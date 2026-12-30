//! High-level AirPlay streaming session management.
//!
//! This is the main public API for most users. It ties together:
//! - WASAPI capture
//! - Real-time ALAC + RTP sender
//! - RTSP control plane (via `RtspSession`)
//! - Device discovery (via `AirPlayDevice`)
//!
//! ### Typical usage with discovery + selection helpers
//! ```ignore
//! use std::time::Duration;
//! use airplay_sender_core::{
//!     discovery::{discover_airplay_devices_async, print_device_list, select_device_by_index},
//!     AirPlaySession, SenderConfig,
//! };
//! use airplay_windows_capture::CaptureConfig;
//!
//! #[tokio::main]
//! async fn main() -> anyhow::Result<()> {
//!     let devices = discover_airplay_devices_async(std::time::Duration::from_secs(4)).await?;
//!     print_device_list(&devices);
//!
//!     // Let the user pick (or auto-select first device)
//!     let device = select_device_by_index(&devices, 0)
//!         .ok_or_else(|| anyhow::anyhow!("No devices found"))?;
//!
//!     let mut session = AirPlaySession::new(SenderConfig::default());
//!     session.connect_to_device(device, CaptureConfig::default()).await?;
//!
//!     // ... stream for a while ...
//!     session.stop();
//!     Ok(())
//! }
//! ```

use crate::discovery::{AirPlayDevice, ReceiverKind};
use crate::error::AirPlayError;
use crate::receiver::AccessoryIdentity;
use crate::rtsp::{generate_alac_announce_sdp, RtspSession};
use crate::windows_sender::{WindowsRealTimeSender, SenderStats};
use crate::SenderConfig;
use airplay_windows_capture::{AudioCapture, AudioFormat, CaptureConfig, CaptureStats, start_system_capture};
use anyhow::Result;
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration as StdDuration;
use tokio::net::TcpStream;
use tokio::sync::watch;
use tokio::time::timeout;

/// High-level connection status for an `AirPlaySession`.
#[derive(Debug, Clone, PartialEq)]
pub enum ConnectionStatus {
    Disconnected,
    Connecting,
    Connected,
    Reconnecting,
    Error(AirPlayError),
}

/// Connect strategy for different receivers (HomePod vs AirServer / generic).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ReceiverProfile {
    /// HomePod → HAP path; AirServer/generic → FairPlay classic first, then ladder.
    #[default]
    Auto,
    /// Force HomePod-style HAP + skip ANNOUNCE.
    HomePod,
    /// Force AirServer-friendly ladder (legacy HAP/AES experiments).
    Compatible,
    /// Force iPhone-style FairPlay SAP + classic RAOP (AirServer gold path).
    AirServerFairPlay,
}

impl ReceiverProfile {
    pub fn label(self) -> &'static str {
        match self {
            Self::Auto => "Auto",
            Self::HomePod => "HomePod",
            Self::Compatible => "Compatible (legacy ladder)",
            Self::AirServerFairPlay => "AirServer (FairPlay RAOP)",
        }
    }
}

#[derive(Clone, Copy)]
struct ConnectAttempt {
    label: &'static str,
    pair: bool,
    skip_announce: bool,
    classic: bool,
    /// True = ANNOUNCE + text Transport SETUP only (no binary plist). AirServer-safe.
    legacy_only: bool,
    /// False = do not attach ChaCha shk to RTP (classic cleartext ALAC trial).
    encrypt_rtp: bool,
    /// Use HAP shared secret as audio shk (and put same key in SETUP).
    hap_audio_shk: bool,
    /// Classic RAOP AES (AirServer native audio). Implies legacy SETUP + SDP keys.
    aes_raop: bool,
    /// CBC vs CTR when aes_raop is true.
    aes_mode: crate::crypto::RaopAesMode,
    /// After HAP/modern SETUP: encrypt RTP with AES using shk[0..16]/shk[16..32]
    /// (AirServer docs: AES-128 over UDP; ChaCha may be accepted in SETUP but unused).
    aes_from_shk: bool,
    /// Omit shk from modern SETUP Phase 2 (clear RTP).
    omit_shk: bool,
    /// Stream type 96 (realtime) or 103 (buffered).
    stream_type: u32,
    /// SETUP audioFormat value (0x40000 ALAC, 0x800 PCM 44.1 stereo).
    audio_format: u32,
    /// Compression type 1=LPCM 2=ALAC.
    compression_type: u8,
    /// SETUP audioMode string.
    audio_mode: &'static str,
    /// LPCM sample endianness (true = big-endian network order).
    pcm_big_endian: bool,
    /// iPhone-style FairPlay SAP + classic ANNOUNCE/SETUP (AirServer gold path).
    fairplay_raop: bool,
}

/// Snapshot of the overall health of an `AirPlaySession`.
#[derive(Debug, Clone)]
pub struct SessionHealth {
    pub status: ConnectionStatus,
    pub last_error: Option<AirPlayError>,
    pub sender_stats: Option<SenderStats>,
    pub capture_stats: Option<CaptureStats>,
    pub rtsp_connected: bool,
    pub capture_running: bool,
    /// RTSP keepalive still succeeding (OPTIONS or /feedback).
    pub keepalive_ok: bool,
    /// Label of the connect path that succeeded (e.g. FairPlay RAOP).
    pub connect_path: Option<String>,
}

/// Live counters for UI / health watchdog (no need to shut the sender down).
#[derive(Debug, Clone, Copy, Default)]
pub struct LiveSenderStats {
    pub packets_sent: u64,
    pub underruns: u64,
    pub control_pkts_recv: u64,
}

/// Events emitted by an `AirPlaySession` for GUI reactivity.
#[derive(Debug, Clone)]
pub enum SessionEvent {
    StatusChanged(ConnectionStatus),
    ErrorOccurred(AirPlayError),
    VolumeChanged(f32),
    FadeStarted { from: f32, to: f32, duration: std::time::Duration },
    DeviceChanged(Option<AirPlayDevice>),
}

#[derive(Clone)]
struct LiveAudioPath {
    rtp_target: Option<SocketAddr>,
    control_target: Option<SocketAddr>,
    render_delay_ms: u64,
    ptp_master_clock_id: Option<[u8; 8]>,
    #[allow(dead_code)]
    classic_timeline: Option<(u16, u32)>,
    data_bind_ip: Option<std::net::Ipv4Addr>,
    encryption_key: Option<crate::crypto::AirPlaySessionKey>,
    aes_raop: Option<crate::crypto::RaopAesKey>,
    use_pcm: bool,
    pcm_be: bool,
}

#[allow(dead_code)]
pub struct AirPlaySession {
    config: SenderConfig,
    capture: Option<AudioCapture>,
    sender: Option<WindowsRealTimeSender>,
    /// Optional RTSP control session wrapped for shared access (so fades and other operations can run concurrently).
    rtsp: Option<Arc<tokio::sync::Mutex<RtspSession>>>,
    /// Background `POST /feedback` keepalive so HomePod does not drop the session.
    keepalive_task: Option<tokio::task::JoinHandle<()>>,
    /// Cleared when keepalive task fails (OPTIONS /feedback). Shared with watchdog.
    keepalive_ok: Arc<AtomicBool>,
    /// Human-readable path used for the last successful connect.
    last_connect_path: Option<String>,
    /// Last volume that was successfully (or best-effort) set.
    /// Used for fade calculations.
    last_volume: Option<f32>,
    /// The last device we successfully connected to (used for auto-reconnect).
    last_device: Option<AirPlayDevice>,
    /// The last capture configuration used (needed for clean reconnect).
    last_capture_config: Option<CaptureConfig>,
    /// RTP/sender parameters so capture can be swapped without RTSP teardown.
    live_audio: Option<LiveAudioPath>,

    /// Per-device last successfully set volume (keyed by device name).
    /// Allows better "remember last volume for this speaker" behavior.
    last_volumes: HashMap<String, f32>,

    /// Pending AirPlay 2 encryption key. If set before starting the sender,
    /// it will be used to enable ChaCha20-Poly1305 encryption on the RTP stream.
    pending_encryption_key: Option<crate::crypto::AirPlaySessionKey>,
    /// Pending classic RAOP AES key (AirServer).
    pending_aes_raop: Option<crate::crypto::RaopAesKey>,
    /// Send LPCM instead of ALAC on next start.
    pending_use_pcm: bool,
    /// LPCM big-endian when true.
    pending_pcm_be: bool,

    /// Diagnostic flag: force classic RTSP command order (ANNOUNCE before SETUP).
    use_classic_order: bool,

    /// Diagnostic flag: completely skip ANNOUNCE for modern encrypted flows.
    skip_announce: bool,

    /// Whether to send preamble commands (OPTIONS + GET /info) before SETUP.
    send_preamble: bool,

    /// AirPlay password for Digest auth when the receiver requires one.
    airplay_password: Option<String>,

    /// Preferred HomePod volume in dB (0 = full, -144 = mute). Applied on connect.
    preferred_volume_db: f32,
    has_volume_preference: bool,

