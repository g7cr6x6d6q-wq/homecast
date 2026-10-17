//! WASAPI loopback capture implementation (Windows only).
//!
//! This is now a **real** implementation that starts an event-driven WASAPI
//! loopback stream and delivers audio frames over a channel.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};



use windows::core::w;
use windows::Win32::Foundation::WAIT_OBJECT_0;
use windows::Win32::Media::Audio::{
    AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
    AUDCLNT_STREAMFLAGS_LOOPBACK, IAudioCaptureClient, IAudioClient, IMMDevice,
    IMMDeviceEnumerator, MMDeviceEnumerator, WAVEFORMATEX,
};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CLSCTX_ALL, COINIT_MULTITHREADED,
};
use windows::Win32::System::Threading::{
    AvSetMmThreadCharacteristicsW, CreateEventW,
    GetCurrentThread, SetThreadPriority, WaitForSingleObject, THREAD_PRIORITY_TIME_CRITICAL,
};

use crate::devices::AudioDevice;
use crate::formats::{airplay_preferred_wave_format, AudioFormat, CaptureConfig, CaptureStats};
use anyhow::{anyhow, Result};



pub struct AudioCapture {
    config: CaptureConfig,
    selected_device: Option<AudioDevice>,
    application: Option<crate::applications::AudioApplication>,

    // Real capture state
    running: Arc<AtomicBool>,
    capture_thread: Option<JoinHandle<()>>,

    // Thread-safe counters for live stats (updated from capture thread)
    frames_captured: Arc<AtomicU64>,
    underruns: Arc<AtomicU64>,

    // The actual negotiated format reported by the capture thread (after possible fallback)
    actual_negotiated_format: Arc<Mutex<Option<AudioFormat>>>,

    // Snapshot fields (set from main thread)
    stats: CaptureStats,
}

impl AudioCapture {
    pub fn new(config: CaptureConfig) -> Self {
        Self {
            config,
            selected_device: None,
            application: None,
            running: Arc::new(AtomicBool::new(false)),
            capture_thread: None,
            frames_captured: Arc::new(AtomicU64::new(0)),
            underruns: Arc::new(AtomicU64::new(0)),
            actual_negotiated_format: Arc::new(Mutex::new(None)),
            stats: CaptureStats::default(),
        }
    }

    pub fn new_with_device(config: CaptureConfig, device: AudioDevice) -> Result<Self> {
        let mut cap = Self::new(config);
        cap.selected_device = Some(device);
        Ok(cap)
    }

    pub fn new_with_application(config: CaptureConfig, app: crate::applications::AudioApplication) -> Self {
        let mut capture = Self::new(config);
        capture.application = Some(app);
        capture
    }

    pub fn selected_device(&self) -> Option<&AudioDevice> {
        self.selected_device.as_ref()
    }

    /// Starts the WASAPI loopback capture.
    /// Returns a `Consumer<i16>` from a raw sample ring buffer (allocation-free handoff).
    pub fn start(&mut self) -> Result<crate::ring_buffer::AudioSampleConsumer> {
        if self.running.load(Ordering::SeqCst) {
            return Err(anyhow!("Capture is already running"));
        }

        if self.selected_device.is_none() && self.application.is_none() {
            return Err(anyhow!("No source selected for capture"));
        }

        tracing::info!("Starting WASAPI audio capture");

        // Raw sample ring (~0.5 s at 48 kHz stereo i16) so resampler never starves.
        let (producer, consumer) =
            crate::ring_buffer::create_audio_sample_ring(48_000);

        let device_id = self.selected_device.as_ref().map(|d| d.id.clone()).unwrap_or_default();
        let process_id = self.application.as_ref().map(|app| app.process_id);
        let process_executable = self.application.as_ref().map(|app| app.executable.clone());
        let running = Arc::clone(&self.running);
        let format = self.config.format.clone();
        let frames_captured = Arc::clone(&self.frames_captured);
        let underruns = Arc::clone(&self.underruns);
        let actual_format_reporter = Arc::clone(&self.actual_negotiated_format);

        running.store(true, Ordering::SeqCst);
        let (startup_tx, startup_rx) = std::sync::mpsc::channel();

        let handle = thread::spawn(move || {
            if let Err(e) = capture_thread_main(
                device_id,
                process_id,
                process_executable,
                &startup_tx,
                Arc::clone(&running),
                producer,
                format,
                frames_captured,
                underruns,
                actual_format_reporter,
            ) {
                let _ = startup_tx.send(Err(format!("Audio capture failed: {e:#}")));
                tracing::error!("WASAPI capture thread exited with error: {:?}", e);
            }
            running.store(false, Ordering::SeqCst);
        });

        self.capture_thread = Some(handle);
        match startup_rx.recv_timeout(std::time::Duration::from_secs(10)) {
            Ok(Ok(())) => {},
            result => {
                self.stop();
                return Err(anyhow!(match result {
                    Ok(Err(message)) => message,
                    _ => "Audio capture startup timed out".into(),
                }));
            }
        }

        Ok(consumer)
    }

