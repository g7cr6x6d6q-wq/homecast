//! AirPlay 2 **buffered** audio (stream type 103).
//!
//! Transport: TCP `dataPort` with length-prefixed RTP-like packets.
//! Crypto: ChaCha20-Poly1305 via SETUP `shk` (32 bytes).
//! Codecs: ALAC (ct=2), AAC-LC (ct=4), AAC-ELD (ct=8) with ASC + ADTS retries.
//!
//! This coexists with the FairPlay realtime (type 96) path.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;

use anyhow::{bail, Context, Result};
use tokio::io::AsyncReadExt;
use tokio::net::TcpListener;
use tokio::task::JoinHandle;
use tracing::{debug, info, warn};

use crate::crypto::AirPlayAudioCipher;

use super::aac_rx::AacRx;
use super::clock::{parse_pt84, FrameQueue, PlayClock};
use super::decode::AlacRx;
use super::render::AudioRenderer;

/// Compression types from SETUP `ct`.
pub const CT_LPCM: u32 = 1;
pub const CT_ALAC: u32 = 2;
pub const CT_AAC: u32 = 4;
pub const CT_AAC_ELD: u32 = 8;

/// Stream parameters from SETUP phase 2 (type 103).
#[derive(Clone, Debug)]
pub struct BufferedStreamParams {
    pub shk: [u8; 32],
    pub ct: u32,
    pub audio_format: u64,
    pub sample_rate: u32,
    pub spf: u32,
    /// Optional AudioSpecificConfig / magic cookie from SETUP `asc`.
    pub asc: Option<Vec<u8>>,
}

/// Live buffered session: TCP accept + decrypt + decode → WASAPI.
pub struct BufferedEngine {
    shutdown: Arc<AtomicBool>,
    volume_gain: Arc<std::sync::atomic::AtomicU32>,
    flush: Arc<AtomicBool>,
    paused: Arc<AtomicBool>,
    task: Option<JoinHandle<()>>,
    pub data_port: u16,
}

impl BufferedEngine {
    /// Bind TCP data port and start accept/decode loop. Control UDP is optional.
    pub async fn start(
        params: BufferedStreamParams,
        flush: Arc<AtomicBool>,
        parent_shutdown: Arc<AtomicBool>,
        rtp_packets_out: Arc<AtomicU64>,
    ) -> Result<Self> {
        let listener = TcpListener::bind("0.0.0.0:0")
            .await
            .context("bind buffered TCP dataPort")?;
        let data_port = listener.local_addr()?.port();
        info!(
            "Buffered audio TCP dataPort={} ct={} af=0x{:x} spf={} rate={}",
            data_port, params.ct, params.audio_format, params.spf, params.sample_rate
        );

        let shutdown = Arc::new(AtomicBool::new(false));
        let paused = Arc::new(AtomicBool::new(false));
        let volume_gain = Arc::new(std::sync::atomic::AtomicU32::new(
            // Match realtime default ≈ −15 dB until phone sets volume
            (10f32.powf(-15.0 / 20.0)).to_bits(),
        ));
        let vol = volume_gain.clone();
        let sh = shutdown.clone();
        let fl = flush.clone();
        let paused_task = paused.clone();
        let pkts = rtp_packets_out;

        let task = tokio::spawn(async move {
            if let Err(e) = run_buffered(
                listener,
                params,
                sh,
                parent_shutdown,
                fl,
                paused_task,
                vol,
                pkts,
            )
            .await
            {
                warn!("Buffered engine exited: {e:#}");
            }
        });

        Ok(Self {
            shutdown,
            volume_gain,
            flush,
            paused,
            task: Some(task),
            data_port,
        })
    }

    pub fn set_volume_db(&self, db: f32) {
        let db = db.clamp(-144.0, 0.0).min(-1.0);
        let gain = if db <= -144.0 {
            0.0
        } else {
            10f32.powf(db / 20.0)
        };
        self.volume_gain.store(gain.to_bits(), Ordering::Relaxed);
        debug!("Buffered volume {db:.3} dB (gain {gain:.4})");
    }

    pub fn volume_db(&self) -> f32 {
        // Approximate inverse for GET_PARAMETER — store not kept; return 0.
        0.0
    }

    pub fn set_paused(&self, paused: bool) {
        self.paused.store(paused, Ordering::Relaxed);
        if paused {
            self.flush.store(true, Ordering::SeqCst);
        }
    }

    pub fn request_flush(&self) {
        self.flush.store(true, Ordering::SeqCst);
    }

