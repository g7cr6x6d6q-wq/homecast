//! Minimal RTSP client for AirPlay 2 session setup.
//!
//! This is a lightweight, custom implementation because the upstream
//! airplay-rtsp crate currently pulls in Unix-only code via airplay-audio.
//!
//! We only implement the parts we need right now:
//! - Basic TCP connection to an AirPlay receiver (usually port 7000)
//! - Sending ANNOUNCE + SETUP for audio streaming
//! - Parsing the response to extract the audio port

use std::collections::HashMap;
use std::net::SocketAddr;
use std::time::Duration;

use anyhow::{Context, Result};

use md5::{Digest, Md5};

// plist is used for modern AirPlay 2 SETUP phase 2 (binary plist containing streams + shk)
use plist;

// Pairing types for transient 3939 flow
use airplay_crypto::chacha::ControlCipher;
use airplay_crypto::keys::SessionKeys;
use airplay_pairing::PairSetup;
use rand::Rng;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpStream, UdpSocket};
use tracing::{debug, info, warn};

const CONTROL_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

async fn connect_with_deadline(
    addr: SocketAddr,
    deadline: Duration,
    connect: impl std::future::Future<Output = std::io::Result<TcpStream>>,
) -> Result<TcpStream> {
    match tokio::time::timeout(deadline, connect).await {
        Ok(result) => result.with_context(|| format!("Failed to connect to AirPlay receiver at {addr}")),
        Err(_) => anyhow::bail!("RTSP TCP connect timed out after {deadline:?} at {addr}"),
    }
}

/// Represents an active RTSP session with an AirPlay receiver.
pub struct RtspSession {
    addr: SocketAddr,
    stream: Option<TcpStream>,
    /// Sequence number for CSeq header (increments per request)
    cseq: u32,
    /// The audio port we should send RTP to (returned by SETUP)
    pub audio_port: Option<u16>,
    /// Session ID returned by the receiver (required for RECORD, TEARDOWN, etc.)
    pub session_id: Option<String>,
    /// Original control address (usually port 7000)
    control_addr: SocketAddr,
    /// Full transport information returned by SETUP
    pub transport: Option<TransportInfo>,

    /// AirPlay 2 session encryption key ("shk"), if known.
    /// Can be set manually via `set_encryption_key` for bring-up/testing,
    /// or populated automatically when we parse modern SETUP responses.
    encryption_key: Option<crate::crypto::AirPlaySessionKey>,

    /// The 32-byte stream key (shk) for RTP audio encryption.
    /// OwnTone/HomePod path: first 32 bytes of the HAP transient SRP shared secret.
    /// (Random shk is an alternate airplay2-rs path; HomePod is more reliable with SRP key.)
    stream_key: Option<[u8; 32]>,

    /// When true, forces the classic order (ANNOUNCE before SETUP).
    /// Useful as a diagnostic when the modern two-phase SETUP flow is rejected.
    use_classic_order: bool,

    /// When true, completely skip the ANNOUNCE step for modern encrypted flows.
    /// Strong diagnostic option — many working AirPlay 2 implementations do not
    /// require ANNOUNCE when the encrypted stream is properly declared via
    /// the plist in SETUP Phase 2.
    skip_announce: bool,

    /// When true, attempt HAP transient pair-setup (PIN 3939) before SETUP.
    /// AirServer / generic receivers often reject or hang on HAP — set false.
    pair_enabled: bool,

    /// Force classic text Transport SETUP only (never binary-plist Phase 1/2).
    /// AirServer Xbox crashes on our modern SETUP plists — use this for RAOP-style receivers.
    force_legacy_setup: bool,

    /// Skip FLUSH after RECORD (legacy RAOP only — HAP AirServer may need FLUSH).
    skip_flush_after_record: bool,

    /// After HAP pair, use first 32 bytes of shared secret as audio shk (OwnTone-style).
    /// AirServer :5000 accepts random shk in SETUP but may only decrypt with HAP secret.
    prefer_hap_audio_shk: bool,

    /// Classic RAOP AES: put rsaaeskey/aesiv in ANNOUNCE SDP and encrypt RTP that way.
    use_aes_raop: bool,
    /// CBC (classic) vs CTR (AirServer docs).
    aes_raop_mode: crate::crypto::RaopAesMode,
    /// AES session key for RAOP (when use_aes_raop).
    aes_raop_keys: Option<crate::crypto::RaopAesKey>,
    /// AirServer path: POST /fp-setup (FairPlay SAP) then ANNOUNCE with fpaeskey.
    use_fairplay_raop: bool,
    /// Keys from a successful FairPlay SAP exchange.
    fairplay_keys: Option<crate::fairplay::FairPlaySessionKeys>,
    /// Classic RAOP session id in RTSP URI path (numeric), matching iPhone style.
    classic_session_id: u64,
    /// Omit `shk` from modern SETUP Phase 2 (clear RTP trial).
    omit_shk: bool,
    /// Stream type for Phase 2: 96 = realtime, 103 = buffered.
    stream_type: u32,
    /// SETUP audioFormat bitmask value (e.g. 0x40000 ALAC, 0x800 PCM 44.1 stereo).
    audio_format: u32,
    /// Compression type: 1=LPCM, 2=ALAC, 4=AAC.
    compression_type: u8,
    /// SETUP `audioMode` ("default" or "media").
    audio_mode: String,

    /// Whether to send preamble commands (OPTIONS + GET /info) before SETUP attempts.
    send_preamble: bool,

    /// AirPlay password (when the receiver requires one).
    /// Used for Digest authentication on 401 challenges.
    airplay_password: Option<String>,

    /// Session UUID used in **both** the RTSP URI path and SETUP plist `sessionUUID`.
    /// airplay2-rs: these MUST match (same string, uppercase).
    session_uuid: String,

    /// Client device ID in MAC form (`AA:BB:CC:DD:EE:FF`) for plist `deviceID` + headers.
    client_device_id: String,

    /// DACP-ID header (hex without colons) — required by many AirPlay 2 receivers.
    dacp_id: String,

    /// Active-Remote header token for DACP control.
    active_remote: String,

    /// Local control UDP port we advertise in Phase 2 (must be a real bound socket).
    local_control_port: u16,

    /// Keep the control UDP socket bound for the session.
    /// HomePod sends RTCP/retransmit to this port; without a listener it gets
    /// ICMP "port unreachable" and often mutes the entire stream (silence).
    #[allow(dead_code)]
    control_socket: Option<std::net::UdpSocket>,

    /// Local timing UDP port advertised in SETUP Phase 1 (must be non-zero).
    local_timing_port: u16,

    /// Keep the timing socket alive for the session lifetime.
    #[allow(dead_code)]
    timing_socket: Option<UdpSocket>,

    /// HomeKit control-channel cipher (set after successful transient pair-setup).
    /// After this is set, all RTSP traffic is framed: [u16_le len][ciphertext][tag].
    control_cipher: Option<ControlCipher>,

    /// True once HAP transient pair-setup completed on this TCP connection.
    paired: bool,

    /// Reverse events TCP (HomePod eventPort). Must stay open for the session.
    #[allow(dead_code)]
    events_stream: Option<TcpStream>,

    /// Background gPTP BMCA yield task (HomePod becomes master; we slave for clock).
    #[allow(dead_code)]
    ptp_task: Option<tokio::task::JoinHandle<()>>,
    buffered_clock: Option<crate::buffered_test::TestClock>,
    buffered_skip_record: bool,
    buffered_stream_id: Option<u64>,

    /// HomePod PTP master clock ID from BMCA (needed for PT=87 sync packets).
    ptp_master_clock_id: Option<[u8; 8]>,

    /// NTP timing server (AirSend path). Kept alive for the session.
    #[allow(dead_code)]
    ntp_server: Option<airplay_timing::NtpTimingServer>,
    /// Extra logging NTP server (counts PT=82 requests at INFO).
    #[allow(dead_code)]
    ntp_log_task: Option<tokio::task::JoinHandle<()>>,

    /// True when SETUP Phase 1 advertised timingProtocol=PTP.
    /// When false (default NTP), RECORD must not start gPTP / set PT=87 clock id.
    use_ptp_timing: bool,

    /// SETUP Phase 2 latencyMin (samples @ 44.1 kHz). Lower = snappier, less retransmit headroom.
    latency_min_samples: u32,
    /// SETUP Phase 2 latencyMax (samples @ 44.1 kHz).
    latency_max_samples: u32,

    /// Classic RAOP first audio RTP sequence (must match FLUSH/RECORD RTP-Info).
    /// iPhone uses a random high value (e.g. 1106), not 0.
    classic_start_seq: u16,
    /// Classic RAOP first audio RTP timestamp (must match FLUSH/RECORD RTP-Info).
    /// iPhone uses a large random value (e.g. ~2.1e9), not min-latency alone.
    classic_start_rtptime: u32,
    /// True for FairPlay / RSA / clear classic RAOP (iPhone-style URI + timeline).
    classic_raop_session: bool,
}

impl RtspSession {
    pub fn new(addr: SocketAddr) -> Self {
        let mut rng = rand::thread_rng();
        // Must match SETUP phase1 sessionUUID (airplay2-rs enforces this).
        let session_uuid = format_uuid_from_u64(rng.gen()).to_uppercase();
        let client_device_id = format_pseudo_mac(&format!("{:012X}", rng.gen::<u64>() & 0xFFFF_FFFF_FFFF));
        let dacp_id = client_device_id.replace(':', "");
        let active_remote = rng.gen::<u32>().to_string();
        Self {
            addr,
            control_addr: addr,
            stream: None,
            cseq: 1,
            audio_port: None,
            session_id: None,
            transport: None,
            encryption_key: None,
            stream_key: None,
            use_classic_order: false,
            skip_announce: true, // modern AirPlay 2 default
            pair_enabled: true,  // HomePod default
            force_legacy_setup: false,
            skip_flush_after_record: false,
            prefer_hap_audio_shk: false,
            use_aes_raop: false,
            use_fairplay_raop: false,
            fairplay_keys: None,
            classic_session_id: rng.gen(),
            aes_raop_mode: crate::crypto::RaopAesMode::Cbc,
            aes_raop_keys: None,
            omit_shk: false,
            stream_type: 96,
            audio_format: 0x40000, // ALAC 44100/16/2
            compression_type: 2,   // ALAC
            audio_mode: "default".to_string(),
            send_preamble: true,
            airplay_password: None,
            session_uuid,
            client_device_id,
            dacp_id,
            active_remote,
            local_control_port: 0, // bound for real in SETUP Phase 2
            control_socket: None,
            local_timing_port: 0,
            timing_socket: None,
            control_cipher: None,
            paired: false,
            events_stream: None,
            ptp_task: None,
            buffered_clock: None,
            buffered_skip_record: false,
            buffered_stream_id: None,
            ptp_master_clock_id: None,
            classic_start_seq: 0,
            classic_start_rtptime: 0,
            classic_raop_session: false,
            ntp_server: None,
            ntp_log_task: None,
            use_ptp_timing: false,
            // Default ~150 ms – 1.5 s (tighter than airplay2-rs 250 ms – 2 s)
            latency_min_samples: 6_615,
            latency_max_samples: 66_150,
        }
    }

    /// Set SETUP stream latency bounds in samples @ 44.1 kHz.
    pub fn set_latency_samples(&mut self, min: u32, max: u32) {
        self.latency_min_samples = min.max(2_205); // ≥50 ms floor
        self.latency_max_samples = max.max(self.latency_min_samples);
    }

    /// Clone of the local control UDP socket (SETUP Phase 2 advertised port).
    /// Used so the RTP sender can send sync from the correct source port.
    pub fn try_clone_control_socket(&self) -> Option<std::net::UdpSocket> {
        self.control_socket
            .as_ref()
            .and_then(|s| s.try_clone().ok())
    }

    /// HomePod's PTP master clock identity after BMCA (for PT=87 audio sync).
    pub fn ptp_master_clock_id(&self) -> Option<[u8; 8]> {
        self.ptp_master_clock_id
    }

    /// RTSP request-URI: `rtsp://<receiver-ip>/<SESSION-UUID>` (UUID must match plist).
    fn rtsp_uri(&self) -> String {
        format!("rtsp://{}/{}", self.addr.ip(), self.session_uuid)
    }

    /// Common Apple headers present on nearly every AirPlay 2 RTSP request.
    fn apple_headers(&self) -> String {
        // iPhone → AirServer gold: classic RAOP requests carry *only*
        // CSeq + User-Agent (plus method-specific Content-* / Transport / etc.).
        // Extra DACP / Device-ID / ProtocolVersion headers are AP2-style and are
        // not present on the working iPhone capture — strip them for classic.
        let classic = self.use_fairplay_raop || self.classic_raop_session;
        if classic {
            // iPhone gold used minimal headers, but Xbox AirServer remote UI
            // (play/pause/next/prev) needs DACP-ID + Active-Remote so it can
            // reach our reverse DACP HTTP server over mDNS.
            format!(
                "CSeq: {}\r\n\
                 User-Agent: AirPlay/950.7.1\r\n\
                 DACP-ID: {}\r\n\
                 Active-Remote: {}\r\n",
                self.cseq, self.dacp_id, self.active_remote
            )
        } else {
            format!(
                "CSeq: {}\r\n\
                 User-Agent: AirPlay/870.6.1\r\n\
                 DACP-ID: {}\r\n\
                 Active-Remote: {}\r\n\
                 X-Apple-Device-ID: {}\r\n\
                 X-Apple-ProtocolVersion: 1\r\n",
                self.cseq, self.dacp_id, self.active_remote, self.client_device_id
            )
        }
    }

    /// Active-Remote token (for reverse DACP mDNS name `iTunes_Ctrl_<token>`).
    pub fn active_remote(&self) -> &str {
        &self.active_remote
    }

    /// DACP-ID token (hex device id without colons).
    pub fn dacp_id(&self) -> &str {
        &self.dacp_id
    }

    /// Local IPv4 address of our side of the RTSP TCP connection (for PTP peer info).
    fn local_ipv4_string(&self) -> Option<String> {
        self.local_ipv4_addr().map(|v| v.to_string())
    }

    /// Local IPv4 of the RTSP TCP socket (SDP o=/c= + RTP data bind).
    pub fn local_ipv4_addr(&self) -> Option<std::net::Ipv4Addr> {
        self.stream
            .as_ref()
            .and_then(|s| s.local_addr().ok())
            .map(|a| a.ip())
            .and_then(|ip| match ip {
                std::net::IpAddr::V4(v4) => Some(v4),
                std::net::IpAddr::V6(v6) => v6.to_ipv4(),
            })
    }

    /// Connect to the receiver over TCP.
    pub async fn connect(&mut self) -> Result<()> {
        let started = std::time::Instant::now();
        info!(receiver = %self.addr, timeout_ms = CONTROL_CONNECT_TIMEOUT.as_millis() as u64,
            "RTSP TCP connect started");
        let stream = match connect_with_deadline(self.addr, CONTROL_CONNECT_TIMEOUT, TcpStream::connect(self.addr)).await {
            Ok(stream) => stream,
            Err(error) => {
                warn!(receiver = %self.addr, elapsed_ms = started.elapsed().as_millis() as u64,
                    error = %format!("{error:#}"), "RTSP TCP connect failed");
                return Err(error);
            }
        };
        info!(elapsed_ms = started.elapsed().as_millis() as u64,
            "Connected to AirPlay receiver at {}", self.addr);
        self.stream = Some(stream);
        Ok(())
    }

    /// Start an audio stream: optional pair → SETUP Phase1/2 → RECORD.
    ///
    /// HomePod path (pair_enabled=true, skip_announce=true):
    /// GET /info → HAP 3939 → OPTIONS → SETUP → RECORD.
    ///
    /// Compatible path (pair_enabled=false): skip HAP; optional ANNOUNCE; SETUP with random shk.
    ///
    /// AirServer FairPlay path (use_fairplay_raop=true):
    /// OPTIONS → POST /fp-setup ×2 → ANNOUNCE (fpaeskey) → classic SETUP → RECORD.
    ///
    /// Env `AIRPLAY_RAOP_CRYPTO` diagnostic override:
    /// - `rsa` — classic RAOP + `a=rsaaeskey` (skip FairPlay SAP)
    /// - `clear` — classic RAOP clear ALAC (et=0 trial)
    /// - `lpcm` — classic RAOP clear L16 big-endian (no ALAC, no crypto)
    /// - unset / `fairplay` — normal FairPlay when flag set
    pub async fn start_audio_session(&mut self, sdp: &str) -> Result<()> {
        let crypto = std::env::var("AIRPLAY_RAOP_CRYPTO")
            .unwrap_or_default()
            .to_lowercase();
        if crypto == "rsa" {
            info!("AIRPLAY_RAOP_CRYPTO=rsa — classic RAOP RSA-AES (no FairPlay)");
            return self.start_classic_rsa_session().await;
        }
        if crypto == "clear" {
            info!("AIRPLAY_RAOP_CRYPTO=clear — classic RAOP clear ALAC (no encryption)");
            return self.start_classic_clear_session().await;
        }
        if crypto == "lpcm" || crypto == "pcm" {
            info!("AIRPLAY_RAOP_CRYPTO=lpcm — classic RAOP clear L16 BE (no ALAC)");
            return self.start_classic_lpcm_session().await;
        }

        // FairPlay classic RAOP (iPhone → AirServer gold path). No HAP.
        if self.use_fairplay_raop {
            return self.start_fairplay_classic_session().await;
        }

        if self.send_preamble {
            info!("GET /info (plaintext) before SETUP...");
            match self.get_info().await {
                Ok(()) => info!("GET /info OK"),
                Err(e) => warn!("GET /info failed (continuing): {e}"),
            }
        }

        if self.pair_enabled {
            if !self.paired {
                info!("HAP transient pair-setup (PIN 3939)...");
                if let Err(e) = self.pair_transient("3939").await {
                    // Do not leave a half-broken control cipher when pair was required.
                    self.control_cipher = None;
                    self.paired = false;
                    anyhow::bail!("HAP pair-setup failed: {e}");
                }
            }
        } else {
            info!("Skipping HAP pair (compatible / AirServer profile)");
            self.control_cipher = None;
            self.paired = false;
        }

        // Modern AP2 path needs a stream key unless omit_shk (clear trial).
        // Legacy RAOP uses AES or clear instead.
        if !self.force_legacy_setup && !self.omit_shk {
            let _ = self.ensure_stream_key();
        }

        if self.force_legacy_setup || self.use_classic_order {
            info!(
                "Legacy/classic path: ANNOUNCE → text SETUP (force_legacy={}, aes_raop={})",
                self.force_legacy_setup, self.use_aes_raop
            );

            // Build SDP: clear ALAC, or RAOP AES with Apple RSA-wrapped key.
            let sdp_body = if self.use_aes_raop {
                let keys = crate::crypto::RaopAesKey::random(self.aes_raop_mode);
                let rsa_ct = crate::crypto::encrypt_aes_key(&keys.key)
                    .map_err(|e| anyhow::anyhow!("RSA wrap AES key failed: {e:?}"))?;
                info!(
                    "RAOP AES ({:?}) keys ready (key first 4: {:02x?}, RSA-wrapped {} bytes)",
                    keys.mode,
                    &keys.key[..4],
                    rsa_ct.len()
                );
                let body = generate_alac_announce_sdp_with_aes(
                    44100,
                    2,
                    352,
                    &rsa_ct,
                    &keys.iv,
                );
                self.aes_raop_keys = Some(keys);
                body
            } else {
                sdp.to_string()
            };

            self.announce(&sdp_body)
                .await
                .map_err(|e| anyhow::anyhow!("ANNOUNCE failed: {e}"))?;
            if self.force_legacy_setup {
                if let Err(e) = self.setup_legacy().await {
                    self.best_effort_teardown().await;
                    return Err(anyhow::anyhow!("SETUP (legacy RAOP) failed: {e}"));
                }
            } else if let Err(e) = self.setup().await {
                self.best_effort_teardown().await;
                return Err(anyhow::anyhow!("SETUP (classic) failed: {e}"));
            }
        } else {
            if !self.skip_announce {
                info!("ANNOUNCE before two-phase SETUP");
                self.announce(sdp)
                    .await
                    .map_err(|e| anyhow::anyhow!("ANNOUNCE failed: {e}"))?;
            } else {
                info!(
                    "Modern flow: skip ANNOUNCE → Phase1 → Phase2 (control encrypted={})",
                    self.control_cipher.is_some()
                );
            }

            if self.send_preamble {
                info!("OPTIONS...");
                match self.send_options().await {
                    Ok(()) => info!("OPTIONS OK"),
                    Err(e) => warn!("OPTIONS failed (continuing): {e}"),
                }
            }

            if let Err(e) = self.setup_phase1().await {
                self.best_effort_teardown().await;
                return Err(anyhow::anyhow!("SETUP Phase 1 failed: {e}"));
            }

            if self.stream_type == 103 {
                if self.buffered_skip_record {
                    info!("BUFFERED TEST: receiver requested skipRecord; omitting RECORD");
                } else {
                    self.record().await.context("Buffered RECORD before stream SETUP failed")?;
                }
                if let Err(e) = self.setup_phase2().await {
                    self.best_effort_teardown().await;
                    return Err(e.context("Buffered stream SETUP failed"));
                }
                return Ok(());
            }

            if let Err(e) = self.setup_phase2().await {
                self.best_effort_teardown().await;
                return Err(anyhow::anyhow!("SETUP Phase 2 failed: {e}"));
            }
        }

        if let Err(e) = self.record().await {
            self.best_effort_teardown().await;
            return Err(anyhow::anyhow!("RECORD failed: {e}"));
        }

        Ok(())
    }