    pub fn stop(&mut self) {
        tracing::info!("Stopping WASAPI capture...");
        self.running.store(false, Ordering::SeqCst);

        // Join the thread
        if let Some(handle) = self.capture_thread.take() {
            let _ = handle.join();
        }

        // frame_sender was removed when switching to rtrb ring buffer
        // Keep the receiver alive so the caller can drain remaining frames if desired
    }

    pub fn stats(&self) -> CaptureStats {
        let mut stats = self.stats.clone();
        stats.frames_captured = self.frames_captured.load(Ordering::Relaxed);
        stats.underruns = self.underruns.load(Ordering::Relaxed) as u32;
        stats.is_running = self.is_running();
        stats.current_device = self.selected_device.as_ref().map(|d| d.name.clone())
            .or_else(|| self.application.as_ref().map(|app| app.name.clone()));

        // Prefer the real format reported by the capture thread (after possible fallback)
        if let Ok(guard) = self.actual_negotiated_format.lock() {
            if let Some(real_format) = *guard {
                stats.actual_format = Some(real_format);
            } else {
                stats.actual_format = Some(self.config.format.clone());
            }
        } else {
            stats.actual_format = Some(self.config.format.clone());
        }
        stats
    }

    /// A retained handle does not mean capture is still producing audio.
    pub fn is_running(&self) -> bool {
        self.running.load(Ordering::SeqCst)
            && self.capture_thread.as_ref().is_some_and(|thread| !thread.is_finished())
    }

    /// Returns the actual audio format negotiated by the capture thread.
    ///
    /// Reads the live mutex written by the WASAPI thread (not a stale snapshot).
    pub fn actual_format(&self) -> Option<AudioFormat> {
        self.actual_negotiated_format
            .lock()
            .ok()
            .and_then(|g| *g)
            .or(self.stats.actual_format)
    }
}

impl Drop for AudioCapture {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn silent_packets_ignore_nonzero_and_null_buffers_in_every_format() {
        let ignored_data = [0xffu8; 32];
        for kind in [MixSampleKind::Pcm16, MixSampleKind::Pcm24, MixSampleKind::Pcm32, MixSampleKind::Float32] {
            for buffer in [ignored_data.as_ptr(), std::ptr::null()] {
                let (mut producer, mut consumer) = crate::ring_buffer::create_audio_sample_ring(8);
                let dropped = unsafe { push_capture_packet(buffer, 8, AUDCLNT_BUFFERFLAGS_SILENT.0 as u32, kind, &mut producer) };
                assert_eq!(dropped, 0);
                for _ in 0..8 { assert_eq!(consumer.pop().unwrap(), 0); }
                assert!(consumer.pop().is_err());
            }
        }
    }