    /// RTP render delay in ms (latency profile). Applied when starting the sender.
    render_delay_ms: u64,

    /// Classic FairPlay/RAOP PT=84 lag in samples @ 44.1 kHz (AirServer path).
    /// 11025≈0.25s, 22050≈0.5s, 44100≈1s, 77175≈1.75s (iPhone gold).
    classic_sync_latency_samples: u32,

    /// How to negotiate RTSP/pairing with the receiver.
    receiver_profile: ReceiverProfile,

    /// Current high-level connection status.
    status: ConnectionStatus,
    /// Last error (if any).
    last_error: Option<AirPlayError>,

    /// Watch channel for session events (GUI reactivity).
    event_tx: watch::Sender<SessionEvent>,
    event_rx: watch::Receiver<SessionEvent>,
}

impl AirPlaySession {
    pub fn new(config: SenderConfig) -> Self {
        Self {
            config,
            capture: None,
            sender: None,
            rtsp: None,
            keepalive_task: None,
            keepalive_ok: Arc::new(AtomicBool::new(false)),
            last_connect_path: None,
            last_volume: None,
            last_device: None,
            last_capture_config: None,
            live_audio: None,
            last_volumes: HashMap::new(),
            pending_encryption_key: None,
            pending_aes_raop: None,
            pending_use_pcm: false,
            pending_pcm_be: true,
            use_classic_order: false,
            // Modern AirPlay 2 default: skip ANNOUNCE (HomePod accepts SETUP-only).
            skip_announce: true,
            send_preamble: true,
            airplay_password: None,
            preferred_volume_db: -12.0,
            has_volume_preference: false,
            render_delay_ms: 120,
            classic_sync_latency_samples: crate::rtp::CLASSIC_RAOP_SYNC_LATENCY_DEFAULT,
            receiver_profile: ReceiverProfile::Auto,
            status: ConnectionStatus::Disconnected,
            last_error: None,
            event_tx: {
                let (tx, _rx) = watch::channel(SessionEvent::StatusChanged(ConnectionStatus::Disconnected));
                tx
            },
            event_rx: {
                let (_tx, rx) = watch::channel(SessionEvent::StatusChanged(ConnectionStatus::Disconnected));
                rx
            },
        }
    }

    /// Start system audio capture + the real-time ALAC sender thread.
    ///
    /// If `rtp_target` is provided, the real-time thread will also emit RTP/ALAC
    /// packets over UDP to that address (unencrypted for now).
    pub fn start_local_capture_and_send(
        &mut self,
        capture_cfg: CaptureConfig,
        rtp_target: Option<SocketAddr>,
    ) -> Result<()> {
        self.start_local_capture_and_send_full(
            capture_cfg,
            rtp_target,
            None,
            None,
            200,
            None,
            None,
            None,
        )
    }

    /// Full start with control port, local control socket, PTP clock id, and render delay.
    pub fn start_local_capture_and_send_full(
        &mut self,
        capture_cfg: CaptureConfig,
        rtp_target: Option<SocketAddr>,
        control_target: Option<SocketAddr>,
        local_control_socket: Option<std::net::UdpSocket>,
        render_delay_ms: u64,
        ptp_master_clock_id: Option<[u8; 8]>,
        classic_timeline: Option<(u16, u32)>,
        data_bind_ip: Option<std::net::Ipv4Addr>,
    ) -> Result<()> {
        self.start_local_capture_and_send_transport(capture_cfg, rtp_target, control_target,
            local_control_socket, render_delay_ms, ptp_master_clock_id, classic_timeline,
            data_bind_ip, None, None)
    }

