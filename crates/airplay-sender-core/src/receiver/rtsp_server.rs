//! Classic RAOP RTSP **server** (OPTIONS / ANNOUNCE / SETUP / RECORD / …).
//!
//! R0.3–R0.5: session setup + ALAC decode + WASAPI playout.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;

use anyhow::{Context, Result};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream, UdpSocket};
use tokio::sync::RwLock;
use tokio::task::JoinHandle;
use tracing::{debug, info, warn};

use super::buffered::{BufferedEngine, BufferedStreamParams, CT_AAC_ELD, CT_ALAC};
use super::decode::SdpAudioInfo;
use super::fairplay_server::FairPlayServerSession;
use super::hap::{build_info_plist, HapConn};
use super::identity::AccessoryIdentity;
use super::pairings::PairingStore;
use super::playout::{parse_rate, parse_volume_db, try_aes_from_sdp, PlayoutEngine};
use crate::crypto::{RaopAesKey, RaopAesMode};
use airplay_crypto::chacha::ControlCipher;

/// Live counters / last-event for the UI.
#[derive(Debug, Clone, Default)]
pub struct ClassicSessionState {
    pub active: bool,
    pub client: Option<String>,
    pub session_id: Option<String>,
    pub last_event: String,
    pub rtp_packets: u64,
    pub announce_sdp_lines: u32,
    pub has_aes: bool,
    pub hap_paired: bool,
    pub setup_pin: String,
}

struct Shared {
    shutdown: Arc<AtomicBool>,
    sessions_active: AtomicU32,
    rtp_packets: Arc<AtomicU64>,
    state: RwLock<ClassicSessionState>,
    identity: AccessoryIdentity,
    friendly_name: String,
    pairings: Arc<std::sync::Mutex<PairingStore>>,
}

/// Background RTSP accept loop + optional RTP drain tasks.
pub struct RtspServerHandle {
    shared: Arc<Shared>,
    accept_task: Option<JoinHandle<()>>,
    port: u16,
}

impl RtspServerHandle {
    /// Bind TCP `port` and start accepting (classic 5000 and/or AirPlay 7000).
    pub async fn start(
        port: u16,
        identity: AccessoryIdentity,
        friendly_name: String,
    ) -> Result<Self> {
        let listener = TcpListener::bind(SocketAddr::from(([0, 0, 0, 0], port)))
            .await
            .with_context(|| format!("bind RTSP receiver on :{port}"))?;
        let bound = listener.local_addr()?.port();
        info!(
            "RTSP receiver listening on 0.0.0.0:{bound} (setup PIN={})",
            identity.pin
        );

        let pairings = Arc::new(std::sync::Mutex::new(
            PairingStore::load_or_create().unwrap_or_else(|e| {
                warn!("Pairing store unavailable ({e:#}) — in-memory only");
                PairingStore::empty()
            }),
        ));

        let shared = Arc::new(Shared {
            shutdown: Arc::new(AtomicBool::new(false)),
            sessions_active: AtomicU32::new(0),
            rtp_packets: Arc::new(AtomicU64::new(0)),
            state: RwLock::new(ClassicSessionState {
                last_event: format!("listening on :{bound}"),
                setup_pin: identity.pin.clone(),
                ..Default::default()
            }),
            identity,
            friendly_name,
            pairings,
        });

        let shared_loop = shared.clone();
        let accept_task = tokio::spawn(async move {
            accept_loop(listener, shared_loop).await;
        });

        Ok(Self {
            shared,
            accept_task: Some(accept_task),
            port: bound,
        })
    }