    #[test]
    fn silence_then_audio_preserves_sample_order_and_values() {
        let (mut producer, mut consumer) = crate::ring_buffer::create_audio_sample_ring(12);
        let samples = [0.5f32, -0.5, 0.25, -0.25];
        unsafe {
            assert_eq!(push_capture_packet(std::ptr::null(), 8, AUDCLNT_BUFFERFLAGS_SILENT.0 as u32, MixSampleKind::Float32, &mut producer), 0);
            assert_eq!(push_capture_packet(samples.as_ptr().cast(), 4, 0, MixSampleKind::Float32, &mut producer), 0);
        }
        for _ in 0..8 { assert_eq!(consumer.pop().unwrap(), 0); }
        assert_eq!((0..4).map(|_| consumer.pop().unwrap()).collect::<Vec<_>>(), vec![16384, -16384, 8192, -8192]);
    }

    #[test]
    fn overflow_drops_whole_packet_without_mixing_left_and_right() {
        let (mut producer, mut consumer) = crate::ring_buffer::create_audio_sample_ring(6);
        for sample in [10, -10, 20, -20] { producer.push(sample).unwrap(); }
        let packet = [100i16, -100, 200, -200];
        let dropped = unsafe { push_capture_packet(packet.as_ptr().cast(), 4, 0, MixSampleKind::Pcm16, &mut producer) };
        assert_eq!(dropped, 4);
        assert_eq!((0..4).map(|_| consumer.pop().unwrap()).collect::<Vec<_>>(), vec![10, -10, 20, -20]);
        assert!(consumer.pop().is_err());
    }

    #[test]
    fn finished_capture_is_unhealthy_even_with_stale_running_flag() {
        let mut capture = AudioCapture::new(CaptureConfig::default());
        capture.running.store(true, Ordering::SeqCst);
        capture.capture_thread = Some(thread::spawn(|| {}));
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !capture.capture_thread.as_ref().unwrap().is_finished() {
            assert!(std::time::Instant::now() < deadline);
            thread::yield_now();
        }
        assert!(!capture.is_running());
        assert!(!capture.stats().is_running);
        // Cleanup must also join a thread whose error path cleared the flag.
        capture.running.store(false, Ordering::SeqCst);
        capture.stop();
        assert!(capture.capture_thread.is_none());
    }
}