    pub fn set_pair_enabled(&mut self, enabled: bool) {
        self.pair_enabled = enabled;
    }

    pub fn set_force_legacy_setup(&mut self, force: bool) {
        self.force_legacy_setup = force;
    }

    pub fn set_skip_flush_after_record(&mut self, skip: bool) {
        self.skip_flush_after_record = skip;
    }

    pub fn set_prefer_hap_audio_shk(&mut self, prefer: bool) {
        self.prefer_hap_audio_shk = prefer;
    }

    pub fn set_use_aes_raop(&mut self, use_aes: bool) {
        self.use_aes_raop = use_aes;
    }

    pub fn set_use_fairplay_raop(&mut self, use_fp: bool) {
        self.use_fairplay_raop = use_fp;
    }

    pub fn set_aes_raop_mode(&mut self, mode: crate::crypto::RaopAesMode) {
        self.aes_raop_mode = mode;
    }

    pub fn fairplay_keys(&self) -> Option<&crate::fairplay::FairPlaySessionKeys> {
        self.fairplay_keys.as_ref()
    }

    /// Classic RAOP RTSP URI: `rtsp://<ip>/<numeric-session-id>` (iPhone style).
    fn classic_rtsp_uri(&self) -> String {
        format!("rtsp://{}/{}", self.addr.ip(), self.classic_session_id)
    }

    /// URI for session-scoped RTSP methods (RECORD/FLUSH/SET_PARAMETER).
    fn session_request_uri(&self) -> String {
        if self.use_fairplay_raop || self.classic_raop_session {
            self.classic_rtsp_uri()
        } else {
            self.rtsp_uri()
        }
    }

    pub fn set_omit_shk(&mut self, omit: bool) {
        self.omit_shk = omit;
    }

    pub fn set_stream_type(&mut self, t: u32) {
        self.stream_type = t;
    }

    /// Bounded diagnostic handshake without capturing or transmitting source audio.
    pub async fn probe_buffered_setup(&mut self) -> Result<()> {
        self.set_stream_type(103);
        self.set_skip_announce(true);
        self.set_pair_enabled(true);
        self.set_prefer_hap_audio_shk(true);
        self.set_audio_format(0x80000);
        self.set_compression_type(2);
        let result = async {
            self.connect().await?;
            self.start_audio_session("").await?;
            let audio = self.start_buffered_test_playback().await?;
            tokio::time::sleep(Duration::from_millis(500)).await;
            info!("BUFFERED SETUP PROBE PASSED: paired, type103 accepted, media TCP connected, PTP probes answered, rate-1 anchor accepted; no source audio sent");
            drop(audio);
            Ok::<(), anyhow::Error>(())
        }.await;
        self.best_effort_teardown().await;
        result
    }

    /// Setup only: source capture and media transmission remain stopped.
    pub async fn probe_realtime_ptp_setup(&mut self) -> Result<()> {
        self.set_stream_type(96);
        self.set_skip_announce(true);
        self.set_pair_enabled(true);
        self.set_audio_format(0x40000);
        self.set_compression_type(2);
        let result = async {
            self.connect().await?;
            self.start_audio_session("").await?;
            let clock = self.prepare_realtime_ptp_clock().await?;
            for _ in 0..10 {
                tokio::time::sleep(Duration::from_millis(500)).await;
                clock.time()?;
            }
            info!("REALTIME PTP SETUP PROBE PASSED: pairing, type96, RECORD, reachable control port, measured receiver clock; no media sent");
            Ok::<(), anyhow::Error>(())
        }.await;
        self.best_effort_teardown().await;
        result
    }

    pub(crate) async fn prepare_realtime_ptp_clock(&mut self) -> Result<crate::buffered_test::ClockHandle> {
        anyhow::ensure!(self.stream_type == 96 && crate::buffered_test::realtime_ptp_enabled(), "Realtime PTP probe must be explicitly enabled");
        anyhow::ensure!(self.use_ptp_timing, "Realtime PTP test requires timingProtocol=PTP");
        anyhow::ensure!(self.transport.as_ref().and_then(|t| t.control_port).is_some_and(|p| p != 0), "Realtime PTP needs a receiver control port");
        let body = buffered_peer_body(self.control_addr.ip(), &self.local_ipv4_string().context("Missing local address")?)?;
        self.buffered_command("SETPEERS", &body).await?;
        let clock = self.buffered_clock.as_ref().context("No measured PTP clock")?;
        clock.wait_for_exchange().await?;
        let handle = clock.handle();
        let (id, ns) = handle.time()?;
        info!("REALTIME PTP TEST: measured clock ready id={id:02x?} ns={ns}; source capture stopped");
        Ok(handle)
    }

    /// Lab-only buffered start. An accepted anchor alone is not evidence of audible playback.
    pub(crate) async fn start_buffered_test_playback(&mut self) -> Result<crate::buffered_test::TcpAudio> {
        anyhow::ensure!(self.stream_type == 103, "Buffered anchor requires type 103");
        self.buffered_clock.as_ref().context("No buffered test clock")?;
        // Some receivers only follow clocks from SETPEERS, even after session SETUP.
        // Establish the media channel before clock readiness/anchor negotiation.
        // Keep this exact connection for the sender; opening and closing a probe
        // connection would end the receiver's buffered stream.
        let target = self.audio_addr().context("Buffered SETUP returned no dataPort")?;
        let key = self.encryption_key.context("Buffered SETUP returned no audio key")?;
        let mut audio = tokio::task::spawn_blocking(move || crate::buffered_test::TcpAudio::connect(target, key))
            .await?.context("Buffered TCP connect failed")?;
        let mut mode = plist::Dictionary::new();
        mode.insert("audioMode".into(), plist::Value::String(self.audio_mode.clone()));
        let mut mode_body = Vec::new();
        plist::Value::Dictionary(mode).to_writer_binary(&mut mode_body)?;
        self.buffered_command_at("POST", "/audioMode", &mode_body).await?;
        // SETPEERS is an array of address strings, NOT timingPeerInfo dictionaries.
        let body = buffered_peer_body(self.control_addr.ip(), &self.local_ipv4_string().context("Missing local address")?)?;
        self.buffered_command("SETPEERS", &body).await?;
        self.buffered_clock.as_ref().unwrap().wait_for_exchange().await?;
        audio.prime_silence().await?;
        let first_buffered_timestamp = audio.timestamp.wrapping_sub(352);
        // Retry explicit receiver rejections before starting capture. Each attempt
        // chooses a future anchor; no samples have been committed yet.
        for attempt in 0..8 {
            let (clock_id, clock_now) = self.buffered_clock.as_ref().unwrap().playback_time()?;
            let id = u64::from_be_bytes(clock_id);
            let anchor = clock_now + 2_000_000_000;
            let body = buffered_anchor_body_for_stream(id, anchor, first_buffered_timestamp, self.buffered_stream_id);
            match self.buffered_command("SETRATEANCHORTIME", &body).await {
                Ok(()) => {
                    info!("BUFFERED TEST: rate=1 anchor accepted, RTP={first_buffered_timestamp} at network_ns={anchor}, clock={id}, nominal lead=2000ms");
                    return Ok(audio);
                }
                Err(e) if attempt < 7 => { warn!("Buffered anchor attempt {} rejected: {e}", attempt + 1); tokio::time::sleep(Duration::from_millis(500)).await; }
                Err(e) => return Err(e),
            }
        }
        unreachable!()
    }

    async fn buffered_command(&mut self, method: &str, body: &[u8]) -> Result<()> {
        let uri = self.session_request_uri();
        self.buffered_command_at(method, &uri, body).await
    }

    async fn buffered_command_at(&mut self, method: &str, uri: &str, body: &[u8]) -> Result<()> {
        let headers = format!("{method} {uri} RTSP/1.0\r\n{}Content-Type: application/x-apple-binary-plist\r\nContent-Length: {}\r\n\r\n", self.apple_headers(), body.len());
        let mut request = headers.into_bytes();
        request.extend_from_slice(body);
        self.send_request(&request).await.map_err(|e| anyhow::anyhow!("Buffered {method} send failed: {e}"))?;
        let response = self.read_response().await.map_err(|e| anyhow::anyhow!("Buffered {method} response failed: {e}"))?;
        self.cseq += 1;
        info!("BUFFERED TEST: {method} {uri} -> {} {}", response.status_code, response.reason);
        if !response.is_success() {
            warn!("BUFFERED TEST: {method} rejected; body_bytes={}, headers={:?}", response.body.len(), response.headers);
            if let Ok(value) = plist::from_bytes::<plist::Value>(&response.body) {
                warn!("BUFFERED TEST: {method} rejection plist: {value:?}");
            }
        }
        anyhow::ensure!(response.is_success(), "{method} rejected: {} {}", response.status_code, response.reason);
        Ok(())
    }

    pub fn set_audio_format(&mut self, fmt: u32) {
        self.audio_format = fmt;
    }

    pub fn set_compression_type(&mut self, ct: u8) {
        self.compression_type = ct;
    }

    pub fn set_audio_mode(&mut self, mode: &str) {
        self.audio_mode = mode.to_string();
    }

    pub fn aes_raop_keys(&self) -> Option<crate::crypto::RaopAesKey> {
        self.aes_raop_keys
    }

    /// Classic FairPlay RAOP timeline for the RTP sender (seq, rtptime).
    /// Matches FLUSH RTP-Info after RECORD. Default (0, 0) for AP2/HomePod.
    pub fn classic_rtp_timeline(&self) -> (u16, u32) {
        (self.classic_start_seq, self.classic_start_rtptime)
    }

    /// True when this session uses iPhone-style classic RAOP timeline/sync.
    pub fn is_classic_raop_session(&self) -> bool {
        self.classic_raop_session || self.use_fairplay_raop
    }

    /// True when SETUP negotiated LPCM (ct=1) rather than ALAC.
    pub fn is_pcm_stream(&self) -> bool {
        self.compression_type == 1
    }

    /// Classic RAOP with Apple RSA-wrapped AES key (no FairPlay SAP).
    /// Same URI/timeline/setup as the iPhone FairPlay path.
    async fn start_classic_rsa_session(&mut self) -> Result<()> {
        info!(
            "Classic RAOP RSA-AES: session_id={} (no HAP, no FairPlay)",
            self.classic_session_id
        );
        self.control_cipher = None;
        self.paired = false;
        self.classic_raop_session = true;
        self.use_fairplay_raop = false;
        self.use_aes_raop = true;

        info!("OPTIONS (classic RSA path)...");
        match self.send_options().await {
            Ok(()) => info!("OPTIONS OK"),
            Err(e) => warn!("OPTIONS failed (continuing): {e}"),
        }

        let keys = crate::crypto::RaopAesKey::random(self.aes_raop_mode);
        let rsa_ct = crate::crypto::encrypt_aes_key(&keys.key)
            .map_err(|e| anyhow::anyhow!("RSA wrap AES key failed: {e:?}"))?;
        info!(
            "RSA-AES keys ready (mode={:?}, key first4={:02x?}, wrapped {} bytes)",
            keys.mode,
            &keys.key[..4],
            rsa_ct.len()
        );
        let client_ip = self
            .local_ipv4_string()
            .unwrap_or_else(|| self.addr.ip().to_string());
        // Reuse fpaeskey-shaped SDP but with rsaaeskey line via generate_alac_announce_sdp_with_aes,
        // then patch o=/c= to client IP like iPhone.
        let mut sdp_body = generate_alac_announce_sdp_with_aes(
            44100,
            2,
            352,
            &rsa_ct,
            &keys.iv,
        );
        // Upgrade SDP origin/connection to client IP + session id (iPhone shape).
        sdp_body = sdp_body
            .replace(
                "o=- 0 0 IN IP4 0.0.0.0",
                &format!("o=AirTunes {} 0 IN IP4 {client_ip}", self.classic_session_id),
            )
            .replace(
                "c=IN IP4 0.0.0.0",
                &format!("c=IN IP4 {client_ip}"),
            )
            .replace("s=AirPlay", "s=AirTunes");
        if !sdp_body.contains("max-latency") {
            sdp_body = sdp_body.replace(
                "a=min-latency:11025\r\n",
                "a=min-latency:11025\r\na=max-latency:88200\r\n",
            );
        }
        self.aes_raop_keys = Some(keys);

        self.announce_classic(&sdp_body)
            .await
            .map_err(|e| anyhow::anyhow!("ANNOUNCE (RSA classic) failed: {e}"))?;
        if let Err(e) = self.setup_legacy_classic_uri().await {
            self.best_effort_teardown().await;
            return Err(anyhow::anyhow!("SETUP (RSA classic) failed: {e}"));
        }
        if let Err(e) = self.record().await {
            self.best_effort_teardown().await;
            return Err(anyhow::anyhow!("RECORD failed: {e}"));
        }
        Ok(())
    }

    /// Classic RAOP with clear L16 big-endian PCM (no ALAC, no AES).
    /// Isolates whether silence is an ALAC decoder issue on Xbox AirServer.
    async fn start_classic_lpcm_session(&mut self) -> Result<()> {
        info!(
            "Classic RAOP clear LPCM: session_id={} (L16/44100/2 BE)",
            self.classic_session_id
        );
        self.control_cipher = None;
        self.paired = false;
        self.classic_raop_session = true;
        self.use_fairplay_raop = false;
        self.use_aes_raop = false;
        self.aes_raop_keys = None;
        self.compression_type = 1; // LPCM
        self.audio_format = 0x800; // PCM 44.1 stereo

        info!("OPTIONS (classic LPCM path)...");
        match self.send_options().await {
            Ok(()) => info!("OPTIONS OK"),
            Err(e) => warn!("OPTIONS failed (continuing): {e}"),
        }

        let client_ip = self
            .local_ipv4_string()
            .unwrap_or_else(|| self.addr.ip().to_string());
        // RAOP L16: network (big-endian) signed 16-bit stereo @ 44.1 kHz.
        let sdp_body = format!(
            "v=0\r\n\
             o=AirTunes {} 0 IN IP4 {client_ip}\r\n\
             s=AirTunes\r\n\
             c=IN IP4 {client_ip}\r\n\
             t=0 0\r\n\
             m=audio 0 RTP/AVP 96\r\n\
             a=rtpmap:96 L16/44100/2\r\n\
             a=min-latency:11025\r\n\
             a=max-latency:88200\r\n",
            self.classic_session_id
        );

        self.announce_classic(&sdp_body)
            .await
            .map_err(|e| anyhow::anyhow!("ANNOUNCE (LPCM classic) failed: {e}"))?;
        if let Err(e) = self.setup_legacy_classic_uri().await {
            self.best_effort_teardown().await;
            return Err(anyhow::anyhow!("SETUP (LPCM classic) failed: {e}"));
        }
        if let Err(e) = self.record().await {
            self.best_effort_teardown().await;
            return Err(anyhow::anyhow!("RECORD failed: {e}"));
        }
        Ok(())
    }

    /// Classic RAOP with clear ALAC (no AES) — et=0 diagnostic.
    async fn start_classic_clear_session(&mut self) -> Result<()> {
        info!(
            "Classic RAOP clear ALAC: session_id={} (no encryption)",
            self.classic_session_id
        );
        self.control_cipher = None;
        self.paired = false;
        self.classic_raop_session = true;
        self.use_fairplay_raop = false;
        self.use_aes_raop = false;
        self.aes_raop_keys = None;

        info!("OPTIONS (classic clear path)...");
        match self.send_options().await {
            Ok(()) => info!("OPTIONS OK"),
            Err(e) => warn!("OPTIONS failed (continuing): {e}"),
        }

        let client_ip = self
            .local_ipv4_string()
            .unwrap_or_else(|| self.addr.ip().to_string());
        let sdp_body = format!(
            "v=0\r\n\
             o=AirTunes {} 0 IN IP4 {client_ip}\r\n\
             s=AirTunes\r\n\
             c=IN IP4 {client_ip}\r\n\
             t=0 0\r\n\
             m=audio 0 RTP/AVP 96\r\n\
             a=rtpmap:96 AppleLossless\r\n\
             a=fmtp:96 352 0 16 40 10 14 2 255 0 0 44100\r\n\
             a=min-latency:11025\r\n\
             a=max-latency:88200\r\n",
            self.classic_session_id
        );

        self.announce_classic(&sdp_body)
            .await
            .map_err(|e| anyhow::anyhow!("ANNOUNCE (clear classic) failed: {e}"))?;
        if let Err(e) = self.setup_legacy_classic_uri().await {
            self.best_effort_teardown().await;
            return Err(anyhow::anyhow!("SETUP (clear classic) failed: {e}"));
        }
        if let Err(e) = self.record().await {
            self.best_effort_teardown().await;
            return Err(anyhow::anyhow!("RECORD failed: {e}"));
        }
        Ok(())
    }

    /// iPhone → AirServer: OPTIONS → fp-setup×2 → ANNOUNCE(fpaeskey) → classic SETUP → RECORD.
    async fn start_fairplay_classic_session(&mut self) -> Result<()> {
        info!(
            "AirServer FairPlay classic RAOP: session_id={} (no HAP)",
            self.classic_session_id
        );
        self.control_cipher = None;
        self.paired = false;
        self.classic_raop_session = true;

        info!("OPTIONS (FairPlay path)...");
        match self.send_options().await {
            Ok(()) => info!("OPTIONS OK"),
            Err(e) => warn!("OPTIONS failed (continuing): {e}"),
        }

        // FairPlay SAP via fairplay_sap.exe helper (doubletake crypto).
        info!(
            "POST /fp-setup (FairPlay SAP, X-Apple-ET={})...",
            crate::fairplay::APPLE_ET_FAIRPLAY
        );
        let mut fp = crate::fairplay::create_fairplay_client()
            .context("create FairPlay SAP client")?;
        match self.fp_setup_exchange(fp.as_mut()).await {
            Ok(keys) => {
                info!(
                    "FairPlay SAP complete: fpaeskey {} bytes, AES key ready",
                    keys.fpaeskey_blob.len()
                );
                // Wire AES-CBC RTP from FP session key.
                self.aes_raop_keys = Some(crate::crypto::RaopAesKey {
                    key: keys.aes_key,
                    iv: keys.aes_iv,
                    mode: crate::crypto::RaopAesMode::Cbc,
                });
                self.fairplay_keys = Some(keys);
            }
            Err(e) => {
                anyhow::bail!("{e}");
            }
        }

        let keys = self
            .fairplay_keys
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("FairPlay keys missing after SAP"))?;
        // SDP o=/c= must be *our* (sender) IP — iPhone uses the client address.
        // Putting the receiver IP here confuses some stacks about the media source.
        let client_ip = self
            .local_ipv4_string()
            .unwrap_or_else(|| self.addr.ip().to_string());
        let device_name = classic_device_display_name();
        info!("FairPlay ANNOUNCE SDP client_ip={client_ip} device={device_name:?}");
        let sdp_body = generate_alac_announce_sdp_with_fpaeskey_named(
            44100,
            2,
            352,
            self.classic_session_id,
            &client_ip,
            &keys.fpaeskey_blob,
            &keys.aes_iv,
            &device_name,
        );

