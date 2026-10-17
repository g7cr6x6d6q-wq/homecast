//! Observe source silence independently of AirPlay without changing playback.
use std::time::{Duration, Instant};
use airplay_windows_capture::{start_system_capture, CaptureConfig};

fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt::init();
    let (mut capture, mut consumer) = start_system_capture(CaptureConfig::default())?;
    let started = Instant::now();
    let mut samples = 0u64;
    let mut zero_run = 0u64;
    let mut longest_zero_run = 0u64;
    let mut peak = 0i16;
    let mut last_report = started;
    while started.elapsed() < Duration::from_secs(40) {
        while let Ok(sample) = consumer.pop() {
            samples += 1;
            peak = peak.max(sample.saturating_abs());
            if sample == 0 {
                zero_run += 1;
                longest_zero_run = longest_zero_run.max(zero_run);
            } else {
                zero_run = 0;
            }
        }
        if last_report.elapsed() >= Duration::from_secs(1) {
            let stats = capture.stats();
            let format = capture.actual_format().unwrap_or(CaptureConfig::default().format);
            let samples_per_sec = format.sample_rate as f64 * format.channels as f64;
            println!("SOURCE t={:.3}s samples={} peak={} longest_exact_silence_ms={:.1} dropped_samples={}",
                started.elapsed().as_secs_f64(), samples, peak,
                longest_zero_run as f64 * 1000.0 / samples_per_sec, stats.underruns);
            peak = 0;
            longest_zero_run = zero_run;
            last_report = Instant::now();
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    capture.stop();
    Ok(())
}
