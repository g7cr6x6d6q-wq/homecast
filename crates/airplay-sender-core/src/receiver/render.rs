//! WASAPI shared-mode render for inbound AirPlay PCM.
//!
//! Opens at the **device mix format** (usually 48 kHz). Callers must resample
//! source audio (e.g. ALAC 44.1 kHz) to that rate. Feeding 44.1 into a client
//! that Windows services at engine rate caused high pitch + periodic underruns.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};

use anyhow::{Context, Result};
use rtrb::{Consumer, Producer, RingBuffer};
use tracing::{info, warn};
use windows::core::w;
use windows::Win32::Foundation::WAIT_OBJECT_0;
use windows::Win32::Media::Audio::{
    eConsole, eRender, AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
    IAudioClient, IAudioRenderClient, IMMDeviceEnumerator, MMDeviceEnumerator,
};
use windows::Win32::System::Com::{CoCreateInstance, CoInitializeEx, CLSCTX_ALL, COINIT_MULTITHREADED};
use windows::Win32::System::Threading::{
    AvRevertMmThreadCharacteristics, AvSetMmThreadCharacteristicsW, CreateEventW, SetThreadPriority,
    WaitForSingleObject, THREAD_PRIORITY_TIME_CRITICAL,
};

/// Default prebuffer for realtime RAOP (type 96) — jitter only; play clock holds the rest.
pub const REALTIME_PREBUFFER_MS: u32 = 80;
/// WASAPI jitter only — lyric/AirPlay lead is applied in [`super::clock::PlayClock`].
pub const MEDIA_PREBUFFER_MS: u32 = 80;
/// WASAPI client buffer duration.
const WASAPI_BUFFER_MS: u32 = 100;
const STARVE_REPRIME_COUNT: u32 = 30;

/// Actual device format the renderer opened with.
#[derive(Debug, Clone, Copy)]
pub struct RenderFormat {
    pub sample_rate: u32,
    pub channels: u16,
    /// True when mix format is float32 (common on Windows shared mode).
    #[allow(dead_code)]
    pub float_mix: bool,
}

/// Push PCM here from the decode path; the render thread drains to WASAPI.
pub struct AudioRenderer {
    producer: Producer<i16>,
    running: Arc<AtomicBool>,
    underruns: Arc<AtomicU64>,
    dropped: Arc<AtomicU64>,
    /// Real samples written to the device (not silence pads).
    samples_out: Arc<AtomicU64>,
    ring_samples: Arc<AtomicU64>,
    join: Option<JoinHandle<()>>,
    format: RenderFormat,
}

impl AudioRenderer {
    /// Open default render endpoint at its **mix format** rate/channels.
    ///
    /// Returns the format so the caller can resample source PCM to match.
    pub fn start(flush: Arc<AtomicBool>, prebuffer_ms: u32) -> Result<(Self, RenderFormat)> {
        // Probe mix format on this thread first (COM), then spawn render thread
        // with the same format choices.
        let format = probe_mix_format()?;
        let sample_rate = format.sample_rate;
        let channels = format.channels;
        let prebuffer_ms = prebuffer_ms.clamp(80, 3_000);

        let ring_cap = (sample_rate as usize) * channels as usize * 4;
        let (producer, consumer) = RingBuffer::<i16>::new(ring_cap.max(8192));
        let running = Arc::new(AtomicBool::new(true));
        let underruns = Arc::new(AtomicU64::new(0));
        let dropped = Arc::new(AtomicU64::new(0));
        let samples_out = Arc::new(AtomicU64::new(0));
        let ring_samples = Arc::new(AtomicU64::new(0));

        let run = running.clone();
        let fl = flush.clone();
        let und = underruns.clone();
        let sout = samples_out.clone();
        let ring_s = ring_samples.clone();

        let join = thread::Builder::new()
            .name("homecast-wasapi-render".into())
            .spawn(move || {
                if let Err(e) = render_thread(
                    consumer,
                    run,
                    fl,
                    und,
                    sout,
                    ring_s,
                    sample_rate,
                    channels,
                    prebuffer_ms,
                ) {
                    warn!("WASAPI render thread exited: {e:#}");
                }
            })
            .context("spawn WASAPI render thread")?;

        info!(
            "WASAPI render started (mix {} Hz / {} ch, ring≈{} samples, prebuffer={}ms)",
            sample_rate, channels, ring_cap, prebuffer_ms
        );

        let this = Self {
            producer,
            running,
            underruns,
            dropped,
            samples_out,
            ring_samples,
            join: Some(join),
            format,
        };
        Ok((this, format))
    }

