//! Windows toast notifications for HomeCast.

use tracing::debug;

/// Show a short Windows notification (best-effort; never fails the app).
pub fn show_connected(device_name: &str) {
    let title = "HomeCast";
    let body = format!("Connected to {device_name}");
    match show_toast(title, &body) {
        Ok(()) => debug!("Toast shown: {body}"),
        Err(e) => debug!("Toast failed (ignored): {e}"),
    }
}

pub fn show_disconnected(device_name: &str) {
    let _ = show_toast("HomeCast", &format!("Disconnected from {device_name}"));
}

fn show_toast(title: &str, body: &str) -> Result<(), String> {
    // winrt-notification is the lightest path for classic Win10/11 toasts.
    winrt_notification::Toast::new(winrt_notification::Toast::POWERSHELL_APP_ID)
        .title(title)
        .text1(body)
        .show()
        .map_err(|e| e.to_string())
}