    fn start_local_capture_and_send_transport(
        &mut self,
        capture_cfg: CaptureConfig,
        rtp_target: Option<SocketAddr>,
        control_target: Option<SocketAddr>,
        local_control_socket: Option<std::net::UdpSocket>,
        render_delay_ms: u64,
        ptp_master_clock_id: Option<[u8; 8]>,
        classic_timeline: Option<(u16, u32)>,
        data_bind_ip: Option<std::net::Ipv4Addr>,
        buffered: Option<crate::buffered_test::TcpAudio>,
        measured_clock: Option<crate::buffered_test::ClockHandle>,
    ) -> Result<()> {
        let (cap, consumer) = start_system_capture(capture_cfg.clone())?;

        // Capture negotiates format on its own thread (often 48 kHz). Wait until
        // the WASAPI thread reports the real rate so we resample correctly.
        let actual_format = {
            let mut fmt = None;
            for _ in 0..50 {
                if let Some(f) = cap.actual_format() {
                    // Prefer the live mutex value from the capture thread
                    fmt = Some(f);
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            fmt.unwrap_or_else(|| AudioFormat::new(48000, 2, 16))
        };

        tracing::info!(
            "Capture format for sender: {} Hz, {} ch, {} bit",
            actual_format.sample_rate,
            actual_format.channels,
            actual_format.bits_per_sample
        );

        let encryption_key = self
            .pending_encryption_key
            .take()
            .or_else(|| self.live_audio.as_ref().and_then(|l| l.encryption_key));
        let aes_raop = self
            .pending_aes_raop
            .take()
            .or_else(|| self.live_audio.as_ref().and_then(|l| l.aes_raop));
        let use_pcm = self.pending_use_pcm || self.live_audio.as_ref().is_some_and(|l| l.use_pcm);
        let pcm_be = if self.pending_use_pcm {
            self.pending_pcm_be
        } else {
            self.live_audio.as_ref().map(|l| l.pcm_be).unwrap_or(self.pending_pcm_be)
        };
        self.pending_use_pcm = false;
        if let Some(ref aes) = aes_raop {
            tracing::info!("Starting RTP sender WITH RAOP AES {:?} encryption", aes.mode);
        } else if encryption_key.is_some() {
            tracing::info!("Starting RTP sender WITH ChaCha20-Poly1305 encryption (shk present)");
        } else {
            tracing::warn!("Starting RTP sender WITHOUT encryption (clear RTP)");
        }
        if use_pcm {
            tracing::info!(
                "Payload codec: LPCM s16 stereo ({})",
                if pcm_be { "big-endian" } else { "little-endian" }
            );
        } else {
            tracing::info!("Payload codec: ALAC");
        }

        let sender = WindowsRealTimeSender::spawn_transport(
            consumer,
            actual_format,
            rtp_target,
            control_target,
            local_control_socket,
            encryption_key,
            aes_raop,
            use_pcm,
            pcm_be,
            render_delay_ms,
            ptp_master_clock_id,
            classic_timeline,
            data_bind_ip,
            buffered,
            measured_clock,
        )?;

        self.live_audio = Some(LiveAudioPath {
            rtp_target,
            control_target,
            render_delay_ms,
            ptp_master_clock_id,
            classic_timeline,
            data_bind_ip,
            encryption_key,
            aes_raop,
            use_pcm,
            pcm_be,
        });
        self.last_capture_config = Some(capture_cfg);
        self.capture = Some(cap);
        self.sender = Some(sender);

        Ok(())
    }

    /// Switch WASAPI loopback device without tearing down RTSP.
    pub async fn restart_capture(&mut self, capture_cfg: CaptureConfig) -> Result<()> {
        anyhow::ensure!(!crate::buffered_test::enabled() && !crate::buffered_test::realtime_ptp_enabled(),
            "Reconnect the diagnostic session to change capture; preserve the fixed playback timeline during the test");
        if self.status != ConnectionStatus::Connected {
            self.last_capture_config = Some(capture_cfg);
            return Ok(());
        }
        let live = self
            .live_audio
            .clone()
            .ok_or_else(|| anyhow::anyhow!("No live audio path to restart"))?;

        let control_sock = if let Some(rtsp) = &self.rtsp {
            rtsp.lock().await.try_clone_control_socket()
        } else {
            None
        };

        if let Some(sender) = self.sender.take() {
            let _ = sender.shutdown();
        }
        if let Some(mut cap) = self.capture.take() {
            let _ = cap.stop();
        }

        self.pending_encryption_key = live.encryption_key;
        self.pending_aes_raop = live.aes_raop;
        self.pending_use_pcm = live.use_pcm;
        self.pending_pcm_be = live.pcm_be;

        self.start_local_capture_and_send_full(
            capture_cfg,
            live.rtp_target,
            live.control_target,
            control_sock,
            live.render_delay_ms,
            live.ptp_master_clock_id,
            None,
            live.data_bind_ip,
        )
        .map_err(|e| anyhow::anyhow!("Restart capture: {e}"))?;
        tracing::info!("Capture device switched (RTSP session kept)");
        Ok(())
    }

    /// Connect strategy for this session (Auto / HomePod / Compatible).
    pub fn set_receiver_profile(&mut self, profile: ReceiverProfile) {
        self.receiver_profile = profile;
    }

    pub fn receiver_profile(&self) -> ReceiverProfile {
        self.receiver_profile
    }

    fn connect_attempts_for(&self, device: &AirPlayDevice) -> Vec<ConnectAttempt> {
        use crate::crypto::RaopAesMode;

        let kind = device.receiver_kind();
        let force = self.receiver_profile;
        let real_homepod = matches!(kind, ReceiverKind::HomePod)
            && force != ReceiverProfile::Compatible;
        let force_homepod = force == ReceiverProfile::HomePod;
        let force_compat = force == ReceiverProfile::Compatible;

        // Fields: label, pair, skip_ann, classic, legacy, enc_rtp, hap_shk, aes_raop,
        // aes_mode, aes_from_shk, omit_shk, stream_type, audio_format, ct, audio_mode, pcm_be, fairplay
        let base = |label,
                    pair,
                    skip_announce,
                    classic,
                    legacy_only,
                    encrypt_rtp,
                    hap_audio_shk,
                    aes_raop,
                    aes_mode,
                    aes_from_shk,
                    omit_shk,
                    stream_type,
                    audio_format,
                    compression_type,
                    audio_mode,
                    pcm_big_endian,
                    fairplay_raop| ConnectAttempt {
            label,
            pair,
            skip_announce,
            classic,
            legacy_only,
            encrypt_rtp,
            hap_audio_shk,
            aes_raop,
            aes_mode,
            aes_from_shk,
            omit_shk,
            stream_type,
            audio_format,
            compression_type,
            audio_mode,
            pcm_big_endian,
            fairplay_raop,
        };

        const ALAC: u32 = 0x40000;
        const PCM_441_ST: u32 = 0x800; // PCM/44100/16/2

        if force == ReceiverProfile::AirServerFairPlay {
            return vec![base(
                "AirServer FairPlay SAP + classic RAOP (iPhone path)",
                false, true, true, true, false, false, false, RaopAesMode::Cbc,
                false, true, 96, ALAC, 2, "default", true, true,
            )];
        }

        let is_airserver = matches!(kind, ReceiverKind::AirServer);
        let is_homecast = matches!(kind, ReceiverKind::HomeCast);
        let port = device.port;

        // HomeCast inbound: prefer HAP + type-96 ChaCha (now wired on the receiver).
        // Fall back to clear classic RAOP for older HomeCast builds / loop tests.
        if is_homecast && force != ReceiverProfile::AirServerFairPlay {
            return vec![
                base(
                    "HomeCast HAP + ChaCha ALAC",
                    true, true, false, false, true, false, false, RaopAesMode::Cbc,
                    false, false, 96, ALAC, 2, "default", true, false,
                ),
                base(
                    "HomeCast clear classic RAOP ALAC",
                    false, false, true, true, false, false, false, RaopAesMode::Cbc,
                    false, false, 96, ALAC, 2, "default", true, false,
                ),
            ];
        }

        // Never apply the HomePod-only HAP path to an AirServer/Xbox endpoint —
        // RTSP succeeds but audio is silent. Prefer FairPlay (or Compatible ladder).
        if (real_homepod || force_homepod) && !force_compat && !is_airserver && !is_homecast {
            return vec![base(
                "HomePod HAP + skip ANNOUNCE",
                true, true, false, false, true, false, false, RaopAesMode::Cbc,
                false, false, 96, ALAC, 2, "default", true, false,
            )];
        }

        // AirServer: iPhone capture proved FairPlay classic RAOP is the working path.
        // Try that first; legacy HAP ladder kept only as diagnostics under Compatible.
        if is_airserver && port == 5000 && force != ReceiverProfile::Compatible {
            return vec![
                base(
                    "AirServer FairPlay SAP + classic RAOP (iPhone path)",
                    false, true, true, true, false, false, false, RaopAesMode::Cbc,
                    false, true, 96, ALAC, 2, "default", true, true,
                ),
            ];
        }

        if is_airserver && port == 5000 {
            return vec![
                base(
                    "AirServer FairPlay SAP + classic RAOP (iPhone path)",
                    false, true, true, true, false, false, false, RaopAesMode::Cbc,
                    false, true, 96, ALAC, 2, "default", true, true,
                ),
                base(
                    "AirServer :5000 HAP + ALAC + ChaCha (legacy ladder)",
                    true, true, false, false, true, false, false, RaopAesMode::Cbc,
                    false, false, 96, ALAC, 2, "default", true, false,
                ),
                base(
                    "AirServer :5000 HAP + ALAC + HAP-derived shk",
                    true, true, false, false, true, true, false, RaopAesMode::Cbc,
                    false, false, 96, ALAC, 2, "default", true, false,
                ),
                base(
                    "AirServer :5000 HAP + LPCM media + ChaCha",
                    true, true, false, false, true, false, false, RaopAesMode::Cbc,
                    false, false, 96, PCM_441_ST, 1, "media", true, false,
                ),
                base(
                    "AirServer :5000 HAP + ALAC + AES-CTR from shk",
                    true, true, false, false, false, false, false, RaopAesMode::Ctr,
                    true, false, 96, ALAC, 2, "default", true, false,
                ),
            ];
        }

        if is_airserver && port == 7000 {
            return vec![
                base(
                    "AirServer FairPlay SAP + classic RAOP (iPhone path)",
                    false, true, true, true, false, false, false, RaopAesMode::Cbc,
                    false, true, 96, ALAC, 2, "default", true, true,
                ),
                base(
                    "AirServer :7000 RAOP AES-128-CBC",
                    false, false, true, true, true, false, true, RaopAesMode::Cbc,
                    false, false, 96, ALAC, 2, "default", true, false,
                ),
                base(
                    "AirServer :7000 RAOP AES-128-CTR",
                    false, false, true, true, true, false, true, RaopAesMode::Ctr,
                    false, false, 96, ALAC, 2, "default", true, false,
                ),
            ];
        }

        if matches!(kind, ReceiverKind::AppleTv) || force_compat {
            // Apple TV spoof / generic: try FairPlay first (matches iPhone → AirServer PC).
            return vec![
                base(
                    "AirServer FairPlay SAP + classic RAOP (iPhone path)",
                    false, true, true, true, false, false, false, RaopAesMode::Cbc,
                    false, true, 96, ALAC, 2, "default", true, true,
                ),
                base(
                    "Compatible: RAOP AES-128-CBC",
                    false, false, true, true, true, false, true, RaopAesMode::Cbc,
                    false, false, 96, ALAC, 2, "default", true, false,
                ),
                base(
                    "Compatible: legacy RAOP clear RTP",
                    false, false, true, true, false, false, false, RaopAesMode::Cbc,
                    false, false, 96, ALAC, 2, "default", true, false,
                ),
                base(
                    "Compatible: HAP + HAP-derived shk",
                    true, true, false, false, true, true, false, RaopAesMode::Cbc,
                    false, false, 96, ALAC, 2, "default", true, false,
                ),
            ];
        }

        vec![
            base(
                "Compatible: no HAP, skip ANNOUNCE",
                false, true, false, false, true, false, false, RaopAesMode::Cbc,
                false, false, 96, ALAC, 2, "default", true, false,
            ),
            base(
                "Compatible: legacy RAOP",
                false, false, true, true, false, false, false, RaopAesMode::Cbc,
                false, false, 96, ALAC, 2, "default", true, false,
            ),
        ]
    }

    /// High-level convenience: Connect to a discovered `AirPlayDevice` and start streaming.
    ///
    /// Uses [`ReceiverProfile`]: HomePod gets the HAP path; Auto/Compatible runs a
    /// multi-step ladder suitable for AirServer Xbox and similar receivers.
    pub async fn connect_to_device(
        &mut self,
        device: &AirPlayDevice,
        capture_cfg: CaptureConfig,
    ) -> Result<()> {
        self.status = ConnectionStatus::Connecting;
        self.last_error = None;
        self.emit_event(SessionEvent::StatusChanged(ConnectionStatus::Connecting));

        if let Some(old_rtsp) = self.rtsp.take() {
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                handle.spawn(async move {
                    let mut rtsp = old_rtsp.lock().await;
                    let _ = rtsp.teardown().await;
                });
            }
        }

        let kind = device.receiver_kind();
        if device.is_this_homecast_instance() || is_own_homecast_identity(device) {
            anyhow::bail!(
                "HomeCast cannot send to itself. On another PC, run HomeCast and \
                 pick this speaker — or use an iPhone (Control Center → AirPlay)."
            );
        }
        tracing::info!(
            "Connecting to '{}' kind={:?} profile={}",
            device.name,
            kind,
            self.receiver_profile.label()
        );

        let attempts = self.connect_attempts_for(device);
        let mut last_err: Option<String> = None;

        for (i, attempt) in attempts.iter().enumerate() {
            tracing::info!(
                "Connect attempt {}/{}: {}",
                i + 1,
                attempts.len(),
                attempt.label
            );
            // Clear partial state between attempts
            self.stop();

            match self
                .connect_once(device, capture_cfg.clone(), *attempt)
                .await
            {
                Ok(()) => {
                    tracing::info!("Connected using: {}", attempt.label);
                    self.last_connect_path = Some(attempt.label.to_string());
                    // FairPlay classic RAOP (iPhone path) plays audio on Xbox AirServer
                    // *without* PT=85 / control UDP. A ctrl_udp_rx probe would falsely
                    // "fail" after ~6s, tear down a working stream, and fall through to
                    // HAP+ChaCha which keeps artwork latched but is silent. Never probe
                    // FairPlay — RTSP success + RTP start is enough.
                    if attempt.fairplay_raop {
                        tracing::info!(
                            "FairPlay path accepted (no control-UDP probe — classic RAOP \
                             often has ctrl_udp_rx=0 while audio plays)"
                        );
                        return Ok(());
                    }
                    // Legacy HAP/AES ladder only: SETUP can succeed with no playout.
                    // Probe ~6s for control UDP; if still 0, try the next variant.
                    if matches!(kind, ReceiverKind::AirServer) && i + 1 < attempts.len() {
                        tracing::info!(
                            "AirServer probe: waiting 6s for audio-path control UDP \
                             (ctrl_udp_rx>0 means receiver engaged playout)…"
                        );
                        tokio::time::sleep(StdDuration::from_secs(6)).await;
                        let ctrl = self
                            .sender
                            .as_ref()
                            .map(|s| s.control_pkts_recv())
                            .unwrap_or(0);
                        let pkts = self
                            .sender
                            .as_ref()
                            .map(|s| s.packets_sent())
                            .unwrap_or(0);
                        if ctrl == 0 && pkts > 200 {
                            tracing::warn!(
                                "AirServer probe failed for '{}' (pkts={pkts}, ctrl_udp_rx=0) — \
                                 trying next connect path",
                                attempt.label
                            );
                            last_err = Some(format!(
                                "{} — silent audio path (no control UDP after 6s)",
                                attempt.label
                            ));
                            self.stop();
                            // Brief pause so AirServer can recover before next SETUP.
                            tokio::time::sleep(StdDuration::from_millis(400)).await;
                            continue;
                        }
                        tracing::info!(
                            "AirServer probe ok (pkts={pkts}, ctrl_udp_rx={ctrl})"
                        );
                    }
                    return Ok(());
                }
                Err(e) => {
                    let msg = format!("{} — {e}", attempt.label);
                    tracing::warn!("Attempt failed: {msg}");
                    last_err = Some(msg.clone());
                    // Receiver hard-closed TCP (AirServer often crashes on bad SETUP).
                    // Stop the ladder so we don't keep hammering a dead process.
                    let el = e.to_string().to_lowercase();
                    if el.contains("10054")
                        || el.contains("forcibly closed")
                        || el.contains("connection reset")
                        || el.contains("broken pipe")
                    {
                        tracing::error!(
                            "Receiver closed the connection — AirServer may have crashed. \
                             Restart AirServer on Xbox, then Connect again."
                        );
                        break;
                    }
                }
            }
        }

        let detail = last_err.unwrap_or_else(|| "all connect attempts failed".into());
        let err = AirPlayError::Rtsp(detail.clone());
        self.status = ConnectionStatus::Error(err.clone());
        self.last_error = Some(err.clone());
        self.emit_event(SessionEvent::ErrorOccurred(err.clone()));
        self.emit_event(SessionEvent::StatusChanged(ConnectionStatus::Error(
            err.clone(),
        )));
        Err(err.into())
    }

    async fn connect_once(
        &mut self,
        device: &AirPlayDevice,
        capture_cfg: CaptureConfig,
        attempt: ConnectAttempt,
    ) -> Result<()> {
        let Some(rtsp_addr) = device.rtsp_addr() else {
            anyhow::bail!("No usable IP address");
        };

        let mut rtsp = RtspSession::new(rtsp_addr);
        rtsp.set_classic_order(attempt.classic || self.use_classic_order);
        rtsp.set_skip_announce(attempt.skip_announce && !attempt.classic && !attempt.legacy_only);
        rtsp.set_pair_enabled(attempt.pair);
        rtsp.set_force_legacy_setup(attempt.legacy_only);
        // Only skip FLUSH on pure legacy RAOP; HAP :5000 gets FLUSH + immediate /feedback.
        rtsp.set_skip_flush_after_record(attempt.legacy_only);
        rtsp.set_prefer_hap_audio_shk(attempt.hap_audio_shk);
        rtsp.set_use_aes_raop(attempt.aes_raop);
        rtsp.set_use_fairplay_raop(attempt.fairplay_raop);
        rtsp.set_aes_raop_mode(attempt.aes_mode);
        rtsp.set_omit_shk(attempt.omit_shk);
        if crate::buffered_test::enabled() {
            rtsp.set_prefer_hap_audio_shk(true);
            anyhow::ensure!(matches!(device.receiver_kind(), ReceiverKind::HomePod)
                && attempt.compression_type == 2 && attempt.pair && !attempt.legacy_only
                && !attempt.classic && !attempt.fairplay_raop && !attempt.aes_raop,
                "Buffered diagnostic test requires the native paired HomePod ALAC path");
            rtsp.set_stream_type(103);
            tracing::info!("BUFFERED TEST enabled: type103/TCP/PTP, 24-bit ALAC preserving captured s16 values; no UDP fallback");
        } else if crate::buffered_test::realtime_ptp_enabled() {
            anyhow::ensure!(matches!(device.receiver_kind(), ReceiverKind::HomePod)
                && attempt.compression_type == 2 && attempt.pair && !attempt.legacy_only
                && !attempt.classic && !attempt.fairplay_raop && !attempt.aes_raop,
                "Realtime PTP test requires the native paired HomePod ALAC path");
            rtsp.set_stream_type(96);
            tracing::info!("REALTIME PTP TEST enabled: UDP, existing 16-bit ALAC encoder, measured HomePod clock");
        } else {
            rtsp.set_stream_type(attempt.stream_type);
        }
        rtsp.set_audio_format(if crate::buffered_test::enabled() { 0x80000 } else { attempt.audio_format });
        rtsp.set_compression_type(attempt.compression_type);
        rtsp.set_audio_mode(attempt.audio_mode);
        self.pending_use_pcm = attempt.compression_type == 1;
        self.pending_pcm_be = attempt.pcm_big_endian;
        // Always probe /info on AirServer (even legacy RAOP) so we log audioFormats.
        let want_info = self.send_preamble
            && (!attempt.legacy_only
                || matches!(device.receiver_kind(), ReceiverKind::AirServer));
        rtsp.set_send_preamble(want_info);

        if let Some(pw) = &self.airplay_password {
            rtsp.set_airplay_password(Some(pw.clone()));
        }

        // Map UI latency profile → SETUP latency bounds + RTP render delay.
        // AirServer FairPlay playout lag is mainly classic PT=84 (see
        // classic_sync_latency_samples); render_delay is for HAP/HomePod.
        let delay = if matches!(device.receiver_kind(), ReceiverKind::AirServer) {
            self.render_delay_ms.clamp(80, 280)
        } else {
            self.render_delay_ms
        };
        let (lat_min, lat_max) = latency_bounds_for_render_delay(delay);
        rtsp.set_latency_samples(lat_min, lat_max);

        // Apply classic PT=84 lag for FairPlay / classic RAOP (this is the
        // multi-second AirServer delay users hear when left at iPhone 77175).
        crate::rtp::set_classic_sync_latency_samples(self.classic_sync_latency_samples);
        if attempt.fairplay_raop || attempt.classic || attempt.aes_raop {
            let s = crate::rtp::classic_sync_latency_samples();
            let ms = crate::rtp::classic_sync_latency_ms(s);
            tracing::info!(
                "Classic/FairPlay playout lag: {s} samples (~{ms} ms) — \
                 lower Latency profile for snappier Xbox audio"
            );
        }

        rtsp.connect()
            .await
            .map_err(|e| anyhow::anyhow!("TCP connect: {e}"))?;

        // Brief settle after reconnect — AirServer is fragile right after a crash.
        tokio::time::sleep(StdDuration::from_millis(150)).await;

        let sdp = generate_alac_announce_sdp(44100, 2, 352);
        rtsp.start_audio_session(&sdp)
            .await
            .map_err(|e| anyhow::anyhow!("{e}"))?;

        // Crypto override (e.g. lpcm) may change codec after attempt flags were set.
        if rtsp.is_pcm_stream() {
            self.pending_use_pcm = true;
            self.pending_pcm_be = true;
            tracing::info!("Session codec overridden to LPCM s16 BE (classic L16 path)");
        }

        // iPhone starts RTP almost immediately after RECORD (FLUSH even lands
        // *after* first audio). Do not idle 250 ms here — that only delays the
        // first packet relative to the FLUSH timeline we already announced.

        let audio_addr = rtsp
            .audio_addr()
            .ok_or_else(|| anyhow::anyhow!("SETUP did not return an audio port"))?;

        let control_addr = rtsp.transport_info().and_then(|t| {
            t.control_port
                .map(|p| SocketAddr::new(audio_addr.ip(), p))
        });
        if let Some(c) = control_addr {
            tracing::info!("Receiver controlPort for sync: {}", c);
        }

        self.pending_aes_raop = None;
        self.pending_encryption_key = None;
        if attempt.fairplay_raop || attempt.aes_raop || rtsp.is_classic_raop_session() {
            if let Some(aes) = rtsp.aes_raop_keys() {
                self.pending_aes_raop = Some(aes);
                tracing::info!(
                    "RTP encryption ON ({} AES {:?}, key first 4: {:02x?})",
                    if attempt.fairplay_raop {
                        "FairPlay"
                    } else {
                        "RAOP"
                    },
                    aes.mode,
                    &aes.key[..4]
                );
            } else if rtsp.is_classic_raop_session() {
                tracing::warn!(
                    "Classic RAOP CLEAR ALAC (no AES keys) — diagnostic et=0 path"
                );
            } else {
                tracing::warn!(
                    "AES RAOP requested but no AES keys on session — clear ALAC"
                );
            }
        } else if attempt.aes_from_shk {
            // Hybrid: SETUP advertised 32-byte shk (AP2 style); RTP uses AES like AirServer docs.
            if let Some(shk) = rtsp.encryption_key().or_else(|| rtsp.stream_key()) {
                let mut key = [0u8; 16];
                let mut iv = [0u8; 16];
                key.copy_from_slice(&shk[..16]);
                iv.copy_from_slice(&shk[16..32]);
                let aes = crate::crypto::RaopAesKey {
                    key,
                    iv,
                    mode: attempt.aes_mode,
                };
                self.pending_aes_raop = Some(aes);
                tracing::info!(
                    "RTP encryption ON (AES {:?} from shk halves, key first 4: {:02x?})",
                    attempt.aes_mode,
                    &key[..4]
                );
            } else {
                tracing::warn!("aes_from_shk requested but no shk — clear ALAC");
            }
        } else if attempt.encrypt_rtp {
            if let Some(key) = rtsp.encryption_key().or_else(|| rtsp.stream_key()) {
                self.pending_encryption_key = Some(key);
                tracing::info!("RTP encryption ON (ChaCha shk first 4: {:02x?})", &key[..4]);
            } else {
                tracing::warn!("encrypt_rtp requested but no shk — sending clear");
            }
        } else {
            tracing::info!("RTP encryption OFF (clear ALAC trial)");
        }

        // An explicit room preference (including mute) takes precedence over
        // the classic startup default before the sender starts.
        let classic_volume = attempt.fairplay_raop
            || attempt.aes_raop
            || rtsp.is_classic_raop_session()
            || matches!(device.receiver_kind(), ReceiverKind::AirServer);
        let volume_db = std::env::var("AIRPLAY_VOLUME_DB")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or_else(|| self.start_volume(classic_volume))
            .clamp(-144.0_f32, 0.0_f32);
        if let Err(e) = rtsp.set_volume(volume_db).await {
            tracing::warn!("SET_PARAMETER volume failed: {e}");
        } else {
            tracing::info!("SET_PARAMETER volume: {:.1} dB", volume_db);
            self.last_volume = Some(volume_db);
        }

        // Classic iPhone order: start RTP *before* FLUSH and before artwork.
        // Non-classic AirServer still does metadata first.
        let classic = attempt.fairplay_raop || rtsp.is_classic_raop_session();
        if !classic && matches!(device.receiver_kind(), ReceiverKind::AirServer) {
            tracing::info!("AirServer media session: one-shot DMAP + artwork + progress");
            rtsp.best_effort_set_now_playing_dmap("HomeCast", "Windows PC", "System Audio")
                .await;
            rtsp.best_effort_set_artwork_jpeg(RtspSession::session_artwork_jpeg())
                .await;
            rtsp.best_effort_set_progress(0, 0, 44_100 * 3600).await;
        }

        let measured_clock = if crate::buffered_test::realtime_ptp_enabled() {
            Some(rtsp.prepare_realtime_ptp_clock().await?)
        } else { None };
        let ptp_clock = rtsp.ptp_master_clock_id();
        let local_control_sock = rtsp.try_clone_control_socket();
        let classic_timeline = if classic || attempt.aes_raop {
            let (seq, ts) = rtsp.classic_rtp_timeline();
            if seq != 0 || ts != 0 || rtsp.is_classic_raop_session() {
                tracing::info!("Passing classic RTP timeline to sender: seq={seq} rtptime={ts}");
                Some((seq, ts))
            } else {
                None
            }
        } else {
            None
        };

        let render_ms = if matches!(device.receiver_kind(), ReceiverKind::AirServer) {
            self.render_delay_ms.clamp(80, 200)
        } else {
            self.render_delay_ms
        };
        let data_bind_ip = rtsp.local_ipv4_addr();
        if let Some(ip) = data_bind_ip {
            tracing::info!("Binding RTP data to local IP {ip} (SDP client address)");
        }
        let buffered = if crate::buffered_test::enabled() {
            Some(rtsp.start_buffered_test_playback().await?)
        } else { None };
        self.start_local_capture_and_send_transport(
            capture_cfg.clone(),
            Some(audio_addr),
            control_addr,
            local_control_sock,
            render_ms,
            ptp_clock,
            classic_timeline,
            data_bind_ip,
            buffered,
            measured_clock,
        )
        .map_err(|e| anyhow::anyhow!("Capture/sender: {e}"))?;

        // iPhone gold: ~2 silence RTP frames then FLUSH(RTP-Info=first packet).
        // Start audio first, then anchor playout with FLUSH.
        if classic {
            if let Some((seq, ts)) = classic_timeline {
                tokio::time::sleep(StdDuration::from_millis(80)).await;
                match rtsp.flush_classic(seq, ts).await {
                    Ok(()) => tracing::info!(
                        "FLUSH after RTP started (iPhone order) seq={seq} rtptime={ts}"
                    ),
                    Err(e) => tracing::warn!("Deferred classic FLUSH failed: {e}"),
                }
            }
            // Artwork after media is live (non-fatal; POST /command often 500).
            let device_name = crate::rtsp::classic_device_display_name();
            tracing::info!(
                "Classic media latch: POST /command now-playing + 500x500 artwork (device={device_name})"
            );
            rtsp.best_effort_post_command_now_playing(
                "System Audio",
                "HomeCast",
                "Windows",
                &device_name,
            )
            .await;
            let art = RtspSession::session_artwork_jpeg();
            tracing::info!("Artwork jpeg {} bytes (expect ~500x500)", art.len());
            rtsp.best_effort_set_artwork_jpeg(art).await;
        }

        let classic_ka = classic;
        let arc_rtsp = Arc::new(tokio::sync::Mutex::new(rtsp));
        self.rtsp = Some(arc_rtsp.clone());

        if let Some(old) = self.keepalive_task.take() {
            old.abort();
        }
        self.keepalive_ok.store(true, Ordering::Relaxed);
        let rtsp_for_keepalive = arc_rtsp.clone();
        let ka_flag = self.keepalive_ok.clone();
        let airserver_ka = matches!(device.receiver_kind(), ReceiverKind::AirServer);
        let keepalive_receiver = rtsp_addr;
        self.keepalive_task = Some(tokio::spawn(async move {
            // HomePod: /feedback every 3s.
            // AirServer HAP: /feedback every 5s (no DMAP refresh).
            // Classic RAOP: OPTIONS only — /feedback is 500 and tears TCP down.
            let period = if classic_ka {
                StdDuration::from_secs(2)
            } else if airserver_ka {
                StdDuration::from_secs(5)
            } else {
                StdDuration::from_secs(3)
            };
            let mut interval = tokio::time::interval(period);
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            interval.tick().await;
            let mut ok_n: u64 = 0;
            let mut last_success = std::time::Instant::now();
            let mut last_slow_warning: Option<std::time::Instant> = None;
            let method = if classic_ka { "OPTIONS" } else { "/feedback" };
            loop {
                interval.tick().await;
                let lock_started = std::time::Instant::now();
                let mut guard = rtsp_for_keepalive.lock().await;
                let lock_wait_ms = lock_started.elapsed().as_millis() as u64;
                if !guard.has_active_session() {
                    tracing::warn!(receiver = %keepalive_receiver, method, lock_wait_ms,
                        last_success_age_ms = last_success.elapsed().as_millis() as u64,
                        "RTSP keepalive stopped: control session unavailable");
                    ka_flag.store(false, Ordering::Relaxed);
                    break;
                }
                let request_started = std::time::Instant::now();
                let response = if classic_ka { guard.send_options().await } else { guard.feedback().await };
                let elapsed_ms = request_started.elapsed().as_millis() as u64;
                match response {
                    Ok(()) => {
                        ok_n += 1;
                        last_success = std::time::Instant::now();
                        if (elapsed_ms >= 250 || lock_wait_ms >= 250)
                            && last_slow_warning.is_none_or(|t| t.elapsed() >= StdDuration::from_secs(30)) {
                            tracing::warn!(receiver = %keepalive_receiver, method, elapsed_ms, lock_wait_ms,
                                "RTSP keepalive delayed but succeeded");
                            last_slow_warning = Some(std::time::Instant::now());
                        }
                        if ok_n <= 3 {
                            tracing::info!(receiver = %keepalive_receiver, elapsed_ms, lock_wait_ms,
                                "RTSP {method} keepalive ok (#{ok_n})");
                        } else if ok_n % 30 == 0 {
                            // One low-volume heartbeat every 90 s on HomePod, without audio or keys.
                            tracing::info!(receiver = %keepalive_receiver, elapsed_ms, lock_wait_ms,
                                successful_checks = ok_n, "RTSP keepalive healthy");
                        }
                    }
                    Err(e) => {
                        tracing::warn!(receiver = %keepalive_receiver, method, elapsed_ms, lock_wait_ms,
                            successful_checks = ok_n,
                            last_success_age_ms = last_success.elapsed().as_millis() as u64,
                            "RTSP keepalive failed: {e:#}");
                        ka_flag.store(false, Ordering::Relaxed);
                        break;
                    }
                }
            }
        }));

        self.last_device = Some(device.clone());
        self.last_capture_config = Some(capture_cfg);
        self.status = ConnectionStatus::Connected;
        self.emit_event(SessionEvent::StatusChanged(ConnectionStatus::Connected));
        self.emit_event(SessionEvent::DeviceChanged(Some(device.clone())));

        // A previously cached volume by display name could belong to another room.
        let restore = if self.has_volume_preference {
            Some(volume_db)
        } else {
            self.last_volumes.get(&device.name).copied().or(self.last_volume)
        };
        if let Some(vol) = restore {
            let _ = self.best_effort_set_volume(vol).await;
        }

        Ok(())
    }

    /// Stop capture and the real-time sender. Returns final sender statistics.
    ///
    /// If an RTSP session is active, a best-effort TEARDOWN is attempted.
    pub fn stop(&mut self) -> SenderStats {
        if let Some(task) = self.keepalive_task.take() {
            task.abort();
        }
        self.keepalive_ok.store(false, Ordering::Relaxed);

        let sender_stats = if let Some(sender) = self.sender.take() {
            sender.shutdown()
        } else {
            SenderStats::default()
        };

        if let Some(mut cap) = self.capture.take() {
            let _ = cap.stop();
        }
        self.live_audio = None;

        // Best-effort RTSP teardown
        if let Some(rtsp_arc) = self.rtsp.take() {
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                handle.spawn(async move {
                    let mut rtsp = rtsp_arc.lock().await;
                    if let Err(e) = rtsp.teardown().await {
                        tracing::warn!("Best-effort RTSP teardown on stop() failed: {}", e);
                    }
                });
            } else {
                tracing::warn!(
                    "AirPlaySession stopped with an active RTSP session but no Tokio runtime available. \
                     Manual rtsp.teardown().await is recommended."
                );
            }
        }

        self.status = ConnectionStatus::Disconnected;
        self.last_error = None;

        sender_stats
    }