    /// Second listener sharing the same session/identity state (e.g. :7000 + :5000).
    pub async fn start_additional_port(&self, port: u16) -> Result<JoinHandle<()>> {
        let listener = TcpListener::bind(SocketAddr::from(([0, 0, 0, 0], port)))
            .await
            .with_context(|| format!("bind additional RTSP on :{port}"))?;
        info!("RTSP also listening on 0.0.0.0:{port}");
        let shared = self.shared.clone();
        Ok(tokio::spawn(async move {
            accept_loop(listener, shared).await;
        }))
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    pub async fn snapshot(&self) -> ClassicSessionState {
        let mut s = self.shared.state.read().await.clone();
        s.rtp_packets = self.shared.rtp_packets.load(Ordering::Relaxed);
        s.active = self.shared.sessions_active.load(Ordering::Relaxed) > 0
            || s.active;
        s
    }

    pub fn rtp_packets(&self) -> u64 {
        self.shared.rtp_packets.load(Ordering::Relaxed)
    }

    /// Non-async stop signal (safe from Drop). Accept loop exits on next connection or error.
    pub fn request_stop(&self) {
        self.shared.shutdown.store(true, Ordering::Relaxed);
        if let Some(t) = &self.accept_task {
            t.abort();
        }
    }

    pub async fn stop(mut self) {
        self.shared.shutdown.store(true, Ordering::Relaxed);
        // Nudge accept by connecting to ourselves so accept returns.
        let _ = TcpStream::connect(SocketAddr::from(([127, 0, 0, 1], self.port))).await;
        if let Some(t) = self.accept_task.take() {
            let _ = t.await;
        }
        info!("RTSP receiver stopped");
    }
}

async fn accept_loop(listener: TcpListener, shared: Arc<Shared>) {
    loop {
        if shared.shutdown.load(Ordering::Relaxed) {
            break;
        }
        match listener.accept().await {
            Ok((stream, peer)) => {
                if shared.shutdown.load(Ordering::Relaxed) {
                    break;
                }
                info!("RTSP client connected from {peer}");
                let s = shared.clone();
                tokio::spawn(async move {
                    if let Err(e) = handle_client(stream, peer, s).await {
                        warn!("RTSP client {peer} ended: {e}");
                    }
                });
            }
            Err(e) => {
                if shared.shutdown.load(Ordering::Relaxed) {
                    break;
                }
                warn!("RTSP accept error: {e}");
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
        }
    }
}

struct ConnState {
    cseq: u32,
    session_id: Option<String>,
    sdp_info: SdpAudioInfo,
    has_aes: bool,
    data_sock: Option<Arc<UdpSocket>>,
    control_sock: Option<Arc<UdpSocket>>,
    timing_sock: Option<Arc<UdpSocket>>,
    data_port: u16,
    control_port: u16,
    timing_port: u16,
    playout: Option<PlayoutEngine>,
    /// AirPlay 2 buffered (type 103) TCP + ChaCha path.
    buffered: Option<BufferedEngine>,
    /// Active stream type: 96 realtime, 103 buffered, 0 unknown.
    stream_type: u32,
    hap: HapConn,
    /// FairPlay SAP (iPhone gold path) when client posts /fp-setup.
    fairplay: Option<FairPlayServerSession>,
    /// AES keys from FairPlay unwrap or RSA ANNOUNCE.
    session_aes: Option<RaopAesKey>,
    /// AirPlay 2 type-96 ChaCha stream key (`shk`).
    session_shk: Option<[u8; 32]>,
    /// Encrypted RTSP after pair-verify (accessory: swapped vs controller).
    control_cipher: Option<ControlCipher>,
    /// TCP reverse-events port (AirPlay 2 SETUP phase 1).
    event_port: u16,
}

async fn handle_client(mut stream: TcpStream, peer: SocketAddr, shared: Arc<Shared>) -> Result<()> {
    shared.sessions_active.fetch_add(1, Ordering::Relaxed);
    {
        let mut st = shared.state.write().await;
        st.client = Some(peer.to_string());
        st.last_event = format!("connected {peer}");
    }

    let hap = HapConn::new(&shared.identity, shared.pairings.clone())
        .context("HAP conn identity")?;
    let mut conn = ConnState {
        cseq: 0,
        session_id: None,
        sdp_info: SdpAudioInfo::default(),
        has_aes: false,
        data_sock: None,
        control_sock: None,
        timing_sock: None,
        data_port: 0,
        control_port: 0,
        timing_port: 0,
        playout: None,
        buffered: None,
        stream_type: 0,
        hap,
        fairplay: None,
        session_aes: None,
        session_shk: None,
        control_cipher: None,
        event_port: 0,
    };
    let mut buf = vec![0u8; 64 * 1024];
    let mut carry = Vec::new();
    let mut plain_carry = Vec::new();

    let result = async {
        loop {
            if shared.shutdown.load(Ordering::Relaxed) {
                break;
            }
            let n = stream.read(&mut buf).await.context("read RTSP")?;
            if n == 0 {
                break;
            }
            carry.extend_from_slice(&buf[..n]);

            loop {
                if conn.control_cipher.is_none()
                    && conn.hap.control_key_bytes().is_some()
                    && looks_like_control_frame(&carry)
                {
                    arm_control_cipher(&mut conn);
                }

                if conn.control_cipher.is_some() {
                    let Some(cipher) = conn.control_cipher.as_mut() else {
                        break;
                    };
                    match take_control_block(&carry) {
                        Some((need, _)) => {
                            match cipher.decrypt(&carry[..need]) {
                                Ok(plain) => {
                                    carry.drain(..need);
                                    plain_carry.extend_from_slice(&plain);
                                }
                                Err(e) => {
                                    warn!("Control decrypt failed from {peer}: {e:?}");
                                    carry.clear();
                                    break;
                                }
                            }
                        }
                        None => break,
                    }
                    while let Some((req, rest)) = split_one_request(&plain_carry) {
                        plain_carry = rest;
                        let response =
                            process_request(&req, &mut conn, &shared, peer).await?;
                        if let Some(cipher) = conn.control_cipher.as_mut() {
                            let wire = cipher.encrypt(&response).map_err(|e| {
                                anyhow::anyhow!("control encrypt: {e:?}")
                            })?;
                            stream
                                .write_all(&wire)
                                .await
                                .context("write encrypted RTSP")?;
                        } else {
                            stream
                                .write_all(&response)
                                .await
                                .context("write RTSP response")?;
                        }
                    }
                } else if let Some((req, rest)) = split_one_request(&carry) {
                    carry = rest;
                    let response = process_request(&req, &mut conn, &shared, peer).await?;
                    stream
                        .write_all(&response)
                        .await
                        .context("write RTSP response")?;
                    if conn.hap.verify_complete && conn.control_cipher.is_none() {
                        arm_control_cipher(&mut conn);
                    }
                } else {
                    break;
                }
            }
        }
        Ok::<(), anyhow::Error>(())
    }
    .await;

    if let Some(p) = conn.playout.take() {
        p.stop();
    }
    if let Some(b) = conn.buffered.take() {
        b.stop();
    }
    shared.sessions_active.fetch_sub(1, Ordering::Relaxed);
    {
        let mut st = shared.state.write().await;
        if st.client.as_deref() == Some(&peer.to_string()) {
            st.active = false;
            st.session_id = None;
            st.last_event = format!("client {peer} disconnected");
        }
    }

    result
}

/// Split one full RTSP/HTTP-style request (headers + Content-Length body).
fn split_one_request(buf: &[u8]) -> Option<(Vec<u8>, Vec<u8>)> {
    let header_end = find_header_end(buf)?;
    let headers = std::str::from_utf8(&buf[..header_end]).ok()?;
    let mut content_len = 0usize;
    for line in headers.lines().skip(1) {
        let line = line.trim_end_matches('\r');
        if let Some(rest) = line
            .strip_prefix("Content-Length:")
            .or_else(|| line.strip_prefix("Content-length:"))
            .or_else(|| line.strip_prefix("content-length:"))
        {
            content_len = rest.trim().parse().unwrap_or(0);
        }
    }
    let total = header_end + content_len;
    if buf.len() < total {
        return None;
    }
    Some((buf[..total].to_vec(), buf[total..].to_vec()))
}

fn find_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4)
        .position(|w| w == b"\r\n\r\n")
        .map(|i| i + 4)
}

