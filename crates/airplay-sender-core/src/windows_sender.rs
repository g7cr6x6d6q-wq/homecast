//! Windows-specific real-time ALAC sender thread.
//!
//! This is the critical low-jitter path for AirPlay 2 on Windows:
//! - Dedicated OS thread (never inside a general-purpose async runtime for the hot path).
//! - MMCSS "Pro Audio" + THREAD_PRIORITY_TIME_CRITICAL (exact pattern proven by AirSend).
//! - Absolute deadline scheduling targeting exactly 8 ms (352 samples @ 44.1 kHz).
//! - Drains the lock-free rtrb Consumer<i16> coming from the WASAPI capture thread.
//! - Feeds the standalone alac-encoder, producing properly sized ALAC frames for RTP.
//!
//! References:
//! - research/JITTER.md (the #1 document for HomePod stability)
//! - research/plan.md (Windows porting notes from AirSend)
//! - airplay2-rs streamer.rs + the 70 ms HomePod buffer reality

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use alac_encoder::{AlacEncoder, FormatDescription};
use anyhow::{Context, Result};
use rtrb::Consumer;
use spin_sleep::sleep;
use std::net::SocketAddr;
use tracing::{debug, info, warn};
use windows::core::PCWSTR;
use windows::Win32::Foundation::HANDLE;
use windows::Win32::System::Threading::{
    AvRevertMmThreadCharacteristics, AvSetMmThreadCharacteristicsW, SetThreadPriority,
    THREAD_PRIORITY_TIME_CRITICAL,
};

use airplay_windows_capture::AudioFormat;

use crate::resampler::StreamingResampler;
use crate::codec_diagnostics::CodecTrace;
use crate::rtp::RtpSender;

/// Target AirPlay parameters (the only ones HomePod reliably accepts well).
pub const AIRPLAY_SAMPLE_RATE: u32 = 44100;
pub const AIRPLAY_CHANNELS: u32 = 2;
pub const AIRPLAY_SAMPLES_PER_FRAME: usize = 352; // 8 ms packets
pub const AIRPLAY_BYTES_PER_FRAME: usize = AIRPLAY_SAMPLES_PER_FRAME * AIRPLAY_CHANNELS as usize * 2;

// Multiply before dividing: rounding the packet rate to 125 Hz sends only
// 44,000 samples/sec and forces periodic backlog drops from a 44,100 Hz source.
const FRAME_INTERVAL: Duration = Duration::from_nanos(
    1_000_000_000 * AIRPLAY_SAMPLES_PER_FRAME as u64 / AIRPLAY_SAMPLE_RATE as u64,
);

#[derive(Default)]
struct PacketCadence {
    remainder: u64,
}

/// Soften only the transition out of sustained digital silence. Track stereo
/// sample frames, rather than packet counts, so the ramp stays exactly 10 ms.
struct IdleStartSmoother {
    silent_frames: usize,
    ramp_remaining: usize,
}

impl IdleStartSmoother {
    const IDLE_FRAMES: usize = AIRPLAY_SAMPLE_RATE as usize * 2;
    const RAMP_FRAMES: usize = AIRPLAY_SAMPLE_RATE as usize / 100;

    fn new() -> Self {
        Self { silent_frames: Self::IDLE_FRAMES, ramp_remaining: 0 }
    }

    fn process(&mut self, pcm: &mut [i16]) {
        for frame in pcm.chunks_exact_mut(AIRPLAY_CHANNELS as usize) {
            if frame.iter().all(|&sample| sample == 0) {
                self.silent_frames = (self.silent_frames + 1).min(Self::IDLE_FRAMES);
            } else {
                if self.silent_frames == Self::IDLE_FRAMES {
                    self.ramp_remaining = Self::RAMP_FRAMES;
                }
                self.silent_frames = 0;
            }
            if self.ramp_remaining > 0 {
                let progress = (Self::RAMP_FRAMES - self.ramp_remaining + 1) as f64
                    / Self::RAMP_FRAMES as f64;
                let gain = 0.5 - 0.5 * (std::f64::consts::PI * progress).cos();
                for sample in frame {
                    *sample = (*sample as f64 * gain).round() as i16;
                }
                self.ramp_remaining -= 1;
            }
        }
    }
}

impl PacketCadence {
    fn next_interval(&mut self) -> Duration {
        let numerator = 1_000_000_000 * AIRPLAY_SAMPLES_PER_FRAME as u64 + self.remainder;
        self.remainder = numerator % AIRPLAY_SAMPLE_RATE as u64;
        Duration::from_nanos(numerator / AIRPLAY_SAMPLE_RATE as u64)
    }
}

/// Statistics reported by the real-time sender.
#[derive(Debug, Default, Clone)]
pub struct SenderStats {
    pub packets_sent: u64,
    pub samples_consumed: u64,
    pub underruns: u64,
    pub encode_errors: u64,
    pub current_buffer_level: usize,
}

/// The handle returned to the session. Dropping it or calling shutdown stops the thread.
pub struct WindowsRealTimeSender {
    shutdown_tx: Option<mpsc::Sender<()>>,
    thread: Option<JoinHandle<SenderStats>>,
    stats_packets: std::sync::Arc<AtomicU64>,
    stats_underruns: std::sync::Arc<AtomicU64>,
    stats_ctrl_rx: std::sync::Arc<AtomicU64>,
}

