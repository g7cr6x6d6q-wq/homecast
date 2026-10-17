//! Controlled, quiet native-audio integration check. Never connects to a receiver.
use airplay_windows_capture::{
    start_system_capture, AudioApplication, AudioCapture, CaptureConfig,
};
use anyhow::{ensure, Result};
use std::{
    process::{Child, Command},
    time::{Duration, Instant},
};
use windows::{
    core::PCWSTR,
    Win32::Media::Audio::{PlaySoundW, SND_ASYNC, SND_LOOP, SND_MEMORY, SND_NODEFAULT},
};

struct Helper(Child);
impl Drop for Helper {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn tone(frequency: f64, parent: Option<u32>) -> Result<()> {
    let rate = 44100u32;
    let count = rate as usize;
    let data_size = count as u32 * 4;
    let mut wav = Vec::new();
    wav.extend(b"RIFF");
    wav.extend((36 + data_size).to_le_bytes());
    wav.extend(b"WAVEfmt ");
    wav.extend(16u32.to_le_bytes());
    wav.extend(1u16.to_le_bytes());
    wav.extend(2u16.to_le_bytes());
    wav.extend(rate.to_le_bytes());
    wav.extend((rate * 4).to_le_bytes());
    wav.extend(4u16.to_le_bytes());
    wav.extend(16u16.to_le_bytes());
    wav.extend(b"data");
    wav.extend(data_size.to_le_bytes());
    for frame in 0..count {
        // Approximately 2% full-scale. Integer cycles make the one-second loop seamless.
        let sample =
            ((frame as f64 * frequency * std::f64::consts::TAU / rate as f64).sin() * 650.0) as i16;
        wav.extend(sample.to_le_bytes());
        wav.extend(sample.to_le_bytes());
    }
    ensure!(
        unsafe {
            PlaySoundW(
                PCWSTR(wav.as_ptr().cast()),
                None,
                SND_MEMORY | SND_ASYNC | SND_LOOP | SND_NODEFAULT,
            )
        }
        .as_bool(),
        "tone playback failed"
    );
    let parent = parent
        .map(|pid| unsafe {
            windows::Win32::System::Threading::OpenProcess(
                windows::Win32::System::Threading::PROCESS_SYNCHRONIZE,
                false,
                pid,
            )
        })
        .transpose()?;
    let deadline = Instant::now() + Duration::from_secs(20);
    while Instant::now() < deadline {
        if parent.is_some_and(|handle| unsafe {
            windows::Win32::System::Threading::WaitForSingleObject(handle, 0)
                == windows::Win32::Foundation::WAIT_OBJECT_0
        }) {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    if let Some(handle) = parent {
        unsafe {
            let _ = windows::Win32::Foundation::CloseHandle(handle);
        }
    }
    Ok(())
}

fn power(samples: &[i16], rate: u32, frequency: f64) -> f64 {
    let (mut real, mut imaginary) = (0.0, 0.0);
    for (index, sample) in samples.iter().enumerate() {
        let angle = index as f64 * frequency * std::f64::consts::TAU / rate as f64;
        real += *sample as f64 * angle.cos();
        imaginary += *sample as f64 * angle.sin();
    }
    2.0 * (real * real + imaginary * imaginary).sqrt() / samples.len().max(1) as f64
}

fn collect(
    consumer: &mut airplay_windows_capture::ring_buffer::AudioSampleConsumer,
    seconds: f64,
) -> Vec<i16> {
    while consumer.pop().is_ok() {}
    let deadline = Instant::now() + Duration::from_secs_f64(seconds);
    let mut samples = Vec::new();
    while Instant::now() < deadline {
        while let Ok(sample) = consumer.pop() {
            samples.push(sample);
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    samples.into_iter().step_by(2).collect()
}

fn main() -> Result<()> {
    let args: Vec<_> = std::env::args().collect();
    if args.get(1).is_some_and(|s| s == "--tone") {
        return tone(
            args[2].parse()?,
            args.get(3).map(|s| s.parse()).transpose()?,
        );
    }
    let exe = std::env::current_exe()?;
    if args
        .get(1)
        .is_some_and(|s| s == "--tree" || s == "--fixture")
    {
        std::thread::sleep(Duration::from_secs(2));
        let _child = Helper(
            Command::new(&exe)
                .args(["--tone", "440", &std::process::id().to_string()])
                .spawn()?,
        );
        std::thread::sleep(Duration::from_secs(if args[1] == "--fixture" {
            120
        } else {
            20
        }));
        return Ok(());
    }
    tracing_subscriber::fmt()
        .with_max_level(tracing::Level::INFO)
        .init();
    ensure!(
        airplay_windows_capture::process_capture_supported(),
        "unsupported Windows build"
    );
    let excluded = Helper(Command::new(&exe).args(["--tone", "880"]).spawn()?);
    // A selected process with no audio of its own; only its child produces 440 Hz.
    let selected = Helper(Command::new(&exe).arg("--tree").spawn()?);
    std::thread::sleep(Duration::from_millis(600));
    let mut capture = AudioCapture::new_with_application(
        CaptureConfig::default(),
        AudioApplication {
            name: "Selected test tree".into(),
            executable: exe.to_string_lossy().into(),
            process_id: selected.0.id(),
        },
    );
    let mut consumer = capture.start()?;
    let idle_samples = collect(&mut consumer, 0.7);
    ensure!(idle_samples.len() > 4410, "idle capture produced no frames");
    ensure!(
        idle_samples.iter().all(|sample| sample.abs() < 5),
        "unrelated audio leaked while selected app was idle"
    );
    println!(
        "Idle: {} silent frames captured while unrelated audio plays",
        idle_samples.len()
    );
    std::thread::sleep(Duration::from_secs(1));
    let (mut baseline, mut baseline_consumer) = start_system_capture(CaptureConfig::default())?;
    let rate = capture.actual_format().unwrap().sample_rate;
    let captured = collect(&mut consumer, 1.25);
    let included_power = power(&captured, rate, 440.0);
    let excluded_power = power(&captured, rate, 880.0);
    let baseline_rate = baseline.actual_format().unwrap().sample_rate;
    let all_audio = collect(&mut baseline_consumer, 1.25);
    let baseline_excluded = power(&all_audio, baseline_rate, 880.0);
    println!("Isolated: target-child 440Hz={included_power:.2}, unrelated 880Hz={excluded_power:.2}; system baseline 880Hz={baseline_excluded:.2}");
    ensure!(
        included_power > 5.0,
        "selected child audio was not captured"
    );
    ensure!(
        baseline_excluded > 5.0,
        "excluded audio wasn't playing, so test is inconclusive"
    );
    ensure!(
        included_power > excluded_power.max(0.05) * 30.0,
        "unrelated audio leaked into isolated capture"
    );
    drop(selected); // Child may still exist briefly, but root exit must fail capture.
    let deadline = Instant::now() + Duration::from_secs(2);
    while capture.is_running() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    ensure!(!capture.is_running(), "closed selected app wasn't detected");
    capture.stop();
    baseline.stop();
    drop(excluded);
    println!("PASS: selected process tree captured; unrelated process excluded; selected app exit detected.");
    Ok(())
}