async fn process_request(
    raw: &[u8],
    conn: &mut ConnState,
    shared: &Arc<Shared>,
    peer: SocketAddr,
) -> Result<Vec<u8>> {
    let (method, uri, headers, body) = parse_request(raw)?;
    let cseq = headers
        .get("cseq")
        .and_then(|v| v.parse().ok())
        .unwrap_or(conn.cseq.wrapping_add(1));
    conn.cseq = cseq;

    let method_u = method.to_uppercase();
    // Keep INFO for session lifecycle; demote keepalives / volume spam.
    let noisy = matches!(
        method_u.as_str(),
        "OPTIONS" | "GET_PARAMETER" | "SET_PARAMETER"
    ) || (method_u == "POST"
        && (uri.contains("feedback")
            || uri.contains("command")
            || uri.contains("audioMode")
            || uri.contains("audio-mode")));
    if noisy {
        debug!(
            "RTSP ← {method} {uri} CSeq={cseq} body={} from {peer}",
            body.len()
        );
    } else {
        info!(
            "RTSP ← {method} {uri} CSeq={cseq} body={} from {peer}",
            body.len()
        );
    }

    match method_u.as_str() {
        "OPTIONS" => {
            Ok(rtsp_ok(
                cseq,
                &[
                    (
                        "Public",
                        "ANNOUNCE, SETUP, RECORD, PAUSE, FLUSH, TEARDOWN, OPTIONS, \
                         GET_PARAMETER, SET_PARAMETER, POST, GET",
                    ),
                    ("Server", "HomeCast/0.1"),
                ],
                b"",
            ))
        }
        "GET" if uri.contains("/info") || uri == "/info" => {
            match build_info_plist(&shared.identity, &shared.friendly_name) {
                Ok(plist) => {
                    info!("GET /info → {} bytes", plist.len());
                    note(shared, format!("GET /info ({})", plist.len())).await;
                    Ok(rtsp_ok(
                        cseq,
                        &[
                            ("Content-Type", "application/x-apple-binary-plist"),
                            ("Server", "HomeCast/0.1"),
                        ],
                        &plist,
                    ))
                }
                Err(e) => {
                    warn!("GET /info failed: {e:#}");
                    Ok(rtsp_status(500, "Internal Server Error", cseq, &[("Server", "HomeCast/0.1")], b""))
                }
            }
        }
        "ANNOUNCE" => {
            let sdp = String::from_utf8_lossy(&body);
            let lines = sdp.lines().count() as u32;
            conn.sdp_info = SdpAudioInfo::parse(&sdp);
            conn.has_aes = conn.sdp_info.aes_key_b64.is_some();
            // Prefer FairPlay unwrap when we completed SAP; else RSA.
            if conn.sdp_info.has_fpaeskey {
                if let Some(ref fp) = conn.fairplay {
                    if let (Some(key_b64), Some(iv_b64)) =
                        (&conn.sdp_info.aes_key_b64, &conn.sdp_info.aes_iv_b64)
                    {
                        use base64::Engine;
                        if let (Ok(ekey), Ok(iv_raw)) = (
                            base64::engine::general_purpose::STANDARD_NO_PAD
                                .decode(key_b64)
                                .or_else(|_| {
                                    base64::engine::general_purpose::STANDARD.decode(key_b64)
                                }),
                            base64::engine::general_purpose::STANDARD_NO_PAD
                                .decode(iv_b64)
                                .or_else(|_| {
                                    base64::engine::general_purpose::STANDARD.decode(iv_b64)
                                }),
                        ) {
                            match fp.unwrap_fpaeskey(&ekey) {
                                Ok(aes_key) if iv_raw.len() == 16 => {
                                    let mut iv = [0u8; 16];
                                    iv.copy_from_slice(&iv_raw);
                                    conn.session_aes = Some(RaopAesKey {
                                        key: aes_key,
                                        iv,
                                        mode: RaopAesMode::Cbc,
                                    });
                                    info!("ANNOUNCE FairPlay AES ready");
                                }
                                Ok(_) => warn!("FairPlay unwrap OK but iv len != 16"),
                                Err(e) => warn!("FairPlay unwrap failed: {e:#}"),
                            }
                        }
                    }
                } else {
                    warn!("ANNOUNCE has fpaeskey but no FairPlay session");
                }
            } else if let Some(aes) = try_aes_from_sdp(&conn.sdp_info) {
                conn.session_aes = Some(aes);
                info!("ANNOUNCE RSA AES ready");
            }
            info!(
                "ANNOUNCE from {peer}: {} bytes, alac={} lpcm={} aes={} fpaeskey={} fmtp={:?}",
                body.len(),
                conn.sdp_info.is_alac,
                conn.sdp_info.is_lpcm,
                conn.session_aes.is_some(),
                conn.sdp_info.has_fpaeskey,
                conn.sdp_info.fmtp
            );
            {
                let mut st = shared.state.write().await;
                st.announce_sdp_lines = lines;
                st.has_aes = conn.session_aes.is_some();
                st.last_event = format!(
                    "ANNOUNCE ({} lines, alac={}, aes={})",
                    lines,
                    conn.sdp_info.is_alac,
                    conn.session_aes.is_some()
                );
            }
            Ok(rtsp_ok(cseq, &[("Server", "HomeCast/0.1")], b""))
        }
        "SETUP" => {
            let transport = headers.get("transport").cloned().unwrap_or_default();
            let ct = headers
                .get("content-type")
                .map(|s| s.to_ascii_lowercase())
                .unwrap_or_default();
            let is_plist = body.starts_with(b"bplist")
                || ct.contains("plist")
                || (!body.is_empty() && transport.is_empty());

            ensure_udp_ports(conn).await?;
            ensure_event_port(conn).await?;
            let sid = conn
                .session_id
                .get_or_insert_with(|| format!("{:08X}", rand::random::<u32>()))
                .clone();

            if is_plist && !body.is_empty() {
                match handle_setup_plist(conn, &body, &shared).await {
                    Ok(plist_body) => {
                        let resp_transport = format!(
                            "RTP/AVP/UDP;unicast;mode=record;server_port={};control_port={};timing_port={}",
                            conn.data_port, conn.control_port, conn.timing_port
                        );
                        info!(
                            "SETUP plist from {peer}: → data={} ctrl={} timing={} event={} Session={sid} resp={}B",
                            conn.data_port,
                            conn.control_port,
                            conn.timing_port,
                            conn.event_port,
                            plist_body.len()
                        );
                        {
                            let mut st = shared.state.write().await;
                            st.session_id = Some(sid.clone());
                            st.last_event = format!(
                                "SETUP plist ok (data={} event={})",
                                conn.data_port, conn.event_port
                            );
                        }
                        Ok(rtsp_ok(
                            cseq,
                            &[
                                ("Session", &sid),
                                ("Transport", &resp_transport),
                                ("Content-Type", "application/x-apple-binary-plist"),
                                ("Server", "HomeCast/0.1"),
                                ("Audio-Jack-Status", "connected; type=analog"),
                            ],
                            &plist_body,
                        ))
                    }
                    Err(e) => {
                        warn!("SETUP plist failed: {e:#}");
                        Ok(rtsp_status(
                            500,
                            "Internal Server Error",
                            cseq,
                            &[("Server", "HomeCast/0.1")],
                            b"",
                        ))
                    }
                }
            } else {
                // Classic RAOP text Transport.
                let resp_transport = format!(
                    "RTP/AVP/UDP;unicast;mode=record;server_port={};control_port={};timing_port={}",
                    conn.data_port, conn.control_port, conn.timing_port
                );
                info!(
                    "SETUP classic from {peer}: Transport={transport} → {resp_transport} Session={sid}"
                );
                {
                    let mut st = shared.state.write().await;
                    st.session_id = Some(sid.clone());
                    st.last_event = format!("SETUP ok (data={})", conn.data_port);
                }
                Ok(rtsp_ok(
                    cseq,
                    &[
                        ("Session", &sid),
                        ("Transport", &resp_transport),
                        ("Server", "HomeCast/0.1"),
                        ("Audio-Jack-Status", "connected; type=analog"),
                    ],
                    b"",
                ))
            }
        }
        "RECORD" => {
            info!(
                "RECORD from {peer} — stream_type={} dataPort={}",
                conn.stream_type, conn.data_port
            );
            if conn.stream_type == 103 {
                // Buffered engine already listening on TCP from SETUP.
                if conn.buffered.is_none() {
                    warn!("RECORD type 103 but buffered engine missing — SETUP incomplete?");
                }
            } else if conn.playout.is_none() {
                let data = conn
                    .data_sock
                    .clone()
                    .context("SETUP must run before RECORD")?;
                let aes = conn
                    .session_aes
                    .or_else(|| try_aes_from_sdp(&conn.sdp_info));
                if conn.session_shk.is_some() {
                    info!("RECORD type 96 ChaCha (shk present)");
                } else if aes.is_none() {
                    if conn.fairplay.as_ref().is_some_and(|f| f.is_complete()) {
                        warn!(
                            "RECORD with FairPlay complete but no session AES — \
                             encrypted RTP will fail ALAC decode (missing ekey unwrap?)"
                        );
                    } else {
                        info!("RECORD without AES (clear ALAC path)");
                    }
                }
                if !conn.sdp_info.is_lpcm && !conn.sdp_info.is_alac {
                    conn.sdp_info.is_alac = true;
                }
                shared.rtp_packets.store(0, Ordering::Relaxed);
                match PlayoutEngine::start(
                    data,
                    conn.control_sock.clone(),
                    conn.timing_sock.clone(),
                    &conn.sdp_info,
                    aes,
                    conn.session_shk,
                    shared.shutdown.clone(),
                    shared.rtp_packets.clone(),
                    peer,
                ) {
                    Ok(engine) => {
                        conn.playout = Some(engine);
                    }
                    Err(e) => {
                        warn!("Playout start failed: {e:#}");
                        {
                            let mut st = shared.state.write().await;
                            st.last_event = format!("playout failed: {e}");
                        }
                    }
                }
            }
            {
                let mut st = shared.state.write().await;
                st.active = true;
                st.client = Some(peer.to_string());
                st.last_event = format!(
                    "RECORD type={} on :{}",
                    conn.stream_type, conn.data_port
                );
            }
            Ok(rtsp_ok(
                cseq,
                &[
                    ("Session", conn.session_id.as_deref().unwrap_or("1")),
                    ("Audio-Latency", "11025"),
                    ("Server", "HomeCast/0.1"),
                ],
                b"",
            ))
        }
        "PAUSE" => {
            apply_rate(conn, 0.0);
            info!("PAUSE from {peer}");
            Ok(rtsp_ok(
                cseq,
                &[
                    ("Session", conn.session_id.as_deref().unwrap_or("1")),
                    ("Server", "HomeCast/0.1"),
                ],
                b"",
            ))
        }
        "FLUSH" => {
            if let Some(ref p) = conn.playout {
                p.flush();
            }
            if let Some(ref b) = conn.buffered {
                b.request_flush();
            }
            Ok(rtsp_ok(
                cseq,
                &[
                    ("Session", conn.session_id.as_deref().unwrap_or("1")),
                    ("RTP-Info", "seq=0;rtptime=0"),
                    ("Server", "HomeCast/0.1"),
                ],
                b"",
            ))
        }
        "TEARDOWN" => {
            info!("TEARDOWN from {peer}");
            if let Some(p) = conn.playout.take() {
                p.stop();
            }
            if let Some(b) = conn.buffered.take() {
                b.stop();
            }
            conn.stream_type = 0;
            {
                let mut st = shared.state.write().await;
                st.active = false;
                st.session_id = None;
                st.last_event = format!("TEARDOWN from {peer}");
            }
            Ok(rtsp_ok(
                cseq,
                &[
                    ("Session", conn.session_id.as_deref().unwrap_or("1")),
                    ("Server", "HomeCast/0.1"),
                ],
                b"",
            ))
        }
        "SET_PARAMETER" => {
            let body_s = String::from_utf8_lossy(&body);
            // Phone volume (AirPlay dB: 0 = max, −144 = mute).
            if let Some(db) = parse_volume_db(&body_s) {
                if let Some(ref p) = conn.playout {
                    p.set_volume_db(db);
                }
                if let Some(ref b) = conn.buffered {
                    b.set_volume_db(db);
                }
            } else if let Some(rate) = parse_rate(&body_s) {
                apply_rate(conn, rate);
            } else if body_s.starts_with("progress:") {
                debug!("SET_PARAMETER progress from {peer}");
            } else if body.len() > 256 {
                // Artwork / metadata — large; don't spam INFO (console I/O).
                debug!("SET_PARAMETER binary/meta {} B from {peer}", body.len());
            } else {
                let preview: String = body_s.chars().take(80).collect();
                debug!("SET_PARAMETER from {peer}: {preview}");
            }
            Ok(rtsp_ok(
                cseq,
                &[
                    ("Session", conn.session_id.as_deref().unwrap_or("1")),
                    ("Server", "HomeCast/0.1"),
                ],
                b"",
            ))
        }
        "GET_PARAMETER" => {
            let vol = conn
                .playout
                .as_ref()
                .map(|p| p.volume_db())
                .or_else(|| conn.buffered.as_ref().map(|b| b.volume_db()))
                .unwrap_or(-15.0);
            let body = format!("volume: {vol:.6}\r\n");
            Ok(rtsp_ok(
                cseq,
                &[
                    ("Session", conn.session_id.as_deref().unwrap_or("1")),
                    ("Server", "HomeCast/0.1"),
                    ("Content-Type", "text/parameters"),
                ],
                body.as_bytes(),
            ))
        }
        // Keepalive / now-playing / mode stubs — accept so iPhone stays happy.
        "POST"
            if uri.contains("feedback")
                || uri.contains("/command")
                || uri.contains("command")
                || uri_path_eq(&uri, "audioMode")
                || uri_path_eq(&uri, "audio-mode")
                || uri_path_eq(&uri, "volume")
                || uri_path_eq(&uri, "action")
                || uri_path_eq(&uri, "player-play")
                || uri_path_eq(&uri, "player-stop")
                || uri_path_eq(&uri, "player-pause")
                || uri_path_eq(&uri, "rate")
                || uri_path_eq(&uri, "scrub")
                || uri_path_eq(&uri, "remote-control") =>
        {
            let body_s = String::from_utf8_lossy(&body);
            if let Some(rate) = parse_rate(&body_s) {
                apply_rate(conn, rate);
            } else if uri.contains("player-pause") || uri_path_eq(&uri, "player-stop") {
                apply_rate(conn, 0.0);
            } else if uri.contains("player-play") {
                apply_rate(conn, 1.0);
            } else {
                debug!("POST {uri} from {peer} ({} B) — ack", body.len());
            }
            Ok(rtsp_ok(
                cseq,
                &[
                    ("Session", conn.session_id.as_deref().unwrap_or("1")),
                    ("Server", "HomeCast/0.1"),
                ],
                b"",
            ))
        }
        "POST" if uri.contains("pair-setup") => {
            match conn.hap.handle_pair_setup(&body) {
                Ok(tlv) => {
                    if conn.hap.paired {
                        let mut st = shared.state.write().await;
                        st.hap_paired = true;
                        st.last_event = "HAP pair-setup complete".into();
                    }
                    Ok(rtsp_ok(
                        cseq,
                        &[
                            ("Content-Type", "application/pairing+tlv8"),
                            ("Server", "HomeCast/0.1"),
                        ],
                        &tlv,
                    ))
                }
                Err(e) => {
                    warn!("pair-setup error: {e:#}");
                    Ok(rtsp_status(500, "Internal Server Error", cseq, &[("Server", "HomeCast/0.1")], b""))
                }
            }
        }
        "POST" if uri.contains("pair-verify") => {
            match conn.hap.handle_pair_verify(&body) {
                Ok(tlv) => {
                    if conn.hap.paired {
                        let mut st = shared.state.write().await;
                        st.hap_paired = true;
                        st.last_event = "HAP pair-verify complete".into();
                    }
                    Ok(rtsp_ok(
                        cseq,
                        &[
                            ("Content-Type", "application/pairing+tlv8"),
                            ("Server", "HomeCast/0.1"),
                        ],
                        &tlv,
                    ))
                }
                Err(e) => {
                    warn!("pair-verify error: {e:#}");
                    Ok(rtsp_status(500, "Internal Server Error", cseq, &[("Server", "HomeCast/0.1")], b""))
                }
            }
        }
        "POST" if uri.contains("fp-setup") => {
            // iPhone gold path: FairPlay SAP (m1/m2 then m3/m4).
            if conn.fairplay.is_none() {
                match FairPlayServerSession::new() {
                    Ok(s) => conn.fairplay = Some(s),
                    Err(e) => {
                        warn!("FairPlay helper unavailable: {e:#}");
                        note(shared, format!("fp-setup failed: {e}")).await;
                        return Ok(rtsp_status(
                            503,
                            "Service Unavailable",
                            cseq,
                            &[("Server", "HomeCast/0.1")],
                            b"",
                        ));
                    }
                }
            }
            match conn.fairplay.as_mut().unwrap().handle(&body) {
                Ok(resp) => {
                    note(shared, format!("fp-setup ok ({} B out)", resp.len())).await;
                    Ok(rtsp_ok(
                        cseq,
                        &[
                            ("Content-Type", "application/octet-stream"),
                            ("Server", "HomeCast/0.1"),
                        ],
                        &resp,
                    ))
                }
                Err(e) => {
                    warn!("fp-setup error: {e:#}");
                    note(shared, format!("fp-setup error: {e}")).await;
                    Ok(rtsp_status(
                        500,
                        "Internal Server Error",
                        cseq,
                        &[("Server", "HomeCast/0.1")],
                        b"",
                    ))
                }
            }
        }
        other => {
            // Prefer 200 OK over 501 — many AirPlay clients hang or glitch on 501.
            debug!("Unhandled RTSP {other} {uri} — accepting as no-op");
            Ok(rtsp_ok(
                cseq,
                &[
                    ("Session", conn.session_id.as_deref().unwrap_or("1")),
                    ("Server", "HomeCast/0.1"),
                ],
                b"",
            ))
        }
    }
}