impl WindowsRealTimeSender {
    /// Spawn the dedicated real-time sender thread.
    ///
    /// The thread will immediately boost itself with MMCSS "Pro Audio" + TIME_CRITICAL.
    /// It drains `consumer` (the raw i16 samples from the WASAPI capture) and encodes
    /// them into ALAC frames at the exact AirPlay cadence.
    ///
    /// If `rtp_target` is provided, the thread will also wrap each ALAC frame in a
    /// basic RTP packet (PT=96) and send it via UDP.
    ///
    /// If `encryption_key` is provided, all RTP audio frames will be encrypted
    /// using AirPlay 2 ChaCha20-Poly1305 (exact reference construction).
    ///
    /// `control_target` is the HomePod controlPort for sync packets.
    /// `local_control_socket` must be the socket bound to the local port we
    /// advertised in SETUP Phase 2 — sync is sent from that source port.
    /// `ptp_master_clock_id` enables PT=87 PTP sync (required after BMCA with HomePod).
    /// `render_delay_ms` schedules audio into the future.
    /// `classic_timeline` is FairPlay FLUSH (seq, rtptime) when AES RAOP is used.
    /// `data_bind_ip` binds the RTP data socket to the SDP client IPv4 when set.
    pub fn spawn(
        consumer: Consumer<i16>,
        capture_format: AudioFormat,
        rtp_target: Option<SocketAddr>,
        control_target: Option<SocketAddr>,
        local_control_socket: Option<std::net::UdpSocket>,
        encryption_key: Option<crate::crypto::AirPlaySessionKey>,
        // Classic RAOP AES (AirServer). Takes priority over ChaCha when set.
        aes_raop: Option<crate::crypto::RaopAesKey>,
        // When true, send raw LPCM s16 stereo instead of ALAC.
        use_pcm: bool,
        // LPCM sample endianness (true = big-endian).
        pcm_big_endian: bool,
        render_delay_ms: u64,
        ptp_master_clock_id: Option<[u8; 8]>,
        classic_timeline: Option<(u16, u32)>,
        data_bind_ip: Option<std::net::Ipv4Addr>,
    ) -> Result<Self> {
        Self::spawn_transport(consumer, capture_format, rtp_target, control_target,
            local_control_socket, encryption_key, aes_raop, use_pcm, pcm_big_endian,
            render_delay_ms, ptp_master_clock_id, classic_timeline, data_bind_ip, None, None)
    }

