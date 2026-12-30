//! System tray icon + menu for HomeCast.
//!
//! When the main window is hidden, egui may stop calling `update()`, so tray
//! actions that only set flags never run. We therefore:
//! - Show/hide via Win32 `ShowWindow` on the main HWND (works while hidden)
//! - Quit via an atomic flag + `PostMessage(WM_CLOSE)` to wake the UI thread
//! - Create the tray *after* the window exists (Windows tray needs a live message loop)

use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::sync::{Mutex, OnceLock};

use tray_icon::menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem};
use tray_icon::{Icon, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};
use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::UI::WindowsAndMessaging::{
    PostMessageW, SetForegroundWindow, ShowWindow, SW_HIDE, SW_RESTORE, SW_SHOW, WM_CLOSE,
};

use crate::backend::{BackendHandle, Command};

/// Events for the UI thread (settings sync after native show).
#[derive(Debug, Clone)]
pub enum TrayMsg {
    ShowWindow,
    Quit,
}

static MAIN_HWND: AtomicIsize = AtomicIsize::new(0);
static QUIT_REQUESTED: AtomicBool = AtomicBool::new(false);
static PENDING: Mutex<Vec<TrayMsg>> = Mutex::new(Vec::new());
static BACKEND: OnceLock<BackendHandle> = OnceLock::new();

pub fn set_main_hwnd(hwnd: isize) {
    MAIN_HWND.store(hwnd, Ordering::SeqCst);
}

pub fn set_backend(backend: BackendHandle) {
    let _ = BACKEND.set(backend);
}

pub fn take_pending() -> Vec<TrayMsg> {
    PENDING.lock().unwrap().drain(..).collect()
}

pub fn quit_requested() -> bool {
    QUIT_REQUESTED.load(Ordering::SeqCst)
}

/// Full quit path that works even when the egui window is hidden.
pub fn request_quit() {
    QUIT_REQUESTED.store(true, Ordering::SeqCst);
    push(TrayMsg::Quit);

    if let Some(hwnd) = hwnd() {
        // Wake a hidden eframe window so the usual exit path saves settings
        // and tears down the session exactly once.
        unsafe {
            let _ = ShowWindow(hwnd, SW_SHOW);
            let _ = PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
        }
    }
}

fn push(msg: TrayMsg) {
    if let Ok(mut g) = PENDING.lock() {
        g.push(msg);
    }
}

fn hwnd() -> Option<HWND> {
    let v = MAIN_HWND.load(Ordering::SeqCst);
    if v == 0 {
        None
    } else {
        Some(HWND(v as *mut std::ffi::c_void))
    }
}

/// Show the main window using the native Win32 API (works when egui is idle).
pub fn native_show_window() {
    if let Some(hwnd) = hwnd() {
        unsafe {
            let _ = ShowWindow(hwnd, SW_SHOW);
            let _ = ShowWindow(hwnd, SW_RESTORE);
            let _ = SetForegroundWindow(hwnd);
        }
    }
    push(TrayMsg::ShowWindow);
}

/// Hide the main window (minimize-to-tray).
pub fn native_hide_window() {
    if let Some(hwnd) = hwnd() {
        unsafe {
            let _ = ShowWindow(hwnd, SW_HIDE);
        }
    }
}

pub struct TrayHandle {
    _tray: TrayIcon,
    _show: MenuItem,
    _connect: MenuItem,
    _disconnect: MenuItem,
    _quit: MenuItem,
}

// The native Windows menu opens immediately after the right-button event,
// even when the hidden egui window isn't rendering. Refresh it on that thread.
thread_local! {
    static ACTIONS: std::cell::OnceCell<(MenuItem, MenuItem)> = const { std::cell::OnceCell::new() };
    static MENU_TARGET: std::cell::RefCell<Option<String>> = const { std::cell::RefCell::new(None) };
}

fn menu_actions(snap: &crate::backend::UiSnapshot) -> (String, Option<String>, bool) {
    use crate::backend::AppStatus;
    let live = snap.status == AppStatus::Connected;
    let Some(row) = snap.selected.and_then(|i| snap.devices.get(i)) else {
        return ("Connect".into(), None, live);
    };
    let enabled = !matches!(snap.status, AppStatus::Connecting | AppStatus::Discovering)
        && snap.capture_ready
        && (!live || snap.target.as_ref().is_none_or(|d| d.key() != row.key()));
    let text = format!(
        "{} {}",
        if live { "Switch to" } else { "Connect to" },
        snap.selected_label.as_deref().unwrap_or(&row.name).replace('&', "&&")
    );
    (text, enabled.then(|| row.key()), live)
}