    pub fn sender_stats(&self) -> Option<(u64, u64)> {
        self.sender.as_ref().map(|s| (s.packets_sent(), s.underruns()))
    }

    /// Push live now-playing metadata + optional JPEG artwork to the receiver
    /// (AirServer shows title/art on the Xbox UI when this succeeds).
    pub async fn update_now_playing(
        &mut self,
        title: &str,
        artist: &str,
        album: &str,
        artwork_jpeg: Option<&[u8]>,
    ) {
        // HomePod rejects all three metadata routes with 400. Keep Windows
        // metadata in the UI without sending unsupported commands to its audio session.
        if self
            .last_device
            .as_ref()
            .is_some_and(|device| device.receiver_kind() == ReceiverKind::HomePod)
        {
            return;
        }
        let Some(rtsp_arc) = self.rtsp.clone() else {
            return;
        };
        let device_name = crate::rtsp::classic_device_display_name();
        let mut rtsp = rtsp_arc.lock().await;
        // MediaRemote POST works better on classic FairPlay; DMAP is best-effort.
        rtsp.best_effort_post_command_now_playing(title, artist, album, &device_name)
            .await;
        rtsp.best_effort_set_now_playing_dmap(title, artist, album)
            .await;
        if let Some(jpeg) = artwork_jpeg {
            if jpeg.len() > 64 {
                rtsp.best_effort_set_artwork_jpeg(jpeg).await;
            }
        }
    }