    pub(crate) fn spawn_transport(
        mut consumer: Consumer<i16>,
        capture_format: AudioFormat,
        rtp_target: Option<SocketAddr>,
        control_target: Option<SocketAddr>,
        local_control_socket: Option<std::net::UdpSocket>,
        encryption_key: Option<crate::crypto::AirPlaySessionKey>,
        aes_raop: Option<crate::crypto::RaopAesKey>,
        use_pcm: bool,
        pcm_big_endian: bool,
        render_delay_ms: u64,
        ptp_master_clock_id: Option<[u8; 8]>,
        classic_timeline: Option<(u16, u32)>,
        data_bind_ip: Option<std::net::Ipv4Addr>,
        prepared_buffered: Option<crate::buffered_test::TcpAudio>,
        measured_clock: Option<crate::buffered_test::ClockHandle>,
    ) -> Result<Self> {
        // Connect on the caller before reporting success; errors cannot become silent UDP fallback.
        let mut buffered = if let Some(audio) = prepared_buffered {
            Some(audio)
        } else if crate::buffered_test::enabled() {
            anyhow::ensure!(!use_pcm && aes_raop.is_none() && classic_timeline.is_none()
                && ptp_master_clock_id.is_some(), "Buffered test requires ALAC/ChaCha/PTP");
            Some(crate::buffered_test::TcpAudio::connect(
                rtp_target.context("Buffered test needs TCP dataPort")?,
                encryption_key.context("Buffered test needs SETUP audio key")?,
            ).context("Buffered TCP connect failed")?)
        } else { None };
        let (shutdown_tx, shutdown_rx) = mpsc::channel();

        let packets = std::sync::Arc::new(AtomicU64::new(0));
        let underruns = std::sync::Arc::new(AtomicU64::new(0));
        let ctrl_rx = std::sync::Arc::new(AtomicU64::new(0));

        let packets_clone = packets.clone();
        let underruns_clone = underruns.clone();
        let ctrl_rx_clone = ctrl_rx.clone();

        // Move encryption key (if any) into the real-time thread
        let encryption_key_for_thread = encryption_key;
        let aes_raop_for_thread = aes_raop;
        let use_pcm_for_thread = use_pcm;
        let pcm_be_for_thread = pcm_big_endian;
        let control_socket_for_thread = local_control_socket;
        let classic_timeline_for_thread = classic_timeline;
        let data_bind_ip_for_thread = data_bind_ip;
        // Dump first N wire packets for offline analysis (set AIRPLAY_RTP_DUMP=1).
        let dump_wire = std::env::var("AIRPLAY_RTP_DUMP")
            .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
            .unwrap_or(false);
        // AIRPLAY_KNOWN_GOOD_ALAC=1: send pre-decoded-offline sine ALAC frames
        // (ffmpeg CAF decode peak≈12k) instead of live WASAPI — isolates capture.
        let known_good = std::env::var("AIRPLAY_KNOWN_GOOD_ALAC")
            .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
            .unwrap_or(false);
        let known_frames: Vec<Vec<u8>> = if known_good {
            let blob = include_bytes!("assets/known_good_alac.bin");
            let mut frames = Vec::new();
            let mut o = 0usize;
            while o + 2 <= blob.len() {
                let n = u16::from_be_bytes([blob[o], blob[o + 1]]) as usize;
                o += 2;
                if o + n > blob.len() {
                    break;
                }
                frames.push(blob[o..o + n].to_vec());
                o += n;
            }
            info!(
                "KNOWN_GOOD_ALAC: {} pre-verified frames (offline ffmpeg peak>0)",
                frames.len()
            );
            frames
        } else {
            Vec::new()
        };

        let thread = thread::Builder::new()
            .name("airplay-rt-sender".into())
            .spawn(move || {
                // === CRITICAL: Boost this thread exactly like AirSend does ===
                let mmcss_handle: Option<HANDLE> = apply_realtime_priority();
                let mut known_idx: usize = 0;
                let use_known = !known_frames.is_empty();

                info!(
                    "Real-time AirPlay sender thread started (target: {} Hz, {} samples/frame = 8 ms)",
                    AIRPLAY_SAMPLE_RATE, AIRPLAY_SAMPLES_PER_FRAME
                );

                let need_resample = capture_format.sample_rate != AIRPLAY_SAMPLE_RATE
                    || capture_format.channels as u32 != AIRPLAY_CHANNELS;
                if need_resample {
                    info!(
                        "Resampling capture {} Hz / {} ch → AirPlay {} Hz / {} ch",
                        capture_format.sample_rate,
                        capture_format.channels,
                        AIRPLAY_SAMPLE_RATE,
                        AIRPLAY_CHANNELS
                    );
                } else {
                    info!("Capture already matches AirPlay format ({} Hz stereo)", AIRPLAY_SAMPLE_RATE);
                }

                // ALAC encoder only when not sending raw LPCM.
                let alac_output_format = if buffered.is_some() { crate::buffered_test::alac_format() } else { FormatDescription::alac(
                    AIRPLAY_SAMPLE_RATE as f64,
                    AIRPLAY_SAMPLES_PER_FRAME as u32,
                    AIRPLAY_CHANNELS,
                ) };
                let pcm_input_format = if buffered.is_some() { FormatDescription::pcm_s24be(AIRPLAY_SAMPLE_RATE as f64, AIRPLAY_CHANNELS) } else { FormatDescription::pcm::<i16>(
                    AIRPLAY_SAMPLE_RATE as f64,
                    AIRPLAY_CHANNELS,
                ) };
                let mut encoder = if use_pcm_for_thread {
                    info!(
                        "Payload mode: raw LPCM s16 stereo ({}, no ALAC encode)",
                        if pcm_be_for_thread {
                            "big-endian"
                        } else {
                            "little-endian"
                        }
                    );
                    None
                } else {
                    let enc = AlacEncoder::new(&alac_output_format);
                    debug!(
                        "ALAC magic cookie length: {} bytes",
                        enc.magic_cookie().len()
                    );
                    Some(enc)
                };

                let codec_trace = encoder.as_ref().and_then(|enc| CodecTrace::from_env(&enc.magic_cookie()));

                let mut rtp = if buffered.is_some() { None } else if let Some(addr) = rtp_target {
                    match RtpSender::new_bound(Some(addr), data_bind_ip_for_thread) {
                        Ok(mut r) => {
                            if let Some(ip) = data_bind_ip_for_thread {
                                info!("RTP data socket bound to {ip}");
                            }
                            if let Some(aes) = aes_raop_for_thread {
                                r.set_aes_raop(aes);
                                info!(
                                    "RTP encryption enabled (RAOP AES {:?}) — AirServer audio path",
                                    aes.mode
                                );
                            } else if let Some(key) = encryption_key_for_thread {
                                let cipher = crate::crypto::AirPlayAudioCipher::new(key);
                                r.set_cipher(cipher);
                                info!("RTP encryption enabled (AirPlay 2 ChaCha20-Poly1305) — required for HomePod audio");
                            } else {
                                warn!("RTP encryption DISABLED — clear ALAC (legacy RAOP trial)");
                            }
                            if let Some(ctrl) = control_target {
                                r.set_control_dest(ctrl);
                                info!("RTP control/sync dest = {}", ctrl);
                            } else {
                                warn!("No control port — sync packets may not reach HomePod");
                            }
                            // CRITICAL: send sync FROM the SETUP-advertised local control port.
                            if let Some(ctrl_sock) = control_socket_for_thread {
                                let src = ctrl_sock
                                    .local_addr()
                                    .map(|a| a.to_string())
                                    .unwrap_or_else(|_| "?".into());
                                r.set_control_socket(ctrl_sock);
                                info!(
                                    "Sync packets will source from local control UDP {} (matches SETUP controlPort)",
                                    src
                                );
                            } else {
                                warn!(
                                    "No local control socket — sync will leave from data port; HomePod often ignores that"
                                );
                            }
                            // airplay2-rs: SSRC=0 always.
                            r.set_ssrc(0);
                            if let Some((seq, rtptime)) = classic_timeline_for_thread {
                                // Classic RAOP / FairPlay / RSA / clear: iPhone-style
                                // FLUSH timeline + PT=84 burst with 77175-sample lag.
                                if aes_raop_for_thread.is_none() {
                                    r.enable_classic_clear_raop();
                                }
                                let sync_lat = crate::rtp::classic_sync_latency_samples();
                                r.enable_classic_raop_timing(seq, rtptime, sync_lat);
                                info!(
                                    "Classic RAOP timeline: seq={seq} rtptime={rtptime} sync_latency={sync_lat}"
                                );
                            } else {
                                // AP2/HomePod: timeline matches RECORD (0/0)
                                r.set_timeline(0, 0);
                            }
                            if let Some(cid) = ptp_master_clock_id {
                                r.set_ptp_master_clock_id(cid);
                                if let Some(clock) = measured_clock.clone() { r.set_measured_ptp_clock(clock); }
                                info!(
                                    "PTP mode: PT=87, SSRC=0, seq=0/ts=0, clock_id={:02x?}",
                                    cid
                                );
                            } else if classic_timeline_for_thread.is_some() {
                                info!(
                                    "Classic RAOP PT=84 sync (sync_latency={}, burst before audio)",
                                    crate::rtp::classic_sync_latency_samples()
                                );
                            } else {
                                info!("NTP sync mode PT=84 (default) — SSRC=0, NtpTimingServer is reference");
                            }
                            // NTP sync schedules playout at wall_clock + render_delay.
                            // Allow aggressive Low profiles (~40–80 ms); clamp only extremes.
                            let delay = if measured_clock.is_some() {
                                render_delay_ms.clamp(40, 800)
                            } else if ptp_master_clock_id.is_some() {
                                render_delay_ms.clamp(40, 400)
                            } else {
                                render_delay_ms.clamp(40, 800)
                            };
                            r.set_render_delay_ms(delay);
                            info!(
                                "RTP/UDP sender ready. data={} SSRC=0x{:08x} render_delay_ms={}",
                                addr,
                                r.ssrc(),
                                delay
                            );
                            Some(r)
                        }
                        Err(e) => {
                            warn!("Failed to create RTP sender socket: {}. Continuing without UDP output.", e);
                            None
                        }
                    }
                } else {
                    info!("No RTP target provided — running in encode-only mode (no UDP packets sent)");
                    None
                };

                let frame_size = AIRPLAY_SAMPLES_PER_FRAME * AIRPLAY_CHANNELS as usize; // 704 i16 values
                // frame_buffer holds **AirPlay-rate** interleaved samples (after optional resample)
                let mut frame_buffer: Vec<i16> = Vec::with_capacity(frame_size);
                let mut resampler = if need_resample {
                    info!("Using cubic Hermite resampler + anti-alias LPF");
                    Some(StreamingResampler::new(
                        capture_format.sample_rate,
                        AIRPLAY_SAMPLE_RATE,
                        capture_format.channels as usize,
                        AIRPLAY_CHANNELS as usize,
                    ))
                } else {
                    None
                };
                // Scratch for raw capture samples when resampling
                let mut raw_scratch: Vec<i16> = Vec::with_capacity(4096);

                let mut local_underruns = 0u64;
                let mut local_packets = 0u64;
                let mut local_samples = 0u64;
                let mut last_stats_log = Instant::now();
                let diagnostic_trace = buffered.as_ref().and_then(|b| b.trace.clone())
                    .or_else(|| rtp.as_ref().and_then(|sender| sender.diagnostic_trace()));
                let mut idle_start = IdleStartSmoother::new();
                let mut last_capture_data = Instant::now();

                // Absolute deadline scheduling (prevents drift, per JITTER.md).
                let frame_interval = FRAME_INTERVAL;

                // Helper: drain WASAPI → frame_buffer (shared by prime + hot loop).
                let drain_capture = |consumer: &mut Consumer<i16>,
                                     resampler: &mut Option<StreamingResampler>,
                                     raw_scratch: &mut Vec<i16>,
                                     frame_buffer: &mut Vec<i16>,
                                     frame_size: usize| {
                    if let Some(ref mut rs) = resampler {
                        raw_scratch.clear();
                        while raw_scratch.len() < 2048 {
                            match consumer.pop() {
                                Ok(s) => raw_scratch.push(s),
                                Err(_) => break,
                            }
                        }
                        if !raw_scratch.is_empty() {
                            rs.push(raw_scratch, frame_buffer);
                        }
                        !raw_scratch.is_empty()
                    } else {
                        let before = frame_buffer.len();
                        while frame_buffer.len() < frame_size * 8 {
                            match consumer.pop() {
                                Ok(sample) => frame_buffer.push(sample),
                                Err(_) => break,
                            }
                        }
                        frame_buffer.len() != before
                    }
                };

                // Prime ~2–3 frames of capture before the first RTP so we don't open
                // with a burst of silence pads / early underruns.
                if !use_known {
                    let prime_deadline = Instant::now() + Duration::from_millis(48);
                    while Instant::now() < prime_deadline && frame_buffer.len() < frame_size * 3 {
                        drain_capture(
                            &mut consumer,
                            &mut resampler,
                            &mut raw_scratch,
                            &mut frame_buffer,
                            frame_size,
                        );
                        if frame_buffer.len() < frame_size * 3 {
                            sleep(Duration::from_millis(1));
                        }
                    }
                    info!(
                        "Sender primed: ~{} frames (~{} ms) in buffer before first RTP",
                        frame_buffer.len() / frame_size,
                        (frame_buffer.len() / AIRPLAY_CHANNELS as usize) as u64 * 1000
                            / AIRPLAY_SAMPLE_RATE as u64
                    );
                }

                let mut cadence = PacketCadence::default();
                let mut next_deadline = Instant::now() + cadence.next_interval();

                'sender: loop {
                    // Check for graceful shutdown.
                    if shutdown_rx.try_recv().is_ok() {
                        info!("Real-time sender received shutdown signal");
                        break;
                    }

                    // Always drain capture so the WASAPI ring does not stall.
                    // When use_known, PCM is discarded — send rate must not wait on capture.
                    if consumer.slots() > 0 && last_capture_data.elapsed() >= Duration::from_secs(2) {
                        // No capture callbacks during idle: do not interpolate new
                        // audio against the samples/filter history from before the gap.
                        if let Some(ref mut rs) = resampler { rs.reset(); }
                        if let (Some(trace), Some(sender)) = (&diagnostic_trace, &rtp) {
                            trace.record("capture_resume", sender.sequence(), sender.timestamp(),
                                [last_capture_data.elapsed().as_nanos() as u64, frame_buffer.len() as u64, 0, 0]);
                        }
                        debug!("Capture resumed after idle; cleared resampler history");
                    }
                    let buffer_before_capture = frame_buffer.len();
                    let received_capture = drain_capture(
                        &mut consumer,
                        &mut resampler,
                        &mut raw_scratch,
                        &mut frame_buffer,
                        frame_size,
                    );
                    if let (Some(trace), Some(sender)) = (&diagnostic_trace, &rtp) {
                        trace.record("capture_read", sender.sequence(), sender.timestamp(),
                            [frame_buffer.len().saturating_sub(buffer_before_capture) as u64,
                                consumer.slots() as u64, received_capture as u64, 0]);
                    }
                    if received_capture { last_capture_data = Instant::now(); }

                    // Bound backlog so latency cannot grow over time.
                    // Keep at most ~64 ms (8 frames) of pending AirPlay audio.
                    // Slightly roomier than 48 ms so brief WASAPI hiccups don't force
                    // silence pads; still well under HomePod's ~70–100 ms buffer.
                    const MAX_BACKLOG_FRAMES: usize = 8;
                    let max_samples = frame_size * MAX_BACKLOG_FRAMES;
                    if frame_buffer.len() > max_samples {
                        let drop_n = frame_buffer.len() - max_samples;
                        // Drop whole frames from the front
                        let drop_frames = drop_n / frame_size;
                        if drop_frames > 0 {
                            frame_buffer.drain(..drop_frames * frame_size);
                            if let (Some(trace), Some(sender)) = (&diagnostic_trace, &rtp) {
                                trace.record("backlog_drop", sender.sequence(), sender.timestamp(),
                                    [(drop_frames * frame_size) as u64, frame_buffer.len() as u64, 0, 0]);
                            }
                            if local_packets % 250 == 0 {
                                debug!(
                                    "Dropped {} backlog frames to hold latency (buf={})",
                                    drop_frames,
                                    frame_buffer.len() / frame_size
                                );
                            }
                        }
                    }

                    // KNOWN_GOOD: fire every deadline regardless of capture fill.
                    // Live path: if the ring is short, pad with silence and still send.
                    // Skipping RTP creates sequence/timestamp gaps → pops and 1–2 s dropouts
                    // on AirServer/HomePod; continuous silence keeps the playout clock filled.
                    let mut padded_samples = 0;
                    if !use_known && frame_buffer.len() < frame_size {
                        let need = frame_size - frame_buffer.len();
                        padded_samples = need;
                        frame_buffer.resize(frame_buffer.len() + need, 0);
                        local_underruns += 1;
                        underruns_clone.store(local_underruns, Ordering::Relaxed);
                    }

                    let can_send = use_known || frame_buffer.len() >= frame_size;
                    if can_send {
                        if !use_known {
                            idle_start.process(&mut frame_buffer[..frame_size]);
                        }
                        let mut peak: i16 = 0;
                        if frame_buffer.len() >= frame_size {
                            for &s in &frame_buffer[..frame_size] {
                                let a = s.saturating_abs();
                                if a > peak {
                                    peak = a;
                                }
                            }
                        }

                        if let (Some(trace), Some(sender)) = (&diagnostic_trace, &rtp) {
                            trace.record("audio_buffer", sender.sequence(), sender.timestamp(),
                                [frame_buffer.len() as u64, consumer.slots() as u64,
                                    padded_samples as u64, peak as u64]);
                        }

                        // Build payload: continuous known-good sine (ALAC or LPCM), live LPCM, or ALAC.
                        let payload_opt: Option<Vec<u8>> = if use_known && !use_pcm_for_thread {
                            // Continuous 440 Hz stereo sine → live ALAC encode.
                            // Do NOT cycle a short pre-baked clip: that loops every
                            // ~168 ms and causes audible clicks/pops at the wrap.
                            // Phase advances every frame so the waveform is seamless.
                            let phase0 = known_idx as f64 * AIRPLAY_SAMPLES_PER_FRAME as f64;
                            known_idx = known_idx.wrapping_add(1);
                            let mut pcm = vec![0i16; frame_size];
                            for i in 0..AIRPLAY_SAMPLES_PER_FRAME {
                                let t = (phase0 + i as f64) * 440.0 * 2.0 * std::f64::consts::PI
                                    / AIRPLAY_SAMPLE_RATE as f64;
                                let s = (t.sin() * 12_000.0) as i16;
                                pcm[i * 2] = s;
                                pcm[i * 2 + 1] = s;
                            }
                            if let Some(ref mut enc) = encoder {
                                let mut output = vec![0u8; 4096];
                                let packed = buffered.as_ref().map(|_| crate::buffered_test::pack_s24be(&pcm));
                                let input_bytes: &[u8] = packed.as_deref().unwrap_or_else(|| unsafe {
                                    std::slice::from_raw_parts(
                                        pcm.as_ptr() as *const u8,
                                        pcm.len() * 2,
                                    )
                                });
                                let written =
                                    enc.encode(&pcm_input_format, input_bytes, &mut output);
                                if written == 0 {
                                    warn!("KNOWN_GOOD ALAC encode produced 0 bytes");
                                    None
                                } else {
                                    output.truncate(written);
                                    // Hard cap: never send >352-sample uncompressed size+slop
                                    // (ffmpeg 4096-sample frames crashed AirServer Xbox).
                                    if output.len() > (if buffered.is_some() { 2112 } else { 1408 }) + 128 {
                                        warn!(
                                            "KNOWN_GOOD ALAC frame too large ({}) — dropping",
                                            output.len()
                                        );
                                        None
                                    } else {
                                        Some(output)
                                    }
                                }
                            } else {
                                // Fallback: cycle asset frames if encoder missing.
                                if known_frames.is_empty() {
                                    None
                                } else {
                                    Some(
                                        known_frames[known_idx % known_frames.len()].clone(),
                                    )
                                }
                            }
                        } else if use_known && use_pcm_for_thread {
                            // Loud 440 Hz stereo sine @ 44.1 kHz — isolates ALAC packing.
                            // Phase advances per frame so tone is continuous across packets.
                            let mut out = Vec::with_capacity(frame_size * 2);
                            let phase0 = known_idx as f64 * AIRPLAY_SAMPLES_PER_FRAME as f64;
                            for i in 0..AIRPLAY_SAMPLES_PER_FRAME {
                                let t = (phase0 + i as f64) * 440.0 * 2.0 * std::f64::consts::PI
                                    / AIRPLAY_SAMPLE_RATE as f64;
                                let s = (t.sin() * 20000.0) as i16;
                                if pcm_be_for_thread {
                                    out.extend_from_slice(&s.to_be_bytes());
                                    out.extend_from_slice(&s.to_be_bytes());
                                } else {
                                    out.extend_from_slice(&s.to_le_bytes());
                                    out.extend_from_slice(&s.to_le_bytes());
                                }
                            }
                            known_idx = known_idx.wrapping_add(1);
                            Some(out)
                        } else if use_pcm_for_thread {
                            let frame = &frame_buffer[..frame_size];
                            let mut out = Vec::with_capacity(frame.len() * 2);
                            for &s in frame {
                                if pcm_be_for_thread {
                                    out.extend_from_slice(&s.to_be_bytes());
                                } else {
                                    out.extend_from_slice(&s.to_le_bytes());
                                }
                            }
                            Some(out)
                        } else if let Some(ref mut enc) = encoder {
                            let frame = &frame_buffer[..frame_size];
                            let mut output = vec![0u8; 4096];
                            let packed = buffered.as_ref().map(|_| crate::buffered_test::pack_s24be(frame));
                            let input_bytes: &[u8] = packed.as_deref().unwrap_or_else(|| unsafe {
                                std::slice::from_raw_parts(
                                    frame.as_ptr() as *const u8,
                                    frame.len() * 2,
                                )
                            });
                            let written =
                                enc.encode(&pcm_input_format, input_bytes, &mut output);
                            if written == 0 {
                                warn!("ALAC encode produced 0 bytes");
                                None
                            } else {
                                output.truncate(written);
                                if let Some(trace) = &codec_trace {
                                    let (seq, timestamp) = buffered.as_ref().map(|b| (b.sequence(), b.timestamp))
                                        .or_else(|| rtp.as_ref().map(|sender| (sender.sequence(), sender.timestamp()))).unwrap_or((0, 0));
                                    trace.record(seq, timestamp, frame, &output);
                                }
                                Some(output)
                            }
                        } else {
                            None
                        };

                        if payload_opt.is_none() {
                            if let (Some(trace), Some(sender)) = (&diagnostic_trace, &rtp) {
                                trace.record("encode_empty", sender.sequence(), sender.timestamp(), [0; 4]);
                            }
                        }
                        if let Some(payload) = payload_opt {
                            if local_packets < 3 {
                                let head: String = payload
                                    .iter()
                                    .take(16)
                                    .map(|b| format!("{b:02x}"))
                                    .collect::<Vec<_>>()
                                    .join(" ");
                                let mode = if use_known && use_pcm_for_thread {
                                    if pcm_be_for_thread {
                                        "KNOWN_GOOD_LPCM-BE"
                                    } else {
                                        "KNOWN_GOOD_LPCM-LE"
                                    }
                                } else if use_known {
                                    "KNOWN_GOOD_SINE_ALAC"
                                } else if use_pcm_for_thread {
                                    if pcm_be_for_thread {
                                        "LPCM-BE"
                                    } else {
                                        "LPCM-LE"
                                    }
                                } else {
                                    "ALAC"
                                };
                                info!(
                                    "Audio frame #{}: payload_bytes={} pcm_peak={} mode={} head=[{head}]",
                                    local_packets + 1,
                                    payload.len(),
                                    peak,
                                    mode
                                );
                            }

                            if let Some(ref mut b) = buffered {
                                if let Some(trace) = &diagnostic_trace {
                                    trace.record("tcp_source_frame", b.sequence(), b.timestamp,
                                        [peak as u64, payload.len() as u64, frame_buffer.len() as u64, local_underruns]);
                                }
                                if let Err(e) = b.send(&payload) {
                                    tracing::error!("BUFFERED TEST ABORTED: {e}");
                                    break 'sender;
                                }
                            } else if let Some(ref mut rtp_sender) = rtp {
                                if let Some(trace) = &diagnostic_trace {
                                    trace.record("encode_ready", rtp_sender.sequence(), rtp_sender.timestamp(),
                                        [payload.len() as u64, 0, 0, 0]);
                                }
                                match rtp_sender.send_alac_frame(&payload) {
                                    Ok(bytes_on_wire) => {
                                        if local_packets < 3 {
                                            info!(
                                                "Sent RTP packet #{} wire_bytes={} encrypted={} ts={}",
                                                local_packets + 1,
                                                bytes_on_wire,
                                                rtp_sender.is_encrypted(),
                                                rtp_sender.timestamp()
                                            );
                                        }
                                        // Capture first packets for offline Wireshark-style analysis.
                                        if dump_wire && local_packets < 40 {
                                            if let Some(last) = rtp_sender.last_wire_packet() {
                                                let dir = std::env::temp_dir()
                                                    .join("homecast_rtp_dump");
                                                let _ = std::fs::create_dir_all(&dir);
                                                let path = dir.join(format!(
                                                    "pkt_{:04}.bin",
                                                    local_packets
                                                ));
                                                if let Err(e) = std::fs::write(&path, last) {
                                                    warn!("RTP dump write failed: {e}");
                                                } else if local_packets == 0 {
                                                    info!(
                                                        "RTP dump: writing first packets to {}",
                                                        dir.display()
                                                    );
                                                }
                                            }
                                        }
                                    }
                                    Err(e) => {
                                        if measured_clock.is_some() {
                                            tracing::error!("REALTIME PTP TEST ABORTED: {e}");
                                            break 'sender;
                                        }
                                        warn!("UDP send failed: {}", e);
                                    }
                                }
                            }

                            local_packets += 1;
                            local_samples += frame_size as u64;
                            packets_clone.store(local_packets, Ordering::Relaxed);

                            // Publish live control-UDP counter for AirServer path probing.
                            if let Some(ref r) = rtp {
                                ctrl_rx_clone
                                    .store(r.stats().control_pkts_recv, Ordering::Relaxed);
                            }
                            // Log off the hot path cadence: time-based, debug only after start.
                            // `info!` every ~1 s on the RT thread caused measurable deadline slips
                            // under default tracing subscribers (console I/O).
                            // AirServer/Xbox often NACKs on control UDP; clear HomeCast RX does not.
                            // Only warn when we expected AES RAOP (classic encrypted path).
                            if local_packets == 625 {
                                let crx = ctrl_rx_clone.load(Ordering::Relaxed);
                                if crx == 0 && aes_raop_for_thread.is_some() {
                                    warn!(
                                        "No control UDP from receiver after ~5s of RTP — Xbox may not \
                                         be acknowledging the audio path (silent playout)."
                                    );
                                }
                            }
                            if last_stats_log.elapsed() >= Duration::from_secs(10) {
                                last_stats_log = Instant::now();
                                let crx = ctrl_rx_clone.load(Ordering::Relaxed);
                                debug!(
                                    "Sender: {} packets (~{} ms), underruns={}, capture_ring≈{}, pcm_peak={}, ctrl_udp_rx={}",
                                    local_packets,
                                    (local_samples as f64 / AIRPLAY_CHANNELS as f64
                                        / AIRPLAY_SAMPLE_RATE as f64 * 1000.0)
                                        as u64,
                                    local_underruns,
                                    consumer.slots(),
                                    peak,
                                    crx
                                );
                            }
                        }

                        // Live path consumed one PCM frame; known-good may drain optional backlog.
                        if frame_buffer.len() >= frame_size {
                            frame_buffer.drain(..frame_size);
                        }
                    }

                    // Precise sleep until next absolute deadline (the key anti-jitter technique).
                    // If we slip more than one frame, resync the timeline so we don't
                    // permanently lag (which would grow end-to-end latency forever).
                    let now = Instant::now();
                    if next_deadline > now {
                        sleep(next_deadline - now);
                        next_deadline += cadence.next_interval();
                    } else {
                        let behind = now.saturating_duration_since(next_deadline);
                        if behind > frame_interval {
                            if let (Some(trace), Some(sender)) = (&diagnostic_trace, &rtp) {
                                trace.record("deadline_reset", sender.sequence(), sender.timestamp(),
                                    [behind.as_nanos() as u64, frame_buffer.len() as u64, 0, 0]);
                            }
                            debug!(
                                "Sender slipped {:?} — resyncing deadline (prevents latency climb)",
                                behind
                            );
                            next_deadline = now + cadence.next_interval();
                        } else {
                            next_deadline += cadence.next_interval();
                        }
                    }
                }

                // Cleanup MMCSS registration.
                if let Some(h) = mmcss_handle {
                    unsafe {
                        let _ = AvRevertMmThreadCharacteristics(h);
                    }
                }

                info!(
                    "Real-time sender thread exiting. Packets: {}, samples: {}, underruns: {}",
                    local_packets, local_samples, local_underruns
                );

                SenderStats {
                    packets_sent: local_packets,
                    samples_consumed: local_samples,
                    underruns: local_underruns,
                    encode_errors: 0,
                    current_buffer_level: 0,
                }
            })
            .context("failed to spawn real-time sender thread")?;

