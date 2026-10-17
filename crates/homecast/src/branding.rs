//! One visual identity for the window, tray, shell shortcuts, and notifications.
pub const APP_ID: &str = "HomeCast.Desktop";
pub const PNG: &[u8] = include_bytes!("../assets/homecast.png");
pub const ICO: &[u8] = include_bytes!("../assets/homecast.ico");

pub fn window_icon() -> egui::IconData {
    let image = image::load_from_memory(PNG).expect("embedded HomeCast icon").to_rgba8();
    egui::IconData { width: image.width(), height: image.height(), rgba: image.into_raw() }
}

pub fn icon_path() -> anyhow::Result<std::path::PathBuf> {
    let dir = crate::settings::Settings::config_dir()?.join("branding");
    std::fs::create_dir_all(&dir)?;
    let path = dir.join("homecast-speaker-house-refined-tight.ico");
    if std::fs::read(&path).ok().as_deref() != Some(ICO) {
        std::fs::write(&path, ICO)?;
    }
    Ok(path)
}
