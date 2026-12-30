//! One visual identity for the window, tray, shell shortcuts, and notifications.
pub const APP_ID: &str = "HomeCast.Desktop";
pub const PNG: &[u8] = include_bytes!("../assets/homecast.png");

pub fn window_icon() -> egui::IconData {
    let image = image::load_from_memory(PNG).expect("embedded HomeCast icon").to_rgba8();
    egui::IconData { width: image.width(), height: image.height(), rgba: image.into_raw() }
}