        self.announce_classic(&sdp_body)
            .await
            .map_err(|e| anyhow::anyhow!("ANNOUNCE (FairPlay) failed: {e}"))?;

        if let Err(e) = self.setup_legacy_classic_uri().await {
            self.best_effort_teardown().await;
            return Err(anyhow::anyhow!("SETUP (FairPlay classic) failed: {e}"));
        }

        if let Err(e) = self.record().await {
            self.best_effort_teardown().await;
            return Err(anyhow::anyhow!("RECORD failed: {e}"));
        }

        Ok(())
    }

    /// Two-round `POST /fp-setup` using a [`FairPlaySapClient`].
    async fn fp_setup_exchange(
        &mut self,
        client: &mut dyn crate::fairplay::FairPlaySapClient,
    ) -> Result<crate::fairplay::FairPlaySessionKeys> {
        let req1 = client.next_request(None).context("fp-setup hello")?;
        let resp1 = self.post_fp_setup(&req1).await.context("fp-setup round 1")?;
        info!("fp-setup round 1: server body {} bytes", resp1.len());

        let req2 = client
            .next_request(Some(&resp1))
            .context("fp-setup client reply (m3)")?;
        if req2.is_empty() {
            anyhow::bail!("fp-setup m3 empty");
        }
        let resp2 = self.post_fp_setup(&req2).await.context("fp-setup round 2")?;
        info!("fp-setup round 2: server body {} bytes", resp2.len());

        // Confirm m4 + wrap AES key into fpaeskey (no further POST).
        let _ = client
            .next_request(Some(&resp2))
            .context("fp-setup finalize (m4 + wrap)")?;
        client.session_keys().context("FairPlay session_keys")
    }

    async fn post_fp_setup(&mut self, body: &[u8]) -> Result<Vec<u8>> {
        let request = format!(
            "POST /fp-setup RTSP/1.0\r\n\
             X-Apple-ET: {}\r\n\
             Content-Type: application/octet-stream\r\n\
             Content-Length: {}\r\n\
             {}\
             \r\n",
            crate::fairplay::APPLE_ET_FAIRPLAY,
            body.len(),
            self.apple_headers(),
        );
        let mut full = request.into_bytes();
        full.extend_from_slice(body);
        self.send_request(&full).await?;
        let response = self.read_response().await?;
        info!(
            "POST /fp-setup → {} {} (body {} bytes)",
            response.status_code,
            response.reason,
            response.body.len()
        );
        if !response.is_success() {
            anyhow::bail!(
                "fp-setup failed: {} {}",
                response.status_code,
                response.reason
            );
        }
        // Every RTSP request must use a unique CSeq (iPhone gold increments each
        // fp-setup / ANNOUNCE / SETUP). Reusing CSeq=2 for all of them confuses
        // response matching and may leave SDP/keys unapplied.
        self.cseq += 1;
        Ok(response.body)
    }

    /// ANNOUNCE using classic numeric session path (FairPlay / iPhone style).
    async fn announce_classic(&mut self, sdp: &str) -> Result<()> {
        let body = sdp.as_bytes();
        let uri = self.classic_rtsp_uri();
        let request = format!(
            "ANNOUNCE {uri} RTSP/1.0\r\n\
             {}\
             Content-Type: application/sdp\r\n\
             Content-Length: {}\r\n\r\n",
            self.apple_headers(),
            body.len()
        );
        let mut full_request = request.into_bytes();
        full_request.extend_from_slice(body);
        info!(
            "ANNOUNCE (classic) {} — SDP {} bytes (CSeq={})",
            uri,
            body.len(),
            self.cseq
        );
        self.send_request(&full_request).await?;
        let response = self.read_response().await?;
        info!(
            "ANNOUNCE response: {} {} (body {} bytes)",
            response.status_code,
            response.reason,
            response.body.len()
        );
        if !response.is_success() {
            anyhow::bail!(
                "ANNOUNCE failed: {} {}",
                response.status_code,
                response.reason
            );
        }
        self.cseq += 1;
        Ok(())
    }

    /// Send ANNOUNCE with SDP describing the audio stream.
    async fn announce(&mut self, sdp: &str) -> Result<()> {
        let body = sdp.as_bytes();
        // Apple-Challenge only with AES keys — bare challenge has closed some stacks
        // with empty status (we saw ANNOUNCE → 0 when challenge+bad key combined).
        let challenge_header = if self.use_aes_raop {
            use base64::Engine;
            use rand::RngCore;
            let mut challenge = [0u8; 16];
            rand::thread_rng().fill_bytes(&mut challenge);
            let challenge_b64 =
                base64::engine::general_purpose::STANDARD_NO_PAD.encode(challenge);
            format!("Apple-Challenge: {challenge_b64}\r\n")
        } else {
            String::new()
        };

        let request = format!(
            "ANNOUNCE rtsp://{}/{} RTSP/1.0\r\n\
             {}\
             {challenge_header}\
             Content-Type: application/sdp\r\n\
             Content-Length: {}\r\n\r\n",
            self.addr.ip(),
            self.addr.port(),
            self.apple_headers(),
            body.len()
        );

        let mut full_request = request.into_bytes();
        full_request.extend_from_slice(body);

        info!(
            "ANNOUNCE send: {} bytes total, SDP {} bytes, aes_raop={}",
            full_request.len(),
            body.len(),
            self.use_aes_raop
        );

        self.send_request(&full_request).await?;
        let response = self.read_response().await?;

        info!(
            "ANNOUNCE response: {} {} (body {} bytes)",
            response.status_code,
            response.reason,
            response.body.len()
        );
        if !response.is_success() {
            anyhow::bail!(
                "ANNOUNCE failed: {} {}",
                response.status_code,
                response.reason
            );
        }

        self.cseq += 1;
        Ok(())
    }

    /// Send SETUP to request an audio channel.
    ///
    /// When a stream encryption key is present (or we are going to encrypt),
    /// this sends a modern AirPlay 2 SETUP Phase 2 request (binary plist)
    /// that includes the `shk` we generated. The receiver will use this key
    /// to decrypt our ChaCha20-Poly1305 protected RTP stream.
    async fn setup(&mut self) -> Result<()> {
        // Best-effort cleanup of any previous partial session state before trying SETUP styles.
        // This prevents a failed modern attempt from poisoning the legacy/classic fallback.
        if self.session_id.is_some() {
            let _ = self.best_effort_teardown().await;
        }

        let use_modern = self.stream_key.is_some() || self.encryption_key.is_some();

        if use_modern {
            // Proper two-phase SETUP for encrypted AirPlay 2:
            // Phase 1: minimal SETUP to establish basic session state / ports
            // Phase 2: modern plist with the encryption key (shk)
            if let Err(e) = self.setup_phase1().await {
                warn!("SETUP Phase 1 failed: {}. Trying classic legacy path...", e);
                return self.setup_legacy().await;
            }

            match self.setup_phase2().await {
                Ok(()) => return Ok(()),
                Err(e) => {
                    warn!("SETUP Phase 2 (modern) failed: {}. Falling back to legacy text SETUP...", e);
                    // Best-effort cleanup again before legacy fallback
                    let _ = self.best_effort_teardown().await;
                    return self.setup_legacy().await;
                }
            }
        }

        // Classic / legacy path (ANNOUNCE first, then this legacy SETUP)
        self.setup_legacy().await
    }

    /// AirPlay 2 SETUP Phase 1 — **AirSend default is NTP** (not PTP).
    ///
    /// Critical: RTSP URI path **must equal** `sessionUUID` in this plist.
    /// AirSend (working Windows→HomePod): TimingProtocol::Ntp + live NtpTimingServer.
    /// Override: AIRPLAY_TIMING=PTP for the PTP/BMCA path.
    async fn setup_phase1(&mut self) -> Result<()> {
        let use_ptp = self.stream_type == 103 || std::env::var("AIRPLAY_TIMING")
            .map(|v| v.eq_ignore_ascii_case("ptp"))
            .unwrap_or(false);
        self.use_ptp_timing = use_ptp;

        if self.stream_type == 103 || crate::buffered_test::realtime_ptp_enabled() {
            let local = self.local_ipv4_addr().context("Buffered test needs a reachable local IPv4")?;
            // Keep the session's advertised clock identity and wire master identical.
            let id = crate::buffered_test::now_ns().to_be_bytes();
            self.buffered_clock = Some(crate::buffered_test::TestClock::start(local.into(), self.control_addr.ip(), id).await
                .context("Cannot start buffered PTP test clock on UDP 319/320")?);
            self.ptp_master_clock_id = Some(id);
        }

        if self.local_timing_port == 0 {
            if use_ptp {
                self.local_timing_port = 319;
                info!("Advertising timingPort=319 for PTP (opt-in via AIRPLAY_TIMING=PTP)");
            } else {
                // Use battle-tested airplay-timing NTP server (same timestamps as PT=84 path).
                // Optionally wrap with a side-channel: we can't dual-bind; log at INFO via RUST_LOG
                // or our thin proxy that reimplements the same wire format with airplay_timing math.
                match start_logging_ntp_server(self.local_ipv4_addr(), TimingClock::Wall).await {
                    Ok((port, handle)) => {
                        self.local_timing_port = port;
                        self.ntp_log_task = Some(handle);
                        info!(
                            "Started NTP timing server on UDP {} (logs each PT=82 from receiver)",
                            port
                        );
                    }
                    Err(e) => {
                        warn!("Logging NTP failed ({e}), using airplay-timing NtpTimingServer");
                        match airplay_timing::NtpTimingServer::start(44100).await {
                            Ok(server) => {
                                self.local_timing_port = server.port();
                                info!("Started NtpTimingServer on UDP {}", self.local_timing_port);
                                self.ntp_server = Some(server);
                            }
                            Err(e2) => {
                                warn!("NtpTimingServer failed ({e2}), bare UDP");
                                let sock = UdpSocket::bind("0.0.0.0:0")
                                    .await
                                    .context("Failed to bind NTP timing UDP")?;
                                self.local_timing_port = sock.local_addr()?.port();
                                self.timing_socket = Some(sock);
                            }
                        }
                    }
                }
            }
        }

        let local_ip = self.local_ipv4_string();
        let (timing_peer_info, timing_peer_list) = if use_ptp {
            let mut addresses = Vec::new();
            if let Some(ip) = local_ip.clone() {
                addresses.push(ip);
            }
            if addresses.is_empty() {
                addresses.push("0.0.0.0".to_string());
            }
            let peer = TimingPeerInfo {
                addresses,
                id: self.session_uuid.clone(),
                // A follower does not advertise its local clock as the
                // grandmaster. Let the receiver retain its elected timeline.
                clock_id: if (self.stream_type == 103 || crate::buffered_test::realtime_ptp_enabled()) && std::env::var("AIRPLAY_PTP_FOLLOW").is_ok_and(|v| v == "1") {
                    None
                } else { self.ptp_master_clock_id.map(u64::from_be_bytes) },
                supports_clock_port_matching_override: self.stream_type != 103,
                device_type: (self.stream_type == 103).then_some(0),
            };
            (Some(peer.clone()), Some(vec![peer]))
        } else {
            (None, None)
        };

        let phase1 = SetupPhase1Request {
            device_id: self.client_device_id.clone(),
            session_uuid: self.session_uuid.clone(),
            timing_port: self.local_timing_port,
            timing_protocol: if use_ptp {
                "PTP".to_string()
            } else {
                "NTP".to_string()
            },
            timing_peer_info,
            timing_peer_list,
            name: (self.stream_type == 103).then(|| "HomeCast".to_string()),
            mac_address: (self.stream_type == 103).then(|| self.client_device_id.clone()),
            group_uuid: (self.stream_type == 103).then(|| self.session_uuid.clone()),
            group_contains_group_leader: (self.stream_type == 103).then_some(false),
        };

        let mut plist_body = Vec::new();
        plist::to_writer_binary(&mut plist_body, &phase1)
            .context("Failed to serialize SETUP Phase 1 binary plist")?;

        // Log keys for diagnostics
        if let Ok(val) = plist::from_bytes::<plist::Value>(&plist_body) {
            if let Some(dict) = val.as_dictionary() {
                info!(
                    "SETUP Phase 1 keys: {:?}",
                    dict.keys().collect::<Vec<_>>()
                );
            }
        }

        info!(
            "SETUP Phase 1: {} bytes, URI path=sessionUUID={}, deviceID={}, timingPort={}, timingProtocol={}, local_ip={:?}, encrypted={}",
            plist_body.len(),
            self.session_uuid,
            self.client_device_id,
            self.local_timing_port,
            phase1.timing_protocol,
            local_ip,
            self.control_cipher.is_some()
        );
        info!("SETUP request URI: {}", self.rtsp_uri());

        let mut response = match self.send_setup_plist(&plist_body).await {
            Ok(r) => r,
            Err(e) => {
                // AirServer Xbox has been observed to hard-close the TCP connection
                // (and crash the UWP app) when it rejects binary-plist SETUP.
                return Err(anyhow::anyhow!(
                    "SETUP Phase 1 request failed (connection may have been reset by receiver): {e}"
                ));
            }
        };

        info!(
            "SETUP Phase 1 response: {} {} (body {} bytes)",
            response.status_code,
            response.reason,
            response.body.len()
        );
        if self.stream_type == 103 {
            if let Ok(plist::Value::Dictionary(fields)) = plist::from_bytes(&response.body) {
                info!("BUFFERED TEST: receiver timingPeerInfo={:?}", fields.get("timingPeerInfo"));
                self.buffered_skip_record = fields.get("skipRecord").and_then(plist::Value::as_boolean).unwrap_or(false);
            }
        }

        if !response.is_success() {
            if !response.body.is_empty() {
                // Try to show plist keys if it's binary plist
                if let Ok(val) = plist::from_bytes::<plist::Value>(&response.body) {
                    warn!("SETUP Phase 1 error plist: {:?}", val);
                } else {
                    warn!(
                        "SETUP Phase 1 error body: {}",
                        String::from_utf8_lossy(&response.body)
                    );
                }
            }
            anyhow::bail!(
                "SETUP Phase 1 failed: {} {} (paired={}, control_encrypted={})",
                response.status_code,
                response.reason,
                self.paired,
                self.control_cipher.is_some()
            );
        }

        if self.stream_type == 103 && std::env::var("AIRPLAY_PTP_FOLLOW").is_ok_and(|v| v == "1") {
            if let Some(clock_id) = plist::from_bytes::<plist::Value>(&response.body).ok()
                .and_then(|v| v.as_dictionary()?.get("timingPeerInfo")?.as_dictionary()?.get("ClockID").cloned()) {
                let mut setup = plist::from_bytes::<plist::Value>(&plist_body)?;
                let fields = setup.as_dictionary_mut().unwrap();
                fields.get_mut("timingPeerInfo").unwrap().as_dictionary_mut().unwrap().insert("ClockID".into(), clock_id.clone());
                for peer in fields.get_mut("timingPeerList").unwrap().as_array_mut().unwrap() {
                    peer.as_dictionary_mut().unwrap().insert("ClockID".into(), clock_id.clone());
                }
                let mut updated = Vec::new();
                setup.to_writer_binary(&mut updated)?;
                self.cseq += 1;
                response = self.send_setup_plist(&updated).await?;
                info!("BUFFERED TEST: session timeline refresh clock={clock_id:?} -> {} {}", response.status_code, response.reason);
                anyhow::ensure!(response.is_success(), "Receiver rejected followed timeline refresh");
            }
        }
        if let Some(sid) = Self::parse_session_id(&response) {
            self.session_id = Some(sid.clone());
            info!("Phase 1 Session header: {}", sid);
        } else if self.session_id.is_none() {
            self.session_id = Some(self.session_uuid.clone());
        }

        let mut transport = Self::parse_transport_header(&response);
        if let Ok(plist_ports) = parse_setup_ports_from_plist(&response.body) {
            if transport.server_port.is_none() {
                transport.server_port = plist_ports.data_port;
            }
            if transport.control_port.is_none() {
                transport.control_port = plist_ports.control_port.or(plist_ports.event_port);
            }
            if transport.timing_port.is_none() {
                transport.timing_port = plist_ports.timing_port;
            }
            if let Some(ep) = plist_ports.event_port {
                info!("Phase 1 eventPort={}", ep);
                // Reverse events TCP must stay open (airplay2-rs keeps it for the session).
                let events_addr = SocketAddr::new(self.addr.ip(), ep);
                match tokio::time::timeout(
                    Duration::from_secs(2),
                    TcpStream::connect(events_addr),
                )
                .await
                {
                    Ok(Ok(stream)) => {
                        info!("Events TCP connected to {} (holding open)", events_addr);
                        self.events_stream = Some(stream);
                    }
                    Ok(Err(e)) => warn!("Events port connect failed (continuing): {}", e),
                    Err(_) => warn!("Events port connect timed out (continuing)"),
                }
            }
            if let Some(tp) = plist_ports.timing_port {
                info!("Phase 1 receiver timingPort={}", tp);
            }
        }

        self.transport = Some(transport);
        self.cseq += 1;
        Ok(())
    }

    /// AirPlay 2 SETUP Phase 2 — streams array with ALAC + optional `shk`.
    async fn setup_phase2(&mut self) -> Result<()> {
        let shk_bytes: Vec<u8> = if self.omit_shk {
            info!("SETUP Phase 2: omit_shk=true (no ChaCha key — clear RTP expected)");
            self.encryption_key = None;
            self.stream_key = None;
            Vec::new()
        } else {
            let key = self.ensure_stream_key();
            self.encryption_key = Some(key);
            key.to_vec()
        };

        // CRITICAL (airplay2-rs): bind a real UDP control socket *before* SETUP phase 2.
        // HomePod sends RTCP / retransmit requests here. An advertised but unbound port
        // yields ICMP port-unreachable and the receiver often mutes → total silence.
        if self.control_socket.is_none() {
            let sock = std::net::UdpSocket::bind("0.0.0.0:0")
                .context("Failed to bind local control UDP (RTCP) socket")?;
            sock.set_nonblocking(true)
                .context("control UDP set_nonblocking failed")?;
            let port = sock.local_addr()?.port();
            self.local_control_port = port;
            self.control_socket = Some(sock);
            info!(
                "Control UDP bound on port {} (held open for RTCP — required to avoid mute)",
                port
            );
        }

        // ALAC magic cookie only when ct=ALAC. LPCM needs no asc.
        let asc = if self.compression_type == 2 {
            let alac_fmt = if self.stream_type == 103 {
                anyhow::ensure!(self.audio_format == 0x80000, "Buffered test requires 24-bit ALAC format");
                crate::buffered_test::alac_format()
            } else { alac_encoder::FormatDescription::alac(44100.0, 352, 2) };
            let alac_enc = alac_encoder::AlacEncoder::new(&alac_fmt);
            let magic_cookie = alac_enc.magic_cookie().to_vec();
            info!(
                "ALAC magic cookie (asc) length={} bytes for SETUP phase 2",
                magic_cookie.len()
            );
            Some(magic_cookie)
        } else {
            info!(
                "SETUP Phase 2: LPCM/other ct={} — no ALAC magic cookie",
                self.compression_type
            );
            None
        };

        info!(
            "SETUP latency_min={} samples (~{} ms), latency_max={} samples (~{} ms)",
            self.latency_min_samples,
            self.latency_min_samples * 1000 / 44100,
            self.latency_max_samples,
            self.latency_max_samples * 1000 / 44100
        );
        let stream_def = StreamDef {
            stream_type: self.stream_type, // 96 realtime / 103 buffered
            audio_format: self.audio_format,
            audio_format_index: (self.stream_type == 103).then_some(19),
            audio_mode: self.audio_mode.clone(),
            sample_rate: 44100,
            ct: self.compression_type,
            control_port: self.local_control_port,
            is_media: true,
            latency_min: (self.stream_type != 103).then_some(self.latency_min_samples),
            latency_max: (self.stream_type != 103).then_some(self.latency_max_samples),
            shk: shk_bytes,
            asc,
            spf: 352,
            supports_dynamic_stream_id: true,
            stream_connection_id: rand::thread_rng().gen(),
        };

        let request_body = SetupPhase2Request {
            streams: vec![stream_def],
        };

        let mut plist_body = Vec::new();
        plist::to_writer_binary(&mut plist_body, &request_body)
            .context("Failed to serialize SETUP Phase 2 binary plist")?;

        info!(
            "SETUP Phase 2: streams type={} ct={} spf=352 audioFormat=0x{:x} omit_shk={} ({} bytes plist)",
            self.stream_type,
            self.compression_type,
            self.audio_format,
            self.omit_shk,
            plist_body.len()
        );

        let response = self
            .send_setup_plist(&plist_body)
            .await
            .context("SETUP Phase 2 request failed")?;

        debug!(
            "SETUP Phase 2 response: {} {} (body {} bytes)",
            response.status_code,
            response.reason,
            response.body.len()
        );

        if !response.is_success() {
            if !response.body.is_empty() {
                warn!(
                    "SETUP Phase 2 error body (utf8 lossy): {}",
                    String::from_utf8_lossy(&response.body)
                );
            }
            anyhow::bail!(
                "SETUP Phase 2 failed: {} {}",
                response.status_code,
                response.reason
            );
        }

        if let Some(sid) = Self::parse_session_id(&response) {
            self.session_id = Some(sid);
        }

        let mut transport = Self::parse_transport_header(&response);
        if self.stream_type == 103 {
            if let Ok(plist::Value::Dictionary(fields)) = plist::from_bytes(&response.body) {
                info!("BUFFERED TEST: stream SETUP response={fields:?}");
                self.buffered_stream_id = fields.get("streams").and_then(plist::Value::as_array)
                    .and_then(|s| s.first()).and_then(plist::Value::as_dictionary)
                    .and_then(|s| s.get("streamID"))
                    .and_then(|v| v.as_unsigned_integer().or_else(|| v.as_signed_integer().map(|v| v as u64)));
            }
        }
        if let Ok(plist_ports) = parse_setup_ports_from_plist(&response.body) {
            if let Some(dp) = plist_ports.data_port {
                transport.server_port = Some(dp);
                self.audio_port = Some(dp);
                info!("Phase 2: dataPort={} (from plist)", dp);
            }
            if let Some(cp) = plist_ports.control_port {
                transport.control_port = Some(cp);
                info!("Phase 2: controlPort={}", cp);
            }
        }

        if self.audio_port.is_none() {
            if let Some(port) = transport.server_port {
                self.audio_port = Some(port);
            }
        }

        if self.audio_port.is_none() {
            warn!(
                "SETUP Phase 2 succeeded but no dataPort found yet — \
                 will fail later if RECORD expects a port"
            );
        } else {
            info!("Phase 2: RTP audio will target port {}", self.audio_port.unwrap());
        }

        self.transport = Some(transport);
        self.cseq += 1;
        Ok(())
    }

    /// Send a SETUP request with binary-plist body (+ Digest retry if password set).
    async fn send_setup_plist(&mut self, plist_body: &[u8]) -> Result<RtspResponse> {
        let uri = self.rtsp_uri();
        // After Phase 1, receivers expect the RTSP Session header on later commands.
        let session_hdr = self
            .session_id
            .as_ref()
            .map(|s| format!("Session: {}\r\n", s))
            .unwrap_or_default();
        let headers = format!(
            "SETUP {} RTSP/1.0\r\n\
             {}\
             {}\
             Content-Type: application/x-apple-binary-plist\r\n\
             Content-Length: {}\r\n\r\n",
            uri,
            self.apple_headers(),
            session_hdr,
            plist_body.len()
        );

        let mut full = headers.into_bytes();
        full.extend_from_slice(plist_body);

        self.send_request(&full).await?;
        let mut response = self.read_response().await?;

        if response.status_code == 401 {
            if let Some(password) = self.airplay_password.clone() {
                info!("SETUP got 401 — retrying with Digest auth");
                if let Some(auth_header) = response.header("www-authenticate") {
                    info!("WWW-Authenticate: {}", auth_header);
                    if let Some((realm, nonce)) = parse_digest_challenge(auth_header) {
                        let username = "AirPlay";
                        let response_hash = self.compute_digest_response(
                            username,
                            &password,
                            &realm,
                            &nonce,
                            "SETUP",
                            &uri,
                        );
                        let auth_line = format!(
                            r#"Authorization: Digest username="{}", realm="{}", nonce="{}", uri="{}", response="{}""#,
                            username, realm, nonce, uri, response_hash
                        );
                        let headers = format!(
                            "SETUP {} RTSP/1.0\r\n\
                             {}\
                             {}\r\n\
                             Content-Type: application/x-apple-binary-plist\r\n\
                             Content-Length: {}\r\n\r\n",
                            uri,
                            self.apple_headers(),
                            auth_line,
                            plist_body.len()
                        );
                        let mut full = headers.into_bytes();
                        full.extend_from_slice(plist_body);
                        self.send_request(&full).await?;
                        response = self.read_response().await?;
                    }
                }
            } else {
                warn!("SETUP 401 but no airplay_password set (export AIRPLAY_PIN=...)");
            }
        }

        Ok(response)
    }

    /// Classic RAOP text SETUP (Transport header only — no binary plist).
    /// Safe for AirServer Xbox; modern Phase1 plists have crashed that app.
    async fn setup_legacy(&mut self) -> Result<()> {
        self.setup_legacy_with_uri(&format!(
            "rtsp://{}/{}",
            self.addr.ip(),
            self.addr.port()
        ))
        .await
    }

    /// Classic SETUP with iPhone-style `rtsp://ip/<session-id>` URI.
    async fn setup_legacy_classic_uri(&mut self) -> Result<()> {
        let uri = self.classic_rtsp_uri();
        self.setup_legacy_with_uri(&uri).await
    }

    async fn setup_legacy_with_uri(&mut self, uri: &str) -> Result<()> {
        // Clear/legacy RAOP is classic for timeline + OPTIONS keepalive (not /feedback).
        self.classic_raop_session = true;

        // Bind control/timing to the same local IPv4 as the RTSP socket (SDP client IP).
        // Binding 0.0.0.0 can make PT=84 leave from a different source IP than RTP data
        // on multi-homed PCs; Xbox then tracks packets (PT=85) but never plays (no sync).
        let bind_ip = self.local_ipv4_addr();
        let control_bind: SocketAddr = match bind_ip {
            Some(ip) => SocketAddr::from((ip, 0)),
            None => "0.0.0.0:0".parse().unwrap(),
        };

        // Bind real local control/timing ports so Transport is complete.
        if self.local_control_port == 0 || self.control_socket.is_none() {
            let sock = std::net::UdpSocket::bind(control_bind)
                .context("bind legacy control UDP")?;
            sock.set_nonblocking(true).ok();
            self.local_control_port = sock.local_addr()?.port();
            info!(
                "Control UDP bound to {} (sync source must match RTP/SDP IP)",
                sock.local_addr()?
            );
            self.control_socket = Some(sock);
        }
        if self.local_timing_port == 0 {
            // Prefer logging NTP so we can confirm AirServer PT=82 → our PT=83.
            // iPhone capture shows continuous timing exchange is required for playout.
            match start_logging_ntp_server(bind_ip, TimingClock::ClassicPeer).await {
                Ok((port, handle)) => {
                    self.local_timing_port = port;
                    self.ntp_log_task = Some(handle);
                    info!(
                        "Started logging NTP timing server on {} port {} (PT=82/83)",
                        bind_ip
                            .map(|i| i.to_string())
                            .unwrap_or_else(|| "0.0.0.0".into()),
                        port
                    );
                }
                Err(e) => {
                    warn!("Logging NTP failed ({e}), trying airplay-timing NtpTimingServer");
                    match airplay_timing::NtpTimingServer::start(44100).await {
                        Ok(server) => {
                            self.local_timing_port = server.port();
                            self.ntp_server = Some(server);
                            info!(
                                "Started NtpTimingServer on UDP {}",
                                self.local_timing_port
                            );
                        }
                        Err(e2) => {
                            warn!("NtpTimingServer failed ({e2}), bare UDP (no PT=83 replies!)");
                            let sock = UdpSocket::bind(control_bind).await?;
                            self.local_timing_port = sock.local_addr()?.port();
                            self.timing_socket = Some(sock);
                        }
                    }
                }
            }
        }

        // Match iPhone Transport order: timing_port then control_port (no interleaved).
        let request = format!(
            "SETUP {uri} RTSP/1.0\r\n\
             {}\
             Transport: RTP/AVP/UDP;unicast;mode=record;timing_port={};control_port={}\r\n\r\n",
            self.apple_headers(),
            self.local_timing_port,
            self.local_control_port
        );

        info!(
            "Legacy SETUP Transport control_port={} timing_port={}",
            self.local_control_port, self.local_timing_port
        );

        self.send_request(request.as_bytes()).await?;
        let response = self.read_response().await?;

        info!(
            "Legacy SETUP response: {} {} (body {} bytes)",
            response.status_code,
            response.reason,
            response.body.len()
        );
        if !response.is_success() {
            anyhow::bail!(
                "Legacy SETUP failed: {} {}",
                response.status_code,
                response.reason
            );
        }

        let transport = Self::parse_transport_header(&response);

        if let Some(port) = transport.server_port {
            self.audio_port = Some(port);
            info!("Receiver allocated audio port: {}", port);
        } else {
            anyhow::bail!("Could not find server_port in SETUP Transport header");
        }

        self.transport = Some(transport.clone());

        if let Some(sid) = Self::parse_session_id(&response) {
            self.session_id = Some(sid.clone());
            info!("Legacy Session header: {}", sid);
        } else {
            // Some RAOP stacks omit Session; invent one for RECORD.
            let fake = format!("{:08X}", rand::random::<u32>());
            warn!("No Session header in SETUP — using synthetic Session={fake}");
            self.session_id = Some(fake);
        }

        self.cseq += 1;
        Ok(())
    }

    /// Send RECORD to tell the receiver to start playing the audio stream.
    /// Must be called after successful SETUP.
    ///
    /// RTP-Info / FLUSH timeline must match the first RTP audio packet.
    /// airplay2-rs uses seq=0, rtptime=0 for AP2. iPhone FairPlay uses a random
    /// high seq + rtptime and puts them on FLUSH (RECORD often has no RTP-Info).
    ///
    /// Classic iPhone order (gold pcap):
    /// GET_PARAMETER volume → RECORD → SET_PARAMETER volume → FLUSH(RTP-Info).
    pub async fn record(&mut self) -> Result<()> {
        let session_id = self.session_id.as_ref()
            .context("No session ID available — SETUP must be called first")?
            .clone();

        // Classic RAOP: iPhone-style random high timeline (capture: seq=1106,
        // rtptime≈2.19e9). Fixed 0/11025 left AirServer latched but silent.
        // AP2/HomePod: airplay2-rs uses seq=0, rtptime=0.
        let classic = self.classic_raop_session || self.use_fairplay_raop;
        let (start_seq, start_rtptime) = if classic {
            use rand::Rng;
            let mut rng = rand::thread_rng();
            let seq = rng.gen::<u16>().max(1);
            // Keep high bit set so timestamp looks like a long-running stream clock.
            let ts = (rng.gen::<u32>() & 0x7fff_ffff) | 0x8000_0000;
            (seq, ts)
        } else {
            (0u16, 0u32)
        };
        self.classic_start_seq = start_seq;
        self.classic_start_rtptime = start_rtptime;

        let uri = self.session_request_uri();

        // iPhone: GET_PARAMETER volume right after SETUP, before RECORD.
        if classic {
            if let Err(e) = self.get_parameter_volume().await {
                warn!("GET_PARAMETER volume failed (continuing): {e}");
            }
        }

        // iPhone RECORD is minimal: no Session, no Range, no RTP-Info.
        let request = if self.stream_type == 103 {
            format!("RECORD {uri} RTSP/1.0\r\n{}\r\n", self.apple_headers())
        } else if classic {
            format!(
                "RECORD {uri} RTSP/1.0\r\n\
                 {}\
                 \r\n",
                self.apple_headers(),
            )
        } else {
            format!(
                "RECORD {uri} RTSP/1.0\r\n\
                 {}\
                 Session: {}\r\n\
                 Range: npt=0-\r\n\
                 RTP-Info: seq={};rtptime={}\r\n\r\n",
                self.apple_headers(),
                session_id,
                start_seq,
                start_rtptime
            )
        };

        self.send_request(request.as_bytes()).await?;
        let response = self.read_response().await?;

        debug!("RECORD response: {} {}", response.status_code, response.reason);

        if !response.is_success() {
            anyhow::bail!("RECORD failed: {} {}", response.status_code, response.reason);
        }

        info!(
            "RECORD successful uri={uri} classic_timeline=seq={start_seq};rtptime={start_rtptime} — RTP sender must match"
        );
        self.cseq += 1;

        // iPhone gold: volume -20 dB after RECORD (opens playout).
        if classic {
            let v: f32 = std::env::var("AIRPLAY_VOLUME_DB")
                .ok()
                .and_then(|s| s.parse().ok())
                .unwrap_or(-20.0);
            match self.set_volume(v).await {
                Ok(()) => info!("Classic volume {v} dB set after RECORD (FLUSH deferred)"),
                Err(e) => warn!("Classic volume after RECORD failed: {e}"),
            }
            // iPhone gold: first PT=84 + PT=96 land *before* FLUSH. Session layer
            // must start RTP then call flush_classic() with this timeline.
            info!(
                "Classic FLUSH deferred until RTP is flowing (timeline seq={start_seq};rtptime={start_rtptime})"
            );
        } else if self.stream_type == 103 {
            info!("BUFFERED TEST: skipping realtime FLUSH before stream SETUP");
        } else if self.skip_flush_after_record || self.force_legacy_setup {
            info!("Skipping FLUSH after RECORD (legacy path)");
        } else if let Err(e) = self.flush(start_seq, start_rtptime).await {
            warn!("FLUSH after RECORD failed (continuing): {}", e);
        }

        // /feedback is AP2 — AirServer classic returns 500 and may tear down TCP.
        // Classic path: OPTIONS keepalive only (matches iPhone capture).
        if classic {
            match self.send_options().await {
                Ok(()) => info!("OPTIONS keepalive after classic RECORD OK"),
                Err(e) => warn!("OPTIONS after classic RECORD failed: {e}"),
            }
        } else {
            match self.feedback().await {
                Ok(()) => info!("Immediate /feedback after RECORD OK"),
                Err(e) => warn!("Immediate /feedback after RECORD failed: {e}"),
            }
        }

        // Only run gPTP when SETUP negotiated PTP. NTP sessions stay on NtpTimingServer + PT=84.
        if self.buffered_clock.is_some() {
            info!("BUFFERED TEST: PTP master already running before SETUP/RECORD");
        } else if self.use_ptp_timing {
            info!("SETUP used PTP — starting gPTP master/BMCA after RECORD");
            self.start_ptp_bmca_yield().await;
        } else {
            info!("SETUP used NTP — skipping gPTP (sync will be PT=84 NTP)");
            self.ptp_master_clock_id = None;
        }

        Ok(())
    }

    /// gPTP timing for HomePod.
    ///
    /// Default: **we stay PTP master** (Priority1=120 < HomePod's 248) so the HomePod
    /// slaves to *our* clock. Yield-to-HomePod (Priority1=250) left offset_ns=0 and
    /// PT=87 wall times in the wrong domain → silence despite valid RTP.
    ///
    /// Override: `AIRPLAY_PTP_YIELD=1` for Mac-style yield (HomePod master).
    async fn start_ptp_bmca_yield(&mut self) {
        use airplay_timing::{
            send_ptp_announce, send_ptp_sync, ClockOffset, PTP_EVENT_PORT, PTP_GENERAL_PORT,
        };
        use tokio::net::UdpSocket;

        self.timing_socket = None;
        if let Some(old) = self.ptp_task.take() {
            old.abort();
        }

        let yield_mode = std::env::var("AIRPLAY_PTP_YIELD")
            .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
            .unwrap_or(false);

        let master_ip = self.addr.ip();

        if yield_mode {
            info!(
                "PTP YIELD mode (AIRPLAY_PTP_YIELD=1): Priority1=250 → HomePod becomes master"
            );
            let (offset_tx, mut offset_rx) =
                tokio::sync::watch::channel(ClockOffset::default());
            let (clock_id_tx, clock_id_rx) = tokio::sync::oneshot::channel::<[u8; 8]>();
            self.ptp_task = Some(tokio::spawn(async move {
                if let Err(e) =
                    airplay_timing::run_bmca_yield_flow(master_ip, 250, offset_tx, clock_id_tx)
                        .await
                {
                    warn!("BMCA yield flow ended with error: {}", e);
                }
            }));
            match tokio::time::timeout(Duration::from_secs(4), clock_id_rx).await {
                Ok(Ok(clock_id)) => {
                    info!("BMCA: HomePod clock ID = {:02x?}", clock_id);
                    self.ptp_master_clock_id = Some(clock_id);
                }
                _ => warn!("BMCA yield: no HomePod clock ID"),
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
            let offset = *offset_rx.borrow_and_update();
            info!("BMCA slave offset_ns={}", offset.offset_ns);
            return;
        }

        // --- Master mode (default): we win BMCA, HomePod slaves to us ---
        // Generate our clock identity (same scheme as airplay-timing)
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let our_clock_id = (now as u64).to_be_bytes();
        self.ptp_master_clock_id = Some(our_clock_id);

        info!(
            "PTP MASTER mode: Priority1=120, our clock_id={:02x?} → continuous Sync/Announce to {}",
            our_clock_id, master_ip
        );

        let event_socket = match UdpSocket::bind(("0.0.0.0", PTP_EVENT_PORT)).await {
            Ok(s) => {
                info!("PTP master bound event port {}", PTP_EVENT_PORT);
                s
            }
            Err(e) => {
                warn!(
                    "Could not bind PTP 319 ({}). Trying ephemeral — HomePod may not sync. \
                     Run elevated if silent.",
                    e
                );
                match UdpSocket::bind("0.0.0.0:0").await {
                    Ok(s) => s,
                    Err(e2) => {
                        warn!("PTP master bind failed entirely: {}", e2);
                        return;
                    }
                }
            }
        };
        let general_socket = match UdpSocket::bind(("0.0.0.0", PTP_GENERAL_PORT)).await {
            Ok(s) => {
                info!("PTP master bound general port {}", PTP_GENERAL_PORT);
                s
            }
            Err(_) => match UdpSocket::bind("0.0.0.0:0").await {
                Ok(s) => s,
                Err(e) => {
                    warn!("PTP general bind failed: {}", e);
                    return;
                }
            },
        };

        let event_dest = std::net::SocketAddr::new(master_ip, PTP_EVENT_PORT);
        let general_dest = std::net::SocketAddr::new(master_ip, PTP_GENERAL_PORT);

        // Initial burst so HomePod locks quickly
        let mut sync_seq: u16 = 0;
        let mut announce_seq: u16 = 0;
        for i in 0..3u32 {
            if let Err(e) = send_ptp_sync(
                &event_socket,
                &general_socket,
                event_dest,
                &our_clock_id,
                &mut sync_seq,
            )
            .await
            {
                warn!("PTP Sync send failed: {}", e);
            }
            if i < 2 {
                let _ = send_ptp_announce(
                    &general_socket,
                    general_dest,
                    &our_clock_id,
                    &mut announce_seq,
                    193, // master clock class
                    120, // priority1 — wins vs HomePod 248
                )
                .await;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        info!("PTP master: initial Sync/Announce burst sent");

        // Background: keep mastership alive for the session
        self.ptp_task = Some(tokio::spawn(async move {
            let mut sync_seq = sync_seq;
            let mut announce_seq = announce_seq;
            let mut tick: u32 = 0;
            loop {
                tokio::time::sleep(Duration::from_millis(125)).await;
                tick = tick.wrapping_add(1);
                if let Err(e) = send_ptp_sync(
                    &event_socket,
                    &general_socket,
                    event_dest,
                    &our_clock_id,
                    &mut sync_seq,
                )
                .await
                {
                    warn!("PTP master Sync error: {}", e);
                    break;
                }
                // Announce every ~2s
                if tick % 16 == 0 {
                    let _ = send_ptp_announce(
                        &general_socket,
                        general_dest,
                        &our_clock_id,
                        &mut announce_seq,
                        193,
                        120,
                    )
                    .await;
                }
            }
        }));
    }

    /// iPhone-style GET_PARAMETER volume (query only) after SETUP.
    async fn get_parameter_volume(&mut self) -> Result<()> {
        let uri = self.session_request_uri();
        let body = b"volume\r\n";
        let request = format!(
            "GET_PARAMETER {uri} RTSP/1.0\r\n\
             {}\
             Content-Type: text/parameters\r\n\
             Content-Length: {}\r\n\r\n",
            self.apple_headers(),
            body.len()
        );
        let mut full = request.into_bytes();
        full.extend_from_slice(body);
        self.send_request(&full).await?;
        let response = self.read_response().await?;
        info!(
            "GET_PARAMETER volume → {} {} body={:?}",
            response.status_code,
            response.reason,
            String::from_utf8_lossy(&response.body)
        );
        self.cseq += 1;
        if !response.is_success() {
            anyhow::bail!(
                "GET_PARAMETER volume failed: {} {}",
                response.status_code,
                response.reason
            );
        }
        Ok(())
    }

    /// FLUSH with RTP-Info — signals start of audio (or discontinuity).
    pub async fn flush(&mut self, seq: u16, rtptime: u32) -> Result<()> {
        let session_id = self
            .session_id
            .as_ref()
            .context("No session ID for FLUSH")?;

        let uri = self.session_request_uri();
        let request = format!(
            "FLUSH {uri} RTSP/1.0\r\n\
             {}\
             Session: {}\r\n\
             RTP-Info: seq={};rtptime={}\r\n\r\n",
            self.apple_headers(),
            session_id,
            seq,
            rtptime
        );

        self.send_request(request.as_bytes()).await?;
        let response = self.read_response().await?;
        debug!("FLUSH response: {} {}", response.status_code, response.reason);
        if !response.is_success() {
            anyhow::bail!("FLUSH failed: {} {}", response.status_code, response.reason);
        }
        info!("FLUSH ok (seq={}, rtptime={})", seq, rtptime);
        self.cseq += 1;
        Ok(())
    }

    /// iPhone classic FLUSH: RTP-Info only (no Session header).
    /// Classic RAOP FLUSH with RTP-Info only (iPhone shape). Public so session
    /// can defer FLUSH until after RTP has started flowing.
    pub async fn flush_classic(&mut self, seq: u16, rtptime: u32) -> Result<()> {
        let uri = self.session_request_uri();
        let request = format!(
            "FLUSH {uri} RTSP/1.0\r\n\
             {}\
             RTP-Info: seq={};rtptime={}\r\n\r\n",
            self.apple_headers(),
            seq,
            rtptime
        );
        self.send_request(request.as_bytes()).await?;
        let response = self.read_response().await?;
        if !response.is_success() {
            anyhow::bail!(
                "FLUSH classic failed: {} {}",
                response.status_code,
                response.reason
            );
        }
        info!("FLUSH ok (seq={}, rtptime={})", seq, rtptime);
        self.cseq += 1;
        Ok(())
    }

    /// Send `POST /feedback` keepalive.
    ///
    /// HomePod / AirPlay 2 receivers commonly drop the session after ~10–30 s
    /// without a control-plane heartbeat. AirSend and reverse-engineering notes
    /// recommend calling this every few seconds while streaming.
    pub async fn feedback(&mut self) -> Result<()> {
        let session_id = self
            .session_id
            .as_ref()
            .context("No session ID — SETUP/RECORD must succeed before feedback")?;

        // Prefer RTSP POST /feedback with Session; AirSend / reverse-eng use this heartbeat.
        let request = format!(
            "POST /feedback RTSP/1.0\r\n\
             {}\
             Session: {}\r\n\
             Content-Length: 0\r\n\r\n",
            self.apple_headers(),
            session_id
        );

        self.send_request(request.as_bytes()).await?;
        let response = self.read_response().await?;

        debug!(
            "FEEDBACK response: {} {}",
            response.status_code, response.reason
        );

        // 200 OK is ideal; some firmwares return 404/501 for alternate paths
        // but still accept the traffic as liveness. Only hard-fail on connection errors.
        if response.status_code == 401 {
            anyhow::bail!(
                "FEEDBACK got 401 Unauthorized — pairing/password required or session expired"
            );
        }

        if !response.is_success() {
            // Non-success: log and try classic RTSP form once next time via alternate.
            warn!(
                "FEEDBACK returned {} {} (session may still be alive)",
                response.status_code, response.reason
            );
        }

        self.cseq += 1;
        Ok(())
    }

    /// Whether this RTSP session has a session id (streaming / keepalive eligible).
    pub fn has_active_session(&self) -> bool {
        self.session_id.is_some()
    }

    /// Send TEARDOWN to cleanly terminate the session with the receiver.
    ///
    /// This is a **resilient / best-effort** cleanup operation:
    /// - Always clears local session state early.
    /// - Attempts reconnect if the TCP connection is dead.
    /// - Uses timeouts and limited retries.
    /// - Non-success responses from the receiver are treated as "good enough".
    ///
    /// Call this when you are finished streaming. It is safe (and recommended)
    /// to call even on error paths.
    pub async fn teardown(&mut self) -> Result<()> {
        // Take the session ID and clear state immediately.
        // This makes teardown resilient: even if the network call fails completely,
        // we no longer consider the session active locally.
        let session_id = match self.session_id.take() {
            Some(id) => id,
            None => {
                debug!("teardown() called with no active session ID — nothing to do");
                self.clear_local_session_state();
                return Ok(());
            }
        };

        self.clear_local_session_state();

        const MAX_ATTEMPTS: u32 = 3;
        let mut last_error: Option<anyhow::Error> = None;

        for attempt in 1u32..=MAX_ATTEMPTS as u32 {
            // Try to ensure we have a usable connection
            if self.stream.is_none() {
                if let Err(e) = self.try_reconnect_for_cleanup().await {
                    last_error = Some(e);
                    if attempt < MAX_ATTEMPTS {
                        tokio::time::sleep(Duration::from_millis(80 * attempt as u64)).await;
                    }
                    continue;
                }
            }

            let request = format!(
                "TEARDOWN rtsp://{}/{} RTSP/1.0\r\n\
                 CSeq: {}\r\n\
                 Session: {}\r\n\r\n",
                self.addr.ip(),
                self.addr.port(),
                self.cseq,
                session_id
            );

            let send_result = tokio::time::timeout(
                Duration::from_secs(2),
                async {
                    self.send_request(request.as_bytes()).await?;
                    self.read_response().await
                },
            )
            .await;

            match send_result {
                Ok(Ok(response)) => {
                    if response.is_success() {
                        debug!("TEARDOWN successful on attempt {}", attempt);
                        self.cseq += 1;
                        return Ok(());
                    } else {
                        // Receiver acknowledged but returned error (e.g. 454 Session Not Found).
                        // This is usually fine for cleanup.
                        debug!(
                            "TEARDOWN got {} {} (acceptable for cleanup)",
                            response.status_code, response.reason
                        );
                        self.cseq += 1;
                        return Ok(());
                    }
                }
                Ok(Err(e)) => {
                    last_error = Some(e);
                    self.stream = None;
                    if attempt < MAX_ATTEMPTS {
                        let delay = Self::jittered_backoff(attempt, 80, 400);
                        tokio::time::sleep(delay).await;
                    }
                }
                Err(_) => {
                    last_error = Some(anyhow::anyhow!("TEARDOWN timed out on attempt {}", attempt));
                    self.stream = None;
                    if attempt < MAX_ATTEMPTS as u32 {
                        let delay = Self::jittered_backoff(attempt, 80, 400);
                        tokio::time::sleep(delay).await;
                    }
                }
            }
        }

        // All attempts failed
        let err = last_error.unwrap_or_else(|| anyhow::anyhow!("TEARDOWN failed after {} attempts", MAX_ATTEMPTS));
        warn!("TEARDOWN ultimately failed (best effort): {}", err);
        self.cseq += 1;
        Err(err)
    }

    fn clear_local_session_state(&mut self) {
        self.buffered_clock.take();
        self.buffered_skip_record = false;
        self.buffered_stream_id = None;
        self.audio_port = None;
        self.transport = None;
    }

    /// Returns a jittered backoff duration using "full jitter" strategy.
    /// This helps prevent synchronized retry storms under congestion.
    fn jittered_backoff(attempt: u32, base_ms: u64, cap_ms: u64) -> Duration {
        let exp_backoff = base_ms.saturating_mul(1u64 << attempt.min(6)); // cap at 64x
        let backoff = exp_backoff.min(cap_ms);
        let jitter = rand::thread_rng().gen_range(0..=backoff);
        Duration::from_millis(jitter)
    }

    /// Best-effort attempt to re-establish the TCP connection just for cleanup.
    /// Includes limited retries with jitter to handle transient network issues.
    async fn try_reconnect_for_cleanup(&mut self) -> Result<()> {
        if self.stream.is_some() {
            return Ok(());
        }

        const MAX_RECONNECT_ATTEMPTS: u32 = 2;

        for attempt in 0..=MAX_RECONNECT_ATTEMPTS {
            match tokio::time::timeout(
                Duration::from_millis(750),
                TcpStream::connect(self.addr),
            )
            .await
            {
                Ok(Ok(stream)) => {
                    self.stream = Some(stream);
                    return Ok(());
                }
                Ok(Err(e)) => {
                    if attempt == MAX_RECONNECT_ATTEMPTS {
                        return Err(e.into());
                    }
                }
                Err(_) => {
                    if attempt == MAX_RECONNECT_ATTEMPTS {
                        return Err(anyhow::anyhow!("Reconnect for TEARDOWN timed out"));
                    }
                }
            }

            // Jittered backoff between reconnect attempts
            let delay = Self::jittered_reconnect_delay(attempt);
            tokio::time::sleep(delay).await;
        }

        Err(anyhow::anyhow!("Failed to reconnect for TEARDOWN after retries"))
    }

    /// Jittered delay used for reconnect attempts during cleanup.
    fn jittered_reconnect_delay(attempt: u32) -> Duration {
        Self::jittered_backoff(attempt, 60, 280)
    }

    /// Attempts to send TEARDOWN if we have an active session.
    /// Errors are logged as warnings only (best-effort cleanup).
    async fn best_effort_teardown(&mut self) {
        if self.session_id.is_some() {
            if let Err(e) = self.teardown().await {
                warn!("Best-effort TEARDOWN during error recovery failed: {}", e);
            }
        }
    }

    /// Returns the SocketAddr the real-time sender should use for RTP audio data.
    /// This is only valid after a successful `start_audio_session()`.
    pub fn audio_addr(&self) -> Option<SocketAddr> {
        self.audio_port.map(|port| SocketAddr::new(self.control_addr.ip(), port))
    }

    /// Returns the full transport information from the last successful SETUP.
    pub fn transport_info(&self) -> Option<&TransportInfo> {
        self.transport.as_ref()
    }

    /// Manually provide the AirPlay 2 session encryption key ("shk").
    ///
    /// This is useful for bring-up/testing when you capture the key from
    /// another working sender, or for future automatic parsing of SETUP responses.
    pub fn set_encryption_key(&mut self, key: crate::crypto::AirPlaySessionKey) {
        self.encryption_key = Some(key);
    }

    /// Returns the encryption key if one has been set (manually or parsed).
    pub fn encryption_key(&self) -> Option<crate::crypto::AirPlaySessionKey> {
        self.encryption_key
    }

    /// Returns the stream key (shk) we are using / will send for audio encryption.
    pub fn stream_key(&self) -> Option<[u8; 32]> {
        self.stream_key
    }

    // ========================================================================
    // Transient pairing (task 4)
    // For HomePod the easiest flow is "transient pair-setup" with PIN 3939.
    // This derives the keys needed for encrypted SETUP.
    //
    // Full implementation uses airplay-pairing (SRP + TLV over HTTP POST /pair-setup
    // with header X-Apple-HKP: 4). For now we provide the entry point + TODO.
    // ========================================================================

    /// HAP transient pair-setup (SRP M1–M4, PIN 3939) on **this** TCP connection.
    ///
    /// This is how open-network AirParrot / AirSend / airplay2-rs talk to HomePod
    /// without a user-visible password: Home app must allow "Anyone on the Same Network"
    /// **without** Require Password. After success we enable control-channel encryption.
    pub async fn pair_transient(&mut self, pin: &str) -> Result<()> {
        use tokio::time::timeout;

        if self.stream.is_none() {
            self.connect().await?;
        }

        info!(
            "Starting HAP transient pair-setup on existing RTSP connection (PIN='{}')...",
            pin
        );

        let pairing_result = timeout(Duration::from_secs(15), async {
            let mut pair = PairSetup::new_transient_with_pin(pin);

            // === M1 ===
            let m1 = pair
                .generate_m1_with_flags()
                .map_err(|e| anyhow::anyhow!("Failed to generate M1: {}", e))?;

            let m1_headers = format!(
                "POST /pair-setup RTSP/1.0\r\n\
                 {}\
                 Content-Type: application/octet-stream\r\n\
                 Content-Length: {}\r\n\
                 X-Apple-HKP: 4\r\n\r\n",
                self.apple_headers(),
                m1.len()
            );
            let mut m1_full = m1_headers.into_bytes();
            m1_full.extend_from_slice(&m1);
            // Pairing is always plaintext (before control cipher exists)
            {
                let stream = self.stream.as_mut().context("Not connected")?;
                stream.write_all(&m1_full).await?;
                stream.flush().await?;
            }
            self.cseq += 1;
            info!("Pairing: M1 sent ({} bytes TLV)", m1.len());

            let m2_resp = self.read_response_plaintext().await?;
            if !m2_resp.is_success() {
                anyhow::bail!(
                    "pair-setup M1→M2 HTTP status {} {}",
                    m2_resp.status_code,
                    m2_resp.reason
                );
            }
            info!("Pairing: M2 received ({} bytes)", m2_resp.body.len());
            pair.process_m2(&m2_resp.body)
                .map_err(|e| anyhow::anyhow!("M2 processing failed: {}", e))?;

            // === M3 ===
            let m3 = pair
                .generate_m3()
                .map_err(|e| anyhow::anyhow!("Failed to generate M3: {}", e))?;

            let m3_headers = format!(
                "POST /pair-setup RTSP/1.0\r\n\
                 {}\
                 Content-Type: application/octet-stream\r\n\
                 Content-Length: {}\r\n\
                 X-Apple-HKP: 4\r\n\r\n",
                self.apple_headers(),
                m3.len()
            );
            let mut m3_full = m3_headers.into_bytes();
            m3_full.extend_from_slice(&m3);
            {
                let stream = self.stream.as_mut().context("Not connected")?;
                stream.write_all(&m3_full).await?;
                stream.flush().await?;
            }
            self.cseq += 1;
            info!("Pairing: M3 sent ({} bytes TLV)", m3.len());

            let m4_resp = self.read_response_plaintext().await?;
            if !m4_resp.is_success() {
                anyhow::bail!(
                    "pair-setup M3→M4 HTTP status {} {}",
                    m4_resp.status_code,
                    m4_resp.reason
                );
            }
            info!("Pairing: M4 received ({} bytes)", m4_resp.body.len());
            pair.process_m4(&m4_resp.body)
                .map_err(|e| anyhow::anyhow!("M4 failed (wrong PIN or device rejected?): {}", e))?;

            let shared = pair
                .complete_transient()
                .map_err(|e| anyhow::anyhow!("complete_transient failed: {}", e))?;

            let session_keys = SessionKeys::derive_control_keys(&shared)
                .map_err(|e| anyhow::anyhow!("derive_control_keys failed: {:?}", e))?;

            let cipher = ControlCipher::new(
                *session_keys.write_key.as_bytes(),
                *session_keys.read_key.as_bytes(),
            );
            self.control_cipher = Some(cipher);
            self.paired = true;

            // Audio shk: random (airplay2-rs default) OR HAP shared-secret (OwnTone / AirServer).
            let use_hap_shk = self.prefer_hap_audio_shk
                || std::env::var("AIRPLAY_SHK_HAP")
                    .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
                    .unwrap_or(false);
            if use_hap_shk {
                let secret_bytes = shared.as_bytes();
                if secret_bytes.len() >= 32 {
                    let mut shk = [0u8; 32];
                    shk.copy_from_slice(&secret_bytes[..32]);
                    self.stream_key = Some(shk);
                    self.encryption_key = Some(shk);
                    info!(
                        "Audio shk from HAP shared secret (first 4: {:02x?}, secret_len={})",
                        &shk[..4],
                        secret_bytes.len()
                    );
                }
            } else {
                self.stream_key = None;
                self.encryption_key = None;
                info!(
                    "Transient pairing OK — control encrypted; audio shk will be random (airplay2-rs default)"
                );
            }
            Ok::<(), anyhow::Error>(())
        })
        .await;

        match pairing_result {
            Ok(Ok(())) => Ok(()),
            Ok(Err(e)) => {
                warn!("Pairing failed: {}", e);
                // Surface error so start_audio_session can log; still non-fatal there
                Err(e)
            }
            Err(_) => {
                warn!(
                    "Pairing timed out after 15s on /pair-setup. \
                     Home app → Speakers & TV: set 'Anyone on the Same Network' and turn OFF Require Password \
                     (AirParrot also needs this). Password mode blocks third-party senders."
                );
                Err(anyhow::anyhow!("pair-setup timed out"))
            }
        }
    }

    /// Return audio shk (random by default; HAP secret only if already set via AIRPLAY_SHK_HAP=1).
    pub fn ensure_stream_key(&mut self) -> [u8; 32] {
        if let Some(key) = self.stream_key {
            return key;
        }
        let mut key = [0u8; 32];
        use rand::RngCore;
        let mut rng = rand::thread_rng();
        rng.fill_bytes(&mut key);
        info!(
            "Using random audio shk (airplay2-rs default) — first 4 bytes {:02x?}",
            &key[..4]
        );
        self.stream_key = Some(key);
        self.encryption_key = Some(key);
        key
    }

    /// Enables or disables classic RTSP command ordering (ANNOUNCE before SETUP).
    /// Used for diagnostics when the modern two-phase encrypted flow is rejected.
    pub fn set_classic_order(&mut self, classic: bool) {
        self.use_classic_order = classic;
    }

    pub fn set_skip_announce(&mut self, skip: bool) {
        self.skip_announce = skip;
    }

    pub fn set_send_preamble(&mut self, send: bool) {
        self.send_preamble = send;
    }



    /// Set the AirPlay password for Digest authentication.
    /// Call this when the receiver has "Require password" enabled.
    pub fn set_airplay_password(&mut self, password: Option<String>) {
        self.airplay_password = password;
    }

    /// Compute Digest response for AirPlay-style authentication.
    fn compute_digest_response(
        &self,
        username: &str,
        password: &str,
        realm: &str,
        nonce: &str,
        method: &str,
        uri: &str,
    ) -> String {
        // HA1 = MD5(username:realm:password)
        let ha1_input = format!("{}:{}:{}", username, realm, password);
        let ha1 = format!("{:x}", Md5::digest(ha1_input.as_bytes()));

        // HA2 = MD5(method:uri)
        let ha2_input = format!("{}:{}", method, uri);
        let ha2 = format!("{:x}", Md5::digest(ha2_input.as_bytes()));

        // response = MD5(HA1:nonce:HA2)
        let response_input = format!("{}:{}:{}", ha1, nonce, ha2);
        format!("{:x}", Md5::digest(response_input.as_bytes()))
    }

    /// Send OPTIONS request (common preamble before SETUP on many AirPlay devices).
    pub async fn send_options(&mut self) -> Result<()> {
        // iPhone classic: `OPTIONS *` (not a session UUID path).
        let classic = self.use_fairplay_raop || self.classic_raop_session;
        let uri = if classic {
            "*".to_string()
        } else {
            self.rtsp_uri()
        };
        let request = format!(
            "OPTIONS {} RTSP/1.0\r\n\
             {}\r\n",
            uri,
            self.apple_headers()
        );

        let response = if self.airplay_password.is_some() {
            self.send_authenticated(&request, "OPTIONS", &uri).await?
        } else {
            self.send_request(request.as_bytes()).await?;
            self.read_response().await?
        };

        debug!("OPTIONS response: {} {}", response.status_code, response.reason);
        if !response.is_success() {
            warn!("OPTIONS returned non-success: {} {}", response.status_code, response.reason);
        }

        self.cseq += 1;
        Ok(())
    }

    /// Send GET /info (common preamble on modern AirPlay 2 devices).
    pub async fn get_info(&mut self) -> Result<()> {
        let uri = "/info";
        let request = format!(
            "GET /info RTSP/1.0\r\n\
             {}\r\n",
            self.apple_headers()
        );

        let response = if self.airplay_password.is_some() {
            self.send_authenticated(&request, "GET", uri).await?
        } else {
            self.send_request(request.as_bytes()).await?;
            self.read_response().await?
        };

        debug!("GET /info response: {} {}", response.status_code, response.reason);
        if !response.is_success() {
            warn!("GET /info returned non-success: {} {}", response.status_code, response.reason);
        } else if !response.body.is_empty() {
            info!("GET /info returned {} bytes of device info", response.body.len());
            log_device_info_plist(&response.body);
        }

        self.cseq += 1;
        Ok(())
    }

    /// Set the volume on the AirPlay receiver.
    ///
    /// `volume` is typically in the range **-144.0** (mute) to **0.0** (full volume).
    /// Many receivers treat values ≤ -144.0 as fully muted.
    ///
    /// This sends a `SET_PARAMETER` RTSP request with `Content-Type: text/parameters`.
    ///
    /// Returns an error if there is no active session or the receiver rejects the request.
    pub async fn set_volume(&mut self, volume: f32) -> Result<()> {
        let session_id = self.session_id.as_ref()
            .context("Cannot set volume: no active RTSP session (did you call start_audio_session?)")?;

        // AirPlay volume is dB: 0.0 = full, -30 typical, -144 = mute.
        let body = format!("volume: {volume:.6}\r\n");
        let body_bytes = body.as_bytes();

        // iPhone classic SET_PARAMETER has no Session header.
        let classic = self.classic_raop_session || self.use_fairplay_raop;
        let request = if classic {
            format!(
                "SET_PARAMETER {} RTSP/1.0\r\n\
                 {}\
                 Content-Type: text/parameters\r\n\
                 Content-Length: {}\r\n\r\n",
                self.session_request_uri(),
                self.apple_headers(),
                body_bytes.len()
            )
        } else {
            format!(
                "SET_PARAMETER {} RTSP/1.0\r\n\
                 {}\
                 Session: {}\r\n\
                 Content-Type: text/parameters\r\n\
                 Content-Length: {}\r\n\r\n",
                self.session_request_uri(),
                self.apple_headers(),
                session_id,
                body_bytes.len()
            )
        };

        let mut full_request = request.into_bytes();
        full_request.extend_from_slice(body_bytes);

        self.send_request(&full_request).await?;
        let response = self.read_response().await?;

        info!(
            "SET_PARAMETER volume: {:.1} dB → {} {}",
            volume, response.status_code, response.reason
        );

        if !response.is_success() {
            anyhow::bail!(
                "Failed to set volume to {:.1}: {} {}",
                volume,
                response.status_code,
                response.reason
            );
        }

        debug!("Volume successfully set to {:.1}", volume);
        self.cseq += 1;
        Ok(())
    }

    /// Best-effort version of `set_volume`.
    ///
    /// Attempts to change the volume on the receiver but never fails the caller.
    /// Any error is logged as a warning only.
    ///
    /// This is useful for non-critical volume adjustments (e.g. during shutdown,
    /// fade-outs, or UI-driven volume sliders where you don't want to block on errors).
    ///
    /// If there is no active RTSP session, the call is silently ignored (with a debug log).
    pub async fn best_effort_set_volume(&mut self, volume: f32) {
        if self.session_id.is_none() {
            debug!("best_effort_set_volume({:.1}) called with no active session — skipping", volume);
            return;
        }

        if let Err(e) = self.set_volume(volume).await {
            warn!("Best-effort set_volume({:.1}) failed: {}", volume, e);
        }
    }

    /// Send playback progress (RTP timeline units). AirServer / Apple clients show
    /// "now playing" and may drop the session if progress never arrives.
    ///
    /// Format: `progress: start/current/end` in RTP timestamp units @ 44.1 kHz.
    pub async fn set_progress(&mut self, start: u32, current: u32, end: u32) -> Result<()> {
        let session_id = self
            .session_id
            .as_ref()
            .context("set_progress: no session")?
            .clone();
        let body = format!("progress: {start}/{current}/{end}\r\n");
        let body_bytes = body.as_bytes();
        let uri = self.session_request_uri();
        let classic = self.classic_raop_session || self.use_fairplay_raop;
        let request = if classic {
            // iPhone classic: no Session header; URI is rtsp://ip/<numeric-sid>
            format!(
                "SET_PARAMETER {uri} RTSP/1.0\r\n\
                 {}\
                 Content-Type: text/parameters\r\n\
                 Content-Length: {}\r\n\r\n",
                self.apple_headers(),
                body_bytes.len()
            )
        } else {
            format!(
                "SET_PARAMETER {uri} RTSP/1.0\r\n\
                 {}\
                 Session: {session_id}\r\n\
                 Content-Type: text/parameters\r\n\
                 Content-Length: {}\r\n\r\n",
                self.apple_headers(),
                body_bytes.len()
            )
        };
        let mut full = request.into_bytes();
        full.extend_from_slice(body_bytes);
        self.send_request(&full).await?;
        let response = self.read_response().await?;
        info!(
            "SET_PARAMETER progress {}/{}/{} → {} {}",
            start, current, end, response.status_code, response.reason
        );
        if !response.is_success() {
            anyhow::bail!(
                "set_progress failed: {} {}",
                response.status_code,
                response.reason
            );
        }
        self.cseq += 1;
        Ok(())
    }

    /// iPhone-style progress nudge: SET_PARAMETER with only `RTP-Info: rtptime=…`
    /// (seen repeatedly in the AirServer gold pcap). Helps keep the UI latched.
    pub async fn set_rtpinfo_progress(&mut self, rtptime: u32) -> Result<()> {
        let uri = self.session_request_uri();
        let request = format!(
            "SET_PARAMETER {uri} RTSP/1.0\r\n\
             {}\
             RTP-Info: rtptime={rtptime}\r\n\r\n",
            self.apple_headers(),
        );
        self.send_request(request.as_bytes()).await?;
        let response = self.read_response().await?;
        info!(
            "SET_PARAMETER RTP-Info rtptime={rtptime} → {} {}",
            response.status_code, response.reason
        );
        self.cseq += 1;
        if !response.is_success() {
            anyhow::bail!(
                "set_rtpinfo_progress failed: {} {}",
                response.status_code,
                response.reason
            );
        }
        Ok(())
    }

    pub async fn best_effort_set_rtpinfo_progress(&mut self, rtptime: u32) {
        if let Err(e) = self.set_rtpinfo_progress(rtptime).await {
            warn!("best_effort_set_rtpinfo_progress failed: {e}");
        }
    }

    pub async fn best_effort_set_progress(&mut self, start: u32, current: u32, end: u32) {
        if self.session_id.is_none() {
            return;
        }
        if let Err(e) = self.set_progress(start, current, end).await {
            warn!("best_effort_set_progress failed: {e}");
        }
    }

    /// Cover art the way many AirPlay music clients send it: SET_PARAMETER + image/jpeg.
    /// (AirServer Xbox returns 501 for PUT /photo — that path is not implemented there.)
    pub async fn set_artwork_jpeg(&mut self, jpeg: &[u8]) -> Result<()> {
        let session_id = self
            .session_id
            .as_ref()
            .context("set_artwork: no session")?
            .clone();
        let uri = self.session_request_uri();
        let classic = self.classic_raop_session || self.use_fairplay_raop;
        // iPhone classic artwork: SET_PARAMETER + image/jpeg on session URI (no Session hdr).
        let request = if classic {
            format!(
                "SET_PARAMETER {uri} RTSP/1.0\r\n\
                 {}\
                 Content-Type: image/jpeg\r\n\
                 Content-Length: {}\r\n\r\n",
                self.apple_headers(),
                jpeg.len()
            )
        } else {
            format!(
                "SET_PARAMETER {uri} RTSP/1.0\r\n\
                 {}\
                 Session: {session_id}\r\n\
                 Content-Type: image/jpeg\r\n\
                 Content-Length: {}\r\n\r\n",
                self.apple_headers(),
                jpeg.len()
            )
        };
        let mut full = request.into_bytes();
        full.extend_from_slice(jpeg);
        self.send_request(&full).await?;
        let response = self.read_response().await?;
        info!(
            "SET_PARAMETER image/jpeg ({} bytes) → {} {}",
            jpeg.len(),
            response.status_code,
            response.reason
        );
        if !response.is_success() {
            anyhow::bail!(
                "set_artwork failed: {} {}",
                response.status_code,
                response.reason
            );
        }
        self.cseq += 1;
        Ok(())
    }

    pub async fn best_effort_set_artwork_jpeg(&mut self, jpeg: &[u8]) {
        if self.session_id.is_none() {
            return;
        }
        if let Err(e) = self.set_artwork_jpeg(jpeg).await {
            warn!("best_effort_set_artwork failed: {e}");
        }
    }

    /// Minimal DAAP/DMAP "now playing" blob (title / artist / album).
    /// iPhone always sends this family of metadata; AirServer shows cover + session UI from it.
    pub async fn set_now_playing_dmap(
        &mut self,
        title: &str,
        artist: &str,
        album: &str,
    ) -> Result<()> {
        let session_id = self
            .session_id
            .as_ref()
            .context("set_now_playing_dmap: no session")?
            .clone();

        // Build: mlit { minm, asar, asal }
        let mut mlit_body = Vec::new();
        mlit_body.extend(dmap_string(b"minm", title));
        mlit_body.extend(dmap_string(b"asar", artist));
        mlit_body.extend(dmap_string(b"asal", album));
        let mut body = Vec::new();
        body.extend_from_slice(b"mlit");
        body.extend_from_slice(&(mlit_body.len() as u32).to_be_bytes());
        body.extend_from_slice(&mlit_body);

        let uri = self.session_request_uri();
        let classic = self.classic_raop_session || self.use_fairplay_raop;
        let request = if classic {
            format!(
                "SET_PARAMETER {uri} RTSP/1.0\r\n\
                 {}\
                 Content-Type: application/x-dmap-tagged\r\n\
                 Content-Length: {}\r\n\r\n",
                self.apple_headers(),
                body.len()
            )
        } else {
            format!(
                "SET_PARAMETER {uri} RTSP/1.0\r\n\
                 {}\
                 Session: {session_id}\r\n\
                 Content-Type: application/x-dmap-tagged\r\n\
                 Content-Length: {}\r\n\r\n",
                self.apple_headers(),
                body.len()
            )
        };
        let mut full = request.into_bytes();
        full.extend_from_slice(&body);
        self.send_request(&full).await?;
        let response = self.read_response().await?;
        info!(
            "SET_PARAMETER dmap now-playing → {} {}",
            response.status_code, response.reason
        );
        if !response.is_success() {
            anyhow::bail!(
                "set_now_playing_dmap failed: {} {}",
                response.status_code,
                response.reason
            );
        }
        self.cseq += 1;
        Ok(())
    }

    pub async fn best_effort_set_now_playing_dmap(
        &mut self,
        title: &str,
        artist: &str,
        album: &str,
    ) {
        if self.session_id.is_none() {
            return;
        }
        if let Err(e) = self.set_now_playing_dmap(title, artist, album).await {
            warn!("best_effort_set_now_playing_dmap failed: {e}");
        }
    }

    /// 500×500 session artwork (matches iPhone UI “500×500” on AirServer).
    /// Solid branded tile — enough for dimensions + non-black tile on Xbox.
    pub fn session_artwork_jpeg() -> &'static [u8] {
        include_bytes!("assets/artwork_500.jpg")
    }

    /// Tiny fallback if the asset is missing at compile time (kept for callers).
    pub fn placeholder_artwork_jpeg() -> &'static [u8] {
        Self::session_artwork_jpeg()
    }

    /// iPhone-style `POST /command` binary plist (`updateMRNowPlayingInfo`).
    /// This is what makes AirServer show the device/track name (DMAP returns 400 on classic).
    pub async fn post_command_now_playing(
        &mut self,
        title: &str,
        artist: &str,
        album: &str,
        device_name: &str,
    ) -> Result<()> {
        use plist::{Dictionary, Value};

        let mut params = Dictionary::new();
        params.insert(
            "mergePolicy".into(),
            Value::String("replace".into()),
        );
        // Full MediaRemote key names as in iPhone → AirServer pcap.
        params.insert(
            "kMRMediaRemoteNowPlayingInfoTitle".into(),
            Value::String(title.into()),
        );
        params.insert(
            "kMRMediaRemoteNowPlayingInfoArtist".into(),
            Value::String(artist.into()),
        );
        params.insert(
            "kMRMediaRemoteNowPlayingInfoAlbum".into(),
            Value::String(album.into()),
        );
        params.insert(
            "kMRMediaRemoteNowPlayingInfoPlaybackRate".into(),
            Value::Real(1.0),
        );
        params.insert(
            "kMRMediaRemoteNowPlayingInfoDefaultPlaybackRate".into(),
            Value::Real(1.0),
        );
        params.insert(
            "kMRMediaRemoteNowPlayingInfoElapsedTime".into(),
            Value::Real(0.0),
        );
        params.insert(
            "kMRMediaRemoteNowPlayingInfoDuration".into(),
            Value::Real(3600.0),
        );
        params.insert(
            "kMRMediaRemoteNowPlayingInfoMediaType".into(),
            Value::String("kMRMediaRemoteMediaTypeMusic".into()),
        );
        // Client / device display name (iPhone shows “A’s iPhone”).
        params.insert(
            "kMRMediaRemoteNowPlayingInfoDeviceDisplayName".into(),
            Value::String(device_name.into()),
        );

        let mut root = Dictionary::new();
        root.insert(
            "type".into(),
            Value::String("updateMRNowPlayingInfo".into()),
        );
        root.insert("params".into(), Value::Dictionary(params));

        let mut body = Vec::new();
        plist::to_writer_binary(&mut body, &Value::Dictionary(root))
            .map_err(|e| anyhow::anyhow!("encode now-playing plist: {e}"))?;

        // iPhone uses path `/command` (not the session URI).
        let request = format!(
            "POST /command RTSP/1.0\r\n\
             {}\
             Content-Type: application/x-apple-binary-plist\r\n\
             Content-Length: {}\r\n\r\n",
            self.apple_headers(),
            body.len()
        );
        let mut full = request.into_bytes();
        full.extend_from_slice(&body);
        self.send_request(&full).await?;
        let response = self.read_response().await?;
        info!(
            "POST /command updateMRNowPlayingInfo ({} bytes, device={device_name:?}) → {} {}",
            body.len(),
            response.status_code,
            response.reason
        );
        self.cseq += 1;
        // iPhone often gets 500 on AirServer for some /command variants; still OK for UI.
        if !response.is_success() && response.status_code != 500 {
            anyhow::bail!(
                "POST /command now-playing failed: {} {}",
                response.status_code,
                response.reason
            );
        }
        Ok(())
    }

    pub async fn best_effort_post_command_now_playing(
        &mut self,
        title: &str,
        artist: &str,
        album: &str,
        device_name: &str,
    ) {
        if let Err(e) = self
            .post_command_now_playing(title, artist, album, device_name)
            .await
        {
            warn!("best_effort_post_command_now_playing failed: {e}");
        }
    }

    /// Smoothly fade from the current (or last known) volume to a target volume.
    ///
    /// Uses best-effort volume updates internally. If no previous volume is known,
    /// the fade starts from `0.0`.
    ///
    /// This method takes ownership of the session for the duration of the fade
    /// and should be spawned as a separate task if you want to continue using
    /// the session concurrently.
    pub async fn fade_to_volume(self, target: f32, duration: Duration) {
        let start = 0.0; // We don't currently track last volume here. Can be improved later.
        let steps = 20u32;
        let step = duration / steps.max(1);

        let mut session = self;

        for i in 1..=steps {
            let progress = i as f32 / steps as f32;
            let vol = start + (target - start) * progress;
            session.best_effort_set_volume(vol).await;
            tokio::time::sleep(step).await;
        }
    }

    // Dropping a timed-out connection is required: a partially read encrypted
    // frame cannot safely be reused, and its cipher counters may have advanced.
    fn invalidate_control_connection(&mut self) {
        self.stream = None;
        self.control_cipher = None;
        self.session_id = None;
    }

    async fn send_request(&mut self, data: &[u8]) -> Result<()> {
        let result =
            tokio::time::timeout(Duration::from_secs(6), self.send_request_inner(data)).await;
        match result {
            Ok(Ok(())) => Ok(()),
            Ok(Err(error)) => {
                self.invalidate_control_connection();
                Err(error)
            }
            Err(_) => {
                self.invalidate_control_connection();
                anyhow::bail!("RTSP control write timed out after 6s; connection discarded")
            }
        }
    }

    async fn send_request_inner(&mut self, data: &[u8]) -> Result<()> {
        let stream = self.stream.as_mut().context("Not connected")?;
        if let Some(ref mut cipher) = self.control_cipher {
            let encrypted = cipher
                .encrypt(data)
                .map_err(|e| anyhow::anyhow!("Control encrypt failed: {:?}", e))?;
            debug!(
                "Sending encrypted RTSP ({} plaintext → {} wire)",
                data.len(),
                encrypted.len()
            );
            stream.write_all(&encrypted).await?;
        } else {
            stream.write_all(data).await?;
        }
        stream.flush().await?;
        Ok(())
    }

    /// Send an RTSP request and automatically handle 401 Digest authentication if we have a password.
    async fn send_authenticated(&mut self, request: &str, method: &str, uri: &str) -> Result<RtspResponse> {
        self.send_request(request.as_bytes()).await?;
        let mut response = self.read_response().await?;

        if response.status_code == 401 {
            tracing::info!("Got 401 Unauthorized - attempting Digest auth...");
            if let Some(password) = &self.airplay_password {
                if let Some(auth_header) = response.header("www-authenticate") {
                    tracing::info!("WWW-Authenticate: {}", auth_header);
                    if let Some((realm, nonce)) = parse_digest_challenge(auth_header) {
                        let username = "AirPlay";
                        let response_hash = self.compute_digest_response(
                            username,
                            password,
                            &realm,
                            &nonce,
                            method,
                            uri,
                        );

                        let auth_line = format!(
                            r#"Authorization: Digest username="{}", realm="{}", nonce="{}", uri="{}", response="{}""#,
                            username, realm, nonce, uri, response_hash
                        );

                        tracing::info!("Retrying with Authorization header");

                        // Rebuild request with Authorization header
                        let auth_request = request.replace("\r\n\r\n", &format!("\r\n{}\r\n\r\n", auth_line));

                        self.send_request(auth_request.as_bytes()).await?;
                        response = self.read_response().await?;
                    } else {
                        tracing::warn!("Could not parse WWW-Authenticate header for Digest");
                    }
                } else {
                    tracing::warn!("401 received but no WWW-Authenticate header found");
                }
            } else {
                tracing::warn!("401 received but no airplay_password set");
            }
        }

        Ok(response)
    }

    async fn read_response(&mut self) -> Result<RtspResponse> {
        self.read_response_with_timeout(Duration::from_secs(6))
            .await
    }

    async fn read_response_with_timeout(&mut self, deadline: Duration) -> Result<RtspResponse> {
        let response = tokio::time::timeout(deadline, async {
            if self.control_cipher.is_some() {
                self.read_response_encrypted().await
            } else {
                self.read_response_plaintext().await
            }
        })
        .await;
        match response {
            Ok(Ok(response)) => Ok(response),
            Ok(Err(error)) => {
                self.invalidate_control_connection();
                Err(error)
            }
            Err(_) => {
                self.invalidate_control_connection();
                anyhow::bail!(
                    "RTSP control response timed out after {:?}; connection discarded",
                    deadline
                )
            }
        }
    }

    /// Plaintext RTSP response (used before pairing and for pair-setup itself).
    async fn read_response_plaintext(&mut self) -> Result<RtspResponse> {
        let stream = self.stream.as_mut().context("Not connected")?;
        let mut reader = BufReader::new(stream);

        let mut line = String::new();
        line.clear();
        let n = reader.read_line(&mut line).await?;
        if n == 0 {
            anyhow::bail!("RTSP peer closed connection (empty status line / EOF)");
        }

        let status_line = line.trim().to_string();
        if status_line.is_empty() {
            warn!(
                "RTSP empty status line (raw bytes: {:02x?})",
                line.as_bytes()
            );
            anyhow::bail!("RTSP empty status line");
        }
        let mut parts = status_line.splitn(3, ' ');
        let _version = parts.next().unwrap_or("");
        let status_code: u16 = parts.next().unwrap_or("0").parse().unwrap_or(0);
        let reason = parts.next().unwrap_or("").to_string();
        if status_code == 0 {
            warn!("RTSP unparseable status line: {:?}", status_line);
        }

        let mut headers = HashMap::new();
        loop {
            line.clear();
            reader.read_line(&mut line).await?;
            let trimmed = line.trim();
            if trimmed.is_empty() {
                break;
            }
            if let Some((key, value)) = trimmed.split_once(':') {
                headers.insert(key.trim().to_lowercase(), value.trim().to_string());
            }
        }

        let mut body = Vec::new();
        if let Some(len_str) = headers.get("content-length") {
            if let Ok(len) = len_str.parse::<usize>() {
                let mut buf = vec![0u8; len];
                reader.read_exact(&mut buf).await?;
                body = buf;
            }
        }

        Ok(RtspResponse {
            status_code,
            reason,
            headers,
            body,
        })
    }

    /// HomeKit-framed encrypted RTSP response (after transient pair-setup).
    async fn read_response_encrypted(&mut self) -> Result<RtspResponse> {
        let mut response_data = Vec::new();

        loop {
            let mut len_buf = [0u8; 2];
            {
                let stream = self.stream.as_mut().context("Not connected")?;
                stream.read_exact(&mut len_buf).await?;
            }
            let block_len = u16::from_le_bytes(len_buf);

            let mut cipher_block = vec![0u8; block_len as usize + 16];
            {
                let stream = self.stream.as_mut().context("Not connected")?;
                stream.read_exact(&mut cipher_block).await?;
            }

            let plain_block = self
                .control_cipher
                .as_mut()
                .context("Missing control cipher")?
                .decrypt_block(&cipher_block, block_len)
                .map_err(|e| anyhow::anyhow!("Control decrypt failed: {:?}", e))?;

            response_data.extend_from_slice(&plain_block);

            if let Some(end) = response_data.windows(4).position(|w| w == b"\r\n\r\n") {
                let header_str = String::from_utf8_lossy(&response_data[..end]);
                let content_length = header_str
                    .lines()
                    .find_map(|line| {
                        let (key, value) = line.split_once(':')?;
                        if key.trim().eq_ignore_ascii_case("Content-Length") {
                            value.trim().parse::<usize>().ok()
                        } else {
                            None
                        }
                    })
                    .unwrap_or(0);
                let total_len = end + 4 + content_length;
                if response_data.len() >= total_len {
                    response_data.truncate(total_len);
                    break;
                }
            }
        }

        // Parse plaintext RTSP from buffer
        let text = String::from_utf8_lossy(&response_data);
        let mut lines = text.split("\r\n");
        let status_line = lines.next().unwrap_or("");
        let mut parts = status_line.splitn(3, ' ');
        let _version = parts.next().unwrap_or("");
        let status_code: u16 = parts.next().unwrap_or("0").parse().unwrap_or(0);
        let reason = parts.next().unwrap_or("").to_string();

        let mut headers = HashMap::new();
        for line in lines.by_ref() {
            if line.is_empty() {
                break;
            }
            if let Some((k, v)) = line.split_once(':') {
                headers.insert(k.trim().to_lowercase(), v.trim().to_string());
            }
        }

        let header_end = response_data
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .map(|p| p + 4)
            .unwrap_or(response_data.len());
        let body = response_data[header_end..].to_vec();

        Ok(RtspResponse {
            status_code,
            reason,
            headers,
            body,
        })
    }

    fn parse_session_id(response: &RtspResponse) -> Option<String> {
        response
            .header("session")
            .map(|s| s.split(';').next().unwrap_or(s).trim().to_string())
            .filter(|s| !s.is_empty())
    }

    fn parse_transport_header(response: &RtspResponse) -> TransportInfo {
        let mut info = TransportInfo::default();

        if let Some(transport) = response.header("transport") {
            for param in transport.split(';') {
                let param = param.trim();
                if let Some(val) = param.strip_prefix("server_port=") {
                    if let Some(first) = val.split('-').next() {
                        if let Ok(p) = first.parse::<u16>() {
                            info.server_port = Some(p);
                        }
                    }
                } else if let Some(val) = param.strip_prefix("control_port=") {
                    if let Ok(p) = val.parse::<u16>() {
                        info.control_port = Some(p);
                    }
                } else if let Some(val) = param.strip_prefix("timing_port=") {
                    if let Ok(p) = val.parse::<u16>() {
                        info.timing_port = Some(p);
                    }
                }
            }
        }

        info
    }
}

