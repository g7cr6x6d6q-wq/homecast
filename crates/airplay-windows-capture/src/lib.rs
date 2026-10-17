//! # airplay-windows-capture
//!
//! Low-latency WASAPI loopback audio capture on Windows.
//!
//! This crate provides the audio input side for the AirPlay sender:
//! - System-wide "what you hear" via **native WASAPI endpoint loopback** (no virtual cable)
//! - Auto-selects the Windows default Speakers/Headphones render endpoint
//! - Format negotiation (prefer 44.1 kHz to match AirPlay ALAC)
//! - Lock-free ring buffer handoff to the real-time AirPlay sender thread
//!
//! ## Capture model
//! Same approach as AirSend, TuneBlade "Direct Loopback", and commercial tools such
//! as AirParrot: open a shared-mode capture stream on a **render** endpoint with
//! `AUDCLNT_STREAMFLAGS_LOOPBACK`. No VB-CABLE or other kernel driver is required.
//!
//! Per-app capture uses `ActivateAudioInterfaceAsync` on Windows build 20348+.
//! See `docs/APPLICATION_AUDIO.md` for scope and verification.
//!
//! ## Proven Strategy
//! - AirSend (Pabldi08/AirSend) — Windows AirPlay 2 sender precedent
//! - Microsoft WASAPI loopback docs + MMCSS "Pro Audio" guidance
//!
//! See `docs/AUDIO_CAPTURE.md` for the full capture policy.

pub mod capture;
pub mod applications;
pub mod devices;
pub mod formats;
pub mod ring_buffer;

pub use capture::AudioCapture;
pub use applications::{enumerate_audio_applications, process_capture_supported, AudioApplication};
pub use devices::{
    enumerate_loopback_devices, find_best_capture_device, get_default_render_device, AudioDevice,
};
pub use formats::{AudioFormat, CaptureConfig, CaptureStats};
pub use ring_buffer::{
    create_audio_sample_ring, AudioSample, AudioSampleConsumer, AudioSampleProducer,
};

use anyhow::Result;

/// Start system or selected-application audio capture.
///
/// Auto-selects the Windows default render endpoint for loopback unless
/// `config.preferred_device_name` is set. **No virtual audio cable is required.**
/// If `config.process_executable` is set, capture only that process tree instead;
/// invalid applications return an error, never a system-audio fallback.
///
/// Returns both the `AudioCapture` handle **and** a `Consumer<i16>` for raw samples.
pub fn start_system_capture(
    config: CaptureConfig,
) -> Result<(AudioCapture, crate::ring_buffer::AudioSampleConsumer)> {
    if let Some(executable) = &config.process_executable {
        let app = applications::resolve_application(executable, config.process_id)?;
        let mut capture = AudioCapture::new_with_application(config, app);
        let consumer = capture.start()?;
        return Ok((capture, consumer));
    }
    let device = if let Some(ref name) = config.preferred_device_name {
        find_best_capture_device(Some(name))?
    } else {
        find_best_capture_device(None)?
    };

    let device = device.ok_or_else(|| {
        anyhow::anyhow!("No suitable WASAPI render device found for loopback capture")
    })?;

    if device.is_virtual_cable {
        tracing::warn!(
            "Starting loopback on virtual cable '{}'. Prefer Speakers/Headphones \
             (default endpoint) unless you intentionally route apps into this cable.",
            device.name
        );
    } else {
        tracing::info!(
            "Starting WASAPI endpoint loopback on '{}' (default={}, no virtual cable required)",
            device.name,
            device.is_default
        );
    }

    let mut capture = AudioCapture::new_with_device(config, device)?;
    let consumer = capture.start()?;

    Ok((capture, consumer))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn basic_format_negotiation() {
        let fmt = AudioFormat::new(44100, 2, 16);
        assert_eq!(fmt.sample_rate, 44100);
    }
}