fn refresh_menu() {
    if let Some(be) = BACKEND.get() {
        let (text, key, live) = menu_actions(&be.snapshot());
        ACTIONS.with(|items| {
            if let Some((connect, disconnect)) = items.get() {
                connect.set_text(text);
                connect.set_enabled(key.is_some());
                disconnect.set_enabled(live);
                MENU_TARGET.replace(key);
            }
        });
    }
}

fn make_icon() -> Icon {
    let image = image::load_from_memory(crate::branding::PNG)
        .expect("embedded HomeCast icon")
        .resize_exact(32, 32, image::imageops::FilterType::Lanczos3)
        .to_rgba8();
    Icon::from_rgba(image.into_raw(), 32, 32).expect("icon")
}

/// Create tray icon. Call only after the eframe window / message loop exists.
pub fn spawn_tray() -> Result<TrayHandle, String> {
    let show = MenuItem::new("Show HomeCast", true, None);
    let connect = MenuItem::new("Connect", true, None);
    let disconnect = MenuItem::new("Disconnect", true, None);
    let quit = MenuItem::new("Quit", true, None);

    let menu = Menu::new();
    menu.append(&show).map_err(|e| e.to_string())?;
    menu.append(&PredefinedMenuItem::separator())
        .map_err(|e| e.to_string())?;
    menu.append(&connect).map_err(|e| e.to_string())?;
    menu.append(&disconnect).map_err(|e| e.to_string())?;
    menu.append(&PredefinedMenuItem::separator())
        .map_err(|e| e.to_string())?;
    menu.append(&quit).map_err(|e| e.to_string())?;

    let show_id = show.id().clone();
    let connect_id = connect.id().clone();
    let disconnect_id = disconnect.id().clone();
    let quit_id = quit.id().clone();

    ACTIONS.with(|items| {
        let _ = items.set((connect.clone(), disconnect.clone()));
    });

    // Handlers run on the tray/menu thread — must not depend on egui update().
    {
        MenuEvent::set_event_handler(Some(move |ev: MenuEvent| {
            if ev.id == show_id {
                native_show_window();
            } else if ev.id == connect_id {
                if let (Some(be), Some(key)) = (BACKEND.get(), MENU_TARGET.take()) {
                    if menu_actions(&be.snapshot()).1.as_ref() == Some(&key) {
                        be.send(Command::Connect(key));
                    }
                }
            } else if ev.id == disconnect_id {
                if let Some(be) = BACKEND.get() {
                    be.send(Command::Disconnect);
                }
            } else if ev.id == quit_id {
                request_quit();
            }
        }));
    }

    {
        TrayIconEvent::set_event_handler(Some(move |ev: TrayIconEvent| {
            // Left click → show window (right-click opens the menu with full options)
            match ev {
                TrayIconEvent::Click {
                    button: MouseButton::Right,
                    button_state: MouseButtonState::Down,
                    ..
                } => refresh_menu(),
                TrayIconEvent::Click {
                    button: MouseButton::Left,
                    button_state: MouseButtonState::Up,
                    ..
                }
                | TrayIconEvent::DoubleClick {
                    button: MouseButton::Left,
                    ..
                } => {
                    native_show_window();
                }
                _ => {}
            }
        }));
    }

    let tray = TrayIconBuilder::new()
        .with_menu(Box::new(menu))
        .with_menu_on_left_click(false)
        .with_tooltip("HomeCast — right-click for menu")
        .with_icon(make_icon())
        .build()
        .map_err(|e| e.to_string())?;

    Ok(TrayHandle {
        _tray: tray,
        _show: show,
        _connect: connect,
        _disconnect: disconnect,
        _quit: quit,
    })
}

#[test]
fn tray_tracks_live_and_pending_destinations() {
    use crate::backend::{AppStatus, UiSnapshot};
    let mut s = UiSnapshot::default();
    assert_eq!(menu_actions(&s), ("Connect".into(), None, false));
    s.status = AppStatus::Connected;
    s.scanning = true;
    assert!(menu_actions(&s).2);
    let mut row = crate::backend::device_row(airplay_sender_core::AirPlayDevice {
        name: "Office".into(),
        host: "office.local.".into(),
        port: 7000,
        addresses: vec![],
        model: None,
        txt_records: vec![],
        service_type: String::new(),
    });
    s.selected = Some(0);
    s.devices = std::sync::Arc::new(vec![row.clone()]);
    s.target = Some(row.clone());
    assert!(menu_actions(&s).1.is_none());
    row.host = "other.local.".into();
    s.target = Some(row);
    assert_eq!(
        menu_actions(&s),
        ("Switch to Office".into(), Some("office.local:7000".into()), true)
    );
    s.status = AppStatus::Disconnected;
    assert_eq!(
        menu_actions(&s),
        ("Connect to Office".into(), Some("office.local:7000".into()), false)
    );
}
