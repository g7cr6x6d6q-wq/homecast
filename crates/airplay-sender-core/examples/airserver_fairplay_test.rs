//! Live AirServer FairPlay RAOP test (iPhone gold path).
//!
//! ```text
//! cargo run -p airplay-sender-core --example airserver_fairplay_test --release
//! ```
//!
//! Requires `fairplay_sap.exe` next to the binary or FAIRPLAY_SAP_HELPER.
//! Optional: AIRPLAY_TARGET_HOST=192.168.1.233 AIRPLAY_TARGET_PORT=5000

use std::time::Duration;

use airplay_sender_core::{
    discovery::{discover_airplay_devices_async, print_device_list, AirPlayDevice},
    AirPlaySession, ReceiverProfile, SenderConfig,
};
use airplay_windows_capture::CaptureConfig;
use tracing::{error, info, warn};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_max_level(tracing::Level::INFO)
        .with_target(false)
        .init();

    println!("\n=== AirServer FairPlay test ===\n");
    if airplay_sender_core::fairplay::find_fairplay_helper().is_none() {
        error!("fairplay_sap.exe not found — put it next to this binary or set FAIRPLAY_SAP_HELPER");
        return Ok(());
    }
    info!(
        "FairPlay helper: {:?}",
        airplay_sender_core::fairplay::find_fairplay_helper()
    );

    println!("Discovering (5s)...\n");
    let devices = discover_airplay_devices_async(Duration::from_secs(5)).await?;
    if devices.is_empty() {
        error!("No devices found");
        return Ok(());
    }
    print_device_list(&devices);

    let device = pick_device(&devices).clone();
    println!(
        "\nSelected: {} kind={:?} {}:{} model={:?}",
        device.name,
        device.receiver_kind(),
        device.host,
        device.port,
        device.model
    );

    // Crypto modes. AIRPLAY_RAOP_CRYPTO=fairplay|fp|rsa|clear|lpcm|all
    // Default = fairplay (iPhone gold). Unset or "clear" alone does NOT test encryption.
    let modes: Vec<&str> = match std::env::var("AIRPLAY_RAOP_CRYPTO")
        .unwrap_or_default()
        .to_lowercase()
        .as_str()
    {
        "fairplay" | "fp" | "" => vec!["fairplay"],
        "rsa" => vec!["rsa"],
        "clear" => vec!["clear"],
        "lpcm" | "pcm" => vec!["lpcm"],
        // Isolate codec packing: clear L16 sine (no ALAC, no AES).
        "all" => vec!["fairplay", "clear", "lpcm"],
        other => {
            warn!("Unknown AIRPLAY_RAOP_CRYPTO={other}, using fairplay");
            vec!["fairplay"]
        }
    };
    info!("Modes this run: {modes:?} (set AIRPLAY_RAOP_CRYPTO to change)");

    let per_mode = if modes.len() == 1 {
        Duration::from_secs(45)
    } else {
        Duration::from_secs(30)
    };

    for mode in &modes {
        println!("\n========== MODE: {mode} ==========\n");
        // Env is read inside RtspSession::start_audio_session.
        if *mode == "fairplay" {
            std::env::remove_var("AIRPLAY_RAOP_CRYPTO");
        } else {
            std::env::set_var("AIRPLAY_RAOP_CRYPTO", mode);
        }

        let mut session = AirPlaySession::new(SenderConfig::default());
        session.set_receiver_profile(ReceiverProfile::AirServerFairPlay);
        session.set_target_device(device.clone());

        match session
            .connect_to_device(&device, CaptureConfig::default())
            .await
        {
            Ok(()) => {
                info!("Connected ({mode}) — streaming {per_mode:?} (play PC audio LOUD)");
                println!("Connected ({mode}). Play loud PC audio...\n");
            }
            Err(e) => {
                error!("Connect failed ({mode}): {e:#}");
                continue;
            }
        }

        let start = std::time::Instant::now();
        let mut last = std::time::Instant::now();
        while start.elapsed() < per_mode {
            tokio::time::sleep(Duration::from_millis(500)).await;
            if last.elapsed() >= Duration::from_secs(5) {
                last = std::time::Instant::now();
                if let Some((pkts, underruns)) = session.sender_stats() {
                    println!(
                        "[{mode} {:>2}s] packets={pkts} underruns={underruns}",
                        start.elapsed().as_secs()
                    );
                }
            }
        }

        session.stop();
        println!("\n--- end {mode} — hear anything? ---\n");
        tokio::time::sleep(Duration::from_secs(2)).await;
    }

    println!("\nDone. Which modes (if any) produced audio?");
    Ok(())
}

fn pick_device(devices: &[AirPlayDevice]) -> &AirPlayDevice {
    if let Ok(host) = std::env::var("AIRPLAY_TARGET_HOST") {
        let port: u16 = std::env::var("AIRPLAY_TARGET_PORT")
            .ok()
            .and_then(|p| p.parse().ok())
            .unwrap_or(5000);
        if let Some(d) = devices.iter().find(|d| {
            d.port == port
                && (d.host.contains(&host)
                    || d.addresses.iter().any(|a| a.to_string() == host)
                    || d.name.to_lowercase().contains(&host.to_lowercase()))
        }) {
            return d;
        }
        warn!("AIRPLAY_TARGET_HOST={host} not found; falling back to heuristics");
    }

    // Prefer Xbox / AirServer :5000. Never silently pick a HomePod for FairPlay
    // tests — that path will sit connected with zero audio.
    if let Some(d) = devices.iter().find(|d| {
        let n = d.name.to_lowercase();
        n.contains("xbox") && d.port == 5000
    }) {
        return d;
    }
    if let Some(d) = devices.iter().find(|d| {
        let n = d.name.to_lowercase();
        (n.contains("airserver") || n.contains("xbox")) && (d.port == 5000 || d.port == 7000)
    }) {
        return d;
    }
    if let Some(d) = devices.iter().find(|d| {
        matches!(
            d.receiver_kind(),
            airplay_sender_core::discovery::ReceiverKind::AirServer
        )
    }) {
        return d;
    }
    // Last resort: any :5000 that is NOT a HomePod/AudioAccessory.
    if let Some(d) = devices.iter().find(|d| {
        d.port == 5000
            && !matches!(
                d.receiver_kind(),
                airplay_sender_core::discovery::ReceiverKind::HomePod
            )
    }) {
        return d;
    }
    warn!("No AirServer/Xbox found — using first device (may be wrong for FairPlay)");
    &devices[0]
}