        Ok(Self {
            shutdown_tx: Some(shutdown_tx),
            thread: Some(thread),
            stats_packets: packets,
            stats_underruns: underruns,
            stats_ctrl_rx: ctrl_rx,
        })
    }

    pub fn packets_sent(&self) -> u64 {
        self.stats_packets.load(Ordering::Relaxed)
    }

    pub fn underruns(&self) -> u64 {
        self.stats_underruns.load(Ordering::Relaxed)
    }

    /// Control UDP packets received from the receiver (0 = never engaged audio path).
    pub fn control_pkts_recv(&self) -> u64 {
        self.stats_ctrl_rx.load(Ordering::Relaxed)
    }

    /// Request clean shutdown and join the thread. Returns final stats.
    pub fn shutdown(mut self) -> SenderStats {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
        if let Some(handle) = self.thread.take() {
            match handle.join() {
                Ok(stats) => stats,
                Err(_) => {
                    warn!("Real-time sender thread panicked during shutdown");
                    SenderStats::default()
                }
            }
        } else {
            SenderStats::default()
        }
    }
}

impl Drop for WindowsRealTimeSender {
    fn drop(&mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
        // We intentionally do not join here (fire-and-forget is acceptable for Drop in many audio apps).
        // Call shutdown() explicitly for clean stats.
    }
}

