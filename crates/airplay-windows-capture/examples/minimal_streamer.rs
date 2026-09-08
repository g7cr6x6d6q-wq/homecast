//! Minimal example showing real WASAPI loopback capture in action.
//!
//! Default behavior: auto-picks the Windows Speakers/Headphones endpoint
//! (no VB-CABLE or other virtual driver required).
//!
//! Optional device selection:
//!   - By name/ID substring:  cargo run ... -- Speakers
//!   - By index:              cargo run ... -- 0

use std::time::Duration;

use airplay_windows_capture::{
    enumerate_loopback_devices, start_system_capture, AudioCapture, CaptureConfig,
};
use rtrb::Consumer;

fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt::init();

    println!("=== airplay-sender: WASAPI Endpoint Loopback (no virtual cable) ===\n");
    println!("Capture model: shared-mode loopback on a render endpoint.");
    println!("Play music through your normal Speakers/Headphones — it will be captured.\n");

    // Parse optional device filter from command line.
    // You can pass:
    //   - A name substring:   -- Speakers
    //   - A device index:     -- 0
    //   - Part of a device ID: -- "{c937ef3d"
    let args: Vec<String> = std::env::args().collect();
    let filter_arg = if args.len() > 1 { Some(args[1].clone()) } else { None };

    // 1. Show devices
    let devices = enumerate_loopback_devices()?;
    println!("Found {} render devices:\n", devices.len());
    for (i, dev) in devices.iter().enumerate() {
        // Always show Name (short-id) format for easy identification in GUI
        let short_id = dev.id
            .rsplit('.')
            .next()
            .unwrap_or(&dev.id)
            .chars()
            .take(8)
            .collect::<String>();

        let display_name = format!("{} ({})", dev.name, short_id);
        let marker = dev.selection_marker();

        println!("  [{}] {}{}", i, display_name, marker);
        println!("       ID: {}", dev.id);
    }

    // 2. Start real capture
    println!("\n--- Starting real WASAPI loopback capture ---");

    let mut config = CaptureConfig::default();
    let mut manually_chosen_device = None;

    if let Some(filter) = filter_arg {
        // Support numeric index first (e.g. "3")
        if let Ok(index) = filter.parse::<usize>() {
            if index < devices.len() {
                let chosen = &devices[index];

                let short_id = chosen.id
                    .rsplit('.')
                    .next()
                    .unwrap_or(&chosen.id)
                    .chars()
                    .take(8)
                    .collect::<String>();
                let display_name = format!("{} ({})", chosen.name, short_id);

                println!("Using device by index [{}]: {}", index, display_name);
                println!("                 ID: {}", chosen.id);
                manually_chosen_device = Some(chosen.clone());
            } else {
                println!("Index {} is out of range (0-{}).", index, devices.len() - 1);
            }
        } else {
            // Otherwise treat it as a name/ID substring filter
            println!("Filtering for device containing: \"{}\"", filter);
            config.preferred_device_name = Some(filter);
        }
    } else {
        println!("No filter: auto-selecting Windows default render endpoint.");
        println!("Tip: pick a device with:");
        println!("  cargo run ... -- 0                  (by index from the list above)");
        println!("  cargo run ... -- Speakers           (by name or ID substring)");
    }

    let (mut capture, mut audio_consumer): (_, Consumer<i16>) = if let Some(dev) = manually_chosen_device {
        let mut cap = AudioCapture::new_with_device(config, dev)?;
        let consumer = cap.start()?;
        (cap, consumer)
    } else {
        start_system_capture(config)?
    };

    if let Some(dev) = capture.selected_device() {
        let short_id = dev.id
            .rsplit('.')
            .next()
            .unwrap_or(&dev.id)
            .chars()
            .take(8)
            .collect::<String>();
        let display_name = format!("{} ({})", dev.name, short_id);

        println!("Capture started on: {}", display_name);
        println!("                 ID: {}", dev.id);
    } else {
        println!("Capture started on: <unknown>");
    }
    println!("Listening for audio frames for 10 seconds...\n");

    let start = std::time::Instant::now();
    let mut total_samples: usize = 0;
    let mut frame_count = 0;
    let mut last_print = std::time::Instant::now();
    let mut audio_flowing = false;

    // Frame size for display purposes
    const DISPLAY_FRAME_SIZE: usize = 960;

    println!("Waiting for audio... (make sure sound is playing through the selected device)\n");

    while start.elapsed() < Duration::from_secs(10) {
        // Drain raw samples from the lock-free ring buffer (allocation-free path)
        match audio_consumer.pop() {
            Ok(_sample) => {
                if !audio_flowing {
                    println!(">>> Audio detected! Receiving samples...");
                    audio_flowing = true;
                }

                total_samples += 1;
                if total_samples % DISPLAY_FRAME_SIZE == 0 {
                    frame_count += 1;
                }

                // Print progress every ~1 second
                if last_print.elapsed() > Duration::from_secs(1) {
                    println!(
                        "  Receiving... {} samples ({:.1} sec)",
                        total_samples,
                        total_samples as f64 / 48000.0
                    );
                    last_print = std::time::Instant::now();
                }
            }
            Err(_) => {
                // Buffer empty — yield briefly
                std::thread::sleep(Duration::from_micros(200));
            }
        }
    }

    capture.stop();

    println!("\n=== Capture stopped ===");
    println!("Total samples received: {}", total_samples);

    if total_samples == 0 {
        println!("\n⚠️  No audio was captured!");
        println!("   → Play sound through the selected Speakers/Headphones (default output).");
        println!("   → Disable exclusive mode on that device if apps mute local audio.");
        println!("   → DRM-protected or exclusive-mode streams may not appear in loopback.");
    } else {
        println!("(Equivalent to ~{} frames of {} samples)", frame_count, DISPLAY_FRAME_SIZE);
    }

    println!("\nFinal stats: {:?}", capture.stats());

    if total_samples > 0 {
        println!("\n✓ Real audio was captured successfully (raw sample path).");
        println!("  Next step: feed these samples into the AirPlay 2 sender thread.");
    }

    Ok(())
}