/// Match last path segment (e.g. `/audioMode` or `rtsp://host/audioMode`).
fn uri_path_eq(uri: &str, name: &str) -> bool {
    let path = uri.split('?').next().unwrap_or(uri);
    path.ends_with(name)
        || path.ends_with(&format!("/{name}"))
        || path.to_ascii_lowercase().ends_with(&name.to_ascii_lowercase())
}

async fn note(shared: &Arc<Shared>, msg: String) {
    let mut st = shared.state.write().await;
    st.last_event = msg;
}

async fn ensure_udp_ports(conn: &mut ConnState) -> Result<()> {
    if conn.data_sock.is_some() {
        return Ok(());
    }
    let data = UdpSocket::bind("0.0.0.0:0").await.context("bind RTP data")?;
    let control = UdpSocket::bind("0.0.0.0:0")
        .await
        .context("bind RTP control")?;
    let timing = UdpSocket::bind("0.0.0.0:0")
        .await
        .context("bind RTP timing")?;
    conn.data_port = data.local_addr()?.port();
    conn.control_port = control.local_addr()?.port();
    conn.timing_port = timing.local_addr()?.port();
    conn.data_sock = Some(Arc::new(data));
    conn.control_sock = Some(Arc::new(control));
    conn.timing_sock = Some(Arc::new(timing));
    info!(
        "Allocated UDP ports data={} control={} timing={}",
        conn.data_port, conn.control_port, conn.timing_port
    );
    Ok(())
}