/// Apply the exact MMCSS + priority boost used by AirSend and recommended in JITTER.md.
/// Returns the MMCSS task handle (must be reverted on thread exit).
fn apply_realtime_priority() -> Option<HANDLE> {
    unsafe {
        // Try to put the process in high priority class (best effort).
        // The thread priority is more important.
        let _ = windows::Win32::System::Threading::SetPriorityClass(
            windows::Win32::System::Threading::GetCurrentProcess(),
            windows::Win32::System::Threading::HIGH_PRIORITY_CLASS,
        );

        // The magic: register with MMCSS "Pro Audio" and ask for critical priority.
        let mut task_index: u32 = 0;
        let task_name: Vec<u16> = "Pro Audio\0".encode_utf16().collect();
        let handle = AvSetMmThreadCharacteristicsW(PCWSTR(task_name.as_ptr()), &mut task_index);

        if let Ok(h) = handle {
            // Now raise to the highest possible within the "Pro Audio" category.
            let _ = SetThreadPriority(
                windows::Win32::System::Threading::GetCurrentThread(),
                THREAD_PRIORITY_TIME_CRITICAL,
            );

            info!("Sender thread boosted with MMCSS 'Pro Audio' + TIME_CRITICAL priority");
            Some(h)
        } else {
            warn!("AvSetMmThreadCharacteristicsW('Pro Audio') failed — running without MMCSS boost");
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resume_after_sustained_silence_has_a_stereo_matched_ten_ms_ramp() {
        let mut smoother = IdleStartSmoother::new();
        let mut warmup = vec![1000; IdleStartSmoother::RAMP_FRAMES * 2];
        smoother.process(&mut warmup);
        let mut silence = vec![0; IdleStartSmoother::IDLE_FRAMES * 2];
        smoother.process(&mut silence);
        assert!(silence.iter().all(|&sample| sample == 0));
        // Exercise a ramp spanning actual 352-sample RTP packet boundaries.
        let mut resumed = Vec::new();
        for _ in 0..2 {
            let mut packet = vec![30000, -30000].repeat(AIRPLAY_SAMPLES_PER_FRAME);
            smoother.process(&mut packet);
            resumed.extend(packet);
        }
        assert!(resumed[0].abs() <= 1);
        for pair in resumed.chunks_exact(2) { assert_eq!(pair[0], -pair[1]); }
        for pair in resumed.chunks_exact(2).collect::<Vec<_>>().windows(2) {
            assert!(pair[0][0] <= pair[1][0]);
        }
        assert_eq!(&resumed[(IdleStartSmoother::RAMP_FRAMES - 1) * 2..IdleStartSmoother::RAMP_FRAMES * 2], &[30000, -30000]);
        assert!(resumed[IdleStartSmoother::RAMP_FRAMES * 2..].chunks_exact(2).all(|pair| pair == [30000, -30000]));
    }

    #[test]
    fn brief_gaps_and_quiet_audio_are_not_faded() {
        let mut smoother = IdleStartSmoother::new();
        smoother.process(&mut vec![1000; IdleStartSmoother::RAMP_FRAMES * 2]);
        smoother.process(&mut vec![0; AIRPLAY_SAMPLE_RATE as usize]); // half a second, stereo
        let original = vec![1, -1].repeat(IdleStartSmoother::IDLE_FRAMES + 100);
        let mut quiet = original.clone();
        smoother.process(&mut quiet);
        assert_eq!(quiet, original);
        let mut loud = vec![30000, -30000].repeat(AIRPLAY_SAMPLES_PER_FRAME);
        let expected = loud.clone();
        smoother.process(&mut loud);
        assert_eq!(loud, expected);
    }

    #[test]
    fn packet_clock_stays_within_one_sample_after_an_hour() {
        let packets = AIRPLAY_SAMPLE_RATE as u64 * 3600 / AIRPLAY_SAMPLES_PER_FRAME as u64;
        let mut cadence = PacketCadence::default();
        let elapsed: Duration = (0..packets).map(|_| cadence.next_interval()).sum();
        let expected_samples = packets * AIRPLAY_SAMPLES_PER_FRAME as u64;
        let drift = (elapsed.as_secs_f64() * AIRPLAY_SAMPLE_RATE as f64 - expected_samples as f64).abs();
        assert!(drift < 1.0, "packet clock drifted by {drift} samples");
    }
}
