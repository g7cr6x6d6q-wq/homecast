//! Opt-in, single-receiver diagnostic transport. No automatic fallback to UDP.
//! Wire-format references: music-assistant/airplay-cli DESIGN.md §9 and
//! mikebrady/shairport-sync ap2_buffered_audio_processor.c (see docs/BUFFERED_TEST.md).
use std::{io::{self, Write}, net::{IpAddr, SocketAddr, TcpStream}, sync::{Arc, atomic::{AtomicBool, AtomicU64, Ordering}, mpsc}, thread, time::{Duration, SystemTime, UNIX_EPOCH}};
use chacha20poly1305::{ChaCha20Poly1305, Nonce, aead::{Aead, KeyInit, Payload}};
use crate::diagnostics::DiagnosticTrace;

pub(crate) fn enabled() -> bool {
    std::env::var("AIRPLAY_BUFFERED_TEST").is_ok_and(|v| v == "1")
}

pub(crate) fn realtime_ptp_enabled() -> bool {
    std::env::var("AIRPLAY_REALTIME_PTP_TEST").is_ok_and(|v| v == "1")
}

pub(crate) fn alac_format() -> alac_encoder::FormatDescription {
    alac_encoder::FormatDescription::alac_with_bit_depth(44100.0, 352, 2, 24)
}

/// Preserve every captured s16 sample; the additional low eight bits are zero.
pub(crate) fn pack_s24be(samples: &[i16]) -> Vec<u8> {
    let mut output = Vec::with_capacity(samples.len() * 3);
    for &sample in samples { output.extend_from_slice(&(i32::from(sample) << 8).to_be_bytes()[1..]); }
    output
}

fn frame(cipher: &ChaCha20Poly1305, counter: u64, timestamp: u32, audio: &[u8]) -> io::Result<Vec<u8>> {
    let mut nonce = [0u8; 12];
    nonce[4..].copy_from_slice(&counter.to_le_bytes());
    let mut aad = [0u8; 8];
    aad[..4].copy_from_slice(&timestamp.to_be_bytes());
    // Buffered Apple packets identify the payload format in SSRC. Zero means
    // no audio in the modern receiver, rather than a generic RTP source ID.
    aad[4..].copy_from_slice(&0x1300_0000u32.to_be_bytes());
    let encrypted = cipher.encrypt(Nonce::from_slice(&nonce), Payload { msg: audio, aad: &aad })
        .map_err(|_| io::Error::other("buffered audio encryption failed"))?;
    let len = u16::try_from(2 + 12 + encrypted.len() + 8)
        .map_err(|_| io::Error::other("buffered audio frame too large"))?;
    let mut out = Vec::with_capacity(len as usize);
    out.extend_from_slice(&len.to_be_bytes());
    // Buffered framing uses the marker plus a 23-bit sequence; it does not
    // reuse the realtime RTP payload-type byte as a fixed value.
    out.extend_from_slice(&(0x8080_0000u32 | (counter as u32 & 0x007f_ffff)).to_be_bytes());
    out.extend_from_slice(&aad);
    out.extend_from_slice(&encrypted);
    out.extend_from_slice(&nonce[4..]);
    Ok(out)
}

pub(crate) struct TcpAudio {
    queue: Option<mpsc::SyncSender<(u64, u32, Vec<u8>)>>,
    stop: Arc<AtomicBool>,
    failed: Arc<AtomicBool>,
    written: Arc<AtomicU64>,
    worker: Option<thread::JoinHandle<()>>,
    cipher: ChaCha20Poly1305,
    counter: u64,
    pub timestamp: u32,
    pub trace: Option<Arc<DiagnosticTrace>>,
}

