//! RTP packet builder for AirPlay ALAC audio + timing sync.
//!
//! Wire format (AirPlay 2 ChaCha):
//!   RTP header (12) + ciphertext + tag (16) + nonce (8)
//!
//! Wire format (RAOP AES-CBC):
//!   RTP header (12) + AES-CBC payload (no tag/nonce)
//!
//! Sync packets (PT=84) correlate RTP timestamps to NTP wall clock so HomePod
//! knows when to render. Without these, many receivers stay silent.
//!
//! **Critical (airplay2-rs):** sync packets must be sent from the *local* control
//! UDP port advertised in SETUP Phase 2 — not from the data socket. HomePod
//! ignores sync arriving from the wrong source port → silence.

use std::net::SocketAddr;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use crate::crypto::{AirPlayAudioCipher, RaopAesKey};

const RTP_VERSION: u8 = 2;
const RTP_PAYLOAD_TYPE_ALAC: u8 = 96;
/// NTP epoch is 1900-01-01; Unix is 1970-01-01.
const NTP_EPOCH_DELTA_SECS: u64 = 2_208_988_800;
/// Recent packet history for HomePod retransmit requests (PT=85).
const PACKET_HISTORY_SIZE: usize = 2048;
/// Classic RAOP SDP `min-latency` (0.25 s @ 44.1 kHz).
pub const CLASSIC_RAOP_LATENCY_SAMPLES: u32 = 11_025;
/// iPhone → AirServer PT=84 measured lag: always `next_rtp − sync_rtp` = 77175
/// (= 7 × min-latency ≈ 1.75 s). That is very stable but feels sluggish for PC
/// system audio. Product default is lower (see profiles); Stable can restore this.
pub const CLASSIC_RAOP_SYNC_LATENCY_SAMPLES: u32 = 77_175;
/// Snappy default when no profile override is set (~0.5 s @ 44.1 kHz).
pub const CLASSIC_RAOP_SYNC_LATENCY_DEFAULT: u32 = 22_050;

/// Optional product/profile override (0 = use default). Env `AIRPLAY_SYNC_LATENCY`
/// still wins when set (lab).
static CLASSIC_SYNC_LATENCY_OVERRIDE: AtomicU32 = AtomicU32::new(0);

/// Set classic PT=84 playout lag in samples @ 44.1 kHz (e.g. 11025 ≈ 0.25 s).
/// Pass 0 to clear and use [`CLASSIC_RAOP_SYNC_LATENCY_DEFAULT`].
pub fn set_classic_sync_latency_samples(samples: u32) {
    let v = if samples == 0 {
        0
    } else {
        samples.max(352)
    };
    CLASSIC_SYNC_LATENCY_OVERRIDE.store(v, Ordering::Relaxed);
}

/// Resolve classic sync latency (samples @ 44.1 kHz).
///
/// Priority: `AIRPLAY_SYNC_LATENCY` env → session/profile override → default 22050.
pub fn classic_sync_latency_samples() -> u32 {
    if let Some(n) = std::env::var("AIRPLAY_SYNC_LATENCY")
        .ok()
        .and_then(|s| s.parse().ok())
        .filter(|&n| n >= 352)
    {
        return n;
    }
    let o = CLASSIC_SYNC_LATENCY_OVERRIDE.load(Ordering::Relaxed);
    if o > 0 {
        o
    } else {
        CLASSIC_RAOP_SYNC_LATENCY_DEFAULT
    }
}

/// Human-readable ms for logs/UI (samples @ 44.1 kHz).
pub fn classic_sync_latency_ms(samples: u32) -> u32 {
    (samples as u64 * 1000 / 44_100) as u32
}

// ---------------------------------------------------------------------------
// Classic peer NTP domain (AirServer / Xbox)
// ---------------------------------------------------------------------------
//
// new_fairplay.pcapng showed Xbox PT=82 transmit NTP ≈ 0x83aa… while our
// PT=83/84 used real wall-clock NTP ≈ 0xee14… (year 2026). iPhone ↔ PC
// AirServer gold kept both sides in the same 0x83xx domain.
//
// If the receiver maps PT=84 NTP without a full offset correction, audio is
// scheduled decades away → permanent silence despite healthy RTP.
//
// Fix: latch the peer's first PT=82 T1 as our classic session clock origin and
// advance it with real elapsed time for both PT=83 replies and PT=84 sync.

static CLASSIC_PEER_NTP_BASE: AtomicU64 = AtomicU64::new(0);
static CLASSIC_PEER_MONO_NS: AtomicU64 = AtomicU64::new(0);

fn mono_ns() -> u64 {
    // Process-relative monotonic nanoseconds (stable across Instant epochs).
    static START: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
    let start = START.get_or_init(Instant::now);
    start.elapsed().as_nanos() as u64
}

/// Convert a nanosecond duration to a 64-bit NTP delta (secs<<32 | frac).
fn ns_to_ntp_delta(ns: u64) -> u64 {
    let secs = ns / 1_000_000_000;
    let sub = ns % 1_000_000_000;
    let frac = ((sub as u128) << 32) / 1_000_000_000u128;
    (secs << 32) | (frac as u64)
}

/// Call from the PT=82 handler with the client's transmit NTP (bytes 24..32).
/// Latches the peer timebase on first sighting; subsequent calls are no-ops
/// until [`reset_classic_peer_ntp`].
pub fn note_classic_peer_ntp(client_t1: u64) {
    if client_t1 == 0 {
        return;
    }
    // First-wins latch for this session.
    if CLASSIC_PEER_NTP_BASE
        .compare_exchange(0, client_t1, Ordering::SeqCst, Ordering::SeqCst)
        .is_ok()
    {
        CLASSIC_PEER_MONO_NS.store(mono_ns(), Ordering::SeqCst);
        tracing::info!(
            "Classic peer NTP domain latched: base_hi=0x{:08x} (match PT=82/83/84)",
            (client_t1 >> 32) as u32
        );
    }
}