/// The actual capture thread.
fn capture_thread_main(
    device_id: String,
    process_id: Option<u32>,
    process_executable: Option<String>,
    startup: &std::sync::mpsc::Sender<std::result::Result<(), String>>,
    running: Arc<AtomicBool>,
    mut sample_producer: crate::ring_buffer::AudioSampleProducer,
    _target_format: AudioFormat,
    frames_captured: Arc<AtomicU64>,
    underruns: Arc<AtomicU64>,
    actual_format_reporter: Arc<Mutex<Option<AudioFormat>>>,
) -> Result<()> {
    unsafe {
        // In windows 0.58+, CoInitializeEx returns HRESULT (not a Rust Result)
        CoInitializeEx(None, COINIT_MULTITHREADED).ok()?;
        struct ComApartment;
        impl Drop for ComApartment {
            fn drop(&mut self) { unsafe { windows::Win32::System::Com::CoUninitialize(); } }
        }
        let _apartment = ComApartment;

        // ============================================================
        // === CRITICAL FOR LOW LATENCY: MMCSS "Pro Audio" Task     ===
        // ============================================================
        let mut task_index: u32 = 0;
        match AvSetMmThreadCharacteristicsW(w!("Pro Audio"), &mut task_index) {
            Ok(_handle) => {
                let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_TIME_CRITICAL);
                tracing::info!("Capture thread boosted with MMCSS 'Pro Audio' + TIME_CRITICAL priority");
                // Note: We are intentionally not reverting the task in this demo version.
            }
            Err(_) => {
                tracing::warn!("Failed to set MMCSS 'Pro Audio' characteristics. Latency may suffer.");
            }
        }

        // === Rest of the capture setup ===
        let process_handle = if let Some(pid) = process_id {
            use windows::Win32::System::Threading::{OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE};
            Some(crate::applications::OwnedHandle(OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE, false, pid)?))
        } else { None };
        if let (Some(process), Some(executable)) = (&process_handle, &process_executable) {
            crate::applications::verify_process_executable(process.0, executable)?;
        }
        let audio_client: IAudioClient = if let Some(pid) = process_id {
            tracing::info!("Starting isolated audio capture for process tree {pid}");
            crate::applications::activate_process(pid)?
        } else {
            let enumerator: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
            let device: IMMDevice = enumerator.GetDevice(&windows::core::HSTRING::from(&device_id))?;
            device.Activate::<IAudioClient>(CLSCTX_ALL, None)?
        };

        // ============================================================
        // === FORMAT NEGOTIATION: Force 44.1 kHz when possible     ===
        // Special handling for LOOPBACK: many devices reject 44.1kHz
        // in loopback mode even if IsFormatSupported says yes.
        // ============================================================
        let preferred = airplay_preferred_wave_format();
        let stream_flags = AUDCLNT_STREAMFLAGS_LOOPBACK | AUDCLNT_STREAMFLAGS_EVENTCALLBACK
            | if process_id.is_some() { windows::Win32::Media::Audio::AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM } else { 0 };
        let buffer_duration = if process_id.is_some() { 0 } else { 10_000_000 };

        // What we *deliver* to the ring (always i16).
        let delivery_format;
        // How to interpret WASAPI buffer bytes (device mix format).
        let source_kind;
        let mut used_fallback = false;

        // First attempt: our preferred 44.1 kHz with loopback
        let init_result = audio_client.Initialize(
            AUDCLNT_SHAREMODE_SHARED,
            stream_flags,
            buffer_duration,
            0,
            &preferred.Format as *const _ as *const WAVEFORMATEX,
            None,
        );

        if init_result.is_ok() {
            tracing::info!("Using preferred 44.1 kHz 16-bit stereo for loopback");
            delivery_format = AudioFormat::airplay_preferred();
            source_kind = MixSampleKind::Pcm16;
            *actual_format_reporter.lock().unwrap() = Some(delivery_format);
        } else {
            if process_id.is_some() {
                return Err(anyhow!("Could not initialize one-app audio capture: {:?}", init_result.err()));
            }
            // Fallback: use the device's actual mix format (most reliable for loopback).
            // On modern Windows this is almost always 48 kHz IEEE float32 stereo.
            let mix_ptr = audio_client.GetMixFormat()?;
            let mix = &*mix_ptr;
            source_kind = detect_mix_sample_kind(mix);

            let fallback_result = audio_client.Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                stream_flags,
                buffer_duration,
                0,
                mix_ptr,
                None,
            );

            if fallback_result.is_ok() {
                used_fallback = true;
                // Copy packed WAVEFORMATEX fields before logging / building structs.
                let mix_rate = mix.nSamplesPerSec;
                let mix_ch = mix.nChannels;
                // Always deliver i16 to the sender; sample_rate/channels come from the mix.
                delivery_format = AudioFormat {
                    sample_rate: mix_rate,
                    channels: mix_ch,
                    bits_per_sample: 16,
                };
                // Reporter must match what the ring actually contains (i16), not the mix bit depth.
                *actual_format_reporter.lock().unwrap() = Some(delivery_format);

                tracing::warn!(
                    "44.1 kHz not supported in loopback mode — falling back to device mix: {} Hz, {} ch, {} (→ i16)",
                    mix_rate,
                    mix_ch,
                    source_kind.as_str()
                );
                windows::Win32::System::Com::CoTaskMemFree(Some(mix_ptr.cast()));
            } else {
                if !mix_ptr.is_null() {
                    windows::Win32::System::Com::CoTaskMemFree(Some(mix_ptr as *const _));
                }
                return Err(anyhow::anyhow!(
                    "Failed to initialize loopback capture (neither preferred nor mix format worked)"
                ));
            }
        }

        tracing::info!(
            "Final capture format: {} Hz, {} ch, source={} → ring i16{}",
            delivery_format.sample_rate,
            delivery_format.channels,
            source_kind.as_str(),
            if used_fallback { " (fell back from 44.1 kHz)" } else { "" }
        );

        let capture_client: IAudioCaptureClient = audio_client.GetService()?;
        let event_handle = CreateEventW(None, false, false, None)?;
        let _event_guard = crate::applications::OwnedHandle(event_handle);
        audio_client.SetEventHandle(event_handle)?;
        audio_client.Start()?;
        let _ = startup.send(Ok(()));

        tracing::info!("WASAPI loopback capture thread started successfully (with MMCSS)");

        while running.load(Ordering::SeqCst) {
            if process_handle.as_ref().is_some_and(|process| WaitForSingleObject(process.0, 0) == WAIT_OBJECT_0) {
                let _ = audio_client.Stop();
                return Err(anyhow!("Selected audio app closed. Open it, then reconnect."));
            }
            let wait_result = WaitForSingleObject(event_handle, 100);

            if wait_result != WAIT_OBJECT_0 {
                continue;
            }

            while running.load(Ordering::SeqCst) && capture_client.GetNextPacketSize()? > 0 {
                let mut buffer: *mut u8 = std::ptr::null_mut();
                let mut frames_available: u32 = 0;
                let mut flags: u32 = 0;

                capture_client.GetBuffer(
                    &mut buffer,
                    &mut frames_available,
                    &mut flags,
                    None,
                    None,
                )?;

                if frames_available == 0 { break; }

                if frames_available > 0 {
                    let sample_count = frames_available as usize * delivery_format.channels as usize;
                    let dropped = push_capture_packet(
                        buffer, sample_count, flags, source_kind, &mut sample_producer,
                    );
                    underruns.fetch_add(dropped, Ordering::Relaxed);
                    frames_captured.fetch_add(frames_available as u64, Ordering::Relaxed);
                }

                capture_client.ReleaseBuffer(frames_available)?;
            }
        }

        audio_client.Stop()?;

        tracing::info!("WASAPI capture thread stopped.");
        Ok(())
    }
}