impl Drop for RtspSession {
    fn drop(&mut self) {
        if self.session_id.is_some() {
            warn!(
                "RtspSession was dropped while still holding an active session (ID: {:?}). \
                 Attempting best-effort async teardown...",
                self.session_id
            );

            // Best-effort: try to spawn a detached task to run teardown.
            // This only works if we're inside a Tokio runtime.
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                let session_id = self.session_id.take();
                handle.spawn(async move {
                    // We can't easily call teardown here because we don't have &mut self anymore.
                    // In a more advanced version we would restructure to allow this.
                    // For now we just log that manual teardown is still recommended.
                    warn!(
                        "RtspSession with ID {:?} dropped outside of explicit teardown. \
                         Manual .teardown().await is strongly recommended for clean shutdown.",
                        session_id
                    );
                });
            } else {
                warn!(
                    "RtspSession with ID {:?} dropped with no active Tokio runtime. \
                     Unable to perform async teardown. Call .teardown().await before dropping.",
                    self.session_id
                );
            }
        }
    }
}

/// Information returned by the receiver in the SETUP response Transport header.
#[derive(Debug, Default, Clone)]
pub struct TransportInfo {
    /// The UDP port the receiver is listening on for RTP audio data.
    pub server_port: Option<u16>,
    /// Control port (used for retransmits / feedback in full AirPlay 2).
    pub control_port: Option<u16>,
    /// Timing port (used for PTP/NTP timing feedback).
    pub timing_port: Option<u16>,
}