async fn ensure_event_port(conn: &mut ConnState) -> Result<()> {
    if conn.event_port != 0 {
        return Ok(());
    }
    let listener = tokio::net::TcpListener::bind("0.0.0.0:0")
        .await
        .context("bind event TCP")?;
    let port = listener.local_addr()?.port();
    conn.event_port = port;
    // Accept reverse-event connections in background (best-effort hold-open).
    tokio::spawn(async move {
        loop {
            match listener.accept().await {
                Ok((mut stream, peer)) => {
                    info!("Events TCP from {peer} (port {port})");
                    tokio::spawn(async move {
                        let mut buf = [0u8; 1024];
                        loop {
                            match tokio::io::AsyncReadExt::read(&mut stream, &mut buf).await {
                                Ok(0) | Err(_) => break,
                                Ok(_) => {}
                            }
                        }
                    });
                }
                Err(_) => break,
            }
        }
    });
    info!("Event TCP port {port}");
    Ok(())
}

/// Try FairPlay SUNWRAP of a 72-byte ekey/fpaeskey + 16-byte IV into session AES.
fn try_fairplay_aes_from_blob(
    conn: &mut ConnState,
    ekey: &[u8],
    eiv: Option<&[u8]>,
    source: &str,
) {
    let Some(ref fp) = conn.fairplay else {
        warn!("SETUP {source}: ekey {} B but no FairPlay session", ekey.len());
        return;
    };
    if ekey.len() != 72 {
        warn!(
            "SETUP {source}: ekey len {} (want 72) — skipping unwrap",
            ekey.len()
        );
        return;
    }
    match fp.unwrap_fpaeskey(ekey) {
        Ok(aes_key) => {
            let mut iv = [0u8; 16];
            if let Some(raw) = eiv {
                if raw.len() == 16 {
                    iv.copy_from_slice(raw);
                } else {
                    warn!(
                        "SETUP {source}: eiv len {} (want 16) — using zeros",
                        raw.len()
                    );
                }
            } else {
                warn!("SETUP {source}: no eiv — using zero IV");
            }
            conn.session_aes = Some(RaopAesKey {
                key: aes_key,
                iv,
                mode: RaopAesMode::Cbc,
            });
            conn.has_aes = true;
            info!(
                "SETUP FairPlay AES ready ({source}) key_first4={:02x?} iv_first4={:02x?}",
                &aes_key[..4],
                &iv[..4]
            );
        }
        Err(e) => warn!("SETUP {source}: FairPlay unwrap failed: {e:#}"),
    }
}