/// Reset before a new classic session so the next PT=82 re-latches.
pub fn reset_classic_peer_ntp() {
    CLASSIC_PEER_NTP_BASE.store(0, Ordering::SeqCst);
    CLASSIC_PEER_MONO_NS.store(0, Ordering::SeqCst);
}

/// NTP timestamp in the classic peer domain (or wall clock if not yet latched).
pub fn classic_ntp_now() -> u64 {
    let base = CLASSIC_PEER_NTP_BASE.load(Ordering::SeqCst);
    if base == 0 {
        let unix_ns = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0);
        return unix_ns_to_ntp(unix_ns as u128);
    }
    let t0 = CLASSIC_PEER_MONO_NS.load(Ordering::SeqCst);
    let elapsed = mono_ns().saturating_sub(t0);
    base.wrapping_add(ns_to_ntp_delta(elapsed))
}

/// RAOP AES-CBC decrypt (full 16-byte blocks + clear trailer) for self-tests.
fn decrypt_raop_payload(aes: &RaopAesKey, ciphertext: &[u8]) -> Result<Vec<u8>, String> {
    let full = (ciphertext.len() / 16) * 16;
    if full == 0 {
        return Ok(ciphertext.to_vec());
    }
    let plain_blocks = aes
        .cipher_cbc()
        .decrypt(&ciphertext[..full])
        .map_err(|e| format!("decrypt: {e:?}"))?;
    let mut out = plain_blocks;
    out.extend_from_slice(&ciphertext[full..]);
    Ok(out)
}

/// Builds a raw RTP packet containing an ALAC frame (or encrypted payload).
pub fn build_alac_rtp_packet(
    sequence_number: u16,
    timestamp: u32,
    ssrc: u32,
    alac_payload: &[u8],
    marker: bool,
) -> Vec<u8> {
    let mut packet = Vec::with_capacity(12 + alac_payload.len());

    let first_byte = (RTP_VERSION << 6) | 0;
    packet.push(first_byte);

    let second_byte = if marker {
        0x80 | RTP_PAYLOAD_TYPE_ALAC
    } else {
        RTP_PAYLOAD_TYPE_ALAC
    };
    packet.push(second_byte);

    packet.extend_from_slice(&sequence_number.to_be_bytes());
    packet.extend_from_slice(&timestamp.to_be_bytes());
    packet.extend_from_slice(&ssrc.to_be_bytes());
    packet.extend_from_slice(alac_payload);

    packet
}

/// Unix epoch nanoseconds from a 64-bit NTP timestamp.
pub fn ntp_to_unix_ns(ntp: u64) -> u128 {
    let secs = ntp >> 32;
    let frac = ntp & 0xffff_ffff;
    let unix_secs = secs.saturating_sub(NTP_EPOCH_DELTA_SECS);
    let nanos = (frac as u128 * 1_000_000_000) >> 32;
    unix_secs as u128 * 1_000_000_000 + nanos
}

/// Current wall clock as Unix nanoseconds.
pub fn unix_now_ns() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0)
}

/// Convert Unix nanoseconds to 64-bit NTP timestamp (seconds << 32 | fraction).
pub fn unix_ns_to_ntp(unix_ns: u128) -> u64 {
    let secs = (unix_ns / 1_000_000_000) as u64 + NTP_EPOCH_DELTA_SECS;
    let nanos = (unix_ns % 1_000_000_000) as u64;
    let frac = ((nanos as u128) << 32) / 1_000_000_000u128;
    (secs << 32) | (frac as u64)
}

/// Current wall clock as NTP timestamp, plus an optional render delay (ns into the future).
pub fn ntp_now_plus_delay(render_delay_ns: u64) -> u64 {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    unix_ns_to_ntp(now + render_delay_ns as u128)
}

#[derive(Debug, Default, Clone)]
pub struct RtpStats {
    pub packets_sent: u64,
    pub bytes_sent: u64,
    pub sync_packets_sent: u64,
    pub retransmits_sent: u64,
    /// Any UDP received on the control socket (RTCP / retransmit / etc.).
    pub control_pkts_recv: u64,
}

fn measured_ptp_positions(anchor: (u64, u32), now_ns: u64, lead_ns: u64) -> (u32, u32) {
    // The realtime PTP receiver renders frame_1 - 11035 at networkTime.
    // Freeze that line independently of packet send jitter.
    let elapsed = now_ns as i128 - anchor.0 as i128 - lead_ns as i128;
    let samples = elapsed * 44_100 / 1_000_000_000;
    let play_position = anchor.1.wrapping_add(samples as u32);
    let first = play_position.wrapping_add(11_035);
    (first, first.wrapping_add(77_175))
}

/// Lightweight RTP sender used from the real-time thread.
pub struct RtpSender {
    /// Data socket (audio RTP → HomePod dataPort).
    socket: Option<std::net::UdpSocket>,
    /// Control socket bound to the local port advertised in SETUP Phase 2.
    /// Sync packets MUST be sent from this socket (airplay2-rs requirement).
    control_socket: Option<std::net::UdpSocket>,
    /// RTP audio data destination (HomePod dataPort).
    target: Option<SocketAddr>,
    /// RTCP/control destination (HomePod controlPort) for sync packets.
    control_dest: Option<SocketAddr>,
    sequence: u16,
    timestamp: u32,
    ssrc: u32,
    first_packet: bool,
    first_sync_sent: bool,
    sync_sequence: u16,
    stats: RtpStats,
    /// AirPlay 2 ChaCha20-Poly1305 (HomePod).
    cipher: Option<AirPlayAudioCipher>,
    /// AirPlay 1 / RAOP AES (AirServer) — CBC or CTR.
    aes_raop: Option<RaopAesKey>,
    /// How far ahead of wall clock to schedule playout (HomePod buffer).
    render_delay_ns: u64,
    packets_since_sync: u32,
    /// When set, send PT=87 PTP sync (HomePod AirPlay 2). Otherwise PT=84 NTP.
    ptp_master_clock_id: Option<[u8; 8]>,
    measured_ptp_clock: Option<crate::buffered_test::ClockHandle>,
    measured_ptp_anchor: Option<(u64, u32)>,
    /// Ring of recently sent wire packets for PT=85 retransmit.
    packet_history: Vec<Option<Vec<u8>>>,
    /// Classic RAOP (FairPlay/AirServer): Apple-style latency + sync burst.
    classic_raop: bool,
    /// Playout latency in RTP samples (classic: 11025).
    latency_samples: u32,
    /// True after classic initial 7× PT=84 sync burst.
    classic_sync_primed: bool,
    /// Last full wire packet (for diagnostic dump).
    last_wire: Option<Vec<u8>>,
    diagnostics: Option<std::sync::Arc<crate::diagnostics::DiagnosticTrace>>,
}

