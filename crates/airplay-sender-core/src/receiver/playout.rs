//! Inbound RTP → decrypt → ALAC → WASAPI (R0.4–R0.5).

use std::net::{IpAddr, Ipv4Addr};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Result;
use tokio::net::UdpSocket;
use tokio::task::JoinHandle;
use tracing::{debug, info, warn};

use crate::crypto::{AirPlayAudioCipher, RaopAesKey};
use crate::resampler::StreamingResampler;

use super::clock::{parse_pt84, FrameQueue, PlayClock};
use super::decode::SdpAudioInfo;
use super::render::AudioRenderer;

/// Gain applied when TX and RX are the same PC (loopback howl protection).
const SELF_LOOP_GAIN: f32 = 0.08;

/// Default session volume until the phone sends SET_PARAMETER volume.
/// 0 dB (max) was painfully loud on connect; −15 dB is a sane start.
const DEFAULT_VOLUME_DB: f32 = -15.0;

/// Typical RAOP ALAC frames per packet (used for gap concealment).
const DEFAULT_FRAME_SAMPLES: usize = 352;

fn db_to_linear(db: f32) -> f32 {
    if db <= -144.0 {
        0.0
    } else {
        10f32.powf(db / 20.0)
    }
}

/// Live playout for one RAOP session.
pub struct PlayoutEngine {
    shutdown: Arc<AtomicBool>,
    volume_gain: Arc<AtomicU32>,
    volume_db_milli: Arc<AtomicU32>,
    flush: Arc<AtomicBool>,
    reset_seq: Arc<AtomicBool>,
    paused: Arc<AtomicBool>,
    task: Option<JoinHandle<()>>,
}