/// A parsed RTSP response.
#[derive(Debug, Clone)]
pub struct RtspResponse {
    pub status_code: u16,
    pub reason: String,
    pub headers: HashMap<String, String>,
    pub body: Vec<u8>,
}

impl RtspResponse {
    pub fn is_success(&self) -> bool {
        (200..300).contains(&self.status_code)
    }

    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(&name.to_lowercase()).map(|s| s.as_str())
    }

    pub fn body_as_string(&self) -> Result<String> {
        Ok(String::from_utf8(self.body.clone())?)
    }
}

// ============================================================================
// AirPlay 2 SETUP binary-plist structures
// Phase 1: session / timing / device metadata
// Phase 2: streams[] with type=96 ALAC + shk (ChaCha20-Poly1305 key)
// ============================================================================

/// Minimal owntone / airplay2-rs Phase 1 — Apple key casing is required.
/// URI path must equal `session_uuid` (uppercase).
#[derive(serde::Serialize, Debug)]
struct SetupPhase1Request {
    #[serde(rename = "deviceID")]
    device_id: String,
    #[serde(rename = "sessionUUID")]
    session_uuid: String,
    #[serde(rename = "timingPort")]
    timing_port: u16,
    #[serde(rename = "timingProtocol")]
    timing_protocol: String,
    #[serde(rename = "timingPeerInfo", skip_serializing_if = "Option::is_none")]
    timing_peer_info: Option<TimingPeerInfo>,
    #[serde(rename = "timingPeerList", skip_serializing_if = "Option::is_none")]
    timing_peer_list: Option<Vec<TimingPeerInfo>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    name: Option<String>,
    #[serde(rename = "macAddress", skip_serializing_if = "Option::is_none")]
    mac_address: Option<String>,
    #[serde(rename = "groupUUID", skip_serializing_if = "Option::is_none")]
    group_uuid: Option<String>,
    #[serde(rename = "groupContainsGroupLeader", skip_serializing_if = "Option::is_none")]
    group_contains_group_leader: Option<bool>,
}

