//! Live HomePod / HomePod Mini stream test.
//!
//! ```text
//! cargo run -p airplay-sender-core --example homepod_test --release
//! ```
//!
//! Prerequisites:
//! - Home app → Home Settings → Speakers & TV → **Anyone on the Same Network**, password OFF
//! - Play audio on PC Speakers/Headphones (native WASAPI loopback — no virtual cable)
//! - Prefer 5 GHz Wi-Fi
//!
//! Optional env:
//! - `AIRPLAY_VOLUME_DB=-12`  (default −12; `0` = full)
//! - `AIRPLAY_TIMING=PTP`    (experimental; default is NTP)
//! - `AIRPLAY_SKIP_ANNOUNCE=0` to force ANNOUNCE
//! - `AIRPLAY_CLASSIC=1`     diagnostic classic SETUP order
//! - `AIRPLAY_PIN=...`       Digest password if speaker password is enabled

use std::time::Duration;

use airplay_sender_core::{
    discovery::{discover_airplay_devices_async, print_device_list},
    AirPlaySession, SenderConfig,
};
use airplay_windows_capture::CaptureConfig;
use tracing::{error, info, warn};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_max_level(tracing::Level::INFO)
        .with_target(false)
        .init();

    println!("\n=== AirPlay Sender — HomePod Test ===\n");
    println!("HomePod access: Anyone on the Same Network, password OFF.");
    println!("Audio source: default Speakers/Headphones (WASAPI loopback).\n");

    println!("Discovering AirPlay devices (5 seconds)...\n");
    let devices = discover_airplay_devices_async(Duration::from_secs(5)).await?;

    if devices.is_empty() {
        error!("No AirPlay devices found. Check Wi-Fi / power.");
        return Ok(());
    }

    print_device_list(&devices);

    let device = devices
        .iter()
        .find(|d| {
            let name = d.name.to_lowercase();
            let model = d.model.as_deref().unwrap_or("").to_lowercase();
            name.contains("homepod")
                || model.contains("audioaccessory")
                || model.contains("homepod")
        })
        .or_else(|| devices.first())
        .expect("non-empty");

    println!(
        "\nSelected: {} ({})",
        device.name,
        device.model.as_deref().unwrap_or("Unknown")
    );

    let capture_cfg = CaptureConfig::default();
    let mut session = AirPlaySession::new(SenderConfig::default());
    session.set_target_device(device.clone());

    // Defaults already match the working path; env only overrides.
    if std::env::var("AIRPLAY_CLASSIC").is_ok() {
        info!("AIRPLAY_CLASSIC — classic ANNOUNCE → SETUP");
        session.set_use_classic_order(true);
    }
    if matches!(
        std::env::var("AIRPLAY_SKIP_ANNOUNCE").as_deref(),
        Ok("0") | Ok("false") | Ok("FALSE")
    ) {
        session.set_skip_announce(false);
        info!("ANNOUNCE enabled (AIRPLAY_SKIP_ANNOUNCE=0)");
    }
    if matches!(
        std::env::var("AIRPLAY_PREAMPLE").as_deref(),
        Ok("0") | Ok("false") | Ok("FALSE")
    ) {
        session.set_send_preamble(false);
        info!("Preamble disabled");
    }
    if let Ok(pw) = std::env::var("AIRPLAY_PIN") {
        if !pw.is_empty() {
            warn!("AIRPLAY_PIN set — prefer open-network access instead");
            session.set_airplay_password(Some(pw));
        }
    }

    println!("\n--- Connect & Start Encrypted Stream ---");
    match session.connect_to_device(device, capture_cfg).await {
        Ok(()) => {
            info!("Successfully connected and started streaming!");
            println!("\nStreaming started to {}!", device.name);
        }
        Err(e) => {
            error!("Failed to connect: {}", e);
            println!("\nCheck: Speakers & TV access, same Wi-Fi, PC audio playing.");
            return Err(e);
        }
    }

    println!("\n--- Streaming Active ---");
    println!("Play audio on your PC Speakers/Headphones. Ctrl+C to stop.\n");

    let start = std::time::Instant::now();
    let mut last_print = std::time::Instant::now();

    loop {
        if last_print.elapsed() > Duration::from_secs(5) {
            if let Some((packets, underruns)) = session.sender_stats() {
                println!(
                    "[{:>3}s] Packets sent: {:>6}   Underruns: {:>4}",
                    start.elapsed().as_secs(),
                    packets,
                    underruns
                );
            }
            last_print = std::time::Instant::now();
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
        if start.elapsed() > Duration::from_secs(300) {
            println!("\n5 minute test completed.");
            break;
        }
    }

    println!("\n--- Shutting down ---");
    let final_stats = session.stop();
    println!("Final stats: {:?}", final_stats);
    Ok(())
}