/// Pull ekey/eiv (or fpaeskey/aesiv) from a SETUP dict into session AES.
fn apply_setup_encryption(conn: &mut ConnState, dict: &plist::Dictionary, source: &str) {
    // Log et (encryption type) when present — iPhone often sends et=3 (FairPlay AES).
    if let Some(et) = dict.get("et") {
        info!("SETUP {source}: et={et:?}");
    }

    let ekey = dict
        .get("ekey")
        .and_then(|v| v.as_data())
        .or_else(|| dict.get("fpaeskey").and_then(|v| v.as_data()));
    let eiv = dict
        .get("eiv")
        .and_then(|v| v.as_data())
        .or_else(|| dict.get("aesiv").and_then(|v| v.as_data()));

    if let Some(ekey) = ekey {
        info!("SETUP {source}: ekey/fpaeskey {} bytes", ekey.len());
        try_fairplay_aes_from_blob(conn, ekey, eiv, source);
    }
}

/// Handle AirPlay 2 binary-plist SETUP (phase 1 session and/or streams).
async fn handle_setup_plist(
    conn: &mut ConnState,
    body: &[u8],
    shared: &Arc<Shared>,
) -> Result<Vec<u8>> {
    use plist::{Dictionary, Value};

    let value: Value = plist::from_bytes(body).context("parse SETUP plist")?;
    let dict = value
        .as_dictionary()
        .context("SETUP plist root not a dict")?;

    let keys: Vec<_> = dict.keys().cloned().collect();
    info!("SETUP plist keys: {keys:?}");

    // Phase-1 SETUP (iPhone AP2): top-level ekey + eiv after FairPlay SAP.
    // This arrives *before* RECORD — must arm AES here or playout starts clear.
    apply_setup_encryption(conn, dict, "session");

    // Pull encryption material / format if present on streams (phase-2 SETUP).
    let mut buffered_params: Option<BufferedStreamParams> = None;
    if let Some(streams) = dict.get("streams").and_then(|v| v.as_array()) {
        info!("SETUP has {} stream(s)", streams.len());
        for (i, stream) in streams.iter().enumerate() {
            if let Some(sdict) = stream.as_dictionary() {
                let st = sdict
                    .get("type")
                    .and_then(|v| v.as_unsigned_integer())
                    .unwrap_or(0) as u32;
                let af = sdict
                    .get("audioFormat")
                    .and_then(|v| v.as_unsigned_integer())
                    .unwrap_or(0);
                let ct = sdict
                    .get("ct")
                    .and_then(|v| v.as_unsigned_integer())
                    .unwrap_or(0) as u32;
                let spf = sdict
                    .get("spf")
                    .and_then(|v| v.as_unsigned_integer())
                    .unwrap_or(352) as u32;
                info!("  stream[{i}] type={st} audioFormat=0x{af:x} ct={ct} spf={spf}");
                conn.stream_type = st;

                match st {
                    96 => info!(
                        "Audio path: REALTIME type=96 (ChaCha shk / FairPlay AES / clear)"
                    ),
                    103 => info!(
                        "Audio path: BUFFERED type=103 (TCP + shk/ChaCha) — preferred AP2 media path"
                    ),
                    other => info!("Audio path: stream type={other}"),
                }

                if st == 96 || af == 0x40000 || ct == CT_ALAC {
                    conn.sdp_info.is_alac = true;
                    if conn.sdp_info.fmtp.is_none() {
                        conn.sdp_info.fmtp =
                            Some("352 0 16 40 10 14 2 255 0 0 44100".into());
                    }
                }

                // shk = 32-byte ChaCha key (type 96 with AP2 or type 103 buffered).
                if let Some(data) = sdict.get("shk").and_then(|v| v.as_data()) {
                    info!("  stream[{i}] shk {} bytes", data.len());
                    if data.len() == 32 && st == 103 {
                        let mut shk = [0u8; 32];
                        shk.copy_from_slice(data);
                        let scid = sdict
                            .get("streamConnectionID")
                            .and_then(|v| v.as_unsigned_integer());
                        let asc = sdict
                            .get("asc")
                            .and_then(|v| v.as_data())
                            .map(|d| d.to_vec());
                        info!(
                            "  buffered SETUP: scid={scid:?} asc={} B ct={}",
                            asc.as_ref().map(|a| a.len()).unwrap_or(0),
                            ct
                        );
                        buffered_params = Some(BufferedStreamParams {
                            shk,
                            ct: if ct == 0 { CT_AAC_ELD } else { ct },
                            audio_format: af,
                            sample_rate: 44100,
                            spf,
                            asc,
                        });
                    } else if data.len() == 32 && st == 96 {
                        let mut shk = [0u8; 32];
                        shk.copy_from_slice(data);
                        conn.session_shk = Some(shk);
                        info!(
                            "  stream[{i}] type 96 ChaCha shk armed (first4={:02x?})",
                            &shk[..4]
                        );
                    }
                }
                apply_setup_encryption(conn, sdict, &format!("stream[{i}]"));
            }
        }
    }

    if conn.session_aes.is_some() {
        let mut st = shared.state.write().await;
        st.has_aes = true;
    }

    // Start buffered TCP engine during SETUP so dataPort is live before RECORD.
    if let Some(params) = buffered_params {
        if conn.buffered.is_some() {
            if let Some(old) = conn.buffered.take() {
                old.stop();
            }
        }
        // Control UDP still useful for RTCP.
        ensure_udp_ports(conn).await.ok();
        let flush = Arc::new(AtomicBool::new(false));
        match BufferedEngine::start(
            params,
            flush,
            shared.shutdown.clone(),
            shared.rtp_packets.clone(),
        )
        .await
        {
            Ok(engine) => {
                conn.data_port = engine.data_port;
                conn.stream_type = 103;
                conn.buffered = Some(engine);
                info!("Buffered type 103 engine ready on TCP :{}", conn.data_port);
            }
            Err(e) => {
                warn!("Buffered engine start failed: {e:#}");
            }
        }
    }

    let has_streams = dict
        .get("streams")
        .and_then(|v| v.as_array())
        .map(|a| !a.is_empty())
        .unwrap_or(false);

    let mut out = Dictionary::new();
    out.insert(
        "eventPort".into(),
        Value::Integer((conn.event_port as u64).into()),
    );
    out.insert(
        "timingPort".into(),
        Value::Integer((conn.timing_port as u64).into()),
    );

    if has_streams {
        let mut out_streams = Vec::new();
        if let Some(streams) = dict.get("streams").and_then(|v| v.as_array()) {
            for stream in streams {
                let mut s_out = Dictionary::new();
                if let Some(sdict) = stream.as_dictionary() {
                    if let Some(t) = sdict.get("type").cloned() {
                        s_out.insert("type".into(), t);
                    }
                    if let Some(id) = sdict.get("streamConnectionID").cloned() {
                        s_out.insert("streamConnectionID".into(), id);
                    }
                }
                s_out.insert(
                    "dataPort".into(),
                    Value::Integer((conn.data_port as u64).into()),
                );
                s_out.insert(
                    "controlPort".into(),
                    Value::Integer((conn.control_port as u64).into()),
                );
                out_streams.push(Value::Dictionary(s_out));
            }
        }
        if out_streams.is_empty() {
            let mut s_out = Dictionary::new();
            s_out.insert(
                "type".into(),
                Value::Integer((if conn.stream_type != 0 {
                    conn.stream_type
                } else {
                    96
                } as u64)
                    .into()),
            );
            s_out.insert(
                "dataPort".into(),
                Value::Integer((conn.data_port as u64).into()),
            );
            s_out.insert(
                "controlPort".into(),
                Value::Integer((conn.control_port as u64).into()),
            );
            out_streams.push(Value::Dictionary(s_out));
        }
        out.insert("streams".into(), Value::Array(out_streams));
    }

    let mut buf = Vec::new();
    plist::to_writer_binary(&mut buf, &Value::Dictionary(out)).context("encode SETUP response")?;
    Ok(buf)
}