impl RtpSender {
    pub fn new(target: Option<SocketAddr>) -> std::io::Result<Self> {
        Self::new_bound(target, None)
    }

    /// Bind the data socket to a specific local IPv4 (matches SDP o=/c=).
    pub fn new_bound(
        target: Option<SocketAddr>,
        local_ip: Option<std::net::Ipv4Addr>,
    ) -> std::io::Result<Self> {
        let socket = if target.is_some() {
            let bind_addr = match local_ip {
                Some(ip) => SocketAddr::from((ip, 0)),
                None => "0.0.0.0:0".parse().unwrap(),
            };
            let sock = std::net::UdpSocket::bind(bind_addr)?;
            Some(sock)
        } else {
            None
        };

        let mut packet_history = Vec::with_capacity(PACKET_HISTORY_SIZE);
        packet_history.resize_with(PACKET_HISTORY_SIZE, || None);

        Ok(Self {
            socket,
            control_socket: None,
            target,
            control_dest: None,
            // Timeline aligned with RECORD/FLUSH (airplay2-rs: seq=0, rtptime=0).
            sequence: 0,
            timestamp: 0,
            // airplay2-rs: SSRC=0 per AirPlay 2 spec (always).
            ssrc: 0,
            first_packet: true,
            first_sync_sent: false,
            sync_sequence: 0,
            stats: RtpStats::default(),
            cipher: None,
            aes_raop: None,
            // airplay2-rs client default: 200 ms render lead over Wi-Fi
            render_delay_ns: 200_000_000,
            packets_since_sync: 0,
            ptp_master_clock_id: None,
            measured_ptp_clock: None,
            measured_ptp_anchor: None,
            packet_history,
            classic_raop: false,
            latency_samples: CLASSIC_RAOP_LATENCY_SAMPLES,
            classic_sync_primed: false,
            last_wire: None,
            diagnostics: crate::diagnostics::DiagnosticTrace::from_env(),
        })
    }

    /// SSRC is almost always 0 for AirPlay 2 (airplay2-rs build_rtp_sender).
    pub fn set_ssrc(&mut self, ssrc: u32) {
        self.ssrc = ssrc;
    }

    /// Align timeline with RTSP RECORD/FLUSH RTP-Info.
    pub fn set_timeline(&mut self, seq: u16, rtptime: u32) {
        self.sequence = seq;
        self.timestamp = rtptime;
        self.first_packet = true;
        self.first_sync_sent = false;
        self.classic_sync_primed = false;
        self.measured_ptp_anchor = None;
    }

    pub fn set_cipher(&mut self, cipher: AirPlayAudioCipher) {
        self.cipher = Some(cipher);
        self.aes_raop = None;
        self.classic_raop = false;
    }

    /// Classic RAOP AES (CBC or CTR). Mutually exclusive with ChaCha.
    /// Enables classic mode; call [`enable_classic_raop_timing`] for the Apple timeline.
    pub fn set_aes_raop(&mut self, keys: RaopAesKey) {
        self.aes_raop = Some(keys);
        self.cipher = None;
        self.classic_raop = true;
        self.latency_samples = classic_sync_latency_samples();
        self.first_packet = true;
        self.first_sync_sent = false;
        self.classic_sync_primed = false;
    }

    /// Enable classic RAOP timing (Apple / iPhone FairPlay).
    ///
    /// `start_seq` / `start_rtptime` must match FLUSH RTP-Info (iPhone uses random high
    /// values). Sync uses `latency_samples` — typically 77175 (iPhone) or 11025.
    pub fn enable_classic_raop_timing(
        &mut self,
        start_seq: u16,
        start_rtptime: u32,
        latency_samples: u32,
    ) {
        self.classic_raop = true;
        self.latency_samples = latency_samples.max(352);
        self.sequence = start_seq;
        // First audio timestamp is the FLUSH/RECORD anchor (not forced to latency).
        self.timestamp = start_rtptime;
        self.first_packet = true;
        self.first_sync_sent = false;
        self.classic_sync_primed = false;
    }

    /// Classic RAOP without AES (et=0 clear path). Still needs Apple timeline + sync.
    pub fn enable_classic_clear_raop(&mut self) {
        self.aes_raop = None;
        self.cipher = None;
        self.classic_raop = true;
        self.latency_samples = classic_sync_latency_samples();
        self.first_packet = true;
        self.first_sync_sent = false;
        self.classic_sync_primed = false;
    }

    /// Send the initial PT=84 sync before any audio (classic RAOP / FairPlay).
    ///
    /// iPhone gold pcap (`iphone_airserver_on_pc_audio`): **one** `0x90` sync
    /// immediately before the first PT=96, then periodic `0x80` later.
    /// A 7-packet burst is not what Apple does and may confuse some receivers.
    pub fn prime_classic_sync_burst(&mut self) {
        if !self.classic_raop || self.classic_sync_primed {
            return;
        }
        // Receive head = first audio timestamp. Sync says
        // "play (rtp_now − latency) now" so the receiver has a playout anchor.
        let rtp_now = self.timestamp;
        if let Err(e) = self.send_ntp_sync_classic(rtp_now, true) {
            tracing::warn!("classic initial PT=84 sync failed: {e}");
        }
        self.classic_sync_primed = true;
        self.first_sync_sent = true;
        self.packets_since_sync = 0;
        tracing::info!(
            "Classic RAOP: sent 1× PT=84 first-sync (0x90, rtp_now={}, latency={}) — iPhone gold",
            rtp_now,
            self.latency_samples
        );
    }

