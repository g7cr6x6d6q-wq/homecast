//! Opt-in, bounded metadata trace. Never write files on the audio thread.
use std::fs::{File, OpenOptions};
use std::io::{BufWriter, Write};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, Arc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[derive(Clone, Copy)]
struct Event {
    elapsed_ns: u64,
    kind: &'static str,
    seq: u16,
    rtp_ts: u32,
    values: [u64; 4],
}

pub(crate) struct DiagnosticTrace {
    sender: Option<mpsc::SyncSender<Event>>,
    started: Instant,
    duration: Duration,
    dropped: Arc<AtomicU64>,
    writer: Option<JoinHandle<()>>,
}

impl DiagnosticTrace {
    pub(crate) fn from_env() -> Option<Arc<Self>> {
        let dir = std::env::var_os("AIRPLAY_DIAGNOSTICS_DIR")?;
        let seconds = std::env::var("AIRPLAY_DIAGNOSTICS_SECONDS")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .unwrap_or(60)
            .clamp(5, 600);
        let result = (|| {
            std::fs::create_dir_all(&dir)?;
            let stamp = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos();
            let path =
                Path::new(&dir).join(format!("rtp-trace-{stamp}-{}.csv", std::process::id()));
            let file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&path)?;
            let trace = Self::start(file, Duration::from_secs(seconds))?;
            tracing::info!(
                "Audio event diagnostics: {} ({} seconds, metadata only)",
                path.display(),
                seconds
            );
            Ok::<_, std::io::Error>(Arc::new(trace))
        })();
        match result {
            Ok(trace) => Some(trace),
            Err(e) => {
                tracing::warn!("Could not start audio diagnostics: {e}");
                None
            }
        }
    }

    pub(crate) fn start(file: File, duration: Duration) -> std::io::Result<Self> {
        let started = Instant::now();
        let wall_origin = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let (sender, receiver) = mpsc::sync_channel::<Event>(4096);
        let dropped = Arc::new(AtomicU64::new(0));
        let writer_dropped = dropped.clone();
        let writer = thread::Builder::new()
            .name("audio-diagnostics".into())
            .spawn(move || {
                let result = (|| -> std::io::Result<()> {
                    let mut out = BufWriter::new(file);
                    writeln!(
                        out,
                        "# wall timestamps anchored to monotonic start; no audio payloads or keys"
                    )?;
                    writeln!(out, "wall_unix_ns,elapsed_ns,event,seq,rtp_ts,a,b,c,d")?;
                    let mut last_flush = Instant::now();
                    loop {
                        match receiver.recv_timeout(Duration::from_millis(100)) {
                            Ok(event) => {
                                writeln!(
                                    out,
                                    "{},{},{},{},{},{},{},{},{}",
                                    wall_origin + event.elapsed_ns as u128,
                                    event.elapsed_ns,
                                    event.kind,
                                    event.seq,
                                    event.rtp_ts,
                                    event.values[0],
                                    event.values[1],
                                    event.values[2],
                                    event.values[3]
                                )?;
                            }
                            Err(mpsc::RecvTimeoutError::Disconnected) => break,
                            Err(mpsc::RecvTimeoutError::Timeout) => {
                                if started.elapsed() >= duration {
                                    break;
                                }
                            }
                        }
                        if last_flush.elapsed() >= Duration::from_secs(1) {
                            out.flush()?;
                            last_flush = Instant::now();
                        }
                    }
                    writeln!(
                        out,
                        "# complete elapsed_ns={} dropped_trace_events={}",
                        started.elapsed().as_nanos(),
                        writer_dropped.load(Ordering::Relaxed)
                    )?;
                    out.flush()
                })();
                if let Err(e) = result {
                    tracing::warn!("Audio diagnostic writer failed: {e}");
                }
            })?;
        Ok(Self {
            sender: Some(sender),
            started,
            duration,
            dropped,
            writer: Some(writer),
        })
    }

    pub(crate) fn record(&self, kind: &'static str, seq: u16, rtp_ts: u32, values: [u64; 4]) {
        let elapsed = self.started.elapsed();
        if elapsed >= self.duration {
            return;
        }
        let event = Event {
            elapsed_ns: elapsed.as_nanos() as u64,
            kind,
            seq,
            rtp_ts,
            values,
        };
        if let Some(sender) = &self.sender {
            if sender.try_send(event).is_err() {
                self.dropped.fetch_add(1, Ordering::Relaxed);
            }
        }
    }
}

impl Drop for DiagnosticTrace {
    fn drop(&mut self) {
        self.sender.take();
        if let Some(writer) = self.writer.take() {
            let _ = writer.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trace_preserves_events_and_reports_completion() {
        let path = std::env::temp_dir().join(format!(
            "homecast-trace-test-{}-{}.csv",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let trace =
            DiagnosticTrace::start(File::create(&path).unwrap(), Duration::from_secs(5)).unwrap();
        trace.record("rtp_send", 65535, u32::MAX - 351, [100, 25, 1, 0]);
        trace.record("rtp_send", 0, 0, [100, 30, 1, 0]);
        drop(trace);
        let contents = std::fs::read_to_string(&path).unwrap();
        let rows: Vec<_> = contents
            .lines()
            .filter(|line| !line.starts_with('#'))
            .skip(1)
            .collect();
        assert_eq!(rows.len(), 2);
        assert!(rows[0].contains(",rtp_send,65535,4294966944,100,25,1,0"));
        assert!(rows[1].contains(",rtp_send,0,0,100,30,1,0"));
        let first: Vec<_> = rows[0].split(',').collect();
        let second: Vec<_> = rows[1].split(',').collect();
        assert!(second[1].parse::<u64>().unwrap() >= first[1].parse::<u64>().unwrap());
        assert!(contents.contains("dropped_trace_events=0"));
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn full_queue_drops_metadata_instead_of_waiting() {
        let (sender, _receiver) = mpsc::sync_channel(1);
        let trace = DiagnosticTrace {
            sender: Some(sender),
            started: Instant::now(),
            duration: Duration::from_secs(5),
            dropped: Arc::new(AtomicU64::new(0)),
            writer: None,
        };
        trace.record("rtp_send", 1, 352, [0; 4]);
        trace.record("rtp_send", 2, 704, [0; 4]);
        assert_eq!(trace.dropped.load(Ordering::Relaxed), 1);
    }
}