fn apply_rate(conn: &ConnState, rate: f32) {
    let paused = rate < 0.5;
    if let Some(ref p) = conn.playout {
        p.set_paused(paused);
    }
    if let Some(ref b) = conn.buffered {
        b.set_paused(paused);
    }
    info!("Transport rate={rate:.3} paused={paused}");
}

fn arm_control_cipher(conn: &mut ConnState) {
    if conn.control_cipher.is_some() {
        return;
    }
    let Some((ctrl_write, ctrl_read)) = conn.hap.control_key_bytes() else {
        return;
    };
    // Accessory writes with the controller's read key and vice versa.
    conn.control_cipher = Some(ControlCipher::new(ctrl_read, ctrl_write));
    info!("RTSP control channel encrypted (accessory keys swapped)");
}

fn looks_like_control_frame(buf: &[u8]) -> bool {
    if looks_like_rtsp(buf) {
        return false;
    }
    take_control_block(buf).is_some()
}

fn looks_like_rtsp(buf: &[u8]) -> bool {
    const METHODS: [&[u8]; 10] = [
        b"OPTIONS",
        b"POST",
        b"GET",
        b"SETUP",
        b"RECORD",
        b"ANNOUNCE",
        b"TEARDOWN",
        b"FLUSH",
        b"PAUSE",
        b"SET_PARAMETER",
    ];
    METHODS.iter().any(|m| buf.starts_with(m))
}