impl TcpAudio {
    pub fn connect(target: SocketAddr, key: [u8; 32]) -> io::Result<Self> {
        let mut socket = TcpStream::connect_timeout(&target, Duration::from_secs(3))?;
        socket.set_nodelay(true)?;
        socket.set_write_timeout(Some(Duration::from_millis(100)))?;
        let (tx, rx) = mpsc::sync_channel::<(u64, u32, Vec<u8>)>(512);
        let stop = Arc::new(AtomicBool::new(false));
        let failed = Arc::new(AtomicBool::new(false));
        let written = Arc::new(AtomicU64::new(0));
        let worker_written = written.clone();
        let (worker_stop, worker_failed) = (stop.clone(), failed.clone());
        let trace = DiagnosticTrace::from_env();
        let worker_trace = trace.clone();
        let worker = thread::Builder::new().name("buffered-tcp-writer".into()).spawn(move || {
            while !worker_stop.load(Ordering::Relaxed) {
                let (seq, ts, data) = match rx.recv_timeout(Duration::from_millis(100)) {
                    Ok(v) => v,
                    Err(mpsc::RecvTimeoutError::Timeout) => continue,
                    Err(_) => break,
                };
                let start = std::time::Instant::now();
                let mut offset = 0;
                while offset < data.len() && !worker_stop.load(Ordering::Relaxed) {
                    match socket.write(&data[offset..]) {
                        Ok(0) => { worker_failed.store(true, Ordering::Relaxed); break; }
                        Ok(n) => offset += n,
                        Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut | io::ErrorKind::Interrupted) => {
                            if let Some(t) = &worker_trace { t.record("tcp_write_wait", seq as u16, ts, [offset as u64, data.len() as u64, start.elapsed().as_micros() as u64, 0]); }
                        }
                        Err(e) => { tracing::error!("Buffered TCP write failed: {e}"); worker_failed.store(true, Ordering::Relaxed); break; }
                    }
                }
                if worker_failed.load(Ordering::Relaxed) { break; }
                if offset == data.len() {
                    worker_written.store(seq + 1, Ordering::Release);
                    if let Some(t) = &worker_trace { t.record("tcp_write_complete", seq as u16, ts, [data.len() as u64, start.elapsed().as_micros() as u64, seq, 0]); }
                }
            }
            let _ = socket.shutdown(std::net::Shutdown::Both);
        })?;
        tracing::info!("BUFFERED TEST: TCP data connected to {target}, bounded writer queue, ALAC 44100/352");
        Ok(Self { queue: Some(tx), stop, failed, written, worker: Some(worker), cipher: ChaCha20Poly1305::new(&key.into()), counter: 0, timestamp: 0x1000_0000, trace })
    }

    pub fn sequence(&self) -> u16 { self.counter as u16 }
    pub async fn prime_silence(&mut self) -> anyhow::Result<()> {
        use alac_encoder::{AlacEncoder, FormatDescription};
        let mut encoder = AlacEncoder::new(&alac_format());
        let mut output = vec![0u8; 4096];
        let length = encoder.encode(&FormatDescription::pcm_s24be(44100.0, 2), &[0u8; 2112], &mut output);
        anyhow::ensure!(length > 0, "Silent ALAC primer was empty");
        self.send(&output[..length])?;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(1);
        while self.written.load(Ordering::Acquire) < self.counter {
            anyhow::ensure!(!self.failed.load(Ordering::Relaxed), "Buffered primer writer failed");
            anyhow::ensure!(tokio::time::Instant::now() < deadline, "Buffered primer write timed out");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        tracing::info!("BUFFERED TEST: silent 24-bit ALAC primer written; next RTP timestamp={}", self.timestamp);
        tokio::time::sleep(Duration::from_millis(100)).await;
        Ok(())
    }
    pub fn send(&mut self, audio: &[u8]) -> io::Result<()> {
        if self.failed.load(Ordering::Relaxed) { return Err(io::Error::other("buffered TCP writer failed")); }
        let data = frame(&self.cipher, self.counter, self.timestamp, audio)?;
        let bytes = data.len();
        self.queue.as_ref().unwrap().try_send((self.counter, self.timestamp, data))
            .map_err(|_| io::Error::other("buffered TCP queue full or disconnected; test aborted rather than discarding audio"))?;
        if let Some(t) = &self.trace { t.record("tcp_enqueue", self.sequence(), self.timestamp, [bytes as u64, self.counter, 0, 0]); }
        self.counter = self.counter.checked_add(1).ok_or_else(|| io::Error::other("nonce counter exhausted"))?;
        self.timestamp = self.timestamp.wrapping_add(352);
        Ok(())
    }
}