    /// Non-blocking push of interleaved i16 samples (already at mix rate).
    pub fn push_pcm(&mut self, samples: &[i16]) -> usize {
        let mut n = 0;
        for &s in samples {
            match self.producer.push(s) {
                Ok(()) => {
                    n += 1;
                    self.ring_samples.fetch_add(1, Ordering::Relaxed);
                }
                Err(_) => {
                    self.dropped
                        .fetch_add((samples.len() - n) as u64, Ordering::Relaxed);
                    break;
                }
            }
        }
        n
    }

    pub fn underruns(&self) -> u64 {
        self.underruns.load(Ordering::Relaxed)
    }

    pub fn dropped(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }

    pub fn samples_out(&self) -> u64 {
        self.samples_out.load(Ordering::Relaxed)
    }

    pub fn buffered_ms(&self) -> u32 {
        let n = self.ring_samples.load(Ordering::Relaxed);
        let ch = self.format.channels.max(1) as u64;
        let rate = self.format.sample_rate.max(1) as u64;
        ((n / ch) * 1000 / rate) as u32
    }

    pub fn stop(mut self) {
        self.running.store(false, Ordering::SeqCst);
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
    }
}

impl Drop for AudioRenderer {
    fn drop(&mut self) {
        self.running.store(false, Ordering::SeqCst);
    }
}

fn probe_mix_format() -> Result<RenderFormat> {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let enumerator: IMMDeviceEnumerator =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
                .context("MMDeviceEnumerator")?;
        let device = enumerator
            .GetDefaultAudioEndpoint(eRender, eConsole)
            .context("default render endpoint")?;
        let audio_client: IAudioClient = device.Activate(CLSCTX_ALL, None)?;
        let mix_ptr = audio_client.GetMixFormat()?;
        // Copy fields out of packed WAVEFORMATEX (avoid unaligned references).
        let rate = (*mix_ptr).nSamplesPerSec;
        let ch = (*mix_ptr).nChannels;
        let bits = (*mix_ptr).wBitsPerSample;
        let tag = (*mix_ptr).wFormatTag;
        // Float mix is common (IEEE float or WAVEFORMATEXTENSIBLE 32-bit).
        let float_mix = tag == 3 || tag == 0xFFFE || bits == 32;
        if !mix_ptr.is_null() {
            windows::Win32::System::Com::CoTaskMemFree(Some(mix_ptr as *const _));
        }
        info!(
            "WASAPI mix format: {rate} Hz / {ch} ch / {bits}-bit (float_path={float_mix})"
        );
        Ok(RenderFormat {
            sample_rate: rate.max(8000),
            channels: ch.max(1),
            float_mix,
        })
    }
}

