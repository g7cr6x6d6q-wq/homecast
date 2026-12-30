//! HomeCast — native Windows UI for system audio → HomePod / AirPlay.

// Release builds: no black console window (Explorer / Start Menu / Desktop).
// Debug builds keep a console for `cargo run` logs.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod backend;
mod branding;
mod media;
mod settings;
mod startup;
mod theme;
mod toast;
mod tray;

use std::sync::{Arc, OnceLock};
use std::time::Instant;

use eframe::egui;
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use single_instance::SingleInstance;
use tracing::info;

use app::HomeCastApp;
use backend::spawn_backend;
use settings::{Settings, UiMode};

static LAUNCHED: OnceLock<Instant> = OnceLock::new();

/// Milliseconds since `main` started, for startup timing logs.
pub fn ms_since_launch() -> u128 {
    LAUNCHED.get().map_or(0, |t| t.elapsed().as_millis())
}

fn main() -> eframe::Result<()> {
    use tracing_subscriber::filter::{LevelFilter, Targets};

    LAUNCHED.get_or_init(Instant::now);
    // mdns-sd emits ERROR "closed channel" on normal teardown — silence that crate.
    // Override with RUST_LOG if you need mdns debug (e.g. RUST_LOG=debug,mdns_sd=info).
    let filter = std::env::var("RUST_LOG")
        .ok()
        .and_then(|value| value.parse::<Targets>().ok())
        .unwrap_or_else(|| {
            Targets::new()
                .with_default(LevelFilter::INFO)
                .with_target("mdns_sd", LevelFilter::OFF)
        });

    let log_dir = Settings::log_dir().unwrap_or_else(|_| {
        std::env::temp_dir().join("HomeCast").join("logs")
    });
    let _ = std::fs::create_dir_all(&log_dir);
    let log_path = log_dir.join("homecast.log");
    rotate_log_if_huge(&log_path);

    use tracing_subscriber::prelude::*;
    let file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path);
    match file {
        Ok(f) => {
            let file_layer = tracing_subscriber::fmt::layer()
                .with_writer(std::sync::Mutex::new(f))
                .with_ansi(false)
                .with_target(false);
            let stderr_layer = tracing_subscriber::fmt::layer()
                .with_writer(std::io::stderr)
                .with_target(false);
            tracing_subscriber::registry()
                .with(filter)
                .with(file_layer)
                .with(stderr_layer)
                .init();
            eprintln!("HomeCast log: {}", log_path.display());
        }
        Err(e) => {
            tracing_subscriber::registry()
                .with(filter)
                .with(tracing_subscriber::fmt::layer().with_target(false))
                .init();
            eprintln!("Could not open log file: {e}");
        }
    }

    info!("Logging to {}", log_path.display());

    let instance = SingleInstance::new("HomeCast-single-instance-mutex")
        .expect("single-instance check failed");
    if !instance.is_single() {
        eprintln!("HomeCast is already running.");
        std::process::exit(1);
    }

    let settings = Settings::load();
    // Reuse the app's existing network allowance for a bounded, audio-free
    // protocol check. It does not open the UI or modify saved settings.
    let realtime_ptp_test = std::env::var("AIRPLAY_REALTIME_PTP_TEST").as_deref() == Ok("1");
    if (std::env::var("AIRPLAY_BUFFERED_TEST").as_deref() == Ok("1") || realtime_ptp_test)
        && std::env::var("AIRPLAY_BUFFERED_SETUP_PROBE").as_deref() == Ok("1") {
        let runtime = tokio::runtime::Runtime::new().expect("probe runtime");
        let result = runtime.block_on(async {
            let ip: std::net::IpAddr = settings.last_device_ip.as_deref()
                .ok_or_else(|| anyhow::anyhow!("No saved diagnostic receiver address"))?.parse()?;
            let addr = std::net::SocketAddr::new(ip, settings.last_device_port.unwrap_or(7000));
            let mut rtsp = airplay_sender_core::RtspSession::new(addr);
            if realtime_ptp_test { rtsp.probe_realtime_ptp_setup().await }
            else { rtsp.probe_buffered_setup().await }
        });
        match result {
            Ok(()) => std::process::exit(0),
            Err(e) => { tracing::error!("BUFFERED SETUP PROBE FAILED: {e:#}"); std::process::exit(1); }
        }
    }
    info!(
        "HomeCast starting (auto_connect={}, latency={:?}, volume={} dB, ui={:?})",
        settings.auto_connect,
        settings.latency_profile,
        settings.volume_db,
        settings.ui_mode
    );

    // First release launch: install Start Menu + Desktop shortcuts for one-click open.
    #[cfg(not(debug_assertions))]
    {
        if std::env::var("AIRPLAY_BUFFERED_TEST").as_deref() != Ok("1") && !realtime_ptp_test {
            if let Err(e) = crate::startup::refresh_app_identity() {
                tracing::warn!("Could not register HomeCast identity: {e:#}");
            }
        }
    }

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .thread_name("homecast-tokio")
        .build()
        .expect("tokio runtime");
    let rt_keep = Arc::new(runtime);
    let backend = spawn_backend(rt_keep.handle(), settings.clone());
    tray::set_backend(backend.clone());

    // Start visible; if last mode was tray we hide after tray is ready.
    let prefer_tray = settings.ui_mode == UiMode::Tray;

    let viewport = egui::ViewportBuilder::default()
        .with_title("HomeCast")
        .with_icon(branding::window_icon())
        .with_inner_size(settings.player_layout.window_size())
        .with_min_inner_size([380.0, 560.0])
        .with_visible(true);

    let native_options = eframe::NativeOptions {
        viewport,
        ..Default::default()
    };

    eframe::run_native(
        "HomeCast",
        native_options,
        Box::new(move |cc| {
            crate::theme::install_fonts(&cc.egui_ctx);
            crate::theme::apply_style(&cc.egui_ctx);

            // Capture HWND for native show/hide from tray (works while egui is idle).
            if let Ok(handle) = cc.window_handle() {
                if let RawWindowHandle::Win32(h) = handle.as_raw() {
                    let hwnd = h.hwnd.get() as isize;
                    tray::set_main_hwnd(hwnd);
                    info!("Main window HWND={hwnd:#x}");
                }
            }

            // Create tray only after the window message loop exists.
            let tray = match tray::spawn_tray() {
                Ok(t) => {
                    if prefer_tray {
                        tray::native_hide_window();
                    }
                    Some(t)
                }
                Err(e) => {
                    tracing::warn!("Tray icon unavailable: {e}");
                    None
                }
            };

            let app = HomeCastApp::new(backend, settings, tray);
            std::mem::forget(rt_keep);
            std::mem::forget(instance);
            Ok(Box::new(app))
        }),
    )
}

fn rotate_log_if_huge(path: &std::path::Path) {
    const MAX: u64 = 8 * 1024 * 1024;
    let Ok(meta) = std::fs::metadata(path) else {
        return;
    };
    if meta.len() < MAX {
        return;
    }
    let bak = path.with_extension("log.1");
    let _ = std::fs::remove_file(&bak);
    let _ = std::fs::rename(path, bak);
}
