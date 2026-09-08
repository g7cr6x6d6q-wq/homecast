//! Sender configuration (latency targets, device filter, timing preference).

use airplay_windows_capture::AudioFormat;

#[derive(Debug, Clone)]
pub struct SenderConfig {
    /// Soft latency target in ms (advisory; HomePod often ignores SETUP latency).
    pub target_latency_ms: u32,
    /// Preferred capture/encode format (AirPlay ALAC is 44.1 kHz stereo).
    pub audio_format: AudioFormat,
    /// Prefer PTP timing when true. Default is **false** (NTP path works on HomePod).
    /// Override at runtime with `AIRPLAY_TIMING=PTP`.
    pub use_ptp: bool,
    /// Optional substring filter for capture device name.
    pub device_name_filter: Option<String>,
}

impl Default for SenderConfig {
    fn default() -> Self {
        Self {
            target_latency_ms: 200,
            audio_format: AudioFormat::airplay_preferred(),
            use_ptp: false, // NTP default (airplay2-rs / proven working path)
            device_name_filter: None,
        }
    }
}