/// PTP peer info (PascalCase keys as reverse-engineered).
#[derive(serde::Serialize, Debug, Clone)]
struct TimingPeerInfo {
    #[serde(rename = "Addresses")]
    addresses: Vec<String>,
    #[serde(rename = "ID")]
    id: String,
    #[serde(rename = "ClockID", skip_serializing_if = "Option::is_none")]
    clock_id: Option<u64>,
    #[serde(rename = "SupportsClockPortMatchingOverride")]
    supports_clock_port_matching_override: bool,
    #[serde(rename = "DeviceType", skip_serializing_if = "Option::is_none")]
    device_type: Option<u8>,
}

#[derive(serde::Serialize, Debug)]
struct SetupPhase2Request {
    streams: Vec<StreamDef>,
}

fn buffered_peer_body(receiver: std::net::IpAddr, local: &str) -> Result<Vec<u8>> {
    let peers = vec![receiver.to_string(), local.to_string()];
    let mut body = Vec::new();
    plist::to_writer_binary(&mut body, &peers)?;
    Ok(body)
}

/// Fixed-width integer objects match the reference sender's anchor encoding.
/// Keep this limited to the five known numeric fields, including fraction bits.
#[cfg(test)]
fn buffered_anchor_body(clock_id: u64, anchor_ns: u64, rtp_time: u32) -> Vec<u8> {
    buffered_anchor_body_for_stream(clock_id, anchor_ns, rtp_time, None)
}