    /// Set control/RTCP destination for sync packets (HomePod controlPort).
    pub fn set_control_dest(&mut self, addr: SocketAddr) {
        self.control_dest = Some(addr);
    }

    /// Socket bound to our SETUP Phase 2 `controlPort`.
    ///
    /// Sync packets are sent from this socket so the source port matches what
    /// the receiver expects. Without this, HomePod ignores PT=84/87 sync.
    pub fn set_control_socket(&mut self, socket: std::net::UdpSocket) {
        let _ = socket.set_nonblocking(true);
        self.control_socket = Some(socket);
    }

    pub fn set_render_delay_ms(&mut self, ms: u64) {
        self.render_delay_ns = ms.saturating_mul(1_000_000);
        if let Some(trace) = &self.diagnostics {
            trace.record("rtp_config", self.sequence, self.timestamp, [ms, 0, 0, 0]);
        }
    }

    /// Enable PTP-mode sync (PT=87) with HomePod's master clock ID from BMCA.
    pub fn set_ptp_master_clock_id(&mut self, id: [u8; 8]) {
        self.ptp_master_clock_id = Some(id);
    }

    pub(crate) fn set_measured_ptp_clock(&mut self, clock: crate::buffered_test::ClockHandle) {
        self.measured_ptp_clock = Some(clock);
        self.measured_ptp_anchor = None;
    }

    /// Send one ALAC frame as an RTP packet (encrypted if a cipher was attached).
    pub fn send_alac_frame(&mut self, alac_data: &[u8]) -> std::io::Result<usize> {
        // Drain any retransmit requests before sending the next frame.
        self.poll_retransmits();

        // Classic RAOP: must burst PT=84 before any audio (Apple / doubletake).
        if self.classic_raop && !self.classic_sync_primed {
            self.prime_classic_sync_burst();
        }

        // Sync: classic ~every 200 ms (25 * 8 ms); AP2 ~1 s (125 * 8 ms).
        let sync_every = if self.classic_raop { 25 } else { 125 };
        if self.first_packet || self.packets_since_sync >= sync_every {
            if self.ptp_master_clock_id.is_some() {
                if self.measured_ptp_clock.is_some() { self.send_ptp_sync(self.timestamp)?; }
                else { let _ = self.send_ptp_sync(self.timestamp); }
            } else if self.classic_raop {
                // After first packet, first_packet is cleared below — use periodic classic sync.
                if !self.first_packet {
                    let _ = self.send_ntp_sync_classic(self.timestamp, false);
                }
            } else {
                let _ = self.send_ntp_sync(self.timestamp);
            }
            self.packets_since_sync = 0;
        }

        // iPhone classic gold pcap: PT=96 with *no* marker bit (0x60), ever.
        // We previously set marker on first packet (0xE0); keep that only for AP2/HomePod.
        let marker = self.first_packet && !self.classic_raop;
        if self.first_packet {
            self.first_packet = false;
        }

        let seq_for_encrypt = self.sequence;
        let ts_for_encrypt = self.timestamp;

        let payload = if let Some(ref cipher) = self.cipher {
            let (ciphertext, nonce_8, tag) = cipher
                .encrypt_with_seq(alac_data, ts_for_encrypt, self.ssrc, seq_for_encrypt)
                .expect("AirPlay audio encryption must succeed (key is valid)");

            let mut packet = build_alac_rtp_packet(
                seq_for_encrypt,
                ts_for_encrypt,
                self.ssrc,
                &ciphertext,
                marker,
            );
            packet.extend_from_slice(&tag);
            packet.extend_from_slice(&nonce_8);
            packet
        } else if let Some(ref aes) = self.aes_raop {
            let ciphertext = aes
                .encrypt_payload_seq(alac_data, seq_for_encrypt)
                .expect("RAOP AES encrypt must succeed");
            // Self-check: decrypt must recover plaintext (catches key/IV bugs).
            if self.stats.packets_sent == 0 {
                match decrypt_raop_payload(aes, &ciphertext) {
                    Ok(dec) => {
                        let match_plain = dec == alac_data;
                        tracing::info!(
                            "AES-CBC RAOP decrypt round-trip: ok={} plain_len={} ct_head={:02x?}",
                            match_plain,
                            alac_data.len(),
                            &ciphertext[..ciphertext.len().min(8)]
                        );
                    }
                    Err(e) => tracing::warn!("AES-CBC RAOP decrypt self-check failed: {e}"),
                }
            }
            build_alac_rtp_packet(
                seq_for_encrypt,
                ts_for_encrypt,
                self.ssrc,
                &ciphertext,
                marker,
            )
        } else {
            build_alac_rtp_packet(
                seq_for_encrypt,
                ts_for_encrypt,
                self.ssrc,
                alac_data,
                marker,
            )
        };

        // Keep for HomePod PT=85 retransmit.
        let hist_idx = (seq_for_encrypt as usize) % PACKET_HISTORY_SIZE;
        self.packet_history[hist_idx] = Some(payload.clone());
        self.last_wire = Some(payload.clone());

        let send_started = Instant::now();
        let send_result = if let (Some(sock), Some(target)) = (&self.socket, self.target) {
            sock.send_to(&payload, target)
        } else {
            Ok(0)
        };
        if let Some(trace) = &self.diagnostics {
            trace.record("rtp_send", seq_for_encrypt, ts_for_encrypt, [payload.len() as u64,
                send_started.elapsed().as_nanos() as u64,
                send_result.as_ref().is_ok_and(|bytes| *bytes == payload.len()) as u64,
                send_result.as_ref().err().and_then(|e| e.raw_os_error()).unwrap_or(0) as u64]);
        }
        let bytes_sent = send_result?;

        if self.stats.packets_sent == 0 {
            let local_data = self
                .socket
                .as_ref()
                .and_then(|s| s.local_addr().ok())
                .map(|a| a.to_string())
                .unwrap_or_else(|| "?".into());
            let local_ctrl = self
                .control_socket
                .as_ref()
                .and_then(|s| s.local_addr().ok())
                .map(|a| a.to_string())
                .unwrap_or_else(|| "NONE (sync from data socket — HomePod may ignore!)".into());
            let wire_head: Vec<String> = payload
                .iter()
                .take(20)
                .map(|b| format!("{b:02x}"))
                .collect();
            tracing::info!(
                "First audio packet: wire={} seq={} ts={} ssrc=0x{:08x} marker={} data_src={} ctrl_src={} rtp_head=[{}]",
                bytes_sent,
                seq_for_encrypt,
                ts_for_encrypt,
                self.ssrc,
                marker,
                local_data,
                local_ctrl,
                wire_head.join(" ")
            );
        }

        self.sequence = self.sequence.wrapping_add(1);
        self.timestamp = self.timestamp.wrapping_add(352);
        self.packets_since_sync = self.packets_since_sync.saturating_add(1);

        self.stats.packets_sent += 1;
        self.stats.bytes_sent += bytes_sent as u64;

        Ok(bytes_sent)
    }

