//! Persistent HomeCast settings under %AppData%\HomeCast\settings.json

use std::fs;
use std::path::PathBuf;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum LatencyProfile {
    Low,
    #[default]
    Normal,
    Stable,
}

impl LatencyProfile {
    pub fn label(self) -> &'static str {
        match self {
            Self::Low => "Low",
            Self::Normal => "Normal",
            Self::Stable => "Stable",
        }
    }

    /// HAP/HomePod NTP playout lead (ms). Secondary for Xbox FairPlay.
    pub fn render_delay_ms(self) -> u64 {
        match self {
            Self::Low => 60,     // aggressive; good Wi‑Fi
            Self::Normal => 120, // daily default
            Self::Stable => 600, // tolerate longer network stalls seen on HomePod
        }
    }

    /// Classic FairPlay / AirServer PT=84 lag in samples @ 44.1 kHz.
    ///
    /// This is the main multi-second delay on Xbox. iPhone gold uses 77175
    /// (~1.75 s); we use lower defaults so system audio feels usable.
    pub fn classic_sync_latency_samples(self) -> u32 {
        match self {
            // SDP min-latency — snappiest; may underrun on busy Wi‑Fi
            Self::Low => 11_025, // ~0.25 s
            // Good balance for daily Xbox use
            Self::Normal => 22_050, // ~0.50 s
            // Extra headroom (still far below iPhone 1.75 s)
            Self::Stable => 44_100, // ~1.0 s
        }
    }

    pub fn classic_sync_latency_ms(self) -> u32 {
        (self.classic_sync_latency_samples() as u64 * 1000 / 44_100) as u32
    }

    pub fn hint(self) -> &'static str {
        match self {
            Self::Low => "Xbox ~0.3–0.6 s · HomePod ~0.2–0.4 s (may glitch on Wi‑Fi)",
            Self::Normal => "Xbox ~0.5–1 s · HomePod ~0.3–0.5 s (recommended)",
            Self::Stable => "Xbox ~1–1.5 s · HomePod ~0.8–1.1 s (flaky Wi‑Fi)",
        }
    }

    pub fn all() -> [Self; 3] {
        [Self::Low, Self::Normal, Self::Stable]
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum UiMode {
    #[default]
    Window,
    Tray,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum PlayerLayout {
    #[default]
    Compact,
    Split,
}

impl PlayerLayout {
    pub fn window_size(self) -> [f32; 2] {
        match self {
            Self::Compact => [420.0, 840.0],
            Self::Split => [900.0, 680.0],
        }
    }
}

/// Mirrors `airplay_sender_core::ReceiverProfile` for settings persistence.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum ReceiverMode {
    /// HomePod → HAP; AirServer/Xbox → FairPlay classic RAOP (proven path).
    #[default]
    Auto,
    Homepod,
    /// Force iPhone-style FairPlay RAOP (AirServer / Xbox).
    #[serde(alias = "airserver")]
    AirServer,
    /// Legacy HAP/AES experiment ladder (debug only).
    Compatible,
}

impl ReceiverMode {
    pub fn label(self) -> &'static str {
        match self {
            Self::Auto => "Auto",
            Self::Homepod => "HomePod",
            Self::AirServer => "AirServer / Xbox",
            Self::Compatible => "Legacy ladder",
        }
    }

    pub fn all() -> [Self; 4] {
        [Self::Auto, Self::Homepod, Self::AirServer, Self::Compatible]
    }

    pub fn to_core(self) -> airplay_sender_core::ReceiverProfile {
        match self {
            Self::Auto => airplay_sender_core::ReceiverProfile::Auto,
            Self::Homepod => airplay_sender_core::ReceiverProfile::HomePod,
            Self::AirServer => airplay_sender_core::ReceiverProfile::AirServerFairPlay,
            Self::Compatible => airplay_sender_core::ReceiverProfile::Compatible,
        }
    }

    pub fn hint(self) -> &'static str {
        match self {
            Self::Auto => "HomePod → HAP; Xbox/AirServer → FairPlay (recommended)",
            Self::Homepod => "Force HomePod HAP path",
            Self::AirServer => "Force FairPlay classic RAOP (iPhone → AirServer gold)",
            Self::Compatible => "Legacy HAP/AES trials — only if FairPlay fails",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub last_device_name: Option<String>,
    pub last_device_host: Option<String>,
    /// IPv4/IPv6 of last successful connect (multi-device disambiguation).
    pub last_device_ip: Option<String>,
    /// RTSP port of last successful connect.
    pub last_device_port: Option<u16>,
    pub volume_db: f32,
    pub muted: bool,
    pub latency_profile: LatencyProfile,
    pub auto_connect: bool,
    /// Reconnect automatically if keepalive/RTP dies mid-session.
    pub auto_reconnect: bool,
    pub start_with_windows: bool,
    pub developer_mode: bool,
    pub ui_mode: UiMode,
    pub player_layout: PlayerLayout,
    pub receiver_mode: ReceiverMode,
    /// Advertise as a classic RAOP speaker and accept inbound sessions (R0 receiver).
    pub receive_enabled: bool,
    /// Friendly name for `_raop._tcp` (shown after MAC@ in the service instance).
    pub receive_name: String,
    /// Classic RAOP RTSP listen port (default 5000).
    pub receive_port: u16,
    /// HomePod / AirPlay access password (Digest). Empty = none.
    #[serde(default)]
    pub airplay_password: String,
    /// Loopback capture device name. Empty = Windows default Speakers/Headphones.
    #[serde(default)]
    pub capture_device: String,
    /// None = system audio; Some(path) = isolated app, Some("") = choose an app.
    #[serde(default)]
    pub capture_application: Option<String>,
    #[serde(skip)]
    pub capture_application_pid: Option<u32>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            last_device_name: None,
            last_device_host: None,
            last_device_ip: None,
            last_device_port: None,
            volume_db: -12.0,
            muted: false,
            latency_profile: LatencyProfile::Normal,
            auto_connect: true,
            auto_reconnect: true,
            start_with_windows: false,
            developer_mode: false,
            ui_mode: UiMode::Window,
            player_layout: PlayerLayout::Compact,
            receiver_mode: ReceiverMode::Auto,
            receive_enabled: false,
            receive_name: default_receive_name(),
            receive_port: 5000,
            airplay_password: String::new(),
            capture_device: String::new(),
            capture_application: None,
            capture_application_pid: None,
        }
    }
}