impl PlayoutEngine {
    pub fn start(
        data: Arc<UdpSocket>,
        control: Option<Arc<UdpSocket>>,
        timing: Option<Arc<UdpSocket>>,
        sdp: &SdpAudioInfo,
        aes: Option<RaopAesKey>,
        chacha_key: Option<[u8; 32]>,
        parent_shutdown: Arc<AtomicBool>,
        rtp_packets_out: Arc<AtomicU64>,
        peer: std::net::SocketAddr,
    ) -> Result<Self> {
        let mut decoder = if sdp.is_lpcm {
            None
        } else {
            Some(sdp.make_decoder()?)
        };
        let sample_rate = decoder
            .as_ref()
            .map(|d| d.sample_rate())
            .unwrap_or(44100);
        let channels = decoder.as_ref().map(|d| d.channels()).unwrap_or(2) as u16;
        let frame_samples = decoder
            .as_ref()
            .map(|d| d.samples_per_frame())
            .unwrap_or(DEFAULT_FRAME_SAMPLES);

        let self_loop = is_self_machine(peer.ip());
        if self_loop {
            info!(
                "Self-loop client {peer} — applying {:.0}% playout gain to reduce speaker howl \
                 (use headphones for a clean loop test)",
                SELF_LOOP_GAIN * 100.0
            );
        }
        let base_gain = if self_loop { SELF_LOOP_GAIN } else { 1.0 };

        let shutdown = Arc::new(AtomicBool::new(false));
        let default_gain = db_to_linear(DEFAULT_VOLUME_DB);
        let volume_gain = Arc::new(AtomicU32::new(default_gain.to_bits()));
        let volume_db_milli =
            Arc::new(AtomicU32::new((DEFAULT_VOLUME_DB * 1000.0).round() as i32 as u32));
        let flush_flag = Arc::new(AtomicBool::new(false));
        let reset_seq = Arc::new(AtomicBool::new(false));
        let paused = Arc::new(AtomicBool::new(false));
        let chacha = chacha_key.map(AirPlayAudioCipher::new);

        // Open WASAPI at device mix rate (typically 48 kHz); resample ALAC 44.1 → mix.
        let clock = Arc::new(Mutex::new(PlayClock::new(sample_rate, 2_000)));
        let (mut renderer, mix) =
            AudioRenderer::start(flush_flag.clone(), super::render::REALTIME_PREBUFFER_MS)?;
        let out_rate = mix.sample_rate;
        let out_ch = mix.channels.max(1);
        let need_resample = out_rate != sample_rate || out_ch != channels.max(1);
        let mut resampler = if need_resample {
            info!(
                "Resampling ALAC {} Hz / {} ch → device mix {} Hz / {} ch (fixes pitch + underruns)",
                sample_rate,
                channels,
                out_rate,
                out_ch
            );
            Some(StreamingResampler::new(
                sample_rate,
                out_rate,
                channels.max(1) as usize,
                out_ch as usize,
            ))
        } else {
            info!("Device mix matches source ({} Hz / {} ch) — no resample", out_rate, out_ch);
            None
        };
        // Silence for gap concealment at *source* rate; resampled when pushed.
        let silence_src = vec![0i16; frame_samples * channels.max(1) as usize];
        // Approx one source frame of silence at mix rate (for decode-error pad).
        let silence_mix_len =
            ((frame_samples as u64 * out_rate as u64) / sample_rate.max(1) as u64) as usize
                * out_ch as usize;
        let _silence_mix = vec![0i16; silence_mix_len.max(out_ch as usize)];

        let rtp_packets = rtp_packets_out;
        let pcm_frames = Arc::new(AtomicU64::new(0));
        let samples_in = Arc::new(AtomicU64::new(0));
        let decode_errors = Arc::new(AtomicU64::new(0));

        info!(
            "Default playout volume {DEFAULT_VOLUME_DB:.0} dB (gain={default_gain:.3}) until phone sets volume"
        );

        // Enlarge UDP receive buffer so bursts don't drop packets.
        bump_recv_buf(&data, 2 * 1024 * 1024);

        if let Some(ctrl) = control {
            let sh = parent_shutdown.clone();
            let clk = clock.clone();
            tokio::spawn(async move {
                let mut buf = vec![0u8; 512];
                loop {
                    if sh.load(Ordering::Relaxed) {
                        break;
                    }
                    match ctrl.recv_from(&mut buf).await {
                        Ok((n, from)) => {
                            if let Some((sync, ntp, next)) = parse_pt84(&buf[..n]) {
                                if let Ok(mut c) = clk.lock() {
                                    c.note_pt84(sync, ntp, next);
                                }
                            } else {
                                debug!("RX control {n} B from {from}");
                            }
                        }
                        Err(_) => break,
                    }
                }
            });
        }
        if let Some(tim) = timing {
            let sh = parent_shutdown.clone();
            tokio::spawn(async move {
                let mut buf = vec![0u8; 512];
                loop {
                    if sh.load(Ordering::Relaxed) {
                        break;
                    }
                    match tim.recv_from(&mut buf).await {
                        Ok((n, from)) => {
                            if n >= 32 && (buf[1] & 0x7f) == 82 {
                                let mut resp = [0u8; 32];
                                resp[0] = 0x80;
                                resp[1] = 83 | 0x80;
                                resp[2..4].copy_from_slice(&buf[2..4]);
                                resp[8..16].copy_from_slice(&buf[24..32]);
                                let now = crate::rtp::classic_ntp_now();
                                resp[16..24].copy_from_slice(&now.to_be_bytes());
                                resp[24..32]
                                    .copy_from_slice(&now.wrapping_add(0x1000).to_be_bytes());
                                let _ = tim.send_to(&resp, from).await;
                            }
                        }
                        Err(_) => break,
                    }
                }
            });
        }

        let sh = shutdown.clone();
        let parent = parent_shutdown;
        let pkts = rtp_packets.clone();
        let pcm_n = pcm_frames.clone();
        let sin = samples_in.clone();
        let err_n = decode_errors.clone();
        let vol_g = volume_gain.clone();
        let reset_seq_rx = reset_seq.clone();
        let paused_rx = paused.clone();
        let is_lpcm = sdp.is_lpcm;
        let clock_rx = clock.clone();

        let task = tokio::spawn(async move {
            let mut buf = vec![0u8; 4096];
            let mut last_seq: Option<u16> = None;
            let mut dups = 0u64;
            let mut gaps = 0u64;
            let mut gap_packets = 0u64;
            let mut smooth_vol = default_gain;
            let mut last_stats = std::time::Instant::now();
            let mut last_sin = 0u64;
            let mut last_sout = 0u64;
            let mut queue = FrameQueue::default();
            let mut tick = tokio::time::interval(Duration::from_millis(5));
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

            let flush_due = |queue: &mut FrameQueue,
                             clock: &PlayClock,
                             resampler: &mut Option<StreamingResampler>,
                             renderer: &mut AudioRenderer,
                             samples_in: &AtomicU64,
                             pcm_n: &AtomicU64| {
                for pcm in queue.take_due(clock) {
                    push_pcm_maybe_resample(&pcm, resampler, renderer, samples_in, pcm_n);
                }
            };

            info!(
                "Playout engine running (lpcm={} aes={} chacha={} src={}/{} mix={}/{} frame={} resample={} self_loop={} base_gain={:.2})",
                is_lpcm,
                aes.is_some(),
                chacha.is_some(),
                sample_rate,
                channels,
                out_rate,
                out_ch,
                frame_samples,
                need_resample,
                self_loop,
                base_gain
            );

            loop {
                if sh.load(Ordering::Relaxed) || parent.load(Ordering::Relaxed) {
                    break;
                }
                if reset_seq_rx.swap(false, Ordering::SeqCst) {
                    last_seq = None;
                    queue.clear();
                    if let Ok(mut c) = clock_rx.lock() {
                        c.reset_anchor();
                    }
                }
                if paused_rx.load(Ordering::Relaxed) {
                    let _ = data.try_recv_from(&mut buf);
                    continue;
                }

                if last_stats.elapsed() >= Duration::from_secs(5) {
                    let sin_now = sin.load(Ordering::Relaxed);
                    let sout_now = renderer.samples_out();
                    let din = sin_now.saturating_sub(last_sin);
                    let dout = sout_now.saturating_sub(last_sout);
                    last_sin = sin_now;
                    last_sout = sout_now;
                    info!(
                        "Playout stats: rtp={} pcm={} dec_err={} underruns={} dropped={} dups={} gaps={} missing_pkts={} queued={} clock_sync={} buf≈{}ms in_s/5s={} out_s/5s={}",
                        pkts.load(Ordering::Relaxed),
                        pcm_n.load(Ordering::Relaxed),
                        err_n.load(Ordering::Relaxed),
                        renderer.underruns(),
                        renderer.dropped(),
                        dups,
                        gaps,
                        gap_packets,
                        queue.len(),
                        clock_rx.lock().map(|c| c.has_remote_sync()).unwrap_or(false),
                        renderer.buffered_ms(),
                        din,
                        dout
                    );
                    last_stats = std::time::Instant::now();
                }

                tokio::select! {
                    _ = tick.tick() => {
                        if let Ok(c) = clock_rx.lock() {
                            flush_due(&mut queue, &c, &mut resampler, &mut renderer, &sin, &pcm_n);
                        }
                    }
                    result = data.recv_from(&mut buf) => {
                        match result {
                            Ok((n, from)) => {
                                process_one(
                                    &buf[..n],
                                    from,
                                    &mut last_seq,
                                    &mut dups,
                                    &mut gaps,
                                    &mut gap_packets,
                                    &mut smooth_vol,
                                    &vol_g,
                                    base_gain,
                                    aes.as_ref(),
                                    chacha.as_ref(),
                                    is_lpcm,
                                    &mut decoder,
                                    &pkts,
                                    &err_n,
                                    &silence_src,
                                    self_loop,
                                    &clock_rx,
                                    &mut queue,
                                );
                                loop {
                                    match data.try_recv_from(&mut buf) {
                                        Ok((n2, from2)) => {
                                            process_one(
                                                &buf[..n2],
                                                from2,
                                                &mut last_seq,
                                                &mut dups,
                                                &mut gaps,
                                                &mut gap_packets,
                                                &mut smooth_vol,
                                                &vol_g,
                                                base_gain,
                                                aes.as_ref(),
                                                chacha.as_ref(),
                                                is_lpcm,
                                                &mut decoder,
                                                &pkts,
                                                &err_n,
                                                &silence_src,
                                                self_loop,
                                                &clock_rx,
                                                &mut queue,
                                            );
                                        }
                                        Err(_) => break,
                                    }
                                }
                                if let Ok(c) = clock_rx.lock() {
                                    flush_due(&mut queue, &c, &mut resampler, &mut renderer, &sin, &pcm_n);
                                }
                            }
                            Err(e) => {
                                if !sh.load(Ordering::Relaxed) {
                                    warn!("RTP data recv: {e}");
                                }
                                break;
                            }
                        }
                    }
                }
            }

            let und = renderer.underruns();
            let drop = renderer.dropped();
            renderer.stop();
            info!(
                "Playout engine stopped (rtp={} pcm_frames={} decode_err={} underruns={} dropped={} dups={} gaps={} missing_pkts={} samples_in={})",
                pkts.load(Ordering::Relaxed),
                pcm_n.load(Ordering::Relaxed),
                err_n.load(Ordering::Relaxed),
                und,
                drop,
                dups,
                gaps,
                gap_packets,
                sin.load(Ordering::Relaxed)
            );
        });

        Ok(Self {
            shutdown,
            volume_gain,
            volume_db_milli,
            flush: flush_flag,
            reset_seq,
            paused,
            task: Some(task),
        })
    }