/// SILENT packets have no usable sample data, even when WASAPI returns a pointer.
/// The pointer is read only for non-silent packets and must remain valid until release.
///
/// # Safety
/// For a non-silent packet, a non-null pointer must cover `sample_count` values
/// in `source_kind` format and have the alignment required by that format.
unsafe fn push_capture_packet(
    buffer: *const u8,
    sample_count: usize,
    flags: u32,
    source_kind: MixSampleKind,
    sample_producer: &mut crate::ring_buffer::AudioSampleProducer,
) -> u64 {
    // Only this thread writes to the ring; the reader can only free more slots.
    // Drop a whole packet on overflow, never half a stereo sample frame.
    if sample_producer.slots() < sample_count { return sample_count as u64; }
    let mut dropped = 0;
    if flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0 {
        for _ in 0..sample_count {
            if sample_producer.push(0).is_err() { dropped += 1; }
        }
        return dropped;
    }
    if buffer.is_null() { return sample_count as u64; }
        match source_kind {
            MixSampleKind::Pcm16 => {
                let src = std::slice::from_raw_parts(buffer as *const i16, sample_count);
                for &sample in src {
                    if sample_producer.push(sample).is_err() {
                        dropped += 1;
                    }
                }
            }
            MixSampleKind::Float32 => {
                let src = std::slice::from_raw_parts(buffer as *const f32, sample_count);
                for &sample in src {
                    // Soft clip then scale to full-scale i16
                    let i16_sample =
                        (sample.clamp(-1.0, 1.0) * 32767.0).round() as i16;
                    if sample_producer.push(i16_sample).is_err() {
                        dropped += 1;
                    }
                }
            }
            MixSampleKind::Pcm32 => {
                let src = std::slice::from_raw_parts(buffer as *const i32, sample_count);
                for &sample in src {
                    // 32-bit PCM → top 16 bits (common WASAPI integer path)
                    let i16_sample = (sample >> 16) as i16;
                    if sample_producer.push(i16_sample).is_err() {
                        dropped += 1;
                    }
                }
            }
            MixSampleKind::Pcm24 => {
                // Packed 24-bit little-endian PCM (3 bytes per sample)
                let bytes = std::slice::from_raw_parts(
                    buffer,
                    sample_count * 3,
                );
                for i in 0..sample_count {
                    let o = i * 3;
                    let raw = (bytes[o] as i32)
                        | ((bytes[o + 1] as i32) << 8)
                        | ((bytes[o + 2] as i32) << 16);
                    // Sign-extend 24 → 32, then take high 16
                    let signed = if raw & 0x80_0000 != 0 {
                        raw | !0xFF_FFFF
                    } else {
                        raw
                    };
                    let i16_sample = (signed >> 8) as i16;
                    if sample_producer.push(i16_sample).is_err() {
                        dropped += 1;
                    }
                }
            }
        }
    dropped
}