    /// Active-Remote / DACP-ID from the live RTSP session (for reverse control).
    pub async fn remote_control_tokens(&self) -> Option<(String, String)> {
        let rtsp = self.rtsp.as_ref()?;
        let g = rtsp.lock().await;
        Some((g.active_remote().to_string(), g.dacp_id().to_string()))
    }

    /// Soft re-latch: re-apply volume so AirServer wakes the audio path after
    /// Xbox headset unplug / speaker-route changes (connection stays up).
    pub async fn relatch_audio_path(&mut self, title: &str, artist: &str, album: &str) {
        let Some(rtsp_arc) = self.rtsp.clone() else {
            return;
        };
        let vol = self.last_volume.unwrap_or(self.preferred_volume_db);
        let mut rtsp = rtsp_arc.lock().await;
        rtsp.best_effort_set_volume(vol).await;
        // Nudge now-playing so AirServer re-engages the TV speakers.
        let device_name = crate::rtsp::classic_device_display_name();
        rtsp.best_effort_post_command_now_playing(title, artist, album, &device_name)
            .await;
    }

    /// Live RTP counters (packets, underruns, control UDP).
    pub fn live_sender_stats(&self) -> Option<LiveSenderStats> {
        self.sender.as_ref().map(|s| LiveSenderStats {
            packets_sent: s.packets_sent(),
            underruns: s.underruns(),
            control_pkts_recv: s.control_pkts_recv(),
        })
    }