fn buffered_anchor_body_for_stream(clock_id: u64, anchor_ns: u64, rtp_time: u32, stream_id: Option<u64>) -> Vec<u8> {
    let mut keys = vec!["networkTimeTimelineID", "networkTimeSecs", "networkTimeFrac", "rtpTime", "rate"];
    let fraction = ((((anchor_ns % 1_000_000_000) as u128) << 64) / 1_000_000_000) as u64;
    let mut values = vec![clock_id, anchor_ns / 1_000_000_000, fraction, rtp_time as u64, 1];
    if let Some(id) = stream_id { keys.push("streamID"); values.push(id); }
    let count = keys.len();
    let mut body = b"bplist00".to_vec();
    let mut offsets = vec![body.len() as u8];
    body.push(0xd0 | count as u8);
    body.extend(1u8..=(2 * count) as u8);
    for key in keys {
        offsets.push(body.len() as u8);
        if key.len() < 15 { body.push(0x50 | key.len() as u8); }
        else { body.extend_from_slice(&[0x5f, 0x10, key.len() as u8]); }
        body.extend_from_slice(key.as_bytes());
    }
    for value in values {
        offsets.push(body.len() as u8);
        body.push(0x13);
        body.extend_from_slice(&value.to_be_bytes());
    }
    let table_offset = body.len() as u64;
    body.extend_from_slice(&offsets);
    body.extend_from_slice(&[0, 0, 0, 0, 0, 0, 1, 1]);
    body.extend_from_slice(&(1 + 2 * count as u64).to_be_bytes());
    body.extend_from_slice(&0u64.to_be_bytes());
    body.extend_from_slice(&table_offset.to_be_bytes());
    body
}

#[cfg(test)]
mod buffered_protocol_tests {
    #[test]
    fn negotiated_stream_identity_preserves_all_64_bits() {
        for id in [1, i64::MAX as u64, 1u64 << 63, u64::MAX] {
            let body = super::buffered_anchor_body_for_stream(99, 115_800_123_000_000, 352, Some(id));
            let value = plist::Value::from_reader(std::io::Cursor::new(body)).unwrap();
            let fields = value.as_dictionary().unwrap();
            assert_eq!(fields.len(), 6);
            assert_eq!(fields["streamID"].as_signed_integer().unwrap() as u64, id);
            assert_eq!(fields["rate"].as_signed_integer(), Some(1));
        }
    }
    #[test]
    fn anchor_round_trips_fixed_width_integers_and_fraction_bits() {
        for (id, ns, rtp) in [(0x58d3496baedc0008, 113_800_900_000_000, 0), (u64::MAX, 113_800_100_000_000, u32::MAX)] {
            let body = super::buffered_anchor_body(id, ns, rtp);
            let value = plist::Value::from_reader(std::io::Cursor::new(&body)).unwrap();
            let fields = value.as_dictionary().unwrap();
            assert_eq!(fields.len(), 5);
            assert_eq!(fields["networkTimeTimelineID"].as_signed_integer().unwrap() as u64, id);
            assert_eq!(fields["networkTimeSecs"].as_signed_integer(), Some((ns / 1_000_000_000) as i64));
            assert_eq!(fields["networkTimeFrac"].as_signed_integer().unwrap() as u64,
                ((((ns % 1_000_000_000) as u128) << 64) / 1_000_000_000) as u64);
            assert_eq!(fields["rtpTime"].as_signed_integer(), Some(rtp as i64));
            assert_eq!(fields["rate"].as_signed_integer(), Some(1));
            let trailer = body.len() - 32;
            let table = u64::from_be_bytes(body[trailer + 24..].try_into().unwrap()) as usize;
            for offset in &body[table + 6..table + 11] { assert_eq!(body[*offset as usize], 0x13); }
        }
    }
    #[test]
    fn setpeers_is_a_bare_receiver_then_sender_address_array() {
        let body = super::buffered_peer_body("192.168.1.117".parse().unwrap(), "192.168.1.234").unwrap();
        let decoded = plist::Value::from_reader(std::io::Cursor::new(body)).unwrap();
        let peers = decoded.as_array().expect("SETPEERS root must be an array");
        assert_eq!(peers.len(), 2);
        assert_eq!(peers[0].as_string(), Some("192.168.1.117"));
        assert_eq!(peers[1].as_string(), Some("192.168.1.234"));
    }
}

/// Stream definition matching airplay2-rs / AirSend `StreamDef`.
#[derive(serde::Serialize, Debug)]
struct StreamDef {
    #[serde(rename = "type")]
    stream_type: u32,
    #[serde(rename = "audioFormat")]
    audio_format: u32,
    #[serde(rename = "audioFormatIndex", skip_serializing_if = "Option::is_none")]
    audio_format_index: Option<u32>,
    #[serde(rename = "audioMode")]
    audio_mode: String,
    #[serde(rename = "sr")]
    sample_rate: u32,
    ct: u8,
    #[serde(rename = "controlPort")]
    control_port: u16,
    #[serde(rename = "isMedia")]
    is_media: bool,
    #[serde(rename = "latencyMin", skip_serializing_if = "Option::is_none")]
    latency_min: Option<u32>,
    #[serde(rename = "latencyMax", skip_serializing_if = "Option::is_none")]
    latency_max: Option<u32>,
    /// 32-byte ChaCha20-Poly1305 stream key (must be plist Data, not int array).
    /// Empty + skip when omit_shk (clear RTP trial).
    #[serde(with = "serde_bytes", skip_serializing_if = "Vec::is_empty")]
    shk: Vec<u8>,
    /// ALAC magic cookie — **required by HomePod** (AirSend comment).
    #[serde(with = "serde_bytes", skip_serializing_if = "Option::is_none")]
    asc: Option<Vec<u8>>,
    spf: u32,
    #[serde(rename = "supportsDynamicStreamID")]
    supports_dynamic_stream_id: bool,
    #[serde(rename = "streamConnectionID")]
    stream_connection_id: u32,
}

#[derive(Debug, Default)]
struct SetupPlistPorts {
    data_port: Option<u16>,
    control_port: Option<u16>,
    event_port: Option<u16>,
    timing_port: Option<u16>,
}

/// Best-effort parse of SETUP response plists for eventPort / dataPort / controlPort.
fn parse_setup_ports_from_plist(body: &[u8]) -> Result<SetupPlistPorts> {
    if body.is_empty() {
        return Ok(SetupPlistPorts::default());
    }

    let value: plist::Value =
        plist::from_bytes(body).context("SETUP response is not a valid binary/XML plist")?;

    let mut ports = SetupPlistPorts::default();

    if let Some(dict) = value.as_dictionary() {
        if let Some(v) = dict.get("eventPort").and_then(|v| v.as_unsigned_integer()) {
            ports.event_port = Some(v as u16);
        }
        if let Some(v) = dict.get("timingPort").and_then(|v| v.as_unsigned_integer()) {
            ports.timing_port = Some(v as u16);
        }
        // streams: [ { dataPort, controlPort, type } ]
        if let Some(streams) = dict.get("streams").and_then(|v| v.as_array()) {
            for stream in streams {
                if let Some(sdict) = stream.as_dictionary() {
                    if let Some(v) = sdict.get("dataPort").and_then(|v| v.as_unsigned_integer()) {
                        ports.data_port = Some(v as u16);
                    }
                    if let Some(v) = sdict
                        .get("controlPort")
                        .and_then(|v| v.as_unsigned_integer())
                    {
                        ports.control_port = Some(v as u16);
                    }
                }
            }
        }
    }

    Ok(ports)
}