    /// Handle HomePod PT=85 retransmit requests on the control socket.
    /// Also logs any other control UDP (proves Xbox is talking back over RTP path).
    fn poll_retransmits(&mut self) {
        let sock = match &self.control_socket {
            Some(s) => s,
            None => return,
        };
        let data_sock = match &self.socket {
            Some(s) => s,
            None => return,
        };
        let target = match self.target {
            Some(t) => t,
            None => return,
        };

        let mut buf = [0u8; 64];
        // Drain a few pending requests per frame so we stay real-time.
        for _ in 0..8 {
            match sock.recv_from(&mut buf) {
                Ok((n, from)) if n >= 4 => {
                    let pt = buf[1] & 0x7f;
                    if let Some(trace) = &self.diagnostics {
                        trace.record("control_rx", u16::from_be_bytes([buf[2], buf[3]]), self.timestamp,
                            [pt as u64, n as u64, self.sequence as u64, 0]);
                    }
                    self.stats.control_pkts_recv =
                        self.stats.control_pkts_recv.saturating_add(1);
                    // First few control packets of any type — if we never see these,
                    // receiver is not engaging the RTP/control path (silent playout).
                    if self.stats.control_pkts_recv <= 5 {
                        tracing::info!(
                            "Control UDP from {} len={} pt={} (#{})",
                            from,
                            n,
                            pt,
                            self.stats.control_pkts_recv
                        );
                    }
                    if pt != 85 {
                        continue;
                    }
                    // 8-byte compact: [0-3] RTP hdr, [4-5] first seq, [6-7] count
                    // 12-byte:       [0-7] header,  [8-9] first seq, [10-11] count
                    let (first_seq, count) = if n == 8 {
                        (
                            u16::from_be_bytes([buf[4], buf[5]]),
                            u16::from_be_bytes([buf[6], buf[7]]),
                        )
                    } else if n >= 12 {
                        (
                            u16::from_be_bytes([buf[8], buf[9]]),
                            u16::from_be_bytes([buf[10], buf[11]]),
                        )
                    } else {
                        continue;
                    };

                    let count = count.min(64);
                    if let Some(trace) = &self.diagnostics {
                        trace.record("rtx_request", first_seq, self.timestamp,
                            [count as u64, self.sequence as u64,
                                u16::from_be_bytes([buf[2], buf[3]]) as u64, 0]);
                    }
                    // If NACK seq is wildly ahead of what we've sent, the receiver is
                    // desynced (bad timeline) — don't spam miss logs for thousands of seqs.
                    let our_seq = self.sequence;
                    let ahead = first_seq.wrapping_sub(our_seq);
                    // Sequence numbers wrap every ~8.7 minutes. A large modular
                    // distance (> half the sequence space) means an older packet,
                    // including 65535 requested just after our sequence wraps to 0.
                    if ahead > 4096 && ahead < 0x8000 {
                        if let Some(trace) = &self.diagnostics {
                            trace.record("rtx_rejected", first_seq, self.timestamp,
                                [count as u64, our_seq as u64, ahead as u64, 0]);
                        }
                        if self.stats.control_pkts_recv <= 20 {
                            tracing::warn!(
                                "PT=85 desync: receiver wants seq={} but we are at seq={} (timeline bug)",
                                first_seq,
                                our_seq
                            );
                        }
                        continue;
                    }
                    if self.stats.retransmits_sent < 8 {
                        tracing::info!(
                            "Retransmit request PT=85 first_seq={} count={} from={} (our_seq={})",
                            first_seq,
                            count,
                            from,
                            our_seq
                        );
                    }
                    for i in 0..count {
                        let seq = first_seq.wrapping_add(i);
                        let idx = (seq as usize) % PACKET_HISTORY_SIZE;
                        let Some(ref pkt) = self.packet_history[idx] else {
                            if let Some(trace) = &self.diagnostics {
                                trace.record("rtx_miss", seq, self.timestamp, [0, 0, self.sequence as u64, 0]);
                            }
                            continue;
                        };
                        if pkt.len() < 12 {
                            continue;
                        }
                        let stored_seq = u16::from_be_bytes([pkt[2], pkt[3]]);
                        if stored_seq != seq {
                            if let Some(trace) = &self.diagnostics {
                                trace.record("rtx_miss", seq, self.timestamp,
                                    [stored_seq as u64, 1, self.sequence as u64, 0]);
                            }
                            continue;
                        }
                        // 1) Resend original audio RTP on the data port.
                        let resend_started = Instant::now();
                        let data_result = data_sock.send_to(pkt, target);
                        if let Some(trace) = &self.diagnostics {
                            trace.record("rtx_data", seq, u32::from_be_bytes(pkt[4..8].try_into().unwrap()),
                                [pkt.len() as u64, resend_started.elapsed().as_nanos() as u64,
                                    data_result.as_ref().is_ok_and(|bytes| *bytes == pkt.len()) as u64,
                                    data_result.as_ref().err().and_then(|e| e.raw_os_error()).unwrap_or(0) as u64]);
                        }
                        // 2) Classic RAOP resend on control path: 4-byte prefix + full RTP
                        //    (shairport-sync: type 0x56, payload starts after 4 bytes).
                        let mut reply = Vec::with_capacity(4 + pkt.len());
                        reply.push(0x80);
                        reply.push(0x80 | 86); // PT=86
                        reply.push(0x00);
                        reply.push(0x00);
                        reply.extend_from_slice(pkt);
                        let ctrl_dest = self.control_dest.unwrap_or(from);
                        let resend_started = Instant::now();
                        let control_result = sock.send_to(&reply, ctrl_dest);
                        if let Some(trace) = &self.diagnostics {
                            trace.record("rtx_control", seq, u32::from_be_bytes(pkt[4..8].try_into().unwrap()),
                                [reply.len() as u64, resend_started.elapsed().as_nanos() as u64,
                                    control_result.as_ref().is_ok_and(|bytes| *bytes == reply.len()) as u64,
                                    control_result.as_ref().err().and_then(|e| e.raw_os_error()).unwrap_or(0) as u64]);
                        }
                        if control_result.is_ok() {
                            self.stats.retransmits_sent += 1;
                        }
                    }
                }
                Ok(_) => continue,
                Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(_) => break,
            }
        }
    }

