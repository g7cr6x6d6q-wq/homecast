//! System tray icon + menu for HomeCast.
//!
//! When the main window is hidden, egui may stop calling `update()`, so tray
//! actions that only set flags never run. We therefore:
//! - Show/hide via Win32 `ShowWindow` on the main HWND (works while hidden)
//! - Quit via an atomic flag + `PostMessage(WM_CLOSE)` to wake the UI thread
//! - Create the tray *after* the window exists (Windows tray needs a live message loop)

use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::sync::mpsc::{self, Receiver};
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
    Connect,
    Disconnect,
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

    if let Some(be) = BACKEND.get() {
        be.shutdown_blocking(std::time::Duration::from_millis(1500));
    }
    if let Some(hwnd) = hwnd() {
        unsafe {
            let _ = PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
        }
    }
    std::process::exit(0);
}

fn push(msg: TrayMsg) {
    if let Ok(mut g) = PENDING.lock() {
        g.push(msg);
    }
}

fn send_backend(cmd: Command) {
    if let Some(be) = BACKEND.get() {
        be.send(cmd);
    } else {
        push(match cmd {
            Command::Connect => TrayMsg::Connect,
            Command::Disconnect => TrayMsg::Disconnect,
            _ => return,
        });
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
    /// Legacy channel (also mirrored into PENDING for reliability)
    pub rx: Receiver<TrayMsg>,
    _show: MenuItem,
    _connect: MenuItem,
    _disconnect: MenuItem,
    _quit: MenuItem,
}

fn make_icon() -> Icon {
    const S: u32 = 32;
    let mut rgba = vec![0u8; (S * S * 4) as usize];
    for y in 0..S {
        for x in 0..S {
            let i = ((y * S + x) * 4) as usize;
            let edge = x.min(y).min(S - 1 - x).min(S - 1 - y);
            if edge < 2 {
                rgba[i] = 30;
                rgba[i + 1] = 34;
                rgba[i + 2] = 42;
                rgba[i + 3] = 255;
            } else {
                rgba[i] = 50;
                rgba[i + 1] = 120;
                rgba[i + 2] = 220;
                rgba[i + 3] = 255;
            }
            if (12..20).contains(&y) && (8..24).contains(&x) {
                rgba[i] = 255;
                rgba[i + 1] = 255;
                rgba[i + 2] = 255;
                rgba[i + 3] = 255;
            }
        }
    }
    Icon::from_rgba(rgba, S, S).expect("icon")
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

    let (tx, rx) = mpsc::channel::<TrayMsg>();

    // Handlers run on the tray/menu thread — must not depend on egui update().
    {
        let tx = tx.clone();
        MenuEvent::set_event_handler(Some(move |ev: MenuEvent| {
            if ev.id == show_id {
                native_show_window();
                let _ = tx.send(TrayMsg::ShowWindow);
            } else if ev.id == connect_id {
                send_backend(Command::Connect);
                let _ = tx.send(TrayMsg::Connect);
            } else if ev.id == disconnect_id {
                send_backend(Command::Disconnect);
                let _ = tx.send(TrayMsg::Disconnect);
            } else if ev.id == quit_id {
                let _ = tx.send(TrayMsg::Quit);
                request_quit();
            }
        }));
    }

    {
        let tx = tx.clone();
        TrayIconEvent::set_event_handler(Some(move |ev: TrayIconEvent| {
            // Left click → show window (right-click opens the menu with full options)
            match ev {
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
                    let _ = tx.send(TrayMsg::ShowWindow);
                }
                _ => {}
            }
        }));
    }

    let tray = TrayIconBuilder::new()
        .with_menu(Box::new(menu))
        .with_tooltip("HomeCast — right-click for menu")
        .with_icon(make_icon())
        .build()
        .map_err(|e| e.to_string())?;

    Ok(TrayHandle {
        _tray: tray,
        rx,
        _show: show,
        _connect: connect,
        _disconnect: disconnect,
        _quit: quit,
    })
}