/// Display name shown on AirServer (iPhone uses “A’s iPhone”). Prefer COMPUTERNAME.
pub fn classic_device_display_name() -> String {
    let host = std::env::var("COMPUTERNAME")
        .or_else(|_| std::env::var("HOSTNAME"))
        .unwrap_or_else(|_| "Windows PC".into());
    format!("HomeCast ({host})")
}

fn format_pseudo_mac(seed_hex: &str) -> String {
    // Build AA:BB:CC:DD:EE:FF style id from hex digits of DACP-ID.
    let hex: String = seed_hex
        .chars()
        .filter(|c| c.is_ascii_hexdigit())
        .flat_map(|c| c.to_lowercase())
        .collect();
    let padded = format!("{:0<12}", hex);
    let b = padded.as_bytes();
    format!(
        "{}{}:{}{}:{}{}:{}{}:{}{}:{}{}",
        b[0] as char,
        b[1] as char,
        b[2] as char,
        b[3] as char,
        b[4] as char,
        b[5] as char,
        b[6] as char,
        b[7] as char,
        b[8] as char,
        b[9] as char,
        b[10] as char,
        b[11] as char
    )
}

fn format_uuid_from_u64(v: u64) -> String {
    // Stable-looking UUID v4-ish string for session/group fields.
    let a = (v >> 32) as u32;
    let b = (v & 0xFFFF_FFFF) as u32;
    format!(
        "{:08X}-{:04X}-4{:03X}-A{:03X}-{:012X}",
        a,
        (b >> 16) as u16,
        (b & 0x0FFF) as u16,
        ((b >> 4) & 0x0FFF) as u16,
        v
    )
}

/// Parses a Digest WWW-Authenticate header and extracts realm and nonce.
/// Example input: `Digest realm="...", nonce="..."`
fn parse_digest_challenge(header: &str) -> Option<(String, String)> {
    if !header.to_lowercase().starts_with("digest") {
        return None;
    }

    let mut realm = None;
    let mut nonce = None;

    for part in header.split(',') {
        let part = part.trim();
        if let Some(rest) = part.strip_prefix("realm=") {
            realm = Some(rest.trim_matches('"').to_string());
        } else if let Some(rest) = part.strip_prefix("nonce=") {
            nonce = Some(rest.trim_matches('"').to_string());
        }
    }

    match (realm, nonce) {
        (Some(r), Some(n)) => Some((r, n)),
        _ => None,
    }
}

fn dmap_string(tag: &[u8; 4], s: &str) -> Vec<u8> {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(8 + bytes.len());
    out.extend_from_slice(tag);
    out.extend_from_slice(&(bytes.len() as u32).to_be_bytes());
    out.extend_from_slice(bytes);
    out
}

#[derive(Clone, Copy, Debug)]
enum TimingClock {
    Wall,
    ClassicPeer,
}

impl TimingClock {
    fn now(self) -> u64 {
        match self {
            Self::Wall => crate::rtp::ntp_now_plus_delay(0),
            Self::ClassicPeer => crate::rtp::classic_ntp_now(),
        }
    }
}

/// PT=83 must use the same sender clock as PT=84 audio synchronization.
/// HomePod/AP2 sync uses wall time; classic AirServer sync uses the peer domain.
/// The request's T1 is echoed unchanged in either mode, not used to select AP2 time.
async fn start_logging_ntp_server(
    bind_ip: Option<std::net::Ipv4Addr>,
    clock: TimingClock,
) -> Result<(u16, tokio::task::JoinHandle<()>)> {
    let bind_addr: SocketAddr = match bind_ip {
        Some(ip) => SocketAddr::from((ip, 0)),
        None => "0.0.0.0:0".parse().unwrap(),
    };
    let sock = UdpSocket::bind(bind_addr)
        .await
        .context("bind logging NTP UDP")?;
    let port = sock.local_addr()?.port();
    if matches!(clock, TimingClock::ClassicPeer) {
        crate::rtp::reset_classic_peer_ntp();
    }
    let handle = tokio::spawn(async move {
        let mut buf = [0u8; 64];
        let mut n_req: u64 = 0;
        loop {
            match sock.recv_from(&mut buf).await {
                Ok((len, from)) if len >= 32 => {
                    let pt = buf[1] & 0x7f;
                    if pt != 82 {
                        if n_req < 3 {
                            info!("Timing UDP non-PT82 from {from} len={len} pt={pt}");
                        }
                        continue;
                    }
                    n_req += 1;
                    let seq = u16::from_be_bytes([buf[2], buf[3]]);
                    // Client transmit timestamp (T1) — latch peer domain.
                    let client_t1 = u64::from_be_bytes([
                        buf[24], buf[25], buf[26], buf[27], buf[28], buf[29], buf[30], buf[31],
                    ]);
                    if matches!(clock, TimingClock::ClassicPeer) {
                        crate::rtp::note_classic_peer_ntp(client_t1);
                    }
                    let now = clock.now();
                    let recv_t = now;
                    let mut resp = [0u8; 32];
                    resp[0] = 0x80;
                    resp[1] = 83 | 0x80;
                    resp[2..4].copy_from_slice(&seq.to_be_bytes());
                    // origin = request transmit (bytes 24-31)
                    resp[8..16].copy_from_slice(&buf[24..32]);
                    resp[16..24].copy_from_slice(&recv_t.to_be_bytes());
                    resp[24..32].copy_from_slice(&clock.now().to_be_bytes());
                    let _ = sock.send_to(&resp, from).await;
                    // First few at info for bring-up; rest debug (NTP is tiny UDP on async task,
                    // not on the audio RT thread — frequent INFO was misleading vs pops/dropouts).
                    if n_req <= 5 {
                        info!(
                            "NTP request #{n_req} from {from} seq={seq} — responded PT=83 \
                             (clock={clock:?} hi=0x{:08x})",
                            (now >> 32) as u32
                        );
                    } else if n_req % 500 == 0 {
                        debug!(
                            "NTP request #{n_req} from {from} seq={seq} — responded PT=83 \
                             (clock={clock:?} hi=0x{:08x})",
                            (now >> 32) as u32
                        );
                    }
                }
                Ok(_) => {}
                Err(e) => {
                    warn!("NTP server recv error: {e}");
                    break;
                }
            }
        }
    });
    Ok((port, handle))
}

#[cfg(test)]
mod control_timeout_tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn unresponsive_tcp_connect_stops_at_the_configured_deadline() {
        let addr = "192.0.2.1:7000".parse().unwrap();
        let started = tokio::time::Instant::now();
        // Model an OS connect that never finishes, without contacting a network.
        let error = connect_with_deadline(addr, CONTROL_CONNECT_TIMEOUT, std::future::pending())
            .await.unwrap_err();
        assert_eq!(started.elapsed(), Duration::from_secs(5));
        let message = error.to_string();
        assert!(message.contains("TCP connect timed out after 5s"), "{message}");
        assert!(message.contains("192.0.2.1:7000"), "{message}");
    }

    #[tokio::test]
    async fn tcp_connect_failure_preserves_the_underlying_socket_error() {
        let addr = "127.0.0.1:7000".parse().unwrap();
        let refused = std::io::Error::from(std::io::ErrorKind::ConnectionRefused);
        let error = connect_with_deadline(addr, CONTROL_CONNECT_TIMEOUT, std::future::ready(Err(refused)))
            .await.unwrap_err();
        assert_eq!(error.downcast_ref::<std::io::Error>().unwrap().kind(), std::io::ErrorKind::ConnectionRefused);
        assert!(error.to_string().contains("127.0.0.1:7000"));
    }

    #[tokio::test]
    async fn tcp_connect_accepts_a_responsive_receiver() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut session = RtspSession::new(listener.local_addr().unwrap());
        session.connect().await.unwrap();
        let (_peer, _) = listener.accept().await.unwrap();
        assert!(session.stream.is_some());
    }

    async fn receiver(response: &[u8], encrypted: bool) -> (RtspSession, TcpStream) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let client = TcpStream::connect(address).await.unwrap();
        let (mut peer, _) = listener.accept().await.unwrap();
        peer.write_all(response).await.unwrap();
        let mut session = RtspSession::new(address);
        session.stream = Some(client);
        session.session_id = Some("test-session".into());
        if encrypted {
            session.control_cipher = Some(ControlCipher::new([0; 32], [1; 32]));
        }
        (session, peer)
    }

    #[tokio::test]
    async fn silent_receiver_and_partial_responses_discard_connection() {
        for (response, encrypted) in [
            (&b""[..], false),
            (
                &b"RTSP/1.0 200 OK\r\nContent-Length: 4\r\n\r\nab"[..],
                false,
            ),
            (&b"\x04\x00ab"[..], true),
        ] {
            // Keep the peer open: EOF must not be what releases the blocked reader.
            let (mut session, _peer) = receiver(response, encrypted).await;
            let error = session
                .read_response_with_timeout(Duration::from_millis(50))
                .await
                .unwrap_err();
            assert!(error.to_string().contains("timed out"), "{error}");
            assert!(session.stream.is_none());
            assert!(session.control_cipher.is_none());
            assert!(session.session_id.is_none());
        }
    }

    #[tokio::test]
    async fn complete_response_preserves_connection() {
        let (mut session, _peer) =
            receiver(b"RTSP/1.0 200 OK\r\nContent-Length: 4\r\n\r\ntest", false).await;
        let response = session
            .read_response_with_timeout(Duration::from_secs(2))
            .await
            .unwrap();
        assert_eq!(response.status_code, 200);
        assert_eq!(response.body, b"test");
        assert!(session.stream.is_some());
        assert!(session.session_id.is_some());
    }
}

#[cfg(test)]
mod timing_tests {
    use super::*;

    #[tokio::test]
    async fn homepod_timing_reply_matches_audio_sync_clock() {
        check_timing_clock(TimingClock::Wall).await;
    }

    #[tokio::test]
    async fn classic_timing_reply_preserves_peer_clock() {
        check_timing_clock(TimingClock::ClassicPeer).await;
    }

    async fn check_timing_clock(clock: TimingClock) {
        let (port, server) = start_logging_ntp_server(Some(std::net::Ipv4Addr::LOCALHOST), clock)
            .await.unwrap();
        let client = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let mut request = [0u8; 32];
        request[0] = 0x80;
        request[1] = 0xd2;
        request[2..4].copy_from_slice(&7u16.to_be_bytes());
        // HomePod uses a session-relative clock in its timing requests.
        request[24..32].copy_from_slice(&(0x83aa7e80u64 << 32).to_be_bytes());
        client.send_to(&request, (std::net::Ipv4Addr::LOCALHOST, port)).await.unwrap();
        let mut reply = [0u8; 32];
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(2), client.recv_from(&mut reply),
        ).await;
        server.abort();
        let (len, _) = result.unwrap().unwrap();
        assert_eq!(len, 32);
        assert_eq!(reply[1], 0xd3);
        assert_eq!(&reply[2..4], &request[2..4]);
        assert_eq!(&reply[8..16], &request[24..32]);
        let receive_time = u64::from_be_bytes(reply[16..24].try_into().unwrap());
        let transmit_time = u64::from_be_bytes(reply[24..32].try_into().unwrap());
        assert!(transmit_time >= receive_time);
        if matches!(clock, TimingClock::ClassicPeer) {
            assert!(receive_time.abs_diff(0x83aa7e80u64 << 32) < (2u64 << 32));
        }

        // Exercise the actual PT=84 serializer, not just a shared clock helper.
        let mut sender = crate::rtp::RtpSender::new_bound(
            Some(client.local_addr().unwrap()), Some(std::net::Ipv4Addr::LOCALHOST),
        ).unwrap();
        sender.set_render_delay_ms(120);
        if matches!(clock, TimingClock::ClassicPeer) {
            sender.enable_classic_clear_raop();
        }
        sender.send_ntp_sync(88_200).unwrap();
        let mut sync = [0u8; 20];
        let (len, _) = tokio::time::timeout(
            std::time::Duration::from_secs(2), client.recv_from(&mut sync),
        ).await.unwrap().unwrap();
        assert_eq!(len, 20);
        assert_eq!(sync[1], 0xd4);
        let audio_sync_time = u64::from_be_bytes(sync[8..16].try_into().unwrap());
        assert!(receive_time.abs_diff(audio_sync_time) < (2u64 << 32),
            "timing replies and audio sync must share a clock: {receive_time:#x} vs {audio_sync_time:#x}");
    }
}

/// Best-effort dump of GET /info binary plist (formats, features, model).
fn log_device_info_plist(body: &[u8]) {
    // Persist raw body for offline analysis (AirServer audioFormats).
    let dump_path = std::env::temp_dir().join("homecast_airplay_info.bin");
    if let Err(e) = std::fs::write(&dump_path, body) {
        warn!("Could not write /info dump: {e}");
    } else {
        info!("GET /info raw body written to {}", dump_path.display());
    }

    let Ok(val) = plist::from_bytes::<plist::Value>(body) else {
        warn!("GET /info: could not parse binary plist");
        return;
    };
    let Some(dict) = val.as_dictionary() else {
        info!("GET /info: root is not a dictionary");
        return;
    };

    let keys: Vec<&str> = dict.keys().map(|k| k.as_str()).collect();
    info!("GET /info plist keys: {:?}", keys);

    for key in ["model", "name", "sourceVersion", "protocolVersion", "deviceID", "macAddress"] {
        if let Some(v) = dict.get(key) {
            info!("GET /info {key} = {v:?}");
        }
    }
    if let Some(v) = dict.get("features") {
        info!("GET /info features = {v:?}");
    }
    if let Some(v) = dict.get("statusFlags") {
        info!("GET /info statusFlags = {v:?}");
    }
    if let Some(v) = dict.get("audioFormats") {
        info!("GET /info audioFormats = {v:#?}");
    }
    if let Some(v) = dict.get("audioLatencies") {
        info!("GET /info audioLatencies = {v:#?}");
    }
}

/// Generates a proper SDP body for the ANNOUNCE request.
///
/// This describes the ALAC audio format to the receiver, including
/// sample rate, channels, and frame size.
pub fn generate_alac_announce_sdp(
    sample_rate: u32,
    _channels: u32,
    frames_per_packet: u32,
) -> String {
    // This fmtp line is commonly accepted for 44.1kHz stereo with 352-sample frames.
    // A future improvement can parse the full magic_cookie for exact parameters.
    let fmtp = format!("{} 0 16 40 10 14 2 255 0 0 {}", frames_per_packet, sample_rate);

    format!(
        "v=0\r\n\
         o=- 0 0 IN IP4 0.0.0.0\r\n\
         s=AirPlay\r\n\
         c=IN IP4 0.0.0.0\r\n\
         t=0 0\r\n\
         m=audio 0 RTP/AVP 96\r\n\
         a=rtpmap:96 AppleLossless\r\n\
         a=fmtp:96 {}\r\n\
         a=min-latency:11025\r\n",
        fmtp
    )
}

/// RAOP ANNOUNCE SDP with AES key exchange (rsaaeskey + aesiv).
/// Same shape as the clear SDP that AirServer already accepts, plus key lines.
pub fn generate_alac_announce_sdp_with_aes(
    sample_rate: u32,
    _channels: u32,
    frames_per_packet: u32,
    rsa_wrapped_key: &[u8],
    aes_iv: &[u8; 16],
) -> String {
    use base64::Engine;
    let fmtp = format!("{} 0 16 40 10 14 2 255 0 0 {}", frames_per_packet, sample_rate);
    // AirPlay SDP convention: base64 without padding.
    let key_b64 = base64::engine::general_purpose::STANDARD_NO_PAD.encode(rsa_wrapped_key);
    let iv_b64 = base64::engine::general_purpose::STANDARD_NO_PAD.encode(aes_iv);
    format!(
        "v=0\r\n\
         o=- 0 0 IN IP4 0.0.0.0\r\n\
         s=AirPlay\r\n\
         c=IN IP4 0.0.0.0\r\n\
         t=0 0\r\n\
         m=audio 0 RTP/AVP 96\r\n\
         a=rtpmap:96 AppleLossless\r\n\
         a=fmtp:96 {fmtp}\r\n\
         a=rsaaeskey:{key_b64}\r\n\
         a=aesiv:{iv_b64}\r\n\
         a=min-latency:11025\r\n"
    )
}

/// FairPlay RAOP ANNOUNCE SDP matching iPhone → AirServer capture
/// (`a=fpaeskey` + `a=aesiv` + min/max latency).
pub fn generate_alac_announce_sdp_with_fpaeskey(
    sample_rate: u32,
    _channels: u32,
    frames_per_packet: u32,
    session_id: u64,
    client_ip: &str,
    fpaeskey_blob: &[u8],
    aes_iv: &[u8; 16],
) -> String {
    generate_alac_announce_sdp_with_fpaeskey_named(
        sample_rate,
        _channels,
        frames_per_packet,
        session_id,
        client_ip,
        fpaeskey_blob,
        aes_iv,
        "HomeCast",
    )
}

/// FairPlay ANNOUNCE SDP with an `i=` session info line (iPhone puts the device name here).
pub fn generate_alac_announce_sdp_with_fpaeskey_named(
    sample_rate: u32,
    _channels: u32,
    frames_per_packet: u32,
    session_id: u64,
    client_ip: &str,
    fpaeskey_blob: &[u8],
    aes_iv: &[u8; 16],
    device_name: &str,
) -> String {
    use base64::Engine;
    let fmtp = format!("{frames_per_packet} 0 16 40 10 14 2 255 0 0 {sample_rate}");
    // iPhone used standard base64 (with padding) for fpaeskey/aesiv in our pcap.
    let key_b64 = base64::engine::general_purpose::STANDARD.encode(fpaeskey_blob);
    let iv_b64 = base64::engine::general_purpose::STANDARD.encode(aes_iv);
    // Sanitize device name for SDP (single line).
    let info = device_name.replace(['\r', '\n'], " ");
    format!(
        "v=0\r\n\
         o=AirTunes {session_id} 0 IN IP4 {client_ip}\r\n\
         s=AirTunes\r\n\
         i={info}\r\n\
         c=IN IP4 {client_ip}\r\n\
         t=0 0\r\n\
         m=audio 0 RTP/AVP 96\r\n\
         a=rtpmap:96 AppleLossless\r\n\
         a=fmtp:96 {fmtp}\r\n\
         a=fpaeskey:{key_b64}\r\n\
         a=aesiv:{iv_b64}\r\n\
         a=min-latency:11025\r\n\
         a=max-latency:88200\r\n"
    )
}

#[cfg(test)]
mod sdp_tests {
    use super::*;

    #[test]
    fn fairplay_sdp_has_gold_shape() {
        let fpaes = [0xABu8; 72];
        let iv = [0x11u8; 16];
        let sdp = generate_alac_announce_sdp_with_fpaeskey_named(
            44100,
            2,
            352,
            123456789u64,
            "192.168.1.10",
            &fpaes,
            &iv,
            "HomeCast (TEST)",
        );
        assert!(sdp.contains("o=AirTunes 123456789"));
        assert!(sdp.contains("c=IN IP4 192.168.1.10"));
        assert!(sdp.contains("a=rtpmap:96 AppleLossless"));
        assert!(sdp.contains("a=fmtp:96 352 0 16 40 10 14 2 255 0 0 44100"));
        assert!(sdp.contains("a=fpaeskey:"));
        assert!(sdp.contains("a=aesiv:"));
        assert!(sdp.contains("a=min-latency:11025"));
        assert!(sdp.contains("a=max-latency:88200"));
        assert!(sdp.contains("i=HomeCast (TEST)"));
        // No HAP / modern stream plist markers
        assert!(!sdp.contains("shk"));
    }

    #[test]
    fn clear_alac_sdp_has_min_latency() {
        let sdp = generate_alac_announce_sdp(44100, 2, 352);
        assert!(sdp.contains("a=rtpmap:96 AppleLossless"));
        assert!(sdp.contains("a=min-latency:11025"));
    }
}