    /// Send sync while recording its clock mapping and actual UDP result.
    fn send_sync_diagnostic(&self, packet: &[u8], dest: SocketAddr) -> std::io::Result<bool> {
        let Some(sock) = self.control_socket.as_ref().or(self.socket.as_ref()) else { return Ok(false); };
        let started = Instant::now();
        let result = sock.send_to(packet, dest);
        if let Some(trace) = &self.diagnostics {
            trace.record(if packet[1] & 0x7f == 87 { "rtp_sync_ptp" } else { "rtp_sync_ntp" },
                u16::from_be_bytes(packet[2..4].try_into().unwrap()),
                u32::from_be_bytes(packet[4..8].try_into().unwrap()),
                [u64::from_be_bytes(packet[8..16].try_into().unwrap()),
                    u32::from_be_bytes(packet[16..20].try_into().unwrap()) as u64,
                    result.as_ref().is_ok_and(|bytes| *bytes == packet.len()) as u64,
                    started.elapsed().as_nanos() as u64]);
        }
        result.map(|_| true)
    }

    /// NTP-mode PT=84 sync (20 bytes) — used when SETUP used timingProtocol=NTP.
    pub fn send_ntp_sync(&mut self, rtp_timestamp: u32) -> std::io::Result<()> {
        if self.classic_raop {
            return self.send_ntp_sync_classic(rtp_timestamp, !self.first_sync_sent);
        }
        self.send_ntp_sync_ap2(rtp_timestamp)
    }

    /// AirPlay 2 / HomePod style PT=84 (incrementing sync seq, same rtp in both slots).
    fn send_ntp_sync_ap2(&mut self, rtp_timestamp: u32) -> std::io::Result<()> {
        let dest = match self.control_dest.or(self.target) {
            Some(d) if d.port() != 0 => d,
            _ => return Ok(()),
        };

        let use_control = self.control_socket.is_some();
        let src_label = if use_control {
            self.control_socket
                .as_ref()
                .and_then(|s| s.local_addr().ok())
                .map(|a| a.to_string())
                .unwrap_or_else(|| "ctrl?".into())
        } else {
            self.socket
                .as_ref()
                .and_then(|s| s.local_addr().ok())
                .map(|a| a.to_string())
                .unwrap_or_else(|| "data?".into())
        };

        let ntp = ntp_now_plus_delay(self.render_delay_ns);

        let mut packet = [0u8; 20];
        packet[0] = if !self.first_sync_sent {
            self.first_sync_sent = true;
            0x90
        } else {
            0x80
        };
        packet[1] = 0xd4; // marker | PT=84
        packet[2..4].copy_from_slice(&self.sync_sequence.to_be_bytes());
        self.sync_sequence = self.sync_sequence.wrapping_add(1);
        packet[4..8].copy_from_slice(&rtp_timestamp.to_be_bytes());
        packet[8..16].copy_from_slice(&ntp.to_be_bytes());
        packet[16..20].copy_from_slice(&rtp_timestamp.to_be_bytes());

        if !self.send_sync_diagnostic(&packet, dest)? { return Ok(()); }
        self.stats.sync_packets_sent += 1;

        if self.stats.sync_packets_sent <= 3 {
            tracing::info!(
                "Sync PT=84 (NTP/AP2) #{} src={} → {} rtp_ts={} ntp_hi={}",
                self.stats.sync_packets_sent,
                src_label,
                dest,
                rtp_timestamp,
                (ntp >> 32) as u32
            );
        }

        Ok(())
    }

