//! Opt-in capture of paired encoder input/output, before RTP encryption.
use std::fs::{File, OpenOptions};
use std::io::{BufWriter, Write};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, Arc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

struct Frame {
    elapsed_ns: u64,
    seq: u16,
    rtp_ts: u32,
    pcm: Vec<i16>,
    payload: Vec<u8>,
}

pub(crate) struct CodecTrace {
    sender: Option<mpsc::SyncSender<Frame>>,
    started: Instant,
    duration: Duration,
    dropped: Arc<AtomicU64>,
    writer: Option<JoinHandle<()>>,
}

impl CodecTrace {
    pub(crate) fn from_env(cookie: &[u8]) -> Option<Self> {
        let directory = std::env::var_os("AIRPLAY_CODEC_DIAGNOSTICS_DIR")?;
        let seconds = std::env::var("AIRPLAY_CODEC_DIAGNOSTICS_SECONDS")
            .ok().and_then(|value| value.parse::<u64>().ok()).unwrap_or(180).clamp(5, 600);
        let result = (|| {
            std::fs::create_dir_all(&directory)?;
            let stamp = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_nanos();
            let path = Path::new(&directory).join(format!("codec-{stamp}-{}.bin", std::process::id()));
            let file = OpenOptions::new().write(true).create_new(true).open(&path)?;
            let trace = Self::start(file, cookie.to_vec(), Duration::from_secs(seconds))?;
            tracing::info!("ALAC input/output diagnostics: {} ({seconds} seconds, contains audio)", path.display());
            Ok::<_, std::io::Error>(trace)
        })();
        match result {
            Ok(trace) => Some(trace),
            Err(error) => { tracing::warn!("Could not start ALAC diagnostics: {error}"); None }
        }
    }

    pub(crate) fn start(file: File, cookie: Vec<u8>, duration: Duration) -> std::io::Result<Self> {
        let started = Instant::now();
        let wall_origin = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_nanos();
        let (sender, receiver) = mpsc::sync_channel::<Frame>(128);
        let dropped = Arc::new(AtomicU64::new(0));
        let writer_dropped = dropped.clone();
        let writer = thread::Builder::new().name("codec-diagnostics".into()).spawn(move || {
            let result = (|| -> std::io::Result<()> {
                let mut output = BufWriter::new(file);
                output.write_all(b"HCALAC01")?;
                output.write_all(&(cookie.len() as u32).to_le_bytes())?;
                output.write_all(&cookie)?;
                let mut count = 0u64;
                let mut last_flush = Instant::now();
                loop {
                    match receiver.recv_timeout(Duration::from_millis(100)) {
                        Ok(frame) => {
                            output.write_all(&[1])?;
                            output.write_all(&frame.seq.to_le_bytes())?;
                            output.write_all(&frame.rtp_ts.to_le_bytes())?;
                            output.write_all(&((wall_origin + frame.elapsed_ns as u128) as u64).to_le_bytes())?;
                            output.write_all(&(frame.pcm.len() as u32).to_le_bytes())?;
                            output.write_all(&(frame.payload.len() as u32).to_le_bytes())?;
                            for sample in frame.pcm { output.write_all(&sample.to_le_bytes())?; }
                            output.write_all(&frame.payload)?;
                            count += 1;
                        }
                        Err(mpsc::RecvTimeoutError::Disconnected) => break,
                        Err(mpsc::RecvTimeoutError::Timeout) if started.elapsed() >= duration => break,
                        Err(mpsc::RecvTimeoutError::Timeout) => {}
                    }
                    if last_flush.elapsed() >= Duration::from_secs(1) {
                        output.flush()?;
                        last_flush = Instant::now();
                    }
                }
                output.write_all(&[255])?;
                output.write_all(&count.to_le_bytes())?;
                output.write_all(&writer_dropped.load(Ordering::Relaxed).to_le_bytes())?;
                output.flush()
            })();
            if let Err(error) = result { tracing::warn!("ALAC diagnostic writer failed: {error}"); }
        })?;
        Ok(Self { sender: Some(sender), started, duration, dropped, writer: Some(writer) })
    }

    pub(crate) fn record(&self, seq: u16, rtp_ts: u32, pcm: &[i16], payload: &[u8]) {
        let elapsed = self.started.elapsed();
        if elapsed >= self.duration { return; }
        if let Some(sender) = &self.sender {
            if sender.try_send(Frame { elapsed_ns: elapsed.as_nanos() as u64, seq, rtp_ts,
                pcm: pcm.to_vec(), payload: payload.to_vec() }).is_err() {
                self.dropped.fetch_add(1, Ordering::Relaxed);
            }
        }
    }
}

impl Drop for CodecTrace {
    fn drop(&mut self) {
        self.sender.take();
        if let Some(writer) = self.writer.take() { let _ = writer.join(); }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn full_queue_drops_diagnostic_frame_without_blocking() {
        let (sender, receiver) = mpsc::sync_channel(1);
        let dropped = Arc::new(AtomicU64::new(0));
        let trace = CodecTrace { sender: Some(sender), started: Instant::now(), duration: Duration::from_secs(5), dropped: dropped.clone(), writer: None };
        trace.record(1, 352, &[1, 2], &[3]);
        trace.record(2, 704, &[4, 5], &[6]);
        assert_eq!(dropped.load(Ordering::Relaxed), 1);
        assert_eq!(receiver.try_recv().unwrap().seq, 1);
        assert!(receiver.try_recv().is_err());
    }

    #[test]
    fn paired_capture_preserves_samples_headers_and_completion() {
        let path = std::env::temp_dir().join(format!("codec-test-{}-{}.bin", std::process::id(), SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos()));
        let trace = CodecTrace::start(File::create(&path).unwrap(), vec![3, 4], Duration::from_secs(5)).unwrap();
        trace.record(65535, 1234, &[i16::MIN, 17, i16::MAX], &[7, 8]);
        drop(trace);
        let bytes = std::fs::read(&path).unwrap();
        assert_eq!(&bytes[..8], b"HCALAC01");
        assert_eq!(&bytes[12..14], &[3, 4]);
        assert_eq!(bytes[14], 1);
        assert_eq!(u16::from_le_bytes(bytes[15..17].try_into().unwrap()), 65535);
        assert_eq!(u32::from_le_bytes(bytes[17..21].try_into().unwrap()), 1234);
        assert_eq!(&bytes[37..43], &[0, 128, 17, 0, 255, 127]);
        assert_eq!(&bytes[43..45], &[7, 8]);
        assert_eq!(bytes[45], 255);
        assert_eq!(u64::from_le_bytes(bytes[46..54].try_into().unwrap()), 1);
        assert_eq!(u64::from_le_bytes(bytes[54..62].try_into().unwrap()), 0);
        std::fs::remove_file(path).unwrap();
    }
}