    /// True while OPTIONS//feedback keepalive is still succeeding.
    pub fn keepalive_ok(&self) -> bool {
        self.keepalive_ok.load(Ordering::Relaxed)
    }

    /// Transport is up (RTSP + sender) and keepalive has not failed.
    pub fn is_transport_live(&self) -> bool {
        self.is_connected()
            && self.keepalive_ok()
            && self.capture.as_ref().is_some_and(|capture| capture.is_running())
    }

    /// Label of the last successful connect attempt (FairPlay / HAP / …).
    pub fn connect_path(&self) -> Option<&str> {
        self.last_connect_path.as_deref()
    }

    /// Returns the currently connected device, if any.
    pub fn current_device(&self) -> Option<&AirPlayDevice> {
        self.last_device.as_ref()
    }

    /// Sets the target device for operations like `pair_transient` before calling `connect_to_device`.
    /// This is mainly useful for examples and advanced flows.
    pub fn set_target_device(&mut self, device: AirPlayDevice) {
        self.last_device = Some(device);
    }

    /// Forces the classic RTSP order (ANNOUNCE before SETUP).
    /// This is a diagnostic mode useful when the modern encrypted two-phase SETUP flow
    /// is being rejected by the receiver (e.g. 400/455 errors).
    pub fn set_use_classic_order(&mut self, classic: bool) {
        self.use_classic_order = classic;

        if let Some(rtsp_arc) = &self.rtsp {
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                let rtsp_arc = rtsp_arc.clone();
                handle.spawn(async move {
                    let mut rtsp = rtsp_arc.lock().await;
                    rtsp.set_classic_order(classic);
                });
            }
        }
    }

    /// When enabled, the modern encrypted path will skip the ANNOUNCE step entirely.
    /// This is often required for HomePods that reject ANNOUNCE before the encryption
    /// key has been delivered via SETUP Phase 2.
    pub fn set_skip_announce(&mut self, skip: bool) {
        self.skip_announce = skip;

        if let Some(rtsp_arc) = &self.rtsp {
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                let rtsp_arc = rtsp_arc.clone();
                handle.spawn(async move {
                    let mut rtsp = rtsp_arc.lock().await;
                    rtsp.set_skip_announce(skip);
                });
            }
        }
    }

    /// Preferred volume in dB applied on the next successful connect (and via set_volume while live).
    pub fn set_preferred_volume_db(&mut self, db: f32) {
        self.has_volume_preference = true;
        self.preferred_volume_db = db.clamp(-144.0, 0.0);
    }

    fn start_volume(&self, classic: bool) -> f32 {
        if classic && !self.has_volume_preference { -20.0 } else { self.preferred_volume_db }
    }

    /// Render delay for the RTP sender (latency profile). Applied on next connect.
    pub fn set_render_delay_ms(&mut self, ms: u64) {
        self.render_delay_ms = ms.clamp(40, 1000);
    }

    /// Classic FairPlay/RAOP PT=84 lag (samples @ 44.1 kHz). Main AirServer latency knob.
    pub fn set_classic_sync_latency_samples(&mut self, samples: u32) {
        self.classic_sync_latency_samples = samples.max(352);
        crate::rtp::set_classic_sync_latency_samples(self.classic_sync_latency_samples);
    }

    pub fn classic_sync_latency_samples(&self) -> u32 {
        self.classic_sync_latency_samples
    }

    pub fn preferred_volume_db(&self) -> f32 {
        self.preferred_volume_db
    }

    pub fn render_delay_ms(&self) -> u64 {
        self.render_delay_ms
    }

    /// Set the AirPlay password for Digest authentication when the receiver requires one.
    pub fn set_airplay_password(&mut self, password: Option<String>) {
        self.airplay_password = password.clone();
        if let Some(rtsp_arc) = &self.rtsp {
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                let pw = password;
                let rtsp_arc = rtsp_arc.clone();
                handle.spawn(async move {
                    let mut rtsp = rtsp_arc.lock().await;
                    rtsp.set_airplay_password(pw);
                });
            }
        }
    }

    /// Enable or disable sending preamble commands (OPTIONS + GET /info) before SETUP.
    /// Many AirPlay 2 devices require these before they will accept SETUP commands.
    pub fn set_send_preamble(&mut self, send: bool) {
        self.send_preamble = send;

        if let Some(rtsp_arc) = &self.rtsp {
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                let rtsp_arc = rtsp_arc.clone();
                handle.spawn(async move {
                    let mut rtsp = rtsp_arc.lock().await;
                    rtsp.set_send_preamble(send);
                });
            }
        }
    }

    /// Enable AirPlay 2 ChaCha20-Poly1305 encryption for the RTP audio stream.
    ///
    /// The 32-byte key is the session key ("shk") obtained from the receiver
    /// during SETUP (or derived via pairing).
    ///
    /// - If called before `connect_to_device` or `start_local_capture_and_send`,
    ///   the key will be applied when the real-time sender thread is created.
    /// - If called after the sender is already running, the key will be stored
    ///   and applied on the next `reconnect()` / restart.
    pub fn enable_encryption(&mut self, key: crate::crypto::AirPlaySessionKey) {
        self.pending_encryption_key = Some(key);

        // Also forward to the RTSP session if one exists (for future automatic use / persistence)
        if let Some(rtsp_arc) = &self.rtsp {
            // Fire-and-forget since we may be called from sync context
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                let key_clone = key;
                let rtsp_arc = rtsp_arc.clone();
                handle.spawn(async move {
                    let mut rtsp = rtsp_arc.lock().await;
                    rtsp.set_encryption_key(key_clone);
                });
            }
        }

        if self.sender.is_some() {
            tracing::info!(
                "Encryption key set on AirPlaySession, but sender is already running. \
                 It will take effect after the next reconnect() or stop+start."
            );
        }
    }

    /// Convenience: manually inject the encryption key (forwards to both the high-level
    /// session and the underlying RTSP session if present).
    pub fn set_encryption_key(&mut self, key: crate::crypto::AirPlaySessionKey) {
        self.enable_encryption(key);
    }

    /// Perform transient pairing with the device (the easy HomePod path using PIN "3939").
    ///
    /// This will create a temporary RTSP connection if one does not exist yet.
    /// After successful pairing, the next `connect_to_device` will be able to
    /// proceed with encryption.
    pub async fn pair_transient(&mut self, pin: &str) -> Result<()> {
        // If we don't have an RTSP session yet, we need to create a temporary one
        // just for pairing. We derive the address from last_device if available,
        // otherwise the caller should have called it after discovery.
        if self.rtsp.is_none() {
            if let Some(device) = &self.last_device {
                if let Some(addr) = device.rtsp_addr() {
                    let mut temp_rtsp = crate::rtsp::RtspSession::new(addr);
                    temp_rtsp.pair_transient(pin).await?;
                    // We don't keep the connection open — pairing is one-time.
                    // The next connect_to_device will create a fresh session.
                    tracing::info!("Transient pairing completed via temporary connection.");
                    return Ok(());
                }
            }
            anyhow::bail!(
                "Cannot perform pairing: no device address available. \
                 Call connect_to_device (or set a device) first, or pass the device explicitly."
            );
        }

        if let Some(rtsp_arc) = &self.rtsp {
            let mut rtsp = rtsp_arc.lock().await;
            rtsp.pair_transient(pin).await?;
        }

        Ok(())
    }

    /// Attach an active RTSP session to this AirPlaySession.
    ///
    /// The session is wrapped in an `Arc<Mutex<...>>` internally so that
    /// background fades and other operations can safely share it.
    pub fn set_rtsp_session(&mut self, rtsp: RtspSession) {
        self.rtsp = Some(Arc::new(tokio::sync::Mutex::new(rtsp)));
    }

    /// Strict volume control.
    ///
    /// Delegates to the underlying `RtspSession::set_volume`.
    /// Returns an error if no RTSP session is attached or the receiver rejects the request.
    pub async fn set_volume(&mut self, volume: f32) -> Result<()> {
        if let Some(rtsp_arc) = &self.rtsp {
            let mut rtsp = rtsp_arc.lock().await;
            rtsp.set_volume(volume).await?;
            self.last_volume = Some(volume);
            if let Some(dev) = &self.last_device {
                self.last_volumes.insert(dev.name.clone(), volume);
            }
            self.emit_event(SessionEvent::VolumeChanged(volume));
            Ok(())
        } else {
            anyhow::bail!("Cannot set volume: no RTSP session is attached to this AirPlaySession")
        }
    }

    /// Best-effort volume control.
    ///
    /// Delegates to the underlying `RtspSession::best_effort_set_volume` if an RTSP session is attached.
    /// Safe to call even if no RTSP session is present.
    pub async fn best_effort_set_volume(&mut self, volume: f32) {
        if let Some(rtsp_arc) = &self.rtsp {
            let mut rtsp = rtsp_arc.lock().await;
            rtsp.best_effort_set_volume(volume).await;
            self.last_volume = Some(volume);
            if let Some(dev) = &self.last_device {
                self.last_volumes.insert(dev.name.clone(), volume);
            }
            self.emit_event(SessionEvent::VolumeChanged(volume));
        } else {
            tracing::debug!("best_effort_set_volume called but no RTSP session is attached");
        }
    }

    /// Fade from the last known volume (or 0.0) to a target volume over the given duration.
    ///
    /// This is a fire-and-forget operation that spawns a background task.
    /// It uses best-effort volume updates so transient errors won't abort the fade.
    pub async fn fade_to_volume(&mut self, target: f32, duration: std::time::Duration) {
        let steps = 20u32;
        let step = duration / steps.max(1);

        if let Some(rtsp_arc) = self.rtsp.clone() {
            // Spawn a background task that locks the session briefly for each volume step.
            // This allows concurrent calls to set_volume / best_effort_set_volume while fading.
            tokio::spawn(async move {
                for i in 1..=steps {
                    let progress = i as f32 / steps as f32;
                    // Simple linear fade from 0.0 for now (can be improved with stored last volume)
                    let vol = target * progress;

                    let mut rtsp = rtsp_arc.lock().await;
                    rtsp.best_effort_set_volume(vol).await;
                    drop(rtsp); // release lock before sleeping
                    tokio::time::sleep(step).await;
                }
            });
        } else {
            tracing::debug!("fade_to_volume called but no RTSP session is attached");
        }
    }

    /// Attempts to reconnect to the last known device using the last capture configuration.
    ///
    /// This provides basic auto-reconnect capability when a device disappears and comes back.
    pub async fn reconnect(&mut self) -> Result<()> {
        self.status = ConnectionStatus::Reconnecting;
        self.last_error = None;
        self.emit_event(SessionEvent::StatusChanged(ConnectionStatus::Reconnecting));

        let device = match self.last_device.clone() {
            Some(d) => d,
            None => {
                let err = AirPlayError::NoPreviousDevice;
                self.status = ConnectionStatus::Error(err.clone());
                self.last_error = Some(err.clone());
                self.emit_event(SessionEvent::ErrorOccurred(err.clone()));
                self.emit_event(SessionEvent::StatusChanged(ConnectionStatus::Error(err.clone())));
                return Err(err.into());
            }
        };

        let capture_cfg = match self.last_capture_config.clone() {
            Some(c) => c,
            None => {
                let err = AirPlayError::Connection("No previous capture configuration stored".to_string());
                self.status = ConnectionStatus::Error(err.clone());
                self.last_error = Some(err.clone());
                self.emit_event(SessionEvent::ErrorOccurred(err.clone()));
                self.emit_event(SessionEvent::StatusChanged(ConnectionStatus::Error(err.clone())));
                return Err(err.into());
            }
        };

        // Stop current resources
        self.stop();

        // Reconnect (this will set status to Connected or Error)
        match self.connect_to_device(&device, capture_cfg).await {
            Ok(()) => Ok(()),
            Err(e) => {
                let err = AirPlayError::Other(e.to_string());
                self.status = ConnectionStatus::Error(err.clone());
                self.last_error = Some(err.clone());
                self.emit_event(SessionEvent::ErrorOccurred(err.clone()));
                self.emit_event(SessionEvent::StatusChanged(ConnectionStatus::Error(err.clone())));
                Err(err.into())
            }
        }
    }

    /// Spawns a background monitoring task that automatically attempts to reconnect
    /// when the last known device becomes unreachable.
    ///
    /// Pass an `Arc<tokio::sync::Mutex<AirPlaySession>>` so the background task can
    /// safely call `reconnect()` (which requires `&mut self`).
    ///
    /// The loop uses:
    /// - Quick TCP probe to the device's RTSP port as the primary reachability signal.
    /// - Health status (Error/Disconnected) and sender underrun counts as secondary signals.
    /// - Light jittered backoff after failed reconnect attempts.
    ///
    /// This is the concrete implementation of the previously-skeleton auto-reconnect helper.
    /// Ideal for long-running GUI or tray apps.
    ///
    /// Example:
    /// ```ignore
    /// let session = Arc::new(tokio::sync::Mutex::new(AirPlaySession::new(config)));
    /// // after a successful connect_to_device...
    /// AirPlaySession::start_basic_auto_reconnect(session.clone(), Duration::from_secs(5));
    /// ```
    pub fn start_basic_auto_reconnect(
        session: Arc<tokio::sync::Mutex<Self>>,
        check_interval: StdDuration,
    ) {
        tokio::spawn(async move {
            let mut backoff = StdDuration::from_secs(1);
            let max_backoff = StdDuration::from_secs(30);

            loop {
                tokio::time::sleep(check_interval).await;

                // Brief lock to snapshot state (never hold across network probe)
                let snapshot = {
                    let guard = session.lock().await;
                    let health = guard.health();
                    let underruns = guard.sender_stats().map(|(_, u)| u).unwrap_or(0);
                    let dev = guard.current_device().cloned();
                    (health.status, dev, underruns)
                };

                let (status, last_device, recent_underruns) = snapshot;

                let should_probe_or_reconnect = matches!(
                    status,
                    ConnectionStatus::Error(_) | ConnectionStatus::Disconnected
                ) || recent_underruns > 200; // heuristic: sustained underruns often mean link trouble

                if !should_probe_or_reconnect {
                    // Even if "Connected", do a cheap liveness probe occasionally.
                    // (We do the probe below only when we decide it might be needed.)
                }

                let mut needs_reconnect = should_probe_or_reconnect;

                if let Some(dev) = &last_device {
                    if let Some(addr) = dev.rtsp_addr() {
                        let reachable =
                            probe_rtsp_reachable(addr, StdDuration::from_millis(750)).await;
                        if !reachable {
                            tracing::warn!(
                                "Auto-reconnect: RTSP port {} unreachable for device '{}'",
                                addr,
                                dev.name
                            );
                            needs_reconnect = true;
                        }
                    }
                }

                if needs_reconnect {
                    if matches!(status, ConnectionStatus::Reconnecting) {
                        // Another task or manual call is already handling it.
                        continue;
                    }

                    tracing::info!("Auto-reconnect: attempting reconnect to last device...");

                    let result = {
                        let mut guard = session.lock().await;
                        guard.reconnect().await
                    };

                    match result {
                        Ok(()) => {
                            tracing::info!("Auto-reconnect succeeded.");
                            backoff = StdDuration::from_secs(1); // reset
                        }
                        Err(e) => {
                            tracing::warn!("Auto-reconnect attempt failed: {}", e);
                            // Light backoff (with a small fixed jitter using cheap hash of time)
                            let now_nanos = std::time::SystemTime::now()
                                .duration_since(std::time::UNIX_EPOCH)
                                .unwrap_or_default()
                                .subsec_nanos() as u64;
                            let jitter = (now_nanos % 400) as u64;
                            tokio::time::sleep(backoff + StdDuration::from_millis(jitter)).await;
                            backoff = std::cmp::min(backoff * 2, max_backoff);
                        }
                    }
                }
            }
        });

        tracing::info!(
            "Basic auto-reconnect monitor started (interval {:?}). Will probe RTSP port and watch health/underruns.",
            check_interval
        );
    }

    // === Connection Status & Health ===

    /// Returns whether the session currently has an active RTSP connection and sender.
    pub fn is_connected(&self) -> bool {
        self.rtsp.is_some() && self.sender.is_some()
    }

    /// Returns the current high-level connection status.
    pub fn status(&self) -> ConnectionStatus {
        self.status.clone()
    }

    /// Returns the last error, if any.
    pub fn last_error(&self) -> Option<&AirPlayError> {
        self.last_error.as_ref()
    }

    /// Returns a snapshot of the overall session health.
    ///
    /// `sender_stats` contains live counters for packets/underruns (other fields are
    /// only meaningful after shutdown). `capture_stats` provides real-time WASAPI
    /// frame/underrun counts + the actual negotiated format.
    pub fn health(&self) -> SessionHealth {
        let sender_stats = self.sender.as_ref().map(|s| SenderStats {
            packets_sent: s.packets_sent(),
            samples_consumed: 0, // live sample count not tracked separately (packets * 352 is a good proxy)
            underruns: s.underruns(),
            encode_errors: 0,
            current_buffer_level: 0,
        });

        let capture_stats = self.capture.as_ref().map(|c| c.stats());

        SessionHealth {
            status: self.status.clone(),
            last_error: self.last_error.clone(),
            sender_stats,
            capture_stats,
            rtsp_connected: self.rtsp.is_some(),
            capture_running: self.capture.as_ref().is_some_and(|capture| capture.is_running()),
            keepalive_ok: self.keepalive_ok(),
            connect_path: self.last_connect_path.clone(),
        }
    }

    // === Device Persistence ===

    /// Saves the last successfully connected device to a JSON file.
    pub fn save_last_device(&self, path: &std::path::Path) -> Result<()> {
        if let Some(device) = &self.last_device {
            crate::discovery::save_device(device, path)
        } else {
            anyhow::bail!("No device has been connected yet")
        }
    }

    /// Loads a previously saved device from disk.
    pub fn load_device(path: &std::path::Path) -> Result<AirPlayDevice> {
        crate::discovery::load_device(path)
    }

    /// Connects to a device previously saved with `save_last_device`.
    pub async fn connect_to_last_device(
        &mut self,
        path: &std::path::Path,
        capture_cfg: CaptureConfig,
    ) -> Result<()> {
        let device = Self::load_device(path)?;
        self.connect_to_device(&device, capture_cfg).await
    }

    // === Event Subscription ===

    /// Returns a `watch::Receiver` that can be used to react to session events (status changes, errors, volume, etc.).
    /// Perfect for GUI reactivity.
    pub fn subscribe(&self) -> watch::Receiver<SessionEvent> {
        self.event_rx.clone()
    }

    fn emit_event(&self, event: SessionEvent) {
        // We ignore send errors (no receivers).
        let _ = self.event_tx.send(event);
    }
}