    /// Classic RAOP / FairPlay PT=84 matching Apple + doubletake captures.
    ///
    /// Layout (20 bytes):
    /// - header: V=2, X=1 on first, M=1, PT=84, **seq=4 constant**
    /// - [4..8]  sync_rtp = receive_head − latency (what should be playing "now")
    /// - [8..16] NTP wall clock
    /// - [16..20] next_rtp = receive_head (newest audio we have / will send)
    fn send_ntp_sync_classic(&mut self, rtp_now: u32, is_first: bool) -> std::io::Result<()> {
        let dest = match self.control_dest.or(self.target) {
            Some(d) if d.port() != 0 => d,
            _ => return Ok(()),
        };

        let use_control = self.control_socket.is_some();
        let src_label = if use_control {
            self.control_socket
                .as_ref()
                .and_then(|s| s.local_addr().ok())
                .map(|a| a.to_string())
                .unwrap_or_else(|| "ctrl?".into())
        } else {
            self.socket
                .as_ref()
                .and_then(|s| s.local_addr().ok())
                .map(|a| a.to_string())
                .unwrap_or_else(|| "data?".into())
        };

        // Use classic peer NTP domain (latched from PT=82) so PT=84 matches PT=83.
        // Latency is rtp_now − sync_rtp only — no extra NTP future-lead.
        let latency = self.latency_samples;
        let _ = is_first; // still selects 0x90 vs 0x80 header below
        let ntp = classic_ntp_now();

        let sync_rtp = rtp_now.saturating_sub(latency);

        let mut packet = [0u8; 20];
        packet[0] = if is_first { 0x90 } else { 0x80 };
        packet[1] = 0xd4; // M=1, PT=84
        // Apple senders use a constant 4 (or 7 for some iTunes paths) in the flags/seq field.
        packet[2..4].copy_from_slice(&4u16.to_be_bytes());
        packet[4..8].copy_from_slice(&sync_rtp.to_be_bytes());
        packet[8..16].copy_from_slice(&ntp.to_be_bytes());
        packet[16..20].copy_from_slice(&rtp_now.to_be_bytes());

        if !self.send_sync_diagnostic(&packet, dest)? { return Ok(()); }
        self.stats.sync_packets_sent += 1;
        if is_first {
            self.first_sync_sent = true;
        }

        if self.stats.sync_packets_sent <= 3 || (is_first && self.stats.sync_packets_sent <= 7) {
            tracing::info!(
                "Sync PT=84 (classic) #{} src={} → {} sync_rtp={} next_rtp={} latency={}",
                self.stats.sync_packets_sent,
                src_label,
                dest,
                sync_rtp,
                rtp_now,
                latency
            );
        }

        Ok(())
    }

    /// PTP-mode PT=87 sync (28 bytes) — OwnTone / Apple Music HomePod format.
    ///
    /// Captured layout (owntone `sync_packet_ptp_make`):
    /// ```text
    /// [0]     0x90 first / 0x80 later
    /// [1]     0xD7  (marker | PT=87)
    /// [2..4]  0x0006  (fixed — NOT a free-running sequence)
    /// [4..8]  current RTP position (BE)
    /// [8..16] wall-clock as BE u64 **nanoseconds** (not NTP secs+frac!)
    /// [16..20] earliest RTP to play = pos - 11025 (AIRPLAY latency samples)
    /// [20..28] master PTP clock ID (8 bytes, same order as Announce)
    /// ```
    pub fn send_ptp_sync(&mut self, rtp_timestamp: u32) -> std::io::Result<()> {
        let mut clock_id = match self.ptp_master_clock_id {
            Some(id) => id,
            None => return Ok(()),
        };

        let dest = match self.control_dest.or(self.target) {
            Some(d) if d.port() != 0 => d,
            _ => return Ok(()),
        };

        let use_control = self.control_socket.is_some();
        let src_label = if use_control {
            self.control_socket
                .as_ref()
                .and_then(|s| s.local_addr().ok())
                .map(|a| a.to_string())
                .unwrap_or_else(|| "ctrl?".into())
        } else {
            self.socket
                .as_ref()
                .and_then(|s| s.local_addr().ok())
                .map(|a| a.to_string())
                .unwrap_or_else(|| "data?".into())
        };

        // OwnTone: wall clock is "now" (player clock), NOT now+delay.
        // Latency is expressed only as (pos - 11025) in the earliest-play field.
        let mut wall_ns = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0);

        let (sync_rtp, earliest_rtp) = if let Some(clock) = &self.measured_ptp_clock {
            let (id, now) = clock.time().map_err(|e| std::io::Error::other(e.to_string()))?;
            clock_id = id;
            wall_ns = now;
            let anchor = *self.measured_ptp_anchor.get_or_insert((now, rtp_timestamp));
            let fields = measured_ptp_positions(anchor, now, self.render_delay_ns);
            if self.stats.sync_packets_sent == 0 {
                tracing::info!("REALTIME PTP TEST: frozen anchor RTP={} at clock_ns={} lead_ms={}", anchor.1, anchor.0, self.render_delay_ns / 1_000_000);
            }
            fields
        } else { (rtp_timestamp, rtp_timestamp.wrapping_sub(11_025)) };

        let mut packet = [0u8; 28];
        packet[0] = if !self.first_sync_sent {
            self.first_sync_sent = true;
            0x90
        } else {
            0x80
        };
        packet[1] = 0xD7;
        packet[2] = 0x00;
        packet[3] = 0x06; // fixed OwnTone / Apple value
        packet[4..8].copy_from_slice(&sync_rtp.to_be_bytes());
        packet[8..16].copy_from_slice(&wall_ns.to_be_bytes());
        packet[16..20].copy_from_slice(&earliest_rtp.to_be_bytes());
        packet[20..28].copy_from_slice(&clock_id);

        if !self.send_sync_diagnostic(&packet, dest)? { return Ok(()); }
        self.stats.sync_packets_sent += 1;

        if self.stats.sync_packets_sent <= 3 {
            tracing::info!(
                "Sync PT=87 (PTP/OwnTone) #{} src={} → {} pos={} earliest={} wall_ns={} clock_id={:02x?}",
                self.stats.sync_packets_sent,
                src_label,
                dest,
                rtp_timestamp,
                earliest_rtp,
                wall_ns,
                clock_id
            );
        }