/// One HomeKit control block: [u16 LE len][ciphertext][16-byte tag].
fn take_control_block(buf: &[u8]) -> Option<(usize, u16)> {
    if buf.len() < 18 {
        return None;
    }
    let block_len = u16::from_le_bytes([buf[0], buf[1]]);
    if block_len == 0 || block_len > 0x8000 {
        return None;
    }
    let need = 2 + block_len as usize + 16;
    if buf.len() < need {
        return None;
    }
    Some((need, block_len))
}

fn parse_request(
    raw: &[u8],
) -> Result<(String, String, HashMap<String, String>, Vec<u8>)> {
    let header_end = find_header_end(raw).context("incomplete RTSP headers")?;
    let header_str = std::str::from_utf8(&raw[..header_end]).context("RTSP headers utf8")?;
    let mut lines = header_str.lines();
    let request_line = lines.next().unwrap_or("").trim_end_matches('\r');
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("").to_string();
    let uri = parts.next().unwrap_or("*").to_string();
    let mut headers = HashMap::new();
    for line in lines {
        let line = line.trim_end_matches('\r');
        if line.is_empty() {
            continue;
        }
        if let Some((k, v)) = line.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }
    let body = raw[header_end..].to_vec();
    Ok((method, uri, headers, body))
}

fn rtsp_ok(cseq: u32, extra: &[(&str, &str)], body: &[u8]) -> Vec<u8> {
    rtsp_status(200, "OK", cseq, extra, body)
}

fn rtsp_status(
    code: u16,
    reason: &str,
    cseq: u32,
    extra: &[(&str, &str)],
    body: &[u8],
) -> Vec<u8> {
    let mut head = format!("RTSP/1.0 {code} {reason}\r\nCSeq: {cseq}\r\n");
    for (k, v) in extra {
        head.push_str(&format!("{k}: {v}\r\n"));
    }
    head.push_str(&format!("Content-Length: {}\r\n\r\n", body.len()));
    let mut out = head.into_bytes();
    out.extend_from_slice(body);
    out
}