    pub fn set_volume_db(&self, db: f32) {
        let db = db.clamp(-144.0, 0.0);
        // Cap at −1 dB headroom so full-scale ALAC doesn't clip the DAC (scratchy).
        let db_eff = db.min(-1.0);
        let gain = db_to_linear(db_eff);
        self.volume_gain.store(gain.to_bits(), Ordering::Relaxed);
        let milli = (db * 1000.0).round() as i32 as u32;
        self.volume_db_milli.store(milli, Ordering::Relaxed);
        debug!("Volume set to {db:.3} dB (applied {db_eff:.3} dB, gain {gain:.4})");
    }

    pub fn volume_db(&self) -> f32 {
        let milli = self.volume_db_milli.load(Ordering::Relaxed) as i32;
        milli as f32 / 1000.0
    }

    pub fn set_paused(&self, paused: bool) {
        self.paused.store(paused, Ordering::Relaxed);
        if paused {
            self.flush.store(true, Ordering::SeqCst);
            info!("Playout paused");
        } else {
            self.reset_seq.store(true, Ordering::SeqCst);
            info!("Playout resumed");
        }
    }

    pub fn flush(&self) {
        self.flush.store(true, Ordering::SeqCst);
        self.reset_seq.store(true, Ordering::SeqCst);
        info!("Playout FLUSH requested");
    }