/// How to interpret bytes from `IAudioCaptureClient::GetBuffer`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MixSampleKind {
    Pcm16,
    Pcm24,
    Pcm32,
    /// IEEE float32 (default shared-mode mix format on Windows)
    Float32,
}

impl MixSampleKind {
    fn as_str(self) -> &'static str {
        match self {
            Self::Pcm16 => "PCM16",
            Self::Pcm24 => "PCM24",
            Self::Pcm32 => "PCM32",
            Self::Float32 => "float32",
        }
    }
}

/// Detect sample type from a WASAPI WAVEFORMATEX / WAVEFORMATEXTENSIBLE.
///
/// Shared-mode mix format is almost always WAVE_FORMAT_EXTENSIBLE + IEEE float.
fn detect_mix_sample_kind(fmt: &WAVEFORMATEX) -> MixSampleKind {
    const WAVE_FORMAT_PCM: u16 = 0x0001;
    const WAVE_FORMAT_IEEE_FLOAT: u16 = 0x0003;
    const WAVE_FORMAT_EXTENSIBLE: u16 = 0xFFFE;

    match fmt.wFormatTag {
        WAVE_FORMAT_PCM => match fmt.wBitsPerSample {
            16 => MixSampleKind::Pcm16,
            24 => MixSampleKind::Pcm24,
            32 => MixSampleKind::Pcm32,
            _ => MixSampleKind::Pcm16,
        },
        WAVE_FORMAT_IEEE_FLOAT => MixSampleKind::Float32,
        WAVE_FORMAT_EXTENSIBLE => {
            // WAVEFORMATEXTENSIBLE layout: WAVEFORMATEX (18 bytes of header fields +
            // cbSize) then Samples union, dwChannelMask, SubFormat GUID.
            // Safe approach: cast when cbSize >= 22.
            if fmt.cbSize >= 22 {
                let ext = unsafe {
                    &*(fmt as *const WAVEFORMATEX as *const windows::Win32::Media::Audio::WAVEFORMATEXTENSIBLE)
                };
                // KSDATAFORMAT_SUBTYPE_IEEE_FLOAT vs PCM
                // GUID Data1: 0x00000003 = float, 0x00000001 = PCM (in Microsoft subtype layout)
                let data1 = ext.SubFormat.data1;
                match data1 {
                    0x0000_0003 => MixSampleKind::Float32,
                    0x0000_0001 => match fmt.wBitsPerSample {
                        16 => MixSampleKind::Pcm16,
                        24 => MixSampleKind::Pcm24,
                        32 => MixSampleKind::Pcm32,
                        _ => MixSampleKind::Pcm16,
                    },
                    // Some drivers use other tags; prefer float when bits==32 (shared mix).
                    _ if fmt.wBitsPerSample == 32 => MixSampleKind::Float32,
                    _ if fmt.wBitsPerSample == 16 => MixSampleKind::Pcm16,
                    _ => MixSampleKind::Float32,
                }
            } else if fmt.wBitsPerSample == 32 {
                MixSampleKind::Float32
            } else if fmt.wBitsPerSample == 16 {
                MixSampleKind::Pcm16
            } else {
                MixSampleKind::Float32
            }
        }
        // Unknown tag: shared mix is float on modern Windows
        _ if fmt.wBitsPerSample == 32 => MixSampleKind::Float32,
        _ if fmt.wBitsPerSample == 16 => MixSampleKind::Pcm16,
        _ => MixSampleKind::Float32,
    }
}