        Ok(())
    }

    pub fn stats(&self) -> &RtpStats {
        &self.stats
    }

    pub fn ssrc(&self) -> u32 {
        self.ssrc
    }

    pub fn is_encrypted(&self) -> bool {
        self.cipher.is_some() || self.aes_raop.is_some()
    }

    pub fn timestamp(&self) -> u32 {
        self.timestamp
    }

    pub(crate) fn diagnostic_trace(&self) -> Option<std::sync::Arc<crate::diagnostics::DiagnosticTrace>> {
        self.diagnostics.clone()
    }

    pub(crate) fn sequence(&self) -> u16 { self.sequence }

    /// Last RTP wire packet bytes (diagnostic dump).
    pub fn last_wire_packet(&self) -> Option<&[u8]> {
        self.last_wire.as_deref()
    }
}

#[cfg(test)]
mod diagnostic_tests {
    #[test]
    fn measured_ptp_schedule_keeps_first_sample_due_after_lead_and_wraps() {
        let initial = u32::MAX - 1000;
        let anchor = (115_000_000_000_000, initial);
        for seconds in [0u64, 1, 60, 3600, 100_000] {
            let now = anchor.0 + 600_000_000 + seconds * 1_000_000_000;
            let (first, second) = super::measured_ptp_positions(anchor, now, 600_000_000);
            assert_eq!(first.wrapping_sub(11_035), initial.wrapping_add((seconds * 44_100) as u32));
            assert_eq!(second.wrapping_sub(first), 77_175);
        }
    }

    #[test]
    fn ptp_wire_uses_measured_receiver_epoch_and_rejects_stale_clock() {
        use super::*;
        use std::net::UdpSocket;
        let peer = UdpSocket::bind("127.0.0.1:0").unwrap();
        peer.set_read_timeout(Some(std::time::Duration::from_secs(1))).unwrap();
        let mut sender = RtpSender::new(Some(peer.local_addr().unwrap())).unwrap();
        sender.set_ptp_master_clock_id([9; 8]);
        sender.set_measured_ptp_clock(crate::buffered_test::ClockHandle::simulated_receiver([7; 8], 115_000_000_000_000, 0));
        sender.set_render_delay_ms(600);
        sender.send_ptp_sync(0).unwrap();
        let mut packet = [0u8; 64];
        assert_eq!(peer.recv(&mut packet).unwrap(), 28);
        assert_eq!(&packet[20..28], &[7; 8]);
        let ns = u64::from_be_bytes(packet[8..16].try_into().unwrap());
        assert!((115_000_000_000_000..115_001_000_000_000).contains(&ns));
        let first = u32::from_be_bytes(packet[4..8].try_into().unwrap());
        assert_eq!(first.wrapping_sub(11_035), 0u32.wrapping_sub(26_460));
        assert_eq!(u32::from_be_bytes(packet[16..20].try_into().unwrap()).wrapping_sub(first), 77_175);
        sender.set_measured_ptp_clock(crate::buffered_test::ClockHandle::simulated_receiver([7; 8], ns, 3_000_000_000));
        assert!(sender.send_ptp_sync(352).is_err());
        assert_eq!(sender.stats().sync_packets_sent, 1);
    }
    use super::*;
    use std::net::UdpSocket;

    #[test]
    fn trace_matches_wire_sequences_and_retransmit_cache_results() {
        let data = UdpSocket::bind("127.0.0.1:0").unwrap();
        data.set_read_timeout(Some(std::time::Duration::from_secs(1))).unwrap();
        let control_peer = UdpSocket::bind("127.0.0.1:0").unwrap();
        let control = UdpSocket::bind("127.0.0.1:0").unwrap();
        let control_addr = control.local_addr().unwrap();
        let path = std::env::temp_dir().join(format!("homecast-rtp-test-{}-{}.csv",
            std::process::id(), SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos()));
        let trace = std::sync::Arc::new(crate::diagnostics::DiagnosticTrace::start(
            std::fs::File::create(&path).unwrap(), std::time::Duration::from_secs(5)).unwrap());
        let mut sender = RtpSender::new(Some(data.local_addr().unwrap())).unwrap();
        sender.diagnostics = Some(trace.clone());
        sender.set_control_socket(control);
        sender.set_control_dest(control_peer.local_addr().unwrap());
        sender.set_timeline(65535, u32::MAX - 351);
        sender.send_alac_frame(&[1, 2, 3]).unwrap();
        let mut packet = [0u8; 256];
        let n = data.recv(&mut packet).unwrap();
        let original = packet[..n].to_vec();
        assert_eq!(u16::from_be_bytes([packet[2], packet[3]]), 65535);
        sender.send_alac_frame(&[4, 5, 6]).unwrap();
        data.recv(&mut packet).unwrap();
        assert_eq!(u16::from_be_bytes([packet[2], packet[3]]), 0);
        control_peer.send_to(&[0x80, 0xd5, 0, 7, 0xff, 0xff, 0, 1], control_addr).unwrap();
        control_peer.send_to(&[0x80, 0xd5, 0, 8, 0, 100, 0, 1], control_addr).unwrap();
        for _ in 0..100 {
            sender.poll_retransmits();
            if sender.stats.control_pkts_recv >= 2 { break; }
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        assert_eq!(sender.stats.control_pkts_recv, 2);
        assert_eq!(sender.stats.retransmits_sent, 1);
        let n = data.recv(&mut packet).unwrap();
        assert_eq!(&packet[..n], original.as_slice());
        drop(sender);
        drop(trace);
        let contents = std::fs::read_to_string(&path).unwrap();
        assert!(contents.contains(",rtp_send,65535,4294966944,"));
        assert!(contents.contains(",rtp_send,0,0,"));
        assert!(contents.contains(",rtp_sync_ntp,"));
        assert!(contents.contains(",rtx_request,65535,"));
        assert!(contents.contains(",rtx_data,65535,"));
        assert!(contents.contains(",rtx_control,65535,"));
        assert!(contents.contains(",rtx_miss,100,"));
        assert!(contents.contains("dropped_trace_events=0"));
        std::fs::remove_file(path).unwrap();
    }
}