fn default_receive_name() -> String {
    std::env::var("COMPUTERNAME")
        .or_else(|_| std::env::var("HOSTNAME"))
        .ok()
        .map(|s| {
            let base = s.split('.').next().unwrap_or("HomeCast");
            format!("{base} HomeCast")
        })
        .unwrap_or_else(|| "HomeCast".into())
}

impl Settings {
    pub fn config_dir() -> Result<PathBuf> {
        let base = directories::ProjectDirs::from("com", "HomeCast", "HomeCast")
            .map(|d| d.config_dir().to_path_buf())
            .or_else(|| std::env::var_os("APPDATA").map(|a| PathBuf::from(a).join("HomeCast")))
            .context("Could not resolve AppData config directory")?;
        Ok(base)
    }

    pub fn path() -> Result<PathBuf> {
        Ok(Self::config_dir()?.join("settings.json"))
    }

    pub fn log_dir() -> Result<PathBuf> {
        Ok(Self::config_dir()?.join("logs"))
    }

    pub fn airplay_password_opt(&self) -> Option<String> {
        let t = self.airplay_password.trim();
        if t.is_empty() {
            None
        } else {
            Some(t.to_string())
        }
    }

    pub fn load() -> Self {
        match Self::path().and_then(|p| {
            let data = fs::read_to_string(&p).with_context(|| format!("read {}", p.display()))?;
            serde_json::from_str(&data).context("parse settings.json")
        }) {
            Ok(s) => s,
            Err(e) => {
                tracing::debug!("Using default settings ({e})");
                Self::default()
            }
        }
    }

    pub fn save(&self) -> Result<()> {
        let dir = Self::config_dir()?;
        fs::create_dir_all(&dir)?;
        let path = dir.join("settings.json");
        let json = serde_json::to_string_pretty(self)?;
        fs::write(&path, json)?;
        Ok(())
    }

    pub fn effective_volume_db(&self) -> f32 {
        if self.muted {
            -144.0
        } else {
            self.volume_db.clamp(-144.0, 0.0)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn existing_settings_keep_audio_preferences_and_default_to_compact() {
        let settings: Settings = serde_json::from_str(
            r#"{"volume_db":-6.0,"auto_connect":false,"last_device_name":"Bedroom"}"#,
        )
        .unwrap();
        assert_eq!(settings.player_layout, PlayerLayout::Compact);
        assert_eq!(settings.volume_db, -6.0);
        assert!(!settings.auto_connect);
        assert_eq!(settings.last_device_name.as_deref(), Some("Bedroom"));
    }

    #[test]
    fn split_layout_survives_settings_round_trip() {
        let settings = Settings {
            player_layout: PlayerLayout::Split,
            ..Settings::default()
        };
        let saved = serde_json::to_string(&settings).unwrap();
        let restored: Settings = serde_json::from_str(&saved).unwrap();
        assert_eq!(restored.player_layout, PlayerLayout::Split);
        assert!(restored.player_layout.window_size()[0] > PlayerLayout::Compact.window_size()[0]);
    }

    #[test]
    fn app_source_survives_restart_without_reusing_a_stale_process_id() {
        let settings = Settings { capture_application: Some("C:\\Music\\player.exe".into()), capture_application_pid: Some(123), ..Settings::default() };
        let saved = serde_json::to_string(&settings).unwrap();
        assert!(!saved.contains("capture_application_pid"));
        let restored: Settings = serde_json::from_str(&saved).unwrap();
        assert_eq!(restored.capture_application, settings.capture_application);
        assert_eq!(restored.capture_application_pid, None);
    }
}