    pub fn stop(mut self) {
        self.shutdown.store(true, Ordering::Relaxed);
        if let Some(t) = self.task.take() {
            t.abort();
        }
    }
}

impl Drop for BufferedEngine {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::Relaxed);
        if let Some(t) = self.task.take() {
            t.abort();
        }
    }
}

async fn run_buffered(
    listener: TcpListener,
    params: BufferedStreamParams,
    shutdown: Arc<AtomicBool>,
    parent: Arc<AtomicBool>,
    flush: Arc<AtomicBool>,
    paused: Arc<AtomicBool>,
    volume_gain: Arc<std::sync::atomic::AtomicU32>,
    rtp_packets: Arc<AtomicU64>,
) -> Result<()> {
    // Accept first client (iPhone opens one TCP connection for the stream).
    let (mut socket, peer) = tokio::select! {
        r = listener.accept() => r.context("accept buffered TCP")?,
        _ = async {
            loop {
                if shutdown.load(Ordering::Relaxed) || parent.load(Ordering::Relaxed) {
                    return;
                }
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
        } => {
            bail!("buffered accept cancelled");
        }
    };
    info!(
        "Audio path: BUFFERED type=103 TCP from {peer} (ct={} af=0x{:x})",
        params.ct, params.audio_format
    );

    let cipher = AirPlayAudioCipher::new(params.shk);
    let sample_rate = guess_rate(params.audio_format, params.sample_rate);
    let channels: u16 = 2;

    // Open WASAPI at mix rate (same as realtime path).
    let mut clock = PlayClock::new(sample_rate, 2_000);
    let mut queue = FrameQueue::default();
    let (mut renderer, mix) =
        AudioRenderer::start(flush.clone(), super::render::MEDIA_PREBUFFER_MS)?;
    let mut resampler = if mix.sample_rate != sample_rate || mix.channels != channels {
        info!(
            "Buffered resample {} Hz → mix {} Hz",
            sample_rate, mix.sample_rate
        );
        Some(crate::resampler::StreamingResampler::new(
            sample_rate,
            mix.sample_rate,
            channels as usize,
            mix.channels as usize,
        ))
    } else {
        None
    };

    let mut alac = if params.ct == CT_ALAC {
        Some(AlacRx::default_raop().context("ALAC decoder for buffered")?)
    } else {
        None
    };
    let mut aac = if params.ct == CT_AAC || params.ct == CT_AAC_ELD {
        match AacRx::new_with_hint(
            params.asc.as_deref(),
            sample_rate,
            channels,
            params.ct == CT_AAC_ELD,
        ) {
            Ok(d) => Some(d),
            Err(e) => {
                warn!("AAC decoder init failed (ct={}): {e:#}", params.ct);
                None
            }
        }
    } else {
        None
    };

    let mut pkt_buf = Vec::with_capacity(8192);
    let mut read_buf = vec![0u8; 8192];
    let mut decrypt_ok = 0u64;
    let mut decrypt_err = 0u64;
    let mut decode_ok = 0u64;
    let mut decode_err = 0u64;
    let mut last_stats = std::time::Instant::now();

    loop {
        if shutdown.load(Ordering::Relaxed) || parent.load(Ordering::Relaxed) {
            break;
        }
        if flush.swap(false, Ordering::SeqCst) {
            pkt_buf.clear();
            queue.clear();
            clock.reset_anchor();
        }
        if paused.load(Ordering::Relaxed) {
            let _ = socket.read(&mut read_buf).await;
            pkt_buf.clear();
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            continue;
        }

        let n = tokio::select! {
            r = socket.read(&mut read_buf) => match r {
                Ok(0) => {
                    info!("Buffered TCP EOF from {peer}");
                    break;
                }
                Ok(n) => n,
                Err(e) => {
                    warn!("Buffered TCP read: {e}");
                    break;
                }
            },
            _ = tokio::time::sleep(std::time::Duration::from_millis(8)) => {
                0
            }
        };

        if n > 0 {
            pkt_buf.extend_from_slice(&read_buf[..n]);
        }

        // Parse length-prefixed packets: u16 BE length of following RTP packet.
        while pkt_buf.len() >= 2 {
            let len = u16::from_be_bytes([pkt_buf[0], pkt_buf[1]]) as usize;
            if len < 12 || len > 16 * 1024 {
                // Not length-prefixed — try raw RTP stream (consume one packet heuristically).
                if let Some(consumed) = try_consume_raw_rtp(
                    &pkt_buf,
                    &cipher,
                    &params,
                    &mut alac,
                    &mut aac,
                    &volume_gain,
                    &rtp_packets,
                    &mut decrypt_ok,
                    &mut decrypt_err,
                    &mut decode_ok,
                    &mut decode_err,
                    &mut clock,
                    &mut queue,
                ) {
                    pkt_buf.drain(..consumed);
                    continue;
                }
                // Resync: drop one byte.
                pkt_buf.drain(..1);
                continue;
            }
            if pkt_buf.len() < 2 + len {
                break; // need more data
            }
            let packet = pkt_buf[2..2 + len].to_vec();
            pkt_buf.drain(..2 + len);
            handle_rtp_packet(
                &packet,
                &cipher,
                &params,
                &mut alac,
                &mut aac,
                &volume_gain,
                &rtp_packets,
                &mut decrypt_ok,
                &mut decrypt_err,
                &mut decode_ok,
                &mut decode_err,
                &mut clock,
                &mut queue,
            );
        }

        for pcm in queue.take_due(&clock) {
            push_resampled(&pcm, &mut resampler, &mut renderer);
        }

        if last_stats.elapsed() >= std::time::Duration::from_secs(5) {
            info!(
                "Buffered stats: decrypt_ok={} decrypt_err={} decode_ok={} decode_err={} queued={} clock_sync={} buf≈{}ms",
                decrypt_ok,
                decrypt_err,
                decode_ok,
                decode_err,
                queue.len(),
                clock.has_remote_sync(),
                renderer.buffered_ms()
            );
            last_stats = std::time::Instant::now();
        }
    }

    renderer.stop();
    info!(
        "Buffered engine stopped (decrypt_ok={} decrypt_err={} decode_ok={})",
        decrypt_ok, decrypt_err, decode_ok
    );
    Ok(())
}

fn try_consume_raw_rtp(
    buf: &[u8],
    cipher: &AirPlayAudioCipher,
    params: &BufferedStreamParams,
    alac: &mut Option<AlacRx>,
    aac: &mut Option<AacRx>,
    volume_gain: &std::sync::atomic::AtomicU32,
    rtp_packets: &AtomicU64,
    decrypt_ok: &mut u64,
    decrypt_err: &mut u64,
    decode_ok: &mut u64,
    decode_err: &mut u64,
    clock: &mut PlayClock,
    queue: &mut FrameQueue,
) -> Option<usize> {
    if buf.len() < 12 + 16 + 8 {
        return None;
    }
    if buf.len() < 100 {
        return None;
    }
    let try_len = buf.len().min(2048);
    let packet = &buf[..try_len];
    if handle_rtp_packet(
        packet,
        cipher,
        params,
        alac,
        aac,
        volume_gain,
        rtp_packets,
        decrypt_ok,
        decrypt_err,
        decode_ok,
        decode_err,
        clock,
        queue,
    ) {
        return Some(try_len);
    }
    None
}

fn apply_gain_pcm(pcm: &mut [i16], gain: f32) {
    if (gain - 1.0).abs() <= f32::EPSILON {
        return;
    }
    for s in pcm {
        *s = ((*s as f32) * gain)
            .round()
            .clamp(i16::MIN as f32, i16::MAX as f32) as i16;
    }
}

/// Returns true if packet looked valid (decrypt or clear decode succeeded).
fn handle_rtp_packet(
    packet: &[u8],
    cipher: &AirPlayAudioCipher,
    params: &BufferedStreamParams,
    alac: &mut Option<AlacRx>,
    aac: &mut Option<AacRx>,
    volume_gain: &std::sync::atomic::AtomicU32,
    rtp_packets: &AtomicU64,
    decrypt_ok: &mut u64,
    decrypt_err: &mut u64,
    decode_ok: &mut u64,
    decode_err: &mut u64,
    clock: &mut PlayClock,
    queue: &mut FrameQueue,
) -> bool {
    if let Some((sync, ntp, next)) = parse_pt84(packet) {
        clock.note_pt84(sync, ntp, next);
        return true;
    }
    if packet.len() < 12 {
        return false;
    }
    let seq = u16::from_be_bytes([packet[2], packet[3]]);
    let ts = u32::from_be_bytes([packet[4], packet[5], packet[6], packet[7]]);
    let ssrc = u32::from_be_bytes([packet[8], packet[9], packet[10], packet[11]]);
    clock.note_audio(ts);
    let body = &packet[12..];

    // ChaCha trailer: tag(16) + nonce(8) at end when encrypted.
    let plain = if body.len() >= 24 {
        let ct_len = body.len() - 24;
        let ciphertext = &body[..ct_len];
        let mut tag = [0u8; 16];
        let mut nonce = [0u8; 8];
        tag.copy_from_slice(&body[ct_len..ct_len + 16]);
        nonce.copy_from_slice(&body[ct_len + 16..ct_len + 24]);
        match cipher.decrypt(ciphertext, &nonce, &tag, ts, ssrc) {
            Ok(p) => {
                *decrypt_ok += 1;
                p
            }
            Err(_) => {
                *decrypt_err += 1;
                if *decrypt_err <= 3 {
                    debug!("Buffered ChaCha decrypt failed seq={seq} body={}", body.len());
                }
                body.to_vec()
            }
        }
    } else {
        body.to_vec()
    };

    rtp_packets.fetch_add(1, Ordering::Relaxed);

    let gain = f32::from_bits(volume_gain.load(Ordering::Relaxed));

    match params.ct {
        CT_ALAC => {
            if let Some(ref mut dec) = alac {
                match dec.decode_frame(&plain) {
                    Ok(mut pcm) => {
                        apply_gain_pcm(&mut pcm, gain);
                        queue.push(ts, pcm);
                        *decode_ok += 1;
                        if *decode_ok == 1 {
                            info!("Buffered first ALAC frame queued for play clock");
                        }
                        return true;
                    }
                    Err(e) => {
                        *decode_err += 1;
                        if *decode_err <= 5 {
                            warn!("Buffered ALAC decode: {e:#}");
                        }
                    }
                }
            }
        }
        CT_AAC | CT_AAC_ELD => {
            if let Some(ref mut dec) = aac {
                match dec.decode_au(&plain) {
                    Ok(mut pcm) if !pcm.is_empty() => {
                        apply_gain_pcm(&mut pcm, gain);
                        queue.push(ts, pcm);
                        *decode_ok += 1;
                        if *decode_ok == 1 {
                            info!(
                                "Buffered first AAC frame queued (ct={} au={} B)",
                                params.ct,
                                plain.len()
                            );
                        }
                        return true;
                    }
                    Ok(_) => {
                        *decode_err += 1;
                    }
                    Err(e) => {
                        *decode_err += 1;
                        if *decode_err <= 5 || *decode_err % 200 == 0 {
                            warn!("Buffered AAC decode (ct={}): {e:#}", params.ct);
                        }
                    }
                }
            } else if *decrypt_ok == 1 {
                warn!(
                    "Buffered AAC/ELD decrypted but no decoder (ct={}, asc={} B)",
                    params.ct,
                    params.asc.as_ref().map(|a| a.len()).unwrap_or(0)
                );
            }
        }
        CT_LPCM => {
            if plain.len() >= 4 {
                let mut pcm = Vec::with_capacity(plain.len() / 2);
                for chunk in plain.chunks_exact(2) {
                    let s = i16::from_be_bytes([chunk[0], chunk[1]]);
                    pcm.push(s);
                }
                apply_gain_pcm(&mut pcm, gain);
                queue.push(ts, pcm);
                *decode_ok += 1;
                return true;
            }
        }
        other => {
            if *decrypt_ok == 1 {
                warn!("Buffered unknown ct={other} — decrypted but no decoder");
            }
        }
    }
    false
}

fn push_resampled(
    pcm: &[i16],
    resampler: &mut Option<crate::resampler::StreamingResampler>,
    renderer: &mut AudioRenderer,
) {
    if let Some(ref mut rs) = resampler {
        let mut out = Vec::with_capacity(pcm.len() + 64);
        rs.push(pcm, &mut out);
        if !out.is_empty() {
            let _ = renderer.push_pcm(&out);
        }
    } else {
        let _ = renderer.push_pcm(pcm);
    }
}

fn guess_rate(audio_format: u64, fallback: u32) -> u32 {
    // See AirPlay audio format bitmasks.
    if audio_format & 0x40000 != 0 || audio_format & 0x80000 != 0 {
        return 44100; // ALAC 44.1
    }
    if audio_format & 0x100000 != 0 || audio_format & 0x200000 != 0 {
        return 48000; // ALAC 48
    }
    if audio_format & 0x400000 != 0 || audio_format & 0x1000000 != 0 {
        return 44100; // AAC-LC / AAC-ELD 44.1
    }
    if audio_format & 0x800000 != 0 || audio_format & 0x2000000 != 0 {
        return 48000;
    }
    if fallback >= 8000 {
        fallback
    } else {
        44100
    }
}