/// Cheap async TCP probe used by the auto-reconnect monitor.
/// Same accessory identity as this process (mDNS `deviceid` / `pi`).
fn is_own_homecast_identity(device: &AirPlayDevice) -> bool {
    if !matches!(device.receiver_kind(), ReceiverKind::HomeCast) {
        return false;
    }
    let Ok(id) = AccessoryIdentity::load_or_create("") else {
        return false;
    };
    let ours = id.device_id_colon();
    let ours_hex = id.device_id_hex.to_ascii_lowercase();
    device
        .txt("deviceid")
        .into_iter()
        .chain(device.txt("pi"))
        .any(|v| {
            v.eq_ignore_ascii_case(&ours) || v.replace(':', "").eq_ignore_ascii_case(&ours_hex)
        })
}

/// Returns true only if a TCP connection to the RTSP port succeeds within the timeout.
async fn probe_rtsp_reachable(addr: SocketAddr, timeout_dur: StdDuration) -> bool {
    match timeout(timeout_dur, TcpStream::connect(addr)).await {
        Ok(Ok(_stream)) => true,
        _ => false,
    }
}

impl Drop for AirPlaySession {
    fn drop(&mut self) {
        // stop() already contains best-effort RTSP teardown logic
        let _ = self.stop();
    }
}