    pub fn stop(mut self) {
        self.shutdown.store(true, Ordering::Relaxed);
        if let Some(t) = self.task.take() {
            t.abort();
        }
    }
}

impl Drop for PlayoutEngine {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::Relaxed);
        if let Some(t) = self.task.take() {
            t.abort();
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn process_one(
    packet: &[u8],
    from: std::net::SocketAddr,
    last_seq: &mut Option<u16>,
    dups: &mut u64,
    gaps: &mut u64,
    gap_packets: &mut u64,
    smooth_vol: &mut f32,
    vol_g: &AtomicU32,
    base_gain: f32,
    aes: Option<&RaopAesKey>,
    chacha: Option<&AirPlayAudioCipher>,
    is_lpcm: bool,
    decoder: &mut Option<super::decode::AlacRx>,
    pkts: &AtomicU64,
    err_n: &AtomicU64,
    silence_src: &[i16],
    self_loop: bool,
    clock: &Mutex<PlayClock>,
    queue: &mut FrameQueue,
) {
    if let Some((sync, ntp, next)) = parse_pt84(packet) {
        if let Ok(mut c) = clock.lock() {
            c.note_pt84(sync, ntp, next);
        }
        return;
    }

    let Some((seq, ts, ssrc, payload)) = parse_rtp_payload(packet) else {
        return;
    };
    if let Ok(mut c) = clock.lock() {
        c.note_audio(ts);
    }

    if let Some(prev) = *last_seq {
        let expected = prev.wrapping_add(1);
        if seq == prev {
            *dups += 1;
            return;
        }
        if seq != expected {
            let missing = seq.wrapping_sub(expected);
            *gaps += 1;
            if missing > 0 && missing <= 32 {
                *gap_packets += missing as u64;
                for i in 0..missing {
                    let gap_ts = ts.wrapping_sub(
                        (missing as u32 - i as u32) * DEFAULT_FRAME_SAMPLES as u32,
                    );
                    queue.push(gap_ts, silence_src.to_vec());
                }
                if *gaps <= 8 || *gaps % 50 == 0 {
                    debug!(
                        "RTP seq gap: prev={prev} got={seq} missing={missing} (gap #{gaps}) — concealed"
                    );
                }
            } else if *gaps <= 5 || *gaps % 100 == 0 {
                debug!("RTP seq jump: prev={prev} got={seq} (gap #{gaps})");
            }
        }
    }
    *last_seq = Some(seq);

    let total = pkts.fetch_add(1, Ordering::Relaxed) + 1;
    if total <= 3 || total % 500 == 0 {
        debug!("RX RTP {} B from {from} (#{total})", packet.len());
    }

    let plain = if let Some(cipher) = chacha {
        match decrypt_chacha_rtp(cipher, payload, ts, ssrc) {
            Ok(p) => p,
            Err(e) => {
                if total <= 5 {
                    warn!("RTP ChaCha decrypt failed: {e}");
                }
                err_n.fetch_add(1, Ordering::Relaxed);
                return;
            }
        }
    } else if let Some(key) = aes {
        match key.decrypt_payload(payload) {
            Ok(p) => p,
            Err(e) => {
                if total <= 5 {
                    warn!("RTP decrypt failed: {e}");
                }
                err_n.fetch_add(1, Ordering::Relaxed);
                return;
            }
        }
    } else {
        payload.to_vec()
    };

    let target_vol = f32::from_bits(vol_g.load(Ordering::Relaxed));
    *smooth_vol += (target_vol - *smooth_vol) * 0.25;
    if (*smooth_vol - target_vol).abs() < 0.0005 {
        *smooth_vol = target_vol;
    }
    let gain = base_gain * *smooth_vol;

    if is_lpcm {
        if plain.len() < 4 {
            return;
        }
        let mut pcm = Vec::with_capacity(plain.len() / 2);
        for chunk in plain.chunks_exact(2) {
            let s = i16::from_be_bytes([chunk[0], chunk[1]]);
            pcm.push(apply_gain(s, gain));
        }
        queue.push(ts, pcm);
    } else if let Some(ref mut dec) = decoder {
        match dec.decode_frame(&plain) {
            Ok(mut pcm) => {
                if (gain - 1.0).abs() > f32::EPSILON {
                    for s in &mut pcm {
                        *s = apply_gain(*s, gain);
                    }
                }
                if total == 1 {
                    let peak = pcm
                        .iter()
                        .map(|s| s.saturating_abs())
                        .max()
                        .unwrap_or(0);
                    info!(
                        "First ALAC frame decoded: {} samples peak={} (held for play clock){}",
                        pcm.len(),
                        peak,
                        if self_loop {
                            " (self-loop attenuated)"
                        } else {
                            ""
                        }
                    );
                }
                queue.push(ts, pcm);
            }
            Err(e) => {
                err_n.fetch_add(1, Ordering::Relaxed);
                queue.push(ts, silence_src.to_vec());
                if total <= 8 || total % 200 == 0 {
                    warn!("ALAC decode error (#{total}): {e}");
                }
            }
        }
    }
}

fn push_pcm_maybe_resample(
    pcm: &[i16],
    resampler: &mut Option<StreamingResampler>,
    renderer: &mut AudioRenderer,
    samples_in: &AtomicU64,
    pcm_n: &AtomicU64,
) {
    if let Some(ref mut rs) = resampler {
        let mut out = Vec::with_capacity(pcm.len() + 64);
        rs.push(pcm, &mut out);
        if out.is_empty() {
            return;
        }
        let n = renderer.push_pcm(&out);
        if n > 0 {
            samples_in.fetch_add(n as u64, Ordering::Relaxed);
            pcm_n.fetch_add(1, Ordering::Relaxed);
        }
    } else {
        let n = renderer.push_pcm(pcm);
        if n > 0 {
            samples_in.fetch_add(n as u64, Ordering::Relaxed);
            pcm_n.fetch_add(1, Ordering::Relaxed);
        }
    }
}

/// Parse RTP header (CSRC + extension) → (seq, timestamp, ssrc, payload).
fn parse_rtp_payload(packet: &[u8]) -> Option<(u16, u32, u32, &[u8])> {
    if packet.len() < 12 {
        return None;
    }
    let v = packet[0] >> 6;
    if v != 2 {
        return None;
    }
    let cc = (packet[0] & 0x0f) as usize;
    let x = (packet[0] & 0x10) != 0;
    let seq = u16::from_be_bytes([packet[2], packet[3]]);
    let ts = u32::from_be_bytes([packet[4], packet[5], packet[6], packet[7]]);
    let ssrc = u32::from_be_bytes([packet[8], packet[9], packet[10], packet[11]]);
    let mut off = 12 + cc * 4;
    if packet.len() < off {
        return None;
    }
    if x {
        if packet.len() < off + 4 {
            return None;
        }
        let ext_words = u16::from_be_bytes([packet[off + 2], packet[off + 3]]) as usize;
        off += 4 + ext_words * 4;
        if packet.len() < off {
            return None;
        }
    }
    // Skip non-audio payload types (timing/sync often use other PTs).
    let pt = packet[1] & 0x7f;
    if pt != 96 && pt != 60 && pt != 86 {
        // 96 = dynamic audio (ALAC); allow a couple known alternates.
        // Still try if it looks like a substantial payload.
        if packet.len() - off < 16 {
            return None;
        }
    }
    Some((seq, ts, ssrc, &packet[off..]))
}

/// ChaCha RTP payload: ciphertext + tag(16) + nonce(8).
fn decrypt_chacha_rtp(
    cipher: &AirPlayAudioCipher,
    payload: &[u8],
    ts: u32,
    ssrc: u32,
) -> Result<Vec<u8>, String> {
    if payload.len() < 24 {
        return Err(format!("ChaCha payload too short ({})", payload.len()));
    }
    let ct_len = payload.len() - 24;
    let ciphertext = &payload[..ct_len];
    let mut tag = [0u8; 16];
    let mut nonce = [0u8; 8];
    tag.copy_from_slice(&payload[ct_len..ct_len + 16]);
    nonce.copy_from_slice(&payload[ct_len + 16..ct_len + 24]);
    cipher
        .decrypt(ciphertext, &nonce, &tag, ts, ssrc)
        .map_err(|e| format!("{e:?}"))
}

fn apply_gain(s: i16, gain: f32) -> i16 {
    if (gain - 1.0).abs() < f32::EPSILON {
        return s;
    }
    if gain <= 0.0 {
        return 0;
    }
    let v = (s as f32 * gain).round();
    v.clamp(i16::MIN as f32, i16::MAX as f32) as i16
}

fn is_self_machine(peer: IpAddr) -> bool {
    match peer {
        IpAddr::V4(v4) if v4.is_loopback() => true,
        IpAddr::V6(v6) if v6.is_loopback() => true,
        IpAddr::V4(v4) => local_ipv4().map(|l| l == v4).unwrap_or(false),
        IpAddr::V6(_) => false,
    }
}

fn local_ipv4() -> Option<Ipv4Addr> {
    let sock = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
    sock.connect("8.8.8.8:80").ok()?;
    match sock.local_addr().ok()?.ip() {
        IpAddr::V4(v4) => Some(v4),
        _ => None,
    }
}

fn bump_recv_buf(sock: &UdpSocket, want: usize) {
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawSocket;
        // SO_RCVBUF = 0x1002, SOL_SOCKET = 0xffff
        const SOL_SOCKET: i32 = 0xffff;
        const SO_RCVBUF: i32 = 0x1002;
        let raw = sock.as_raw_socket();
        let val = want as u32;
        let ret = unsafe {
            windows::Win32::Networking::WinSock::setsockopt(
                windows::Win32::Networking::WinSock::SOCKET(raw as usize),
                SOL_SOCKET,
                SO_RCVBUF,
                Some(std::slice::from_raw_parts(
                    &val as *const u32 as *const u8,
                    std::mem::size_of::<u32>(),
                )),
            )
        };
        if ret == 0 {
            info!("RTP SO_RCVBUF set to ~{want} bytes");
        } else {
            debug!("RTP SO_RCVBUF set failed (ret={ret})");
        }
    }
    #[cfg(not(windows))]
    {
        let _ = (sock, want);
    }
}

