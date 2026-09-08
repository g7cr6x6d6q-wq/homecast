//! HomeCast — native Windows UI for system audio → HomePod / AirPlay.

// Release builds: no black console window (Explorer / Start Menu / Desktop).
// Debug builds keep a console for `cargo run` logs.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod backend;
mod media;
mod settings;
mod startup;
mod theme;
mod toast;
mod tray;

use std::sync::Arc;

use eframe::egui;
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use single_instance::SingleInstance;
use tracing::info;

use app::HomeCastApp;
use backend::spawn_backend;
use settings::{Settings, UiMode};

fn main() -> eframe::Result<()> {
    // mdns-sd emits ERROR "closed channel" on normal teardown — silence that crate.
    // Override with RUST_LOG if you need mdns debug (e.g. RUST_LOG=debug,mdns_sd=info).
    let filter = tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| {
        tracing_subscriber::EnvFilter::new("info,mdns_sd=off")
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
            tracing_subscriber::fmt()
                .with_env_filter(filter)
                .with_target(false)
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
        if !crate::startup::start_menu_shortcut_exists() {
            if let Err(e) = crate::startup::install_app_shortcuts() {
                tracing::warn!("Could not install app shortcuts: {e:#}");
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
        .with_inner_size([400.0, 720.0])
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