/// SETUP Phase 2 latencyMin/Max from render-delay profile (samples @ 44.1 kHz).
pub fn latency_bounds_for_render_delay(render_delay_ms: u64) -> (u32, u32) {
    match render_delay_ms {
        0..=80 => (4_410, 44_100),    // ~100 ms / ~1 s
        81..=160 => (6_615, 66_150),  // ~150 ms / ~1.5 s
        161..=240 => (8_820, 88_200), // ~200 ms
        _ => (11_025, 88_200),        // Stable / Wi‑Fi headroom (~250 ms floor)
    }
}

#[cfg(test)]
mod tests {
    use super::latency_bounds_for_render_delay;

    #[test]
    fn explicit_room_volume_and_mute_apply_to_classic_and_modern_sessions() {
        let mut session = super::AirPlaySession::new(super::SenderConfig::default());
        assert_eq!(session.start_volume(true), -20.0);
        for volume in [-24.0, -144.0] {
            session.set_preferred_volume_db(volume);
            assert_eq!(session.start_volume(true), volume);
            assert_eq!(session.start_volume(false), volume);
        }
    }

    #[test]
    fn latency_bounds_scale_with_profile() {
        let (lo_min, lo_max) = latency_bounds_for_render_delay(60);
        let (hi_min, hi_max) = latency_bounds_for_render_delay(280);
        assert!(lo_min < hi_min);
        assert!(lo_max <= hi_max);
        assert_eq!(lo_min, 4_410);
        assert_eq!(hi_min, 11_025);
    }
}