/// Build AES session key from SDP `a=rsaaeskey` / `a=aesiv` (Airport RSA-OAEP).
pub fn try_aes_from_sdp(sdp: &SdpAudioInfo) -> Option<RaopAesKey> {
    use base64::Engine;
    if sdp.has_fpaeskey {
        return None;
    }
    let iv_b64 = sdp.aes_iv_b64.as_ref()?;
    let key_b64 = sdp.aes_key_b64.as_ref()?;
    let iv_raw = base64::engine::general_purpose::STANDARD_NO_PAD
        .decode(iv_b64)
        .or_else(|_| base64::engine::general_purpose::STANDARD.decode(iv_b64))
        .ok()?;
    let key_raw = base64::engine::general_purpose::STANDARD_NO_PAD
        .decode(key_b64)
        .or_else(|_| base64::engine::general_purpose::STANDARD.decode(key_b64))
        .ok()?;
    if iv_raw.len() != 16 {
        warn!("SDP aesiv length {} (want 16)", iv_raw.len());
        return None;
    }
    let mut iv = [0u8; 16];
    iv.copy_from_slice(&iv_raw);

    let aes_key = if key_raw.len() == 16 {
        let mut k = [0u8; 16];
        k.copy_from_slice(&key_raw);
        k
    } else if key_raw.len() == 256 {
        match super::rsa_airport::decrypt_rsaaeskey(&key_raw) {
            Ok(k) => {
                info!(
                    "Unwrapped rsaaeskey via Airport RSA (AES key first4={:02x?})",
                    &k[..4]
                );
                k
            }
            Err(e) => {
                warn!("rsaaeskey unwrap failed: {e:#}");
                return None;
            }
        }
    } else {
        warn!(
            "SDP aeskey length {} (want 16 raw or 256 RSA)",
            key_raw.len()
        );
        return None;
    };

    Some(RaopAesKey {
        key: aes_key,
        iv,
        mode: crate::crypto::RaopAesMode::Cbc,
    })
}

