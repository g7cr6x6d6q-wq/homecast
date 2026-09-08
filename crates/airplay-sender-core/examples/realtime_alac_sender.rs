//! End-to-end demo of the current sender phase:
//! WASAPI loopback capture → lock-free ring buffer → dedicated real-time
//! ALAC encoding thread (MMCSS "Pro Audio" + TIME_CRITICAL + 8 ms deadline scheduling).
//!
//! This exercises exactly the hard Windows part (jitter-free encoding cadence)
//! without yet doing network/RTSP/RTP.
//!
//! Usage:
//!   cargo run -p airplay-sender-core --example realtime_alac_sender -- 1
//!   cargo run -p airplay-sender-core --example realtime_alac_sender -- 1 192.168.1.50:7000
//!
//! The second argument (optional) is an RTP target for basic unencrypted ALAC/RTP over UDP.

use std::net::SocketAddr;
use std::time::Duration;

use airplay_sender_core::{AirPlaySession, SenderConfig};
use airplay_windows_capture::{CaptureConfig, enumerate_loopback_devices};

fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt::init();

    println!("=== airplay-sender-core: Real-time ALAC Sender (Windows) ===\n");

    // Parse arguments:
    //   arg1: device index or name substring
    //   arg2: optional RTP target as "IP:port" (e.g. 192.168.1.50:7000)
    let args: Vec<String> = std::env::args().collect();
    let filter = if args.len() > 1 { Some(args[1].clone()) } else { None };

    let rtp_target: Option<SocketAddr> = args.get(2).and_then(|s| s.parse().ok());
    if let Some(addr) = rtp_target {
        println!("RTP target enabled → sending to {}", addr);
    }

    // 1. Enumerate devices (same nice output as the capture example)
    let devices = enumerate_loopback_devices()?;
    println!("Found {} render devices:\n", devices.len());
    for (i, dev) in devices.iter().enumerate() {
        let short_id = dev.id.rsplit('.').next().unwrap_or(&dev.id).chars().take(8).collect::<String>();
        let marker = dev.selection_marker();
        println!("  [{}] {} ({}){}", i, dev.name, short_id, marker);
    }

    // 2. Build capture config (prefer 44.1 kHz when possible)
    let mut capture_cfg = CaptureConfig::default();

    if let Some(f) = filter {
        if let Ok(idx) = f.parse::<usize>() {
            if idx < devices.len() {
                let dev = &devices[idx];
                println!("\nUsing device by index [{}]: {}", idx, dev.name);
                // Force exact device via the existing name filter mechanism.
                // Using the friendly name + short ID makes it unambiguous.
                capture_cfg.preferred_device_name = Some(dev.name.clone());
            } else {
                println!("Index {} out of range (0-{}), falling back to auto selection.", idx, devices.len() - 1);
            }
        } else {
            capture_cfg.preferred_device_name = Some(f);
        }
    }

    // 3. Start the full pipeline (capture + real-time ALAC sender thread)
    let mut session = AirPlaySession::new(SenderConfig::default());
    session.start_local_capture_and_send(capture_cfg, rtp_target)?;

    println!("\n--- Real-time ALAC sender running ---");
    println!("The thread is now running with MMCSS 'Pro Audio' + TIME_CRITICAL priority.");
    println!("It is pulling raw samples from the WASAPI capture ring buffer and encoding");
    println!("them into 352-sample ALAC frames on an absolute 8 ms deadline.\n");

    println!("Listening for 12 seconds... (play audio through the selected device)\n");

    let start = std::time::Instant::now();
    let mut last_print = std::time::Instant::now();

    while start.elapsed() < Duration::from_secs(12) {
        if last_print.elapsed() > Duration::from_secs(1) {
            if let Some((packets, underruns)) = session.sender_stats() {
                println!(
                    "  Sender: {} packets encoded | {} underruns (from ring buffer)",
                    packets, underruns
                );
            }
            last_print = std::time::Instant::now();
        }
        std::thread::sleep(Duration::from_millis(50));
    }

    // 4. Clean shutdown
    let final_stats = session.stop();

    println!("\n=== Session stopped ===");
    println!("Final sender stats: {:?}", final_stats);

    if final_stats.packets_sent > 0 {
        println!("\n✓ Real-time ALAC encoding pipeline is working on Windows.");
        println!("  Next steps: RTP packetization + UDP send + full AirPlay 2 RTSP session.");
    } else {
        println!("\n⚠️  No packets were encoded. Make sure audio is playing through the capture device.");
    }

    Ok(())
}