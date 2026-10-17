//! Audio format negotiation helpers.
//!
//! Goal: Match 44.1 kHz 16-bit stereo as closely as possible (AirPlay ALAC native).
//! Avoid resampling in the capture path for lowest latency and best quality.

#[derive(Debug, Clone)]
pub struct CaptureConfig {
    pub format: AudioFormat,
    /// Optional filter to prefer a specific device by name substring (e.g. "VB-Cable")
    pub preferred_device_name: Option<String>,
    /// Capture only this executable's process tree. Never falls back to system audio.
    pub process_executable: Option<String>,
    /// Live picker selection, verified against executable before use (not persisted).
    pub process_id: Option<u32>,
}

impl Default for CaptureConfig {
    fn default() -> Self {
        Self {
            format: AudioFormat::airplay_preferred(),
            preferred_device_name: None,
            process_executable: None,
            process_id: None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AudioFormat {
    pub sample_rate: u32,
    pub channels: u16,
    pub bits_per_sample: u16,
}

impl AudioFormat {
    pub fn new(sample_rate: u32, channels: u16, bits_per_sample: u16) -> Self {
        Self { sample_rate, channels, bits_per_sample }
    }

    /// Preferred format for AirPlay 2 to HomePod (lossless ALAC path).
    pub fn airplay_preferred() -> Self {
        Self::new(44100, 2, 16)
    }

    /// Bytes per frame (all channels)
    pub fn block_align(&self) -> u16 {
        self.channels * (self.bits_per_sample / 8)
    }

    /// Bytes per second
    pub fn avg_bytes_per_sec(&self) -> u32 {
        self.sample_rate * self.block_align() as u32
    }
}

#[derive(Debug, Clone, Default)]
pub struct CaptureStats {
    pub frames_captured: u64,
    pub underruns: u32,
    pub current_device: Option<String>,
    pub is_running: bool,
    pub actual_format: Option<AudioFormat>,
}

// ============================================================================
// Windows WASAPI Format Helpers
// ============================================================================


use windows::Win32::Media::Audio::{WAVEFORMATEX, WAVEFORMATEXTENSIBLE};
use windows::Win32::Media::KernelStreaming::KSDATAFORMAT_SUBTYPE_PCM;

/// Creates a WAVEFORMATEXTENSIBLE for the given AudioFormat (preferred 44.1kHz 16-bit stereo).
pub fn create_wave_format_extensible(format: &AudioFormat) -> WAVEFORMATEXTENSIBLE {
    let block_align = format.block_align();
    let avg_bytes = format.avg_bytes_per_sec();

    WAVEFORMATEXTENSIBLE {
        Format: WAVEFORMATEX {
            wFormatTag: 0xFFFE, // WAVE_FORMAT_EXTENSIBLE
            nChannels: format.channels,
            nSamplesPerSec: format.sample_rate,
            nAvgBytesPerSec: avg_bytes,
            nBlockAlign: block_align,
            wBitsPerSample: format.bits_per_sample,
            cbSize: 22, // size of the extension
        },
        Samples: windows::Win32::Media::Audio::WAVEFORMATEXTENSIBLE_0 {
            wValidBitsPerSample: format.bits_per_sample,
        },
        dwChannelMask: 0, // 0 = default (stereo = front left + front right)
        SubFormat: KSDATAFORMAT_SUBTYPE_PCM,
    }
}

/// Preferred format as WAVEFORMATEXTENSIBLE (44.1 kHz, 16-bit, stereo).
pub fn airplay_preferred_wave_format() -> WAVEFORMATEXTENSIBLE {
    create_wave_format_extensible(&AudioFormat::airplay_preferred())
}