fn render_thread(
    mut consumer: Consumer<i16>,
    running: Arc<AtomicBool>,
    flush: Arc<AtomicBool>,
    underruns: Arc<AtomicU64>,
    samples_out: Arc<AtomicU64>,
    ring_samples: Arc<AtomicU64>,
    want_rate: u32,
    want_ch: u16,
    prebuffer_ms: u32,
) -> Result<()> {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
    }

    let mut task_idx = 0u32;
    let mmcss = unsafe {
        AvSetMmThreadCharacteristicsW(w!("Pro Audio"), &mut task_idx).ok()
    };
    let _ = unsafe {
        SetThreadPriority(
            windows::Win32::System::Threading::GetCurrentThread(),
            THREAD_PRIORITY_TIME_CRITICAL,
        )
    };

    let result = (|| -> Result<()> {
        unsafe {
            let enumerator: IMMDeviceEnumerator =
                CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
                    .context("MMDeviceEnumerator")?;
            let device = enumerator
                .GetDefaultAudioEndpoint(eRender, eConsole)
                .context("default render endpoint")?;
            let audio_client: IAudioClient = device.Activate(CLSCTX_ALL, None)?;

            let mix_ptr = audio_client.GetMixFormat()?;
            let rate = (*mix_ptr).nSamplesPerSec as usize;
            let ch = (*mix_ptr).nChannels as usize;
            let bits = (*mix_ptr).wBitsPerSample;
            let tag = (*mix_ptr).wFormatTag;
            let use_float_mix = tag == 3 || tag == 0xFFFE || bits == 32;

            let buffer_duration: i64 =
                (10_000_000i64 * WASAPI_BUFFER_MS as i64) / 1000;
            let stream_flags = AUDCLNT_STREAMFLAGS_EVENTCALLBACK;

            // Native mix format (engine rate) — we resample ALAC into this rate.
            audio_client
                .Initialize(
                    AUDCLNT_SHAREMODE_SHARED,
                    stream_flags,
                    buffer_duration,
                    0,
                    mix_ptr,
                    None,
                )
                .context("IAudioClient::Initialize mix format")?;

            if !mix_ptr.is_null() {
                windows::Win32::System::Com::CoTaskMemFree(Some(mix_ptr as *const _));
            }

            // Sanity: should match probe.
            if rate as u32 != want_rate || ch as u16 != want_ch {
                warn!(
                    "WASAPI mix rate/ch changed between probe and open: probe={want_rate}/{want_ch} now={rate}/{ch}"
                );
            }

            let event = CreateEventW(None, false, false, None)?;
            audio_client.SetEventHandle(event)?;
            let render: IAudioRenderClient = audio_client.GetService()?;
            let buffer_frames = audio_client.GetBufferSize()?;

            let mut default_period = 0i64;
            let mut min_period = 0i64;
            let _ = audio_client.GetDevicePeriod(
                Some(&mut default_period as *mut _),
                Some(&mut min_period as *mut _),
            );
            let period_frames = if default_period > 0 {
                ((default_period as u64 * rate as u64) / 10_000_000).max(64) as usize
            } else {
                (rate * 10 / 1000).max(64)
            };

            audio_client.Start()?;

            info!(
                "WASAPI render running: {} Hz / {} ch, buffer_frames={} period_frames≈{} float_mix={} buffer_ms={}",
                rate, ch, buffer_frames, period_frames, use_float_mix, WASAPI_BUFFER_MS
            );

            let prebuffer_samples = (rate * ch * prebuffer_ms as usize) / 1000;
            // Fill at most one period per event (matches engine clock).
            let max_frames = period_frames.max(64).min(buffer_frames as usize);
            let mut pcm_i16 = vec![0i16; buffer_frames as usize * ch.max(1)];
            let mut primed = false;
            let mut last_und_log = 0u64;
            let mut consecutive_empty = 0u32;
            let mut last_sample = 0i16;
            let fade_total = ((rate * ch * 60) / 1000) as i32; // ~60 ms
            let mut fade_left = fade_total;

            while running.load(Ordering::SeqCst) {
                if flush.swap(false, Ordering::SeqCst) {
                    while consumer.pop().is_ok() {}
                    ring_samples.store(0, Ordering::Relaxed);
                    primed = false;
                    consecutive_empty = 0;
                    last_sample = 0;
                    fade_left = fade_total;
                    info!("WASAPI ring flushed — re-prebuffering");
                }

                let wr = WaitForSingleObject(event, 40);
                if wr != WAIT_OBJECT_0 {
                    ring_samples.store(consumer.slots() as u64, Ordering::Relaxed);
                    continue;
                }

                let padding = audio_client.GetCurrentPadding()?;
                let available = buffer_frames.saturating_sub(padding);
                if available == 0 {
                    continue;
                }

                let frames = (available as usize).min(max_frames);
                let samples_needed = frames * ch;
                let frames_u32 = frames as u32;

                let slots = consumer.slots();
                ring_samples.store(slots as u64, Ordering::Relaxed);

                if !primed {
                    if slots < prebuffer_samples {
                        write_silence(&render, frames_u32, samples_needed, use_float_mix)?;
                        continue;
                    }
                    primed = true;
                    consecutive_empty = 0;
                    info!(
                        "WASAPI prebuffer ready ({} samples ≈ {} ms @ {} Hz)",
                        prebuffer_samples, prebuffer_ms, rate
                    );
                }

                // Pure 1:1 at mix rate.
                let mut got = 0usize;
                while got < samples_needed {
                    match consumer.pop() {
                        Ok(s) => {
                            let mut out = s;
                            if fade_left > 0 {
                                let g = (fade_total - fade_left) as f32 / fade_total.max(1) as f32;
                                out = ((s as f32) * g.clamp(0.0, 1.0)).round() as i16;
                                fade_left -= 1;
                            }
                            pcm_i16[got] = out;
                            last_sample = out;
                            got += 1;
                        }
                        Err(_) => break,
                    }
                }

                if got < samples_needed {
                    let u = underruns.fetch_add(1, Ordering::Relaxed) + 1;
                    let rem = samples_needed - got;
                    for i in 0..rem {
                        let t = (i + 1) as f32 / rem as f32;
                        let v = (last_sample as f32 * (1.0 - t) * 0.4).round() as i32;
                        pcm_i16[got + i] = v.clamp(i16::MIN as i32, i16::MAX as i32) as i16;
                    }
                    if got == 0 {
                        consecutive_empty = consecutive_empty.saturating_add(1);
                    } else {
                        consecutive_empty = 0;
                    }
                    if consecutive_empty >= STARVE_REPRIME_COUNT {
                        primed = false;
                        consecutive_empty = 0;
                        fade_left = fade_total;
                        warn!("WASAPI starved ({u} underruns) — re-prebuffer");
                    } else if u == 1 || u.saturating_sub(last_und_log) >= 500 {
                        let ms = consumer.slots() * 1000 / (rate * ch).max(1);
                        warn!(
                            "WASAPI underrun #{u} (got {got}/{samples_needed}, ring≈{ms}ms)"
                        );
                        last_und_log = u;
                    }
                } else {
                    consecutive_empty = 0;
                }

                ring_samples.store(consumer.slots() as u64, Ordering::Relaxed);

                let buf_ptr = render.GetBuffer(frames_u32)?;
                if use_float_mix {
                    let fptr = buf_ptr as *mut f32;
                    for i in 0..samples_needed {
                        let f = pcm_i16.get(i).copied().unwrap_or(0) as f32 / 32768.0;
                        *fptr.add(i) = f;
                    }
                } else {
                    // Mix is integer; may be 16 or 24/32 — for non-float we requested i16 path
                    // only if Initialize with mix failed. Mix float is the common case.
                    let dest =
                        std::slice::from_raw_parts_mut(buf_ptr as *mut i16, samples_needed);
                    dest.copy_from_slice(&pcm_i16[..samples_needed]);
                }
                render.ReleaseBuffer(frames_u32, 0)?;
                // Count only real audio (not silence pads) for rate diagnostics.
                samples_out.fetch_add(got as u64, Ordering::Relaxed);
            }

            audio_client.Stop()?;
        }
        Ok(())
    })();

    if let Some(h) = mmcss {
        unsafe {
            let _ = AvRevertMmThreadCharacteristics(h);
        }
    }
    result
}

unsafe fn write_silence(
    render: &IAudioRenderClient,
    available: u32,
    samples_needed: usize,
    use_float_mix: bool,
) -> Result<()> {
    let buf_ptr = render.GetBuffer(available)?;
    if use_float_mix {
        let fptr = buf_ptr as *mut f32;
        for i in 0..samples_needed {
            *fptr.add(i) = 0.0;
        }
    } else {
        let dest = std::slice::from_raw_parts_mut(buf_ptr as *mut i16, samples_needed);
        dest.fill(0);
    }
    render.ReleaseBuffer(available, 0)?;
    Ok(())
}
