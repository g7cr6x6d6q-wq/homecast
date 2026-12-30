//! Background Tokio worker: discovery, connect, disconnect, volume, health.

use std::sync::Arc;
use std::time::Duration;

use airplay_sender_core::{
    discover_airplay_devices_async, discover_airplay_devices_streaming, find_fairplay_helper,
    set_inbound_play_ahead_ms, AirPlayDevice, AirPlaySession, ReceiverConfig, ReceiverKind, ReceiverProfile,
    ReceiverSession, ReceiverStatus, SenderConfig,
};
use airplay_windows_capture::CaptureConfig;
use std::sync::Mutex;
use tokio::sync::mpsc;
use tracing::{error, info, warn};

use crate::media;
use crate::settings::{LatencyProfile, Settings};
use crate::toast;

/// Stable error codes for developer-mode UI (normal UI only shows "Error").
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorCode {
    None,
    NoDevices,
    Pairing,
    Setup,
    Network,
    Capture,
    Unknown,
}

impl ErrorCode {
    pub fn dev_label(self) -> &'static str {
        match self {
            Self::None => "",
            Self::NoDevices => "no devices found",
            Self::Pairing => "pairing failed",
            Self::Setup => "setup failed",
            Self::Network => "network error",
            Self::Capture => "capture error",
            Self::Unknown => "unknown error",
        }
    }

    pub fn from_message(msg: &str) -> Self {
        let m = msg.to_lowercase();
        if m.contains("pair") || m.contains("3939") || m.contains("hap") {
            Self::Pairing
        } else if m.contains("setup") || m.contains("record") || m.contains("rtsp") {
            Self::Setup
        } else if m.contains("capture") || m.contains("wasapi") || m.contains("device") {
            Self::Capture
        } else if m.contains("connect") || m.contains("timeout") || m.contains("network") {
            Self::Network
        } else {
            Self::Unknown
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AppStatus {
    Disconnected,
    Discovering,
    Connecting,
    Connected,
    Error,
}

#[derive(Debug, Clone)]
pub struct DeviceRow {
    /// Friendly name only (e.g. "XBOX") for normal UI.
    pub name: String,
    pub host: String,
    pub model: Option<String>,
    pub ip_display: String,
    pub kind_label: String,
    /// Short path hint (FairPlay / HAP / …) — dev mode.
    pub path_hint: String,
    pub port: u16,
    pub device: AirPlayDevice,
}

impl DeviceRow {
    pub fn key(&self) -> String {
        let host = self.host.trim_end_matches('.');
        format!(
            "{}:{}",
            if host.is_empty() { &self.ip_display } else { host }.to_ascii_lowercase(),
            self.port
        )
    }
}

fn unique_index(devices: &[DeviceRow], key: &str) -> Option<usize> {
    let mut matches = devices.iter().enumerate().filter(|(_, d)| d.key() == key);
    let (i, _) = matches.next()?;
    matches.next().is_none().then_some(i)
}

#[derive(Debug, Clone)]
pub struct UiSnapshot {
    pub selected_label: Option<String>,
    pub capture_ready: bool,
    pub scanning: bool,
    pub target: Option<DeviceRow>,
    pub volume_db: f32,
    pub latency: LatencyProfile,
    pub status: AppStatus,
    pub error_code: ErrorCode,
    pub error_detail: String,
    pub devices: Arc<Vec<DeviceRow>>,
    pub selected: Option<usize>,
    pub connected_name: Option<String>,
    /// Identity of the live stream target (for connect-to-switch).
    pub connected_ip: Option<String>,
    pub connected_port: Option<u16>,
    pub packets: u64,
    pub underruns: u64,
    pub control_pkts: u64,
    pub connect_path: Option<String>,
    pub render_delay_ms: u64,
    pub packets_per_sec: f32,
    pub reconnecting: bool,
    /// Now-playing from Windows SMTC (when available).
    pub now_playing_title: Option<String>,
    pub now_playing_artist: Option<String>,
    /// JPEG cover art for the UI hero (from SMTC).
    pub now_playing_art: Option<Arc<[u8]>>,
    pub media_playing: bool,
    pub media_controls: media::MediaControls,
    /// R0 receiver: advertising as a classic RAOP speaker.
    pub receive_running: bool,
    pub receive_advertising: bool,
    pub receive_name: String,
    pub receive_port: u16,
    pub receive_airplay_port: u16,
    pub receive_session_active: bool,
    pub receive_rtp_packets: u64,
    pub receive_last_client: Option<String>,
    pub receive_last_event: String,
    pub receive_hap_paired: bool,
    pub receive_setup_pin: String,
}

impl Default for UiSnapshot {
    fn default() -> Self {
        Self {
            selected_label: None,
            capture_ready: true,
            scanning: false,
            target: None,
            volume_db: -12.0,
            latency: LatencyProfile::Normal,
            status: AppStatus::Disconnected,
            error_code: ErrorCode::None,
            error_detail: String::new(),
            devices: Arc::default(),
            selected: None,
            connected_name: None,
            connected_ip: None,
            connected_port: None,
            packets: 0,
            underruns: 0,
            control_pkts: 0,
            connect_path: None,
            render_delay_ms: 120,
            packets_per_sec: 0.0,
            reconnecting: false,
            now_playing_title: None,
            now_playing_artist: None,
            now_playing_art: None,
            media_playing: false,
            media_controls: media::MediaControls::default(),
            receive_running: false,
            receive_advertising: false,
            receive_name: String::new(),
            receive_port: 5000,
            receive_airplay_port: 7000,
            receive_session_active: false,
            receive_rtp_packets: 0,
            receive_last_client: None,
            receive_last_event: String::new(),
            receive_hap_paired: false,
            receive_setup_pin: "3939".into(),
        }
    }
}

pub enum Command {
    Discover,
    Select(String),
    Connect(String),
    Disconnect,
    SpeakerPreferences(std::collections::BTreeMap<String, crate::settings::Speaker>),
    SetVolumeDb(f32),
    SetMuted(bool),
    SetLatency(LatencyProfile),
    SetReceiverProfile(ReceiverProfile),
    /// Transport control for the current Windows media session (play/pause/next/prev).
    MediaControl(media::MediaCommand),
    /// Apply settings fields that affect the live session.
    ApplySettings(Settings),
    /// Start / stop classic RAOP receiver (R0).
    SetReceiveEnabled(bool, String),
    Shutdown(std::sync::mpsc::Sender<()>),
}

struct Worker {
    scanning: bool,
    speakers: std::collections::BTreeMap<String, crate::settings::Speaker>,
    session: AirPlaySession,
    devices: Arc<Vec<DeviceRow>>,
    selected: Option<usize>,
    status: AppStatus,
    error_code: ErrorCode,
    error_detail: String,
    connected_name: Option<String>,
    volume_db: f32,
    muted: bool,
    latency: LatencyProfile,
    receiver_profile: ReceiverProfile,
    auto_reconnect: bool,
    /// User intentionally connected — allow health-driven reconnect.
    user_wants_connected: bool,
    reconnect_attempts: u32,
    next_reconnect_at: Option<std::time::Instant>,
    connection_health: ConnectionHealth,
    recovery_started_at: Option<std::time::Instant>,
    last_pkt_sample: u64,
    pkt_rate_ema: f32,
    /// Last SMTC fingerprint we pushed to the receiver.
    last_media_fp: String,
    now_playing_title: Option<String>,
    now_playing_artist: Option<String>,
    now_playing_art: Option<Arc<[u8]>>,
    media_playing: bool,
    media_controls: media::MediaControls,
    media_tick: u32,
    connected_ip: Option<String>,
    connected_port: Option<u16>,
    /// Reverse DACP so Xbox play/pause/next/prev reach Windows SMTC.
    dacp: Option<media::DacpServer>,
    /// Classic RAOP speaker (R0 receiver).
    receiver: Option<ReceiverSession>,
    receive_status: ReceiverStatus,
    receive_name: String,
    receive_port: u16,
    airplay_password: String,
    capture_device: String,
    capture_application: Option<String>,
    capture_application_pid: Option<u32>,
    snapshot_tx: Arc<Mutex<UiSnapshot>>,
}

/// Track health within one connection, never across time spent reconnecting.
struct ConnectionHealth {
    last_wall: std::time::SystemTime,
    last_packets: u64,
    stall_ticks: u32,
}

struct HealthSample {
    gap: Duration,
    packets_advanced: bool,
    stalled_ticks: u32,
}

impl ConnectionHealth {
    fn new(now: std::time::SystemTime, packets: u64) -> Self {
        Self {
            last_wall: now,
            last_packets: packets,
            stall_ticks: 0,
        }
    }

    fn sample(&mut self, now: std::time::SystemTime, packets: u64) -> HealthSample {
        let gap = now.duration_since(self.last_wall).unwrap_or_default();
        self.last_wall = now;
        let packets_advanced = packets > self.last_packets;
        self.stall_ticks = if packets_advanced {
            0
        } else {
            self.stall_ticks.saturating_add(1)
        };
        self.last_packets = packets;
        HealthSample {
            gap,
            packets_advanced,
            stalled_ticks: self.stall_ticks,
        }
    }
}

impl HealthSample {
    fn stalled_after_gap(&self) -> bool {
        self.gap >= Duration::from_secs(8) && !self.packets_advanced
    }

    fn needs_recovery(&self, retrying: bool, transport_live: bool) -> bool {
        retrying || !transport_live || self.stalled_ticks >= 4 || self.stalled_after_gap()
    }
}

pub(crate) fn device_row(d: AirPlayDevice) -> DeviceRow {
    let ip = d.best_ip().map(|ip| ip.to_string()).unwrap_or_else(|| "—".into());
    let kind = d.receiver_kind();
    let path_hint = match kind {
        ReceiverKind::HomePod => "HAP".into(),
        ReceiverKind::AirServer => "FairPlay".into(),
        ReceiverKind::AppleTv => "Apple TV".into(),
        ReceiverKind::HomeCast => "HAP".into(),
        ReceiverKind::Generic => "AirPlay".into(),
    };
    DeviceRow {
        // Friendly name only — port/IP are for developer mode.
        name: d.name.clone(),
        host: d.host.clone(),
        model: d.model.clone(),
        ip_display: ip,
        kind_label: kind.label().to_string(),
        path_hint,
        port: d.port,
        device: d,
    }
}

impl Worker {
    fn publish(&self) {
        let live = self.session.live_sender_stats();
        let packets = live.map(|s| s.packets_sent).unwrap_or(0);
        let underruns = live.map(|s| s.underruns).unwrap_or(0);
        let control_pkts = live.map(|s| s.control_pkts_recv).unwrap_or(0);
        let rs = &self.receive_status;
        let snap = UiSnapshot {
            selected_label: self
                .selected
                .and_then(|i| self.devices.get(i))
                .and_then(|row| self.speakers.get(&row.key()))
                .map(|p| p.alias.trim())
                .filter(|s| !s.is_empty())
                .map(str::to_owned),
            capture_ready: self.capture_application.as_ref().is_none_or(|s| !s.is_empty()),
            scanning: self.scanning,
            target: self
                .session
                .current_device()
                .filter(|_| self.status == AppStatus::Connected)
                .cloned()
                .map(device_row),
            volume_db: self.volume_db,
            latency: self.latency,
            status: self.status,
            error_code: self.error_code,
            error_detail: self.error_detail.clone(),
            devices: self.devices.clone(),
            selected: self.selected,
            connected_name: self.connected_name.clone(),
            connected_ip: self.connected_ip.clone(),
            connected_port: self.connected_port,
            packets,
            underruns,
            control_pkts,
            connect_path: self.session.connect_path().map(|s| s.to_string()),
            render_delay_ms: self
                .latency
                .render_delay_ms()
                .max(self.latency.classic_sync_latency_ms() as u64),
            packets_per_sec: self.pkt_rate_ema,
            reconnecting: self.status == AppStatus::Connecting && self.reconnect_attempts > 0,
            now_playing_title: self.now_playing_title.clone(),
            now_playing_artist: self.now_playing_artist.clone(),
            now_playing_art: self.now_playing_art.clone(),
            media_playing: self.media_playing,
            media_controls: self.media_controls,
            receive_running: rs.running,
            receive_advertising: rs.advertising,
            receive_name: if rs.name.is_empty() {
                self.receive_name.clone()
            } else {
                rs.name.clone()
            },
            receive_port: if rs.port == 0 { self.receive_port } else { rs.port },
            receive_airplay_port: rs.airplay_port,
            receive_session_active: rs.session_active,
            receive_rtp_packets: rs.rtp_packets,
            receive_last_client: rs.last_client.clone(),
            receive_last_event: rs.last_event.clone(),
            receive_hap_paired: rs.hap_paired,
            receive_setup_pin: if rs.setup_pin.is_empty() {
                "3939".into()
            } else {
                rs.setup_pin.clone()
            },
        };
        if let Ok(mut g) = self.snapshot_tx.lock() {
            *g = snap;
        }
    }

    async fn refresh_receive_status(&mut self) {
        if let Some(ref rx) = self.receiver {
            self.receive_status = rx.status().await;
        } else {
            self.receive_status = ReceiverStatus {
                running: false,
                advertising: false,
                name: self.receive_name.clone(),
                service_instance: String::new(),
                port: self.receive_port,
                airplay_port: 7000,
                session_active: false,
                last_client: None,
                last_event: String::new(),
                rtp_packets: 0,
                has_aes: false,
                hap_paired: false,
                setup_pin: "3939".into(),
            };
        }
    }

    async fn start_receiver(&mut self) {
        if self.receiver.as_ref().map(|r| r.is_running()).unwrap_or(false) {
            return;
        }
        let cfg = ReceiverConfig {
            name: self.receive_name.clone(),
            port: self.receive_port,
            airplay_port: 7000,
            ..ReceiverConfig::default()
        };
        let mut rx = ReceiverSession::new(cfg);
        match rx.start().await {
            Ok(()) => {
                info!(
                    "HomeCast receiver advertising as '{}' on :{}",
                    self.receive_name, self.receive_port
                );
                self.receiver = Some(rx);
                self.refresh_receive_status().await;
                self.publish();
            }
            Err(e) => {
                error!("Failed to start receiver: {e:#}");
                self.receive_status.last_event = format!("start failed: {e}");
                self.publish();
            }
        }
    }

    async fn stop_receiver(&mut self) {
        if let Some(mut rx) = self.receiver.take() {
            rx.stop().await;
        }
        self.refresh_receive_status().await;
        self.publish();
    }

    fn set_error(&mut self, code: ErrorCode, detail: impl Into<String>) {
        self.status = AppStatus::Error;
        self.error_code = code;
        self.error_detail = detail.into();
        self.publish();
    }

    fn clear_error(&mut self) {
        self.error_code = ErrorCode::None;
        self.error_detail.clear();
    }

    async fn discover(&mut self) {
        let (scan, _) = self.begin_discovery();
        let result = scan
            .await
            .unwrap_or_else(|e| Err(anyhow::anyhow!("discovery task: {e}")));
        self.apply_discovery(result);
    }

    /// Publish "Discovering" and start the mDNS scan without blocking the worker.
    /// Endpoints are also streamed on the returned receiver as they resolve.
    fn begin_discovery(&mut self) -> (DiscoveryScan, mpsc::UnboundedReceiver<AirPlayDevice>) {
        self.scanning = true;
        if self.status != AppStatus::Connected {
            self.status = AppStatus::Discovering;
        }
        self.clear_error();
        self.publish();
        let (found_tx, found_rx) = mpsc::unbounded_channel();
        let scan = tokio::spawn(discover_airplay_devices_streaming(Duration::from_secs(4), found_tx));
        (scan, found_rx)
    }

    fn apply_discovery(&mut self, result: anyhow::Result<Vec<AirPlayDevice>>) {
        self.scanning = false;
        let live = self.session.is_connected();
        if live && result.as_ref().map_or(true, |rows| rows.is_empty()) {
            self.publish();
            return;
        }
        match result {
            Ok(list) => {
                let previous = self.selected.and_then(|i| self.devices.get(i)).map(DeviceRow::key);
                let mut rows: Vec<_> = list.into_iter().map(device_row).collect();
                if live {
                    if let Some(target) = self.session.current_device().cloned().map(device_row) {
                        if !rows.iter().any(|d| d.key() == target.key()) {
                            rows.push(target);
                        }
                    }
                }
                self.devices = Arc::new(rows);
                if self.devices.is_empty() {
                    self.selected = None;
                    self.set_error(ErrorCode::NoDevices, "No AirPlay devices on the network");
                    return;
                }
                self.selected = match previous {
                    Some(key) => unique_index(&self.devices, &key),
                    None if !live => Some(0),
                    None => None,
                };
                self.status = if self.session.is_connected() {
                    AppStatus::Connected
                } else if self.status != AppStatus::Error {
                    AppStatus::Disconnected
                } else {
                    self.status
                };
                self.publish();
            }
            Err(e) => {
                self.set_error(ErrorCode::Network, e.to_string());
            }
        }
    }

    async fn connect_selected(&mut self) {
        let Some(idx) = self.selected else {
            self.set_error(ErrorCode::NoDevices, "No device selected");
            return;
        };
        let Some(row) = self.devices.get(idx).cloned() else {
            self.set_error(ErrorCode::NoDevices, "Invalid device selection");
            return;
        };

        self.user_wants_connected = true;
        self.reconnect_attempts = 0;
        self.next_reconnect_at = None;
        self.connection_health = ConnectionHealth::new(std::time::SystemTime::now(), 0);
        self.recovery_started_at = None;
        self.status = AppStatus::Connecting;
        self.clear_error();
        self.publish();

        // Tear down any existing session first (clean multi-device switch).
        let _ = self.session.stop();

        // Lab env vars from airserver_fairplay_test must not leak into product connects.
        for key in [
            "AIRPLAY_RAOP_CRYPTO",
            "AIRPLAY_KNOWN_GOOD_ALAC",
            "AIRPLAY_RTP_DUMP",
            "AIRPLAY_SYNC_LATENCY",
        ] {
            // SAFETY: single-threaded connect path; no concurrent env reads in child yet.
            std::env::remove_var(key);
        }

        // Resolve effective profile. AirServer *must* use FairPlay RAOP for audio
        // (HAP+ChaCha connects but is silent). HomePod must use HAP. Compatible
        // keeps the legacy ladder. Never let a forced HomePod mode break Xbox.
        if let Some(source) = &self.capture_application {
            if let Err(error) =
                airplay_windows_capture::applications::validate_application(source, self.capture_application_pid)
            {
                self.user_wants_connected = false;
                self.set_error(ErrorCode::Capture, &format!("Audio source: {error:#}"));
                return;
            }
        }
        let kind = row.device.receiver_kind();
        if row.device.is_this_homecast_instance() {
            self.user_wants_connected = false;
            self.set_error(
                ErrorCode::Setup,
                "HomeCast cannot send to itself. On another PC run HomeCast and \
                 choose this speaker, or AirPlay here from an iPhone.",
            );
            return;
        }
        let profile = match (self.receiver_profile, kind) {
            (ReceiverProfile::Compatible, _) => ReceiverProfile::Compatible,
            (_, ReceiverKind::AirServer) => {
                if !matches!(
                    self.receiver_profile,
                    ReceiverProfile::AirServerFairPlay | ReceiverProfile::Auto
                ) {
                    warn!(
                        "Receiver mode {:?} ignored for AirServer '{}' — using FairPlay RAOP \
                         (HAP path is silent on Xbox)",
                        self.receiver_profile.label(),
                        row.name
                    );
                }
                ReceiverProfile::AirServerFairPlay
            }
            (_, ReceiverKind::HomePod) => {
                if matches!(self.receiver_profile, ReceiverProfile::AirServerFairPlay) {
                    warn!("Receiver mode AirServer ignored for HomePod '{}' — using HAP", row.name);
                }
                ReceiverProfile::HomePod
            }
            (ReceiverProfile::Auto, _) => ReceiverProfile::Auto,
            (p, _) => p,
        };

        let needs_fairplay =
            matches!(kind, ReceiverKind::AirServer) && !matches!(profile, ReceiverProfile::HomePod);
        if needs_fairplay {
            match find_fairplay_helper() {
                Some(p) => info!("FairPlay helper: {}", p.display()),
                None => {
                    self.user_wants_connected = false;
                    self.set_error(
                        ErrorCode::Setup,
                        "fairplay_sap.exe not found. Place it next to HomeCast.exe \
                         (or under target/release/). Required for Xbox / AirServer audio.",
                    );
                    return;
                }
            }
        }

        let previous = (self.volume_db, self.latency);
        (self.volume_db, self.latency) = room_audio(self.speakers.get(&row.key()), previous);
        let vol = if self.muted { -144.0 } else { self.volume_db };
        self.session.set_preferred_volume_db(vol);
        self.session.set_render_delay_ms(self.latency.render_delay_ms());
        // Main Xbox/AirServer delay knob (PT=84 lag). Was fixed ~1.75 s (iPhone).
        self.session
            .set_classic_sync_latency_samples(self.latency.classic_sync_latency_samples());
        info!(
            "Latency profile={:?} classic_sync≈{} ms render_delay={} ms",
            self.latency,
            self.latency.classic_sync_latency_ms(),
            self.latency.render_delay_ms()
        );
        let pw = self.airplay_password.trim();
        self.session
            .set_airplay_password(if pw.is_empty() { None } else { Some(pw.to_string()) });
        self.session.set_target_device(row.device.clone());
        self.session.set_send_preamble(true);
        self.session.set_receiver_profile(profile);
        info!(
            "Connect '{}' kind={:?} profile={} (ui={})",
            row.name,
            kind,
            profile.label(),
            self.receiver_profile.label()
        );

        match self.session.connect_to_device(&row.device, self.capture_config()).await {
            Ok(()) => {
                info!("Connected to {} via {}", row.name, profile.label());
                static FIRST_CONNECT: std::sync::Once = std::sync::Once::new();
                FIRST_CONNECT.call_once(|| {
                    info!("Startup: first connection at {} ms", crate::ms_since_launch());
                });
                self.status = AppStatus::Connected;
                let pref = self.speakers.entry(row.key()).or_default();
                pref.name.clone_from(&row.name);
                pref.volume_db = Some(self.volume_db);
                pref.latency = Some(self.latency);
                self.connected_name = Some(row.name.clone());
                self.connected_ip = Some(row.ip_display.clone());
                self.connected_port = Some(row.port);
                self.reconnect_attempts = 0;
                self.next_reconnect_at = None;
                self.last_media_fp.clear();
                self.now_playing_title = None;
                self.now_playing_artist = None;
                self.now_playing_art = None;
                self.media_tick = 0;
                self.clear_error();
                toast::show_connected(&row.name);
                // Reverse DACP for Xbox AirServer media buttons.
                self.start_dacp_if_possible().await;
                // Push whatever Windows is playing right now (title + art).
                self.push_now_playing_if_changed().await;
                self.reset_connection_health();
                self.publish();
            }
            Err(e) => {
                (self.volume_db, self.latency) = previous;
                error!("Connect failed: {e}");
                let mut msg = e.to_string();
                if msg.contains("FairPlay") || msg.contains("fairplay") || msg.contains("fp-setup") {
                    msg.push_str(" — Ensure fairplay_sap.exe is next to HomeCast.exe and AirServer is running.");
                }
                self.connected_name = None;
                self.connected_ip = None;
                self.connected_port = None;
                self.user_wants_connected = false;
                self.set_error(ErrorCode::from_message(&msg), msg);
            }
        }
    }

    async fn disconnect(&mut self) {
        let name = self.connected_name.clone();
        self.user_wants_connected = false;
        self.reconnect_attempts = 0;
        self.next_reconnect_at = None;
        self.connection_health = ConnectionHealth::new(std::time::SystemTime::now(), 0);
        self.recovery_started_at = None;
        self.last_media_fp.clear();
        self.now_playing_title = None;
        self.now_playing_artist = None;
        self.now_playing_art = None;
        self.media_playing = false;
        self.media_controls = media::MediaControls::default();
        if let Some(dacp) = self.dacp.take() {
            dacp.stop();
        }
        let _ = self.session.stop();
        self.status = AppStatus::Disconnected;
        self.connected_name = None;
        self.connected_ip = None;
        self.connected_port = None;
        self.clear_error();
        self.publish();
        if let Some(n) = name {
            toast::show_disconnected(&n);
        }
        info!("Disconnected");
    }

    fn capture_config(&self) -> CaptureConfig {
        let mut cfg = CaptureConfig::default();
        cfg.process_executable = self.capture_application.clone();
        cfg.process_id = self.capture_application_pid;
        let name = self.capture_device.trim();
        if !name.is_empty() {
            cfg.preferred_device_name = Some(name.to_string());
        }
        cfg
    }

    async fn start_dacp_if_possible(&mut self) {
        if let Some(old) = self.dacp.take() {
            old.stop();
        }
        // Reverse DACP currently uses global media commands. In app mode only the
        // explicitly selected SMTC session may be controlled from HomeCast.
        if self.capture_application.is_some() {
            return;
        }
        let Some((active_remote, _dacp_id)) = self.session.remote_control_tokens().await else {
            warn!("No Active-Remote token — Xbox media buttons unavailable");
            return;
        };
        match media::DacpServer::start(&active_remote) {
            Ok(s) => {
                self.dacp = Some(s);
            }
            Err(e) => warn!("DACP reverse control failed to start: {e}"),
        }
    }

    /// Poll Windows SMTC and push title/artwork to AirServer when it changes.
    async fn push_now_playing_if_changed(&mut self) {
        // SMTC COM is sync; don't block the async runtime long.
        let source = self.capture_application.clone();
        let np = match tokio::task::spawn_blocking(move || media::poll_now_playing_for(source.as_deref())).await {
            Ok(v) => v,
            Err(_) => None,
        };
        let Some(np) = np else {
            self.media_playing = false;
            self.media_controls = media::MediaControls::default();
            self.now_playing_title = None;
            self.now_playing_artist = None;
            self.now_playing_art = None;
            self.last_media_fp.clear();
            self.publish();
            return;
        };
        self.media_playing = np.playing;
        self.media_controls = np.controls;
        let fp = np.fingerprint();
        if fp == self.last_media_fp {
            self.publish();
            return;
        }
        self.last_media_fp = fp;
        self.now_playing_title = Some(np.title.clone());
        self.now_playing_artist = if np.artist.is_empty() {
            None
        } else {
            Some(np.artist.clone())
        };
        self.now_playing_art = np.artwork_jpeg.clone().map(Arc::from);

        let title = if np.title.is_empty() {
            "System Audio".to_string()
        } else {
            np.title.clone()
        };
        let artist = if np.artist.is_empty() {
            "HomeCast".to_string()
        } else {
            np.artist.clone()
        };
        let album = if np.album.is_empty() {
            "Windows".to_string()
        } else {
            np.album.clone()
        };

        // Artwork is always JPEG after conversion (PNG/WebP from Brave etc.).
        let art = np.artwork_jpeg.as_deref();

        info!(
            "Now playing → receiver: \"{}\" — \"{}\" (art={} B)",
            artist,
            title,
            art.map(|a| a.len()).unwrap_or(0)
        );
        self.session.update_now_playing(&title, &artist, &album, art).await;
    }

    fn reset_connection_health(&mut self) {
        let packets = self.session.live_sender_stats().map(|s| s.packets_sent).unwrap_or(0);
        self.connection_health = ConnectionHealth::new(std::time::SystemTime::now(), packets);
        self.last_pkt_sample = packets;
        self.pkt_rate_ema = 0.0;
        self.recovery_started_at = None;
    }

    /// Detect failed transport before optional metadata work, then retry recovery.
    async fn health_tick(&mut self) {
        let now = std::time::SystemTime::now();
        let live_stats = self.session.live_sender_stats();
        let packets = live_stats.map(|s| s.packets_sent).unwrap_or(0);
        let health = self.connection_health.sample(now, packets);
        if let Some(stats) = self.session.live_sender_stats() {
            let delta = stats.packets_sent.saturating_sub(self.last_pkt_sample);
            self.last_pkt_sample = stats.packets_sent;
            let rate = delta as f32 / 2.0;
            self.pkt_rate_ema = if self.pkt_rate_ema <= 0.0 {
                rate
            } else {
                self.pkt_rate_ema * 0.6 + rate * 0.4
            };
        }
        if !self.user_wants_connected || !recovery_can_run(self.status, self.reconnect_attempts) {
            return;
        }
        let retrying = self.status == AppStatus::Connecting;
        let transport_live = self.session.is_transport_live();
        if !transport_live {
            if let Some(source) = &self.capture_application {
                if let Err(error) = airplay_windows_capture::applications::validate_application(
                    source,
                    self.capture_application_pid,
                ) {
                    self.session.stop();
                    self.user_wants_connected = false;
                    self.now_playing_title = None;
                    self.now_playing_artist = None;
                    self.now_playing_art = None;
                    self.media_controls = media::MediaControls::default();
                    self.set_error(ErrorCode::Capture, &format!("Audio source: {error:#}"));
                    return;
                }
            }
        }
        let needs_recovery = health.needs_recovery(retrying, transport_live);
        if !needs_recovery {
            self.media_tick = self.media_tick.wrapping_add(1);
            if self.media_tick % 2 == 0 {
                self.push_now_playing_if_changed().await;
            }
            self.publish();
            return;
        }
        if !retrying {
            self.recovery_started_at.get_or_insert_with(std::time::Instant::now);
            let keepalive_ok = self.session.keepalive_ok();
            let reason = if !keepalive_ok {
                "keepalive_failed"
            } else if !transport_live {
                "transport_unavailable"
            } else if health.stalled_after_gap() {
                "sender_stalled_after_health_gap"
            } else {
                "sender_stalled"
            };
            warn!(
                reason,
                transport_live,
                keepalive_ok,
                session_connected = self.session.is_connected(),
                packets,
                packets_advanced = health.packets_advanced,
                health_gap_ms = health.gap.as_millis() as u64,
                stalled_ticks = health.stalled_ticks,
                underruns = live_stats.map(|s| s.underruns).unwrap_or(0),
                control_packets = live_stats.map(|s| s.control_pkts_recv).unwrap_or(0),
                "Health: session lost"
            );
        }
        if !self.auto_reconnect {
            self.session.stop();
            self.user_wants_connected = false;
            self.set_error(
                ErrorCode::Network,
                "Connection lost. Auto-reconnect is off; click Connect to retry.",
            );
            return;
        }
        if self
            .next_reconnect_at
            .is_some_and(|deadline| std::time::Instant::now() < deadline)
        {
            return;
        }
        self.recover_connection().await;
    }

    async fn recover_connection(&mut self) {
        const MAX_RECONNECT: u32 = 5;
        let attempt_started = std::time::Instant::now();
        self.reconnect_attempts += 1;
        let attempt = self.reconnect_attempts;
        self.status = AppStatus::Connecting;
        self.publish();
        warn!("Auto-reconnect attempt {attempt}/{MAX_RECONNECT}: refreshing receiver address");
        let previous = self.session.current_device().cloned();
        self.session.stop();
        if let Some(old) = self.dacp.take() {
            old.stop();
        }
        let Some(previous) = previous else {
            self.user_wants_connected = false;
            self.set_error(
                ErrorCode::Network,
                "Connection lost without a saved receiver. Choose a speaker and Connect.",
            );
            return;
        };
        // Refresh mDNS without selecting some other speaker if the original is absent.
        let mut target = previous.clone();
        let discovery_started = std::time::Instant::now();
        match discover_airplay_devices_async(Duration::from_secs(4)).await {
            Ok(devices) => {
                self.devices = Arc::new(devices.into_iter().map(device_row).collect());
                self.selected = recovery_device_index(&self.devices, &previous);
                if let Some(index) = self.selected {
                    target = self.devices[index].device.clone();
                }
            }
            Err(error) => warn!("Recovery discovery failed; retrying previous receiver: {error}"),
        }
        let discovery_ms = discovery_started.elapsed().as_millis() as u64;
        let connect_started = std::time::Instant::now();
        match self.session.connect_to_device(&target, self.capture_config()).await {
            Ok(()) => {
                info!(
                    attempt,
                    discovery_ms,
                    connect_ms = connect_started.elapsed().as_millis() as u64,
                    attempt_ms = attempt_started.elapsed().as_millis() as u64,
                    outage_ms = self.recovery_started_at.map(|t| t.elapsed().as_millis() as u64),
                    "Auto-reconnect succeeded: {} at {:?}:{}",
                    target.name,
                    target.best_ip(),
                    target.port
                );
                self.status = AppStatus::Connected;
                self.connected_name = Some(target.name.clone());
                self.connected_ip = target.best_ip().map(|ip| ip.to_string());
                self.connected_port = Some(target.port);
                self.reconnect_attempts = 0;
                self.next_reconnect_at = None;
                self.last_media_fp.clear();
                self.clear_error();
                self.publish();
                self.start_dacp_if_possible().await;
                self.reset_connection_health();
            }
            Err(error) => {
                warn!(
                    attempt,
                    discovery_ms,
                    connect_ms = connect_started.elapsed().as_millis() as u64,
                    attempt_ms = attempt_started.elapsed().as_millis() as u64,
                    outage_ms = self.recovery_started_at.map(|t| t.elapsed().as_millis() as u64),
                    "Auto-reconnect attempt {attempt} failed: {error:#}"
                );
                if attempt >= MAX_RECONNECT {
                    self.user_wants_connected = false;
                    self.set_error(ErrorCode::Network, format!("Connection lost after {MAX_RECONNECT} recovery attempts: {error}. Click Connect to retry."));
                } else {
                    // Do not sleep inside the worker: Stop remains responsive during backoff.
                    self.next_reconnect_at =
                        Some(std::time::Instant::now() + Duration::from_secs(2 * attempt as u64));
                    self.status = AppStatus::Connecting;
                    self.publish();
                }
            }
        }
    }

    async fn apply_volume(&mut self) {
        let db = if self.muted { -144.0 } else { self.volume_db };
        self.session.set_preferred_volume_db(db);
        if !self.session.is_connected() {
            return;
        }
        if let Err(e) = self.session.set_volume(db).await {
            warn!("set_volume failed: {e}");
        }
    }

    async fn auto_connect(&mut self, settings: &Settings) {
        if !wants_auto_connect(settings) {
            return;
        }

        if self.devices.is_empty() {
            self.discover().await;
        }

        let idx = saved_index(settings, &self.devices);
        if let Some(idx) = idx {
            self.auto_connect_to(idx, settings).await;
        } else {
            warn!("Auto-connect: last device not found on network");
        }
    }

    async fn auto_connect_to(&mut self, idx: usize, settings: &Settings) {
        self.selected = Some(idx);
        info!(
            "Auto-connect to '{}' (ip={:?} port={:?})",
            self.devices[idx].name, settings.last_device_ip, settings.last_device_port
        );
        self.connect_selected().await;
    }
}

fn room_audio(pref: Option<&crate::settings::Speaker>, current: (f32, LatencyProfile)) -> (f32, LatencyProfile) {
    let volume = pref.and_then(|p| p.volume_db).unwrap_or(current.0).clamp(-144.0, 0.0);
    let latency = pref.and_then(|p| p.latency).unwrap_or(current.1);
    (volume, latency)
}

#[test]
fn switching_back_restores_volume_and_latency() {
    let bedroom = crate::settings::Speaker {
        volume_db: Some(-12.0),
        latency: Some(LatencyProfile::Stable),
        ..Default::default()
    };
    let kitchen = crate::settings::Speaker {
        volume_db: Some(-18.0),
        latency: Some(LatencyProfile::Low),
        ..Default::default()
    };
    let a = room_audio(Some(&bedroom), (0.0, LatencyProfile::Normal));
    let b = room_audio(Some(&kitchen), a);
    assert_eq!(b, (-18.0, LatencyProfile::Low));
    assert_eq!(room_audio(Some(&bedroom), b), (-12.0, LatencyProfile::Stable));
    assert_eq!(room_audio(None, b), b);
}

fn wants_auto_connect(settings: &Settings) -> bool {
    settings.auto_connect
        && (settings.last_device_name.is_some()
            || settings.last_device_host.is_some()
            || settings.last_device_ip.is_some())
}

/// The exact endpoint (IP and port) HomeCast last streamed to. Only this is
/// safe to connect before the scan finishes: host/name matches may still be
/// replaced by a better endpoint for the same receiver once results merge.
fn is_saved_endpoint(settings: &Settings, row: &DeviceRow) -> bool {
    settings.last_device_host.as_ref().is_none_or(|host| host == &row.host)
        && settings.last_device_name.as_ref().is_none_or(|name| name == &row.name)
        && matches!(
            (settings.last_device_ip.as_deref(), settings.last_device_port),
            (Some(ip), Some(port)) if row.ip_display == ip && row.port == port
        )
}

fn saved_index(s: &Settings, rows: &[DeviceRow]) -> Option<usize> {
    let mut matches = rows.iter().enumerate().filter(|(_, row)| {
        s.last_device_name.as_ref().is_none_or(|name| name == &row.name)
            && s.last_device_port.is_none_or(|port| port == row.port)
            && match s.last_device_host.as_deref().filter(|h| !h.is_empty()) {
                Some(host) => host == row.host,
                None => s
                    .last_device_ip
                    .as_ref()
                    .map_or(s.last_device_name.is_some(), |ip| ip == &row.ip_display),
            }
    });
    let (i, _) = matches.next()?;
    matches.next().is_none().then_some(i)
}

type DiscoveryScan = tokio::task::JoinHandle<anyhow::Result<Vec<AirPlayDevice>>>;

fn recovery_can_run(status: AppStatus, attempts: u32) -> bool {
    status == AppStatus::Connected || (status == AppStatus::Connecting && attempts > 0)
}

#[cfg(test)]
mod recovery_tests {
    use super::*;

    #[test]
    fn slow_successful_reconnect_does_not_disconnect_its_new_sender() {
        let before = std::time::SystemTime::UNIX_EPOCH + Duration::from_secs(100);
        let completed = before + Duration::from_secs(37);
        let mut health = ConnectionHealth::new(before, 188_980);
        // The old connection's baseline would mistake a long recovery for resume.
        assert!(health.sample(completed, 2).needs_recovery(false, true));
        // Both initial connect and automatic recovery install this new baseline.
        health = ConnectionHealth::new(completed, 2);
        let next = health.sample(completed + Duration::from_millis(1), 2);
        assert!(!next.needs_recovery(false, true));
        assert_eq!(next.stalled_ticks, 1);
        assert!(!health
            .sample(completed + Duration::from_secs(2), 252)
            .needs_recovery(false, true));
    }

    #[test]
    fn delayed_health_poll_preserves_a_live_advancing_sender() {
        let now = std::time::SystemTime::UNIX_EPOCH;
        let mut health = ConnectionHealth::new(now, 100);
        let sample = health.sample(now + Duration::from_secs(20), 2600);
        assert!(!sample.needs_recovery(false, true));
        // Actual loss of the control/capture transport still requires recovery.
        assert!(sample.needs_recovery(false, false));
        assert!(sample.needs_recovery(true, true));
    }

    #[test]
    fn health_still_detects_stalls_and_resume_without_packet_progress() {
        let now = std::time::SystemTime::UNIX_EPOCH;
        let mut health = ConnectionHealth::new(now, 100);
        for tick in 1..=4 {
            let sample = health.sample(now + Duration::from_secs(tick * 2), 100);
            assert_eq!(sample.needs_recovery(false, true), tick == 4);
        }
        let mut health = ConnectionHealth::new(now, 100);
        assert!(health
            .sample(now + Duration::from_secs(30), 100)
            .needs_recovery(false, true));
    }

    #[test]
    fn backwards_wall_clock_does_not_disconnect_a_live_sender() {
        let now = std::time::SystemTime::UNIX_EPOCH + Duration::from_secs(100);
        let mut health = ConnectionHealth::new(now, 100);
        let sample = health.sample(now - Duration::from_secs(30), 101);
        assert_eq!(sample.gap, Duration::ZERO);
        assert!(!sample.needs_recovery(false, true));
    }

    fn device(name: &str, host: &str, ip: &str) -> AirPlayDevice {
        AirPlayDevice {
            name: name.into(),
            host: host.into(),
            port: 7000,
            addresses: vec![ip.parse().unwrap()],
            model: Some("AudioAccessory5,1".into()),
            txt_records: vec![],
            service_type: "_airplay._tcp.local.".into(),
        }
    }

    #[test]
    fn room_selection_survives_reordering_and_rejects_stale_endpoints() {
        let a = device_row(device("Bedroom", "a.local.", "192.168.1.2"));
        let b = device_row(device("Bedroom", "b.local.", "192.168.1.3"));
        let rows = [b.clone(), a.clone()];
        assert_eq!(unique_index(&rows, &a.key()), Some(1));
        assert_eq!(unique_index(&rows[..1], &a.key()), None);
        let mut s = Settings {
            last_device_name: Some(a.name.clone()),
            ..Default::default()
        };
        assert_eq!(saved_index(&s, &rows), None);
        s.last_device_host = Some(a.host.clone());
        s.last_device_ip = Some(b.ip_display.clone());
        s.last_device_port = Some(b.port);
        assert!(!is_saved_endpoint(&s, &b));
        assert_eq!(saved_index(&s, &rows), Some(1));
        assert_eq!(saved_index(&s, &rows[..1]), None);
    }

    #[test]
    fn early_auto_connect_requires_exact_saved_endpoint() {
        let row = device_row(device("Kitchen", "kitchen.local.", "192.168.1.50"));
        let mut settings = Settings {
            auto_connect: true,
            last_device_ip: Some("192.168.1.50".into()),
            last_device_port: Some(7000),
            ..Settings::default()
        };
        assert!(wants_auto_connect(&settings));
        assert!(is_saved_endpoint(&settings, &row));

        settings.last_device_port = Some(5000);
        assert!(!is_saved_endpoint(&settings, &row));

        // Host/name-only matches wait for the full scan.
        settings.last_device_ip = None;
        settings.last_device_port = None;
        settings.last_device_host = Some("kitchen.local.".into());
        assert!(!is_saved_endpoint(&settings, &row));
    }

    #[test]
    fn failed_recovery_remains_eligible_for_another_attempt() {
        assert!(recovery_can_run(AppStatus::Connected, 0));
        assert!(recovery_can_run(AppStatus::Connecting, 1));
        assert!(recovery_can_run(AppStatus::Connecting, 4));
        assert!(!recovery_can_run(AppStatus::Connecting, 0));
        assert!(!recovery_can_run(AppStatus::Disconnected, 2));
        assert!(!recovery_can_run(AppStatus::Error, 5));
    }

    #[test]
    fn recovery_follows_receiver_identity_when_ip_changes() {
        let previous = device("Bedroom", "bedroom.local.", "192.168.1.117");
        let devices = vec![
            device_row(device("Living Room", "living.local.", "192.168.1.100")),
            device_row(device("Bedroom", "bedroom.local.", "192.168.1.118")),
        ];
        let index = recovery_device_index(&devices, &previous).unwrap();
        assert_eq!(index, 1);
        assert_eq!(devices[index].ip_display, "192.168.1.118");
        assert_eq!(recovery_device_index(&devices[..1], &previous), None);
    }

    #[test]
    fn recovery_name_fallback_rejects_ambiguous_rooms() {
        let previous = device("Bedroom", "", "192.168.1.117");
        let devices = vec![
            device_row(device("Bedroom", "one.local.", "192.168.1.118")),
            device_row(device("Bedroom", "two.local.", "192.168.1.119")),
        ];
        assert_eq!(recovery_device_index(&devices[..1], &previous), Some(0));
        assert_eq!(recovery_device_index(&devices, &previous), None);
    }
}

fn recovery_device_index(devices: &[DeviceRow], previous: &AirPlayDevice) -> Option<usize> {
    devices
        .iter()
        .position(|row| !previous.host.is_empty() && row.host == previous.host && row.port == previous.port)
        .or_else(|| {
            let mut matches = devices
                .iter()
                .enumerate()
                .filter(|(_, row)| row.name == previous.name && row.port == previous.port);
            let first = matches.next().map(|(index, _)| index);
            if matches.next().is_none() {
                first
            } else {
                None
            }
        })
}

/// Shared handle the UI polls each frame.
#[derive(Clone)]
pub struct BackendHandle {
    cmd_tx: mpsc::UnboundedSender<Command>,
    snapshot: Arc<Mutex<UiSnapshot>>,
}

impl BackendHandle {
    #[cfg(test)]
    pub(crate) fn for_ui_test() -> Self {
        let (cmd_tx, _) = mpsc::unbounded_channel();
        Self {
            cmd_tx,
            snapshot: Arc::new(Mutex::new(UiSnapshot::default())),
        }
    }

    pub fn send(&self, cmd: Command) {
        let _ = self.cmd_tx.send(cmd);
    }

    /// Ask the worker to TEARDOWN, then wait up to `timeout`.
    pub fn shutdown_blocking(&self, timeout: Duration) {
        let (tx, rx) = std::sync::mpsc::channel();
        self.send(Command::Shutdown(tx));
        let _ = rx.recv_timeout(timeout);
    }

    pub fn snapshot(&self) -> UiSnapshot {
        self.snapshot.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }
}

/// Spawn the Tokio worker. Call from main after building a multi-thread runtime.
pub fn spawn_backend(runtime: &tokio::runtime::Handle, initial: Settings) -> BackendHandle {
    let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel::<Command>();
    let snapshot = Arc::new(Mutex::new(UiSnapshot::default()));
    let snapshot_tx = snapshot.clone();

    runtime.spawn(async move {
        let mut worker = Worker {
            scanning: false, speakers: initial.speakers.clone(),
            session: AirPlaySession::new(SenderConfig::default()),
            devices: Arc::default(),
            selected: None,
            status: AppStatus::Disconnected,
            error_code: ErrorCode::None,
            error_detail: String::new(),
            connected_name: None,
            volume_db: initial.volume_db,
            muted: initial.muted,
            latency: initial.latency_profile,
            receiver_profile: initial.receiver_mode.to_core(),
            auto_reconnect: initial.auto_reconnect,
            user_wants_connected: false,
            reconnect_attempts: 0,
            next_reconnect_at: None,
            connection_health: ConnectionHealth::new(std::time::SystemTime::now(), 0),
            recovery_started_at: None,
            last_pkt_sample: 0,
            pkt_rate_ema: 0.0,
            last_media_fp: String::new(),
            now_playing_title: None,
            now_playing_artist: None,
            now_playing_art: None,
            media_playing: false,
            media_controls: media::MediaControls::default(),
            media_tick: 0,
            connected_ip: None,
            connected_port: None,
            dacp: None,
            receiver: None,
            receive_status: ReceiverStatus::default(),
            receive_name: initial.receive_name.clone(),
            receive_port: initial.receive_port,
            airplay_password: initial.airplay_password.clone(),
            capture_device: initial.capture_device.clone(),
            capture_application: initial.capture_application.clone(),
            capture_application_pid: initial.capture_application_pid,
            snapshot_tx,
        };
        worker.session.set_preferred_volume_db(initial.effective_volume_db());
        worker
            .session
            .set_airplay_password(initial.airplay_password_opt());
        worker
            .session
            .set_render_delay_ms(initial.latency_profile.render_delay_ms());
        worker.session.set_classic_sync_latency_samples(
            initial.latency_profile.classic_sync_latency_samples(),
        );
        // Inbound always uses the sender RTP/NTP clock (lyrics). Never play-ahead.
        set_inbound_play_ahead_ms(0);
        worker
            .session
            .set_receiver_profile(initial.receiver_mode.to_core());
        worker.publish();

        // R0: optional classic RAOP speaker (inbound).
        if initial.receive_enabled {
            worker.start_receiver().await;
        }

        // Initial discovery runs in the background so volume/mute/receiver
        // commands are serviced during the 4 s scan; auto-connect follows it.
        let (initial_scan, found_rx) = worker.begin_discovery();
        let mut scan = Some(initial_scan);
        let mut auto_connect_pending = wants_auto_connect(&initial);
        // Watch endpoints as they resolve while an early auto-connect is possible.
        let mut found_rx = auto_connect_pending.then_some(found_rx);
        let mut health = tokio::time::interval(Duration::from_secs(2));
        health.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        // Skip the immediate first tick.
        health.tick().await;

        loop {
            tokio::select! {
                found = async { found_rx.as_mut().unwrap().recv().await }, if found_rx.is_some() => {
                    let Some(device) = found else { found_rx = None; continue; };
                    let row = device_row(device);
                    if is_saved_endpoint(&initial, &row) {
                        found_rx = None;
                        auto_connect_pending = false;
                        info!(
                            "Auto-connect: saved endpoint answered at {} ms, connecting while the scan continues",
                            crate::ms_since_launch()
                        );
                        worker.devices = Arc::new(vec![row]);
                        worker.auto_connect_to(0, &initial).await;
                    }
                }
                result = async { scan.as_mut().unwrap().await }, if scan.is_some() => {
                    scan = None;
                    found_rx = None;
                    worker.apply_discovery(
                        result.unwrap_or_else(|e| Err(anyhow::anyhow!("discovery task: {e}"))),
                    );
                    if std::mem::take(&mut auto_connect_pending) {
                        worker.auto_connect(&initial).await;
                    }
                }
                cmd = cmd_rx.recv() => {
                    let Some(cmd) = cmd else { break; };
                    match cmd {
                        Command::Discover => {
                            if scan.is_none() {
                                scan = Some(worker.begin_discovery().0);
                            }
                        }
                        Command::Select(key) => {
                            auto_connect_pending = false;
                            found_rx = None;
                            worker.selected = unique_index(&worker.devices, &key);
                            worker.publish();
                        }
                        Command::Connect(key) => {
                            auto_connect_pending = false;
                            found_rx = None;
                            if let Some(i) = unique_index(&worker.devices, &key) {
                                worker.selected = Some(i);
                                worker.connect_selected().await;
                            }
                        }
                        Command::Disconnect => worker.disconnect().await,
                        Command::MediaControl(cmd) => {
                            // Run on blocking pool (WinRT SMTC).
                            let c = cmd;
                            let source = worker.capture_application.clone();
                            let _ = tokio::task::spawn_blocking(move || {
                                media::send_media_command_for(c, source.as_deref())
                            })
                            .await;
                        }
                        Command::SpeakerPreferences(prefs) => { worker.speakers = prefs; worker.publish(); }
                        Command::SetVolumeDb(db) => {
                            worker.volume_db = db.clamp(-144.0, 0.0);
                            if let Some(row) = worker.session.current_device().filter(|_| worker.status == AppStatus::Connected).cloned().map(device_row) {
                                worker.speakers.entry(row.key()).or_default().volume_db = Some(worker.volume_db);
                            }
                            worker.apply_volume().await;
                            worker.publish();
                        }
                        Command::SetMuted(m) => {
                            worker.muted = m;
                            worker.apply_volume().await;
                            worker.publish();
                        }
                        Command::SetLatency(p) => {
                            worker.latency = p;
                            if let Some(row) = worker.session.current_device().filter(|_| worker.status == AppStatus::Connected).cloned().map(device_row) {
                                worker.speakers.entry(row.key()).or_default().latency = Some(worker.latency);
                            }
                            worker
                                .session
                                .set_render_delay_ms(p.render_delay_ms());
                            worker
                                .session
                                .set_classic_sync_latency_samples(p.classic_sync_latency_samples());
                            set_inbound_play_ahead_ms(0);
                            worker.publish();
                        }
                        Command::SetReceiverProfile(p) => {
                            worker.receiver_profile = p;
                            worker.session.set_receiver_profile(p);
                            worker.publish();
                        }
                        Command::ApplySettings(s) => {
                            worker.speakers = s.speakers.clone();
                            worker.volume_db = s.volume_db;
                            worker.muted = s.muted;
                            worker.latency = s.latency_profile;
                            worker.airplay_password = s.airplay_password.clone();
                            worker
                                .session
                                .set_airplay_password(s.airplay_password_opt());
                            worker.auto_reconnect = s.auto_reconnect;
                            worker.receiver_profile = s.receiver_mode.to_core();
                            worker
                                .session
                                .set_receiver_profile(worker.receiver_profile);
                            let capture_changed = worker.capture_device.trim() != s.capture_device.trim()
                                || worker.capture_application != s.capture_application
                                || worker.capture_application_pid != s.capture_application_pid;
                            worker.capture_device = s.capture_device.clone();
                            worker.capture_application = s.capture_application.clone();
                            worker.capture_application_pid = s.capture_application_pid;
                            if capture_changed && worker.status == AppStatus::Connected {
                                worker.now_playing_title = None;
                                worker.now_playing_artist = None;
                                worker.now_playing_art = None;
                                worker.media_controls = media::MediaControls::default();
                                worker.last_media_fp.clear();
                                if let Some(dacp) = worker.dacp.take() { dacp.stop(); }
                                match worker.session.restart_capture(worker.capture_config()).await
                                {
                                    Ok(()) => {
                                        info!("Live capture source switched (one_app={})", worker.capture_application.is_some());
                                        worker.start_dacp_if_possible().await;
                                        worker.push_now_playing_if_changed().await;
                                    },
                                    Err(e) => {
                                        warn!("Live capture switch failed: {e:#}");
                                        // Old capture has stopped. Show the failure instead of claiming
                                        // the new source is playing, or reverting to the system mix.
                                        worker.disconnect().await;
                                        worker.user_wants_connected = false;
                                        worker.status = AppStatus::Error;
                                        worker.error_code = ErrorCode::Capture;
                                        worker.error_detail = format!("Audio source: {e:#}");
                                    },
                                }
                            } else if capture_changed && worker.status == AppStatus::Error && worker.error_code == ErrorCode::Capture {
                                worker.status = AppStatus::Disconnected;
                                worker.connected_name = None;
                                worker.connected_ip = None;
                                worker.connected_port = None;
                                worker.clear_error();
                            }
                            worker
                                .session
                                .set_preferred_volume_db(s.effective_volume_db());
                            worker
                                .session
                                .set_render_delay_ms(s.latency_profile.render_delay_ms());
                            set_inbound_play_ahead_ms(0);
                            worker.session.set_classic_sync_latency_samples(
                                s.latency_profile.classic_sync_latency_samples(),
                            );
                            // Receiver name/port apply on next start.
                            if worker.receive_name != s.receive_name && s.receive_enabled {
                                worker.stop_receiver().await;
                            }
                            worker.receive_name = s.receive_name.clone();
                            worker.receive_port = s.receive_port;
                            let want_rx = s.receive_enabled;
                            let running = worker
                                .receiver
                                .as_ref()
                                .map(|r| r.is_running())
                                .unwrap_or(false);
                            if want_rx && !running {
                                worker.start_receiver().await;
                            } else if !want_rx && running {
                                worker.stop_receiver().await;
                            }
                            worker.apply_volume().await;
                            worker.publish();
                        }
                        Command::SetReceiveEnabled(on, name) => {
                            worker.receive_name = name;
                            if on {
                                worker.start_receiver().await;
                            } else {
                                worker.stop_receiver().await;
                            }
                        }
                        Command::Shutdown(done) => {
                            info!("Shutdown: FLUSH/TEARDOWN");
                            worker.stop_receiver().await;
                            worker.disconnect().await;
                            let _ = done.send(());
                            break;
                        }
                    }
                }
                _ = health.tick() => {
                    worker.refresh_receive_status().await;
                    worker.health_tick().await;
                }
            }
        }
    });

    BackendHandle { cmd_tx, snapshot }
}