impl Drop for TcpAudio {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        self.queue.take();
        if let Some(worker) = self.worker.take() { let _ = worker.join(); }
    }
}

// PTP test engine: one local timebase for Sync, delay responses and playback anchors.
// Reject unavailable ports; never advertise an ephemeral clock as ready.
pub(crate) struct TestClock {
    pub id: [u8; 8],
    pub exchanges: Arc<AtomicU64>,
    followed: Option<Arc<std::sync::Mutex<FollowedClock>>>,
    task: tokio::task::JoinHandle<()>,
}

#[derive(Clone, Copy, Default)]
struct FollowedClock {
    id: [u8; 8],
    offset_ns: i64,
    samples: u64,
    updated_ns: u64,
}

#[derive(Clone)]
pub(crate) struct ClockHandle {
    id: [u8; 8],
    followed: Option<Arc<std::sync::Mutex<FollowedClock>>>,
}
impl ClockHandle {
    #[cfg(test)]
    pub fn simulated_receiver(id: [u8; 8], peer_now: u64, age_ns: u64) -> Self {
        let local = now_ns();
        Self { id: [0; 8], followed: Some(Arc::new(std::sync::Mutex::new(FollowedClock {
            id, offset_ns: (peer_now as i128 - local as i128) as i64,
            samples: 3, updated_ns: local.saturating_sub(age_ns),
        }))) }
    }
    pub fn time(&self) -> anyhow::Result<([u8; 8], u64)> {
        let local = now_ns();
        if let Some(followed) = &self.followed {
            let state = *followed.lock().unwrap();
            anyhow::ensure!(state.samples >= 3 && local.saturating_sub(state.updated_ns) < 2_000_000_000,
                "Followed HomePod clock is not fresh and measured");
            Ok((state.id, u64::try_from(local as i128 + state.offset_ns as i128)?))
        } else { Ok((self.id, local)) }
    }
}

fn read_timestamp(b: &[u8]) -> Option<u64> {
    if b.len() < 10 { return None; }
    let mut seconds = [0u8; 8];
    seconds[2..].copy_from_slice(&b[..6]);
    let nanos = u32::from_be_bytes(b[6..10].try_into().ok()?) as u64;
    if nanos >= 1_000_000_000 { return None; }
    u64::from_be_bytes(seconds).checked_mul(1_000_000_000)?.checked_add(nanos)
}

fn measured_offset(t1: u64, t2: u64, t3: u64, t4: u64) -> Option<(i64, i64)> {
    // t1/t4 use the HomePod clock; t2/t3 use our clock. Wide arithmetic
    // cancels differing epochs before reducing to nanoseconds.
    let offset = ((t1 as i128 - t2 as i128) + (t4 as i128 - t3 as i128)) / 2;
    let delay = ((t2 as i128 - t1 as i128) + (t4 as i128 - t3 as i128)) / 2;
    if !(-1_000_000..=250_000_000).contains(&delay) { return None; }
    Some((i64::try_from(offset).ok()?, delay as i64))
}

pub(crate) fn now_ns() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_nanos() as u64
}

fn header(kind: u8, len: usize, id: [u8; 8], seq: u16, flags: u16) -> Vec<u8> {
    let mut b = vec![0u8; len];
    b[0] = 0x10 | kind; // gPTP majorSdoId = 1
    b[1] = 2;
    b[2..4].copy_from_slice(&(len as u16).to_be_bytes());
    b[6..8].copy_from_slice(&flags.to_be_bytes());
    b[20..28].copy_from_slice(&id);
    b[28..30].copy_from_slice(&1u16.to_be_bytes());
    b[30..32].copy_from_slice(&seq.to_be_bytes());
    b[32] = if kind == 12 { 5 } else { 0 };
    b[33] = (-3i8) as u8;
    b
}

fn timestamp(b: &mut [u8], ns: u64) {
    b[..6].copy_from_slice(&(ns / 1_000_000_000).to_be_bytes()[2..]);
    b[6..10].copy_from_slice(&((ns % 1_000_000_000) as u32).to_be_bytes());
}