/// Parse `rate: 0.000000` / `rate: 1` from SET_PARAMETER or POST /rate.
pub fn parse_rate(body: &str) -> Option<f32> {
    for line in body.lines() {
        let line = line.trim().trim_end_matches('\r');
        if let Some(rest) = line
            .strip_prefix("rate:")
            .or_else(|| line.strip_prefix("rate :"))
            .or_else(|| line.strip_prefix("value:"))
        {
            return rest.trim().parse::<f32>().ok();
        }
        if let Ok(v) = line.parse::<f32>() {
            return Some(v);
        }
    }
    None
}

pub fn parse_volume_db(body: &str) -> Option<f32> {
    for line in body.lines() {
        let line = line.trim().trim_end_matches('\r');
        if let Some(rest) = line
            .strip_prefix("volume:")
            .or_else(|| line.strip_prefix("volume :"))
        {
            return rest.trim().parse::<f32>().ok();
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crypto::AirPlayAudioCipher;

    #[test]
    fn parse_rate_lines() {
        assert_eq!(parse_rate("rate: 0.000000\r\n"), Some(0.0));
        assert_eq!(parse_rate("rate: 1\n"), Some(1.0));
        assert_eq!(parse_rate("1.000000"), Some(1.0));
        assert!(parse_volume_db("volume: -15.0\n").unwrap() < -14.0);
    }

    #[test]
    fn chacha_rtp_roundtrip() {
        let key = [7u8; 32];
        let cipher = AirPlayAudioCipher::new(key);
        let alac = vec![0x20u8; 32];
        let ts = 12_345u32;
        let ssrc = 99u32;
        let (ct, nonce, tag) = cipher.encrypt_with_seq(&alac, ts, ssrc, 7).unwrap();
        let mut payload = ct;
        payload.extend_from_slice(&tag);
        payload.extend_from_slice(&nonce);
        let dec = decrypt_chacha_rtp(&cipher, &payload, ts, ssrc).unwrap();
        assert_eq!(dec, alac);
    }
}