impl TestClock {
    pub async fn start(local: IpAddr, peer: IpAddr, id: [u8; 8]) -> anyhow::Result<Self> {
        use tokio::net::UdpSocket;
        let event = UdpSocket::bind((local, 319)).await?;
        let general = UdpSocket::bind((local, 320)).await?;
        let exchanges = Arc::new(AtomicU64::new(0));
        let count = exchanges.clone();
        let followed = std::env::var("AIRPLAY_PTP_FOLLOW").is_ok_and(|v| v == "1")
            .then(|| Arc::new(std::sync::Mutex::new(FollowedClock::default())));
        let follower = followed.clone();
        if followed.is_some() { tracing::info!("BUFFERED PTP: following the HomePod clock with four-timestamp delay measurements"); }
        let task = tokio::spawn(async move {
            let result = async {
                let mut tick = tokio::time::interval(Duration::from_millis(125));
                tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                let mut seq: u16 = 0;
                let mut ebuf = [0u8; 2048];
                let mut gbuf = [0u8; 2048];
                let mut syncs = std::collections::VecDeque::<(u16, [u8; 8], u64, i64)>::new();
                let mut delays = std::collections::VecDeque::<(u16, [u8; 8], u64, u64, u64)>::new();
                let mut delay_sequence: u16 = 0;
                loop {
                    tokio::select! {
                        _ = tick.tick() => {
                            seq = seq.wrapping_add(1);
                            if follower.is_none() {
                            let sync = header(0, 44, id, seq, 0x0608);
                            event.send_to(&sync, (peer, 319)).await?;
                            let mut follow = header(8, 96, id, seq, 0x0408);
                            timestamp(&mut follow[34..44], now_ns());
                            follow[44..46].copy_from_slice(&3u16.to_be_bytes());
                            follow[46..48].copy_from_slice(&28u16.to_be_bytes());
                            follow[48..54].copy_from_slice(&[0, 0x80, 0xc2, 0, 0, 1]);
                            follow[76..86].copy_from_slice(&[0, 3, 0, 16, 0, 0x0d, 0x93, 0, 0, 4]);
                            follow[86..94].copy_from_slice(&id);
                            general.send_to(&follow, (peer, 320)).await?;
                            }
                            if seq % 8 == 1 {
                                if follower.is_none() {
                                let mut a = header(11, 76, id, seq, 0x0408);
                                a[33] = 0;
                                // Reference Apple's advertised grandmaster dataset.
                                // This does not imply hardware timestamp accuracy.
                                a[47] = 128; a[48] = 6; a[49] = 0x21;
                                a[50..52].copy_from_slice(&0x436au16.to_be_bytes());
                                a[52] = 128; a[53..61].copy_from_slice(&id); a[63] = 0x20;
                                a[64..68].copy_from_slice(&[0, 8, 0, 8]);
                                a[68..76].copy_from_slice(&id);
                                general.send_to(&a, (peer, 320)).await?;
                                }
                                let mut signaling = header(12, 106, id, seq, 0x0408);
                                signaling[34..44].fill(0xff);
                                signaling[44..54].copy_from_slice(&[0, 3, 0, 22, 0, 0x0d, 0x93, 0, 0, 1]);
                                signaling[54..58].copy_from_slice(&[0, 0, 3, 1]);
                                signaling[70..80].copy_from_slice(&[0, 3, 0, 32, 0, 0x0d, 0x93, 0, 0, 5]);
                                signaling[80..84].copy_from_slice(&[0, 0, 3, 1]);
                                general.send_to(&signaling, (peer, 320)).await?;
                            }
                        }
                        r = event.recv_from(&mut ebuf) => {
                            let (n, src) = r?;
                            if src.ip() != peer || n < 44 || ebuf[1] & 15 != 2 { continue; }
                            let rx = now_ns();
                            let kind = ebuf[0] & 15;
                            if kind == 0 && follower.is_some() {
                                let seq = u16::from_be_bytes([ebuf[30], ebuf[31]]);
                                let source: [u8; 8] = ebuf[20..28].try_into().unwrap();
                                let correction = i64::from_be_bytes(ebuf[8..16].try_into().unwrap()) >> 16;
                                if syncs.len() >= 16 { syncs.pop_front(); }
                                syncs.push_back((seq, source, rx, correction));
                            }
                            if kind == 1 || kind == 2 {
                                let seq = u16::from_be_bytes([ebuf[30], ebuf[31]]);
                                let mut reply = header(if kind == 1 { 9 } else { 3 }, 54, id, seq, 0x0608);
                                reply[4] = ebuf[4];
                                timestamp(&mut reply[34..44], rx);
                                reply[44..54].copy_from_slice(&ebuf[20..30]);
                                if kind == 1 { general.send_to(&reply, (peer, 320)).await?; }
                                else {
                                    event.send_to(&reply, (peer, 319)).await?;
                                    let mut follow = header(10, 54, id, seq, 0x0408);
                                    follow[4] = ebuf[4];
                                    timestamp(&mut follow[34..44], now_ns());
                                    follow[44..54].copy_from_slice(&ebuf[20..30]);
                                    general.send_to(&follow, (peer, 320)).await?;
                                }
                                let total = count.fetch_add(1, Ordering::Relaxed) + 1;
                                if total <= 3 { tracing::info!("BUFFERED PTP: answered delay request kind={kind} seq={seq} peer={peer}"); }
                            }
                        }
                        r = general.recv_from(&mut gbuf) => {
                            let (n, src) = r?;
                            let rx = now_ns();
                            if src.ip() != peer || n < 34 { continue; }
                            let kind = gbuf[0] & 15;
                            if let Some(follower) = &follower {
                                let seq = u16::from_be_bytes([gbuf[30], gbuf[31]]);
                                let source: [u8; 8] = gbuf[20..28].try_into().unwrap();
                                if kind == 11 && n >= 64 {
                                    let announced: [u8; 8] = gbuf[53..61].try_into().unwrap();
                                    let mut state = follower.lock().unwrap();
                                    if state.id != announced {
                                        *state = FollowedClock { id: announced, ..Default::default() };
                                        syncs.clear();
                                        delays.clear();
                                        tracing::info!("BUFFERED PTP: HomePod grandmaster={announced:02x?}");
                                    }
                                } else if kind == 8 && n >= 44 {
                                    if let Some(pos) = syncs.iter().position(|s| s.0 == seq && s.1 == source) {
                                        let (_, _, t2, sync_correction) = syncs.remove(pos).unwrap();
                                        if let Some(t1) = read_timestamp(&gbuf[34..44]) {
                                            let correction = sync_correction + (i64::from_be_bytes(gbuf[8..16].try_into().unwrap()) >> 16);
                                            let corrected = t1 as i128 + correction as i128;
                                            if let Ok(t1) = u64::try_from(corrected) {
                                                delay_sequence = delay_sequence.wrapping_add(1);
                                                let mut request = header(1, 44, id, delay_sequence, 0x0408);
                                                let t3 = now_ns();
                                                timestamp(&mut request[34..44], t3);
                                                event.send_to(&request, (peer, 319)).await?;
                                                if delays.len() >= 16 { delays.pop_front(); }
                                                delays.push_back((delay_sequence, source, t1, t2, t3));
                                            }
                                        }
                                    }
                                } else if kind == 9 && n >= 54 && gbuf[44..52] == id && gbuf[52..54] == [0, 1] {
                                    if let Some(pos) = delays.iter().position(|d| d.0 == seq && d.1 == source) {
                                        let (_, source, t1, t2, t3) = delays.remove(pos).unwrap();
                                        if let Some(t4) = read_timestamp(&gbuf[34..44]) {
                                            let correction = i64::from_be_bytes(gbuf[8..16].try_into().unwrap()) >> 16;
                                            // Apple's captured Delay_Resp repeats a base timestamp
                                            // and carries the elapsed part in correctionField.
                                            // Subtracting it produces impossible negative paths.
                                            let corrected = t4 as i128 + correction as i128;
                                            if let Ok(t4) = u64::try_from(corrected) {
                                                if let Some((offset_ns, delay_ns)) = measured_offset(t1, t2, t3, t4) {
                                                    let mut state = follower.lock().unwrap();
                                                    if state.id == [0; 8] { state.id = source; }
                                                    state.offset_ns = if state.samples == 0 { offset_ns } else { state.offset_ns + (offset_ns - state.offset_ns) / 8 };
                                                    state.samples += 1;
                                                    state.updated_ns = rx;
                                                    count.fetch_add(1, Ordering::Relaxed);
                                                    if state.samples <= 3 { tracing::info!("BUFFERED PTP: followed clock sample={} offset_ns={} delay_ns={delay_ns}", state.samples, state.offset_ns); }
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                            if n < 48 || kind != 12 { continue; }
                            // Grant bounded unicast transmission requests; include all valid request TLVs.
                            let mut grant = header(12, 44, id, u16::from_be_bytes([gbuf[30], gbuf[31]]), 0x0408);
                            grant[34..44].copy_from_slice(&gbuf[20..30]);
                            let mut off = 44;
                            while off + 4 <= n {
                                let typ = u16::from_be_bytes([gbuf[off], gbuf[off+1]]);
                                let len = u16::from_be_bytes([gbuf[off+2], gbuf[off+3]]) as usize;
                                if off + 4 + len > n { break; }
                                if typ == 4 && len == 6 {
                                    grant.extend_from_slice(&[0, 5, 0, 8]);
                                    grant.extend_from_slice(&gbuf[off+4..off+10]);
                                    grant.extend_from_slice(&[1, 0]);
                                }
                                off += 4 + len;
                            }
                            if grant.len() > 44 {
                                let len = grant.len() as u16;
                                grant[2..4].copy_from_slice(&len.to_be_bytes());
                                general.send_to(&grant, (peer, 320)).await?;
                            }
                        }
                    }
                }
                #[allow(unreachable_code)] Ok::<(), std::io::Error>(())
            }.await;
            if let Err(e) = result { tracing::error!("BUFFERED PTP clock stopped: {e}"); }
        });
        Ok(Self { id, exchanges, followed, task })
    }
    pub async fn wait_for_exchange(&self) -> anyhow::Result<()> {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(8);
        let needed = if self.followed.is_some() { 3 } else { 1 };
        while self.exchanges.load(Ordering::Relaxed) < needed {
            anyhow::ensure!(!self.task.is_finished(), "PTP clock task stopped");
            anyhow::ensure!(tokio::time::Instant::now() < deadline, "HomePod did not exchange PTP delay probes; buffered test cannot start");
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        Ok(())
    }
    pub fn playback_time(&self) -> anyhow::Result<([u8; 8], u64)> {
        self.handle().time()
    }
    pub fn handle(&self) -> ClockHandle {
        ClockHandle { id: self.id, followed: self.followed.clone() }
    }
}
impl Drop for TestClock { fn drop(&mut self) { self.task.abort(); } }

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn packed_s24_preserves_s16_amplitude_and_sign() {
        assert_eq!(pack_s24be(&[i16::MIN, -1, 0, 1, i16::MAX]),
            [0x80, 0, 0, 0xff, 0xff, 0, 0, 0, 0, 0, 1, 0, 0x7f, 0xff, 0]);
        assert_eq!(alac_encoder::AlacEncoder::new(&alac_format()).magic_cookie()[5], 24);
    }
    #[test]
    fn encrypted_frames_round_trip_across_sequence_wrap() {
        let key = [17u8; 32];
        let cipher = ChaCha20Poly1305::new(&key.into());
        let decoder = crate::crypto::AirPlayAudioCipher::new(key);
        for seq in [0u64, 65535, 65536, 8388608] {
            let ts = (seq as u32).wrapping_mul(352);
            let packet = frame(&cipher, seq, ts, b"ALAC test payload").unwrap();
            assert_eq!(u16::from_be_bytes(packet[..2].try_into().unwrap()) as usize, packet.len());
            let tag_at = packet.len() - 24;
            assert_eq!(u32::from_be_bytes(packet[2..6].try_into().unwrap()) & 0x7fffff, seq as u32 & 0x7fffff);
            assert_eq!(u32::from_be_bytes(packet[10..14].try_into().unwrap()), 0x13000000);
            let decoded = decoder.decrypt(&packet[14..tag_at], packet[packet.len()-8..].try_into().unwrap(), packet[tag_at..tag_at+16].try_into().unwrap(), ts, 0x13000000).unwrap();
            assert_eq!(decoded, b"ALAC test payload");
            assert_eq!(&packet[packet.len()-8..], &seq.to_le_bytes());
        }
    }
    #[test]
    fn clock_offset_cancels_different_epochs_and_accounts_for_path_delay() {
        let local = 1_790_000_000_000_000_000u64;
        let peer = 7_000_000_000_000u64;
        let (offset, delay) = measured_offset(peer, local + 2_000_000, local + 3_000_000, peer + 5_000_000).unwrap();
        assert_eq!(offset as i128, peer as i128 - local as i128);
        assert_eq!(delay, 2_000_000);
        assert!(measured_offset(0, 0, 0, 1_000_000_000).is_none());
    }
    #[test]
    fn apple_delay_response_correction_advances_the_base_timestamp() {
        let local = 1_790_000_000_000_000_000u64;
        let remote = 7_000_000_000_000u64;
        let t2 = local + 2_000_000;
        let t3 = local + 8_000_000;
        let correction = 10_000_000;
        let (_, path) = measured_offset(remote, t2, t3, remote + correction).unwrap();
        assert_eq!(path, 2_000_000);
        assert!(measured_offset(remote, t2, t3, remote - correction).is_none());
    }
    #[test]
    fn ptp_headers_and_timestamps_use_shared_identity() {
        let id = [42u8; 8];
        let mut p = header(9, 54, id, 123, 0x0608);
        timestamp(&mut p[34..44], 1_700_000_000_123_456_789);
        assert_eq!(p[0], 0x19);
        assert_eq!(&p[20..28], &id);
        assert_eq!(&p[34..40], &1_700_000_000u64.to_be_bytes()[2..]);
        assert_eq!(&p[40..44], &123_456_789u32.to_be_bytes());
    }

    #[test]
    fn tcp_writer_preserves_frames_when_reader_splits_every_three_bytes() {
        use std::io::Read;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let reader = thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            socket.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
            let mut all = Vec::new();
            let mut chunk = [0u8; 3];
            while all.len() < 6 * (2 + 12 + 1000 + 16 + 8) {
                let n = socket.read(&mut chunk).unwrap();
                assert!(n > 0);
                all.extend_from_slice(&chunk[..n]);
            }
            all
        });
        let key = [42u8; 32];
        let mut audio = TcpAudio::connect(addr, key).unwrap();
        let first_timestamp = audio.timestamp;
        let plain = vec![7u8; 1000];
        for _ in 0..6 { audio.send(&plain).unwrap(); }
        let received = reader.join().unwrap();
        let cipher = ChaCha20Poly1305::new(&key.into());
        let expected: Vec<u8> = (0..6).flat_map(|seq| frame(&cipher, seq, first_timestamp.wrapping_add(seq as u32 * 352), &plain).unwrap()).collect();
        assert_eq!(received, expected);
        drop(audio);
    }

    #[tokio::test]
    async fn ptp_engine_answers_receiver_delay_probes() {
        use tokio::net::UdpSocket;
        let local: IpAddr = "127.0.0.1".parse().unwrap();
        let peer: IpAddr = "127.0.0.2".parse().unwrap();
        let event = UdpSocket::bind((peer, 319)).await.unwrap();
        let general = UdpSocket::bind((peer, 320)).await.unwrap();
        let clock = TestClock::start(local, peer, [42; 8]).await.unwrap();
        let requester = [7u8; 8];
        let request = header(1, 44, requester, 555, 0x0408);
        event.send_to(&request, (local, 319)).await.unwrap();
        let mut buffer = [0u8; 2048];
        let reply = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let (n, _) = general.recv_from(&mut buffer).await.unwrap();
                if buffer[0] & 15 == 9 { break buffer[..n].to_vec(); }
            }
        }).await.unwrap();
        assert_eq!(reply.len(), 54);
        assert_eq!(&reply[20..28], &[42; 8]);
        assert_eq!(&reply[30..32], &555u16.to_be_bytes());
        assert_eq!(&reply[44..54], &request[20..30]);
        assert_eq!(clock.exchanges.load(Ordering::Relaxed), 1);
        clock.wait_for_exchange().await.unwrap();
    }
}
