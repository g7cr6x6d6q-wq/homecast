//! HomeCast main window — Apple-adjacent product UI (egui).

use eframe::egui::{self, TextureHandle, TextureOptions, ViewportCommand};
use egui::{ColorImage, Sense, Vec2};

use crate::backend::{AppStatus, BackendHandle, Command, UiSnapshot};
use crate::settings::{Appearance, LatencyProfile, PlayerLayout, ReceiverMode, Settings, UiMode};
use crate::theme::{self, accent, label, secondary, success};
use crate::tray::{TrayHandle, TrayMsg};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Page {
    Main,
    Settings,
}

#[derive(Clone, PartialEq)]
struct CaptureDraft {
    app: Option<String>,
    pid: Option<u32>,
    device: String,
}

impl CaptureDraft {
    fn current(s: &Settings) -> Self {
        Self {
            app: s.capture_application.clone(),
            pid: s.capture_application_pid,
            device: s.capture_device.clone(),
        }
    }

    fn commit(&self, s: &mut Settings) -> anyhow::Result<()> {
        if let Some(app) = &self.app {
            anyhow::ensure!(!app.is_empty(), "Choose an audio app first.");
            airplay_windows_capture::applications::validate_application(app, self.pid)?;
        }
        s.capture_application = self.app.clone();
        s.capture_application_pid = self.pid;
        s.capture_device = self.device.clone();
        Ok(())
    }
}

pub struct HomeCastApp {
    draft: CaptureDraft,
    capture_error: Option<String>,
    receiver_name: String,
    active_key: Option<String>,
    preview_key: Option<String>,
    save_error: bool,
    notice: String,
    appearance: Option<(crate::settings::Appearance, bool)>,
    pub backend: BackendHandle,
    pub settings: Settings,
    settings_dirty: bool,
    last_save_attempt: std::time::Instant,
    tray: Option<TrayHandle>,
    quit_requested: bool,
    teardown_done: bool,
    page: Page,
    /// Cached cover art texture + fingerprint.
    art_tex: Option<TextureHandle>,
    fallback_tex: Option<TextureHandle>,
    device_tex: Vec<TextureHandle>,
    art_fp: String,
    capture_list: Vec<airplay_windows_capture::AudioDevice>,
    capture_list_at: Option<std::time::Instant>,
    audio_apps: Vec<airplay_windows_capture::AudioApplication>,
    audio_apps_at: Option<std::time::Instant>,
    audio_apps_error: Option<String>,
    /// In-flight WASAPI enumerations (run off the UI thread).
    capture_list_rx: Option<Listing<Vec<airplay_windows_capture::AudioDevice>>>,
    audio_apps_rx: Option<Listing<Result<Vec<airplay_windows_capture::AudioApplication>, String>>>,
    first_frame_logged: bool,
}

type Listing<T> = std::sync::mpsc::Receiver<T>;

/// Run a slow enumeration on its own thread and repaint when it finishes.
fn spawn_listing<T: Send + 'static>(ctx: &egui::Context, list: impl FnOnce() -> T + Send + 'static) -> Listing<T> {
    let (tx, rx) = std::sync::mpsc::channel();
    let ctx = ctx.clone();
    std::thread::spawn(move || {
        let _ = tx.send(list());
        ctx.request_repaint();
    });
    rx
}

/// Take a finished listing, clearing the slot when it's done (or its thread died).
fn take_listing<T>(slot: &mut Option<Listing<T>>) -> Option<T> {
    match slot.as_ref()?.try_recv() {
        Ok(value) => {
            *slot = None;
            Some(value)
        }
        Err(std::sync::mpsc::TryRecvError::Empty) => None,
        Err(std::sync::mpsc::TryRecvError::Disconnected) => {
            *slot = None;
            None
        }
    }
}

impl HomeCastApp {
    pub fn new(backend: BackendHandle, settings: Settings, tray: Option<TrayHandle>) -> Self {
        Self {
            draft: CaptureDraft::current(&settings),
            receiver_name: settings.receive_name.clone(),
            capture_error: None,
            active_key: None,
            preview_key: None,
            save_error: false,
            notice: String::new(),
            appearance: None,
            backend,
            settings,
            settings_dirty: false,
            last_save_attempt: std::time::Instant::now(),
            tray,
            quit_requested: false,
            teardown_done: false,
            page: Page::Main,
            art_tex: None,
            fallback_tex: None,
            device_tex: Vec::new(),
            art_fp: String::new(),
            capture_list: Vec::new(),
            capture_list_at: None,
            audio_apps: Vec::new(),
            audio_apps_at: None,
            audio_apps_error: None,
            capture_list_rx: None,
            audio_apps_rx: None,
            first_frame_logged: false,
        }
    }

    fn commit_name(&mut self) {
        let name = self.receiver_name.trim();
        self.settings.receive_name = if name.is_empty() {
            "HomeCast".into()
        } else {
            name.to_owned()
        };
        self.receiver_name.clone_from(&self.settings.receive_name);
        self.mark_dirty();
    }

    fn source_label(&self) -> String {
        self.settings
            .capture_application
            .as_deref()
            .map(application_name)
            .unwrap_or_else(|| {
                if self.settings.capture_device.is_empty() {
                    "System audio".to_owned()
                } else {
                    format!("System audio · {}", self.settings.capture_device)
                }
            })
    }

    // Before connecting, show and edit the selected room's levels without
    // making it the automatic destination. A live cast always owns the controls.
    fn preview_room(&mut self, snap: &UiSnapshot) {
        let pending = matches!(snap.status, AppStatus::Disconnected | AppStatus::Error)
            .then(|| snap.selected.and_then(|i| snap.devices.get(i)))
            .flatten();
        let next = pending.map(|d| d.key());
        if next == self.preview_key {
            return;
        }
        self.preview_key = next;
        if let Some(pref) = self
            .preview_key
            .as_ref()
            .and_then(|key| self.settings.speakers.get(key))
        {
            if let Some(db) = pref.volume_db {
                self.settings.volume_db = db;
            }
            if let Some(latency) = pref.latency {
                self.settings.latency_profile = latency;
            }
        }
    }

    fn save_room_controls(&mut self, snap: &UiSnapshot) {
        let row = if snap.status == AppStatus::Connected {
            snap.target.as_ref()
        } else if matches!(snap.status, AppStatus::Disconnected | AppStatus::Error) {
            snap.selected.and_then(|i| snap.devices.get(i))
        } else {
            None
        };
        if let Some(d) = row {
            let p = self.settings.speakers.entry(d.key()).or_default();
            p.name.clone_from(&d.name);
            p.volume_db = Some(self.settings.volume_db);
            p.latency = Some(self.settings.latency_profile);
            self.backend
                .send(Command::SpeakerPreferences(self.settings.speakers.clone()));
            self.mark_dirty();
        }
    }

    fn sync_room(&mut self, snap: &UiSnapshot) {
        self.preview_room(snap);
        if snap.status != AppStatus::Connected {
            self.active_key = None;
            return;
        }
        let Some(row) = &snap.target else {
            return;
        };
        let key = row.key();
        if self.active_key.as_ref() != Some(&key)
            || (self.settings.last_device_ip.is_some()
                && self.settings.last_device_ip.as_ref() != Some(&row.ip_display))
        {
            self.settings.last_device_name = Some(row.name.clone());
            self.settings.last_device_host = Some(row.host.clone());
            self.settings.last_device_ip = Some(row.ip_display.clone());
            self.settings.last_device_port = Some(row.port);
            self.settings.volume_db = snap.volume_db;
            self.settings.latency_profile = snap.latency;
            self.active_key = Some(key.clone());
            self.mark_dirty();
        }
        let speaker = self.settings.speakers.entry(key).or_default();
        if speaker.volume_db != Some(self.settings.volume_db)
            || speaker.latency != Some(self.settings.latency_profile)
            || speaker.name != row.name
        {
            speaker.name.clone_from(&row.name);
            speaker.volume_db = Some(self.settings.volume_db);
            speaker.latency = Some(self.settings.latency_profile);
            self.mark_dirty();
        }
    }

    fn mark_dirty(&mut self) {
        self.settings_dirty = true;
    }

    fn flush_now(&mut self) {
        if self.settings_dirty {
            self.save_error = self.settings.save().is_err();
            self.settings_dirty = self.save_error;
        }
    }

    fn flush_settings_if_needed(&mut self) {
        if !self.settings_dirty {
            return;
        }
        if self.last_save_attempt.elapsed().as_millis() < 400 {
            return;
        }
        self.last_save_attempt = std::time::Instant::now();
        if let Err(e) = self.settings.save() {
            self.save_error = true;
            tracing::warn!("Failed to save settings: {e}");
        } else {
            self.save_error = false;
            self.settings_dirty = false;
        }
    }

    fn sync_art_texture(&mut self, ctx: &egui::Context, snap: &UiSnapshot) {
        if self.fallback_tex.is_none() {
            if let Ok(icon) = image::load_from_memory(include_bytes!("../assets/default-art.jpg")) {
                let rgba = icon.to_rgba8();
                self.fallback_tex = Some(ctx.load_texture(
                    "default_art",
                    ColorImage::from_rgba_unmultiplied(
                        [rgba.width() as usize, rgba.height() as usize],
                        rgba.as_raw(),
                    ),
                    TextureOptions::LINEAR,
                ));
            }
        }
        if self.device_tex.is_empty() {
            for (name, bytes) in [
                (
                    "device_homepod",
                    include_bytes!("../assets/device-homepod.png").as_slice(),
                ),
                (
                    "device_apple_tv",
                    include_bytes!("../assets/device-apple-tv.png").as_slice(),
                ),
                (
                    "device_speaker",
                    include_bytes!("../assets/device-speaker.png").as_slice(),
                ),
            ] {
                let rgba = image::load_from_memory(bytes)
                    .expect("embedded device picture")
                    .to_rgba8();
                self.device_tex.push(ctx.load_texture(
                    name,
                    ColorImage::from_rgba_unmultiplied(
                        [rgba.width() as usize, rgba.height() as usize],
                        rgba.as_raw(),
                    ),
                    TextureOptions::LINEAR,
                ));
            }
        }
        let fp = match (&snap.now_playing_title, &snap.now_playing_art) {
            (Some(t), Some(a)) => format!("{}:{}", t, a.len()),
            (Some(t), None) => format!("{t}:0"),
            _ => String::new(),
        };
        if fp == self.art_fp {
            return;
        }
        self.art_fp = fp;
        if let Some(bytes) = snap.now_playing_art.as_ref() {
            if let Ok(dyn_img) = image::load_from_memory(bytes) {
                let rgba = dyn_img.to_rgba8();
                let size = [rgba.width() as usize, rgba.height() as usize];
                let color = ColorImage::from_rgba_unmultiplied(size, rgba.as_raw());
                self.art_tex = Some(ctx.load_texture("now_playing_art", color, TextureOptions::LINEAR));
                return;
            }
        }
        self.art_tex = None;
    }

    fn uses_split(&self, width: f32) -> bool {
        self.settings.player_layout == PlayerLayout::Split && width >= 620.0
    }

    fn ui_main(&mut self, ui: &mut egui::Ui, snap: &UiSnapshot) {
        self.ui_receive(ui, snap);
        if self.uses_split(ui.available_width()) {
            let width = ui.available_width();
            let height = ui.available_height();
            let player_width = (width - 16.0) * 0.45;
            ui.spacing_mut().item_spacing.x = 16.0;
            ui.horizontal_top(|ui| {
                ui.allocate_ui_with_layout(
                    Vec2::new(player_width, height),
                    egui::Layout::top_down(egui::Align::Min),
                    |ui| {
                        if theme::player_with_settings(ui, |ui| {
                            ui.set_min_width(player_width - 26.0);
                            ui.set_min_height(height - 34.0);
                            self.ui_player(ui, snap, false);
                        }) {
                            self.page = Page::Settings;
                        }
                    },
                );
                ui.allocate_ui_with_layout(
                    Vec2::new(width - player_width - 16.0, height),
                    egui::Layout::top_down(egui::Align::Min),
                    |ui| {
                        let panel_width = ui.available_width();
                        theme::player_panel().show(ui, |ui| {
                            ui.set_min_width(panel_width - 26.0);
                            ui.set_min_height(height - 34.0);
                            self.ui_speakers(ui, snap, height - 26.0);
                        });
                    },
                );
            });
        } else {
            let width = ui.available_width();
            if theme::player_with_settings(ui, |ui| {
                ui.set_min_width(width - 26.0);
                self.ui_player(ui, snap, true);
            }) {
                self.page = Page::Settings;
            }
            ui.add_space(12.0);
            let remaining = ui.available_height();
            theme::player_panel().show(ui, |ui| {
                ui.set_min_width(width - 26.0);
                self.ui_speakers(ui, snap, (remaining - 34.0).max(32.0));
            });
        }
    }

    fn ui_player(&mut self, ui: &mut egui::Ui, snap: &UiSnapshot, compact: bool) {
        let connected = snap.status == AppStatus::Connected;
        ui.spacing_mut().item_spacing.y = 4.0;
        let roomy = ui.available_height() >= 500.0;
        let stacked = !compact || roomy;
        // The notch reserves its own top-right space, leaving the art centered.
        ui.add_space(if stacked { 16.0 } else { 24.0 });
        if stacked {
            let art_size = if compact {
                (ui.available_height() - 490.0).clamp(112.0, 208.0)
            } else {
                (ui.available_height() - 270.0)
                    .clamp(80.0, 256.0)
                    .min(ui.available_width() - 40.0)
            };
            if !compact {
                ui.add_space(((ui.available_height() - art_size - 240.0) * 0.5).max(0.0));
            }
            ui.vertical_centered(|ui| {
                self.ui_art(ui, art_size);
                ui.add_space(8.0);
                self.ui_track_info(ui, snap, connected);
            });
        } else {
            ui.horizontal_top(|ui| {
                self.ui_art(ui, 64.0);
                ui.add_space(8.0);
                ui.vertical(|ui| self.ui_track_info(ui, snap, connected));
            });
        }
        ui.add_space(12.0);
        let inset = (ui.available_width() - 152.0).max(0.0) * 0.5;
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 16.0;
            ui.add_space(inset);
            for (label, icon, primary, command) in [
                (
                    "Previous",
                    theme::ControlIcon::Previous,
                    false,
                    crate::media::MediaCommand::Previous,
                ),
                (
                    if snap.media_playing { "Pause" } else { "Play" },
                    if snap.media_playing {
                        theme::ControlIcon::Pause
                    } else {
                        theme::ControlIcon::Play
                    },
                    true,
                    if snap.media_playing {
                        crate::media::MediaCommand::Pause
                    } else {
                        crate::media::MediaCommand::Play
                    },
                ),
                (
                    "Next",
                    theme::ControlIcon::Next,
                    false,
                    crate::media::MediaCommand::Next,
                ),
            ] {
                let enabled = media_command_available(snap, command);
                let response = ui
                    .add_enabled_ui(enabled, |ui| theme::control_button(ui, icon, primary, false, label))
                    .inner;
                let response = if enabled {
                    response
                } else {
                    response.on_disabled_hover_text(if !connected {
                        "Connect a speaker to use playback controls."
                    } else {
                        "This control isn't available. Use your media app on the PC."
                    })
                };
                if response.clicked() {
                    self.backend.send(Command::MediaControl(command));
                }
            }
        });
        ui.add_space(8.0);
        self.ui_volume(ui);
        if self.settings.developer_mode && connected {
            ui.add_space(8.0);
            ui.add(
                egui::Label::new(theme::caption(format!(
                    "{:.0} pkt/s · total {} · underruns {} · ctrl_udp {} · delay {} ms",
                    snap.packets_per_sec, snap.packets, snap.underruns, snap.control_pkts, snap.render_delay_ms
                )))
                .truncate(),
            )
            .on_hover_text(snap.connect_path.as_deref().unwrap_or(""));
        }
    }

    fn ui_volume(&mut self, ui: &mut egui::Ui) {
        ui.allocate_ui_with_layout(
            egui::vec2(ui.available_width(), 32.0),
            egui::Layout::left_to_right(egui::Align::Center),
            |ui| {
                ui.spacing_mut().item_spacing.x = 10.0;
                ui.spacing_mut().item_spacing.x = 8.0;
                let (speaker_rect, label) = ui.allocate_exact_size(egui::vec2(24.0, 32.0), Sense::hover());
                theme::paint_volume_speaker(ui.painter(), speaker_rect.center());
                let label = label.on_hover_text("Volume · Scroll to adjust");
                ui.spacing_mut().slider_width = (ui.available_width() - 90.0).max(48.0);
                let mut percent = volume_percent(self.settings.volume_db);
                let before = percent;
                let slider = theme::volume_slider(ui, &mut percent, ui.spacing().slider_width)
                    .on_hover_text("Scroll to adjust volume. Hold Shift for finer adjustment.");
                let mute = theme::mute_button(ui, self.settings.muted);
                let shown = if self.settings.muted { 0.0 } else { percent };
                let value = ui.add_sized(
                    [42.0, 32.0],
                    egui::Label::new(theme::callout(format!("{shown:.0}%"))).wrap_mode(egui::TextWrapMode::Extend),
                );
                let volume_rect = label.rect.union(slider.rect).union(value.rect);
                let wheel = volume_wheel_delta(ui, volume_rect);
                percent = (percent + wheel).clamp(0.0, 100.0);
                if (percent - before).abs() > 0.0001 {
                    let db = volume_db(percent);
                    self.settings.volume_db = db;
                    self.backend.send(Command::SetVolumeDb(db));
                    if self.settings.muted {
                        self.settings.muted = false;
                        self.backend.send(Command::SetMuted(false));
                    }
                    self.mark_dirty();
                }
                if mute.clicked() {
                    self.settings.muted = !self.settings.muted;
                    self.mark_dirty();
                    self.backend.send(Command::SetMuted(self.settings.muted));
                }
            },
        );
    }

    fn ui_art(&self, ui: &mut egui::Ui, size: f32) {
        if let Some(tex) = &self.art_tex {
            theme::paint_art_texture(ui, tex, size);
        } else if let Some(tex) = &self.fallback_tex {
            theme::paint_art_texture(ui, tex, size);
        } else {
            theme::paint_art_placeholder(ui, size);
        }
    }

    fn ui_track_info(&self, ui: &mut egui::Ui, snap: &UiSnapshot, _connected: bool) {
        let (caption, title, subtitle) = player_copy(snap);
        if !caption.is_empty() {
            ui.label(theme::caption(caption));
        }
        theme::track_title(ui, &title);
        let subtitle = if snap.status == AppStatus::Connected && snap.now_playing_title.is_none() {
            self.settings
                .capture_application
                .as_ref()
                .map(|path| format!("Play audio in {}.", application_name(path)))
                .unwrap_or(subtitle)
        } else if snap.status == AppStatus::Disconnected && snap.selected.is_some() {
            self.settings
                .capture_application
                .as_ref()
                .map(|path| format!("{} · One app", application_name(path)))
                .unwrap_or_else(|| "System audio from this PC".into())
        } else {
            subtitle
        };
        if !subtitle.is_empty() {
            let tooltip = if self.settings.developer_mode && snap.status == AppStatus::Error {
                format!("{} — {}", snap.error_code.dev_label(), snap.error_detail)
            } else {
                subtitle.clone()
            };
            ui.add(egui::Label::new(theme::callout(&subtitle)).truncate())
                .on_hover_text(tooltip);
        }
    }

    fn ui_receive(&mut self, ui: &mut egui::Ui, snap: &UiSnapshot) {
        if !snap.receive_running && !self.settings.receive_enabled {
            return;
        }
        let label = if snap.receive_session_active {
            "Receiving"
        } else if snap.receive_hap_paired {
            "Paired"
        } else if snap.receive_advertising {
            "Advertising"
        } else {
            "Receiver"
        };
        let name = if snap.receive_name.is_empty() {
            &self.settings.receive_name
        } else {
            &snap.receive_name
        };
        let details = format!(
            "RAOP :{} · AirPlay :{} · RTP {} · PIN {}\n{}\nClient {}",
            snap.receive_port,
            snap.receive_airplay_port,
            snap.receive_rtp_packets,
            snap.receive_setup_pin,
            snap.receive_last_event,
            snap.receive_last_client.as_deref().unwrap_or("—")
        );
        ui.add(egui::Label::new(theme::callout(format!("{label} · {name}"))).truncate())
            .on_hover_text(details);
        ui.add_space(8.0);
    }

    fn speaker_preferences(&mut self, ui: &mut egui::Ui, snap: &UiSnapshot) {
        ui.add_space(6.0);
        ui.label(theme::caption(
            "Favorites appear first. HomeCast remembers each speaker's volume and latency. Names stay on this PC.",
        ));
        let mut rooms: Vec<_> = snap.devices.iter().map(|d| (d.key(), d.name.clone(), true)).collect();
        for (key, pref) in &self.settings.speakers {
            if !rooms.iter().any(|(k, _, _)| k == key) {
                rooms.push((key.clone(), pref.name.clone(), false));
            }
        }
        if rooms.is_empty() {
            ui.label("No speakers yet.");
        }
        for (key, name, online) in rooms {
            let mut pref = self.settings.speakers.get(&key).cloned().unwrap_or_default();
            let mut changed = false;
            ui.add_space(8.0);
            ui.push_id(&key, |ui| {
                ui.spacing_mut().item_spacing.y = 6.0;
                ui.horizontal(|ui| {
                    changed |= ui.checkbox(&mut pref.favorite, "Favorite").changed();
                    let title = if online {
                        name.clone()
                    } else {
                        format!("{name} · offline")
                    };
                    ui.add(egui::Label::new(title).truncate());
                });
                changed |= ui
                    .add(
                        egui::TextEdit::singleline(&mut pref.alias)
                            .char_limit(40)
                            .desired_width(f32::INFINITY)
                            .hint_text("Custom name (optional)"),
                    )
                    .changed();
                if let (Some(volume), Some(latency)) = (pref.volume_db, pref.latency) {
                    ui.label(theme::caption(format!(
                        "{:.0}% volume · {} latency",
                        volume_percent(volume),
                        latency.label()
                    )));
                }
                if self.settings.speakers.contains_key(&key)
                    && ui
                        .small_button("Reset speaker")
                        .on_hover_text("Remove favorite and custom name. Restore default volume and latency.")
                        .clicked()
                {
                    pref = Default::default();
                    if self.active_key.as_ref() == Some(&key) || self.preview_key.as_ref() == Some(&key) {
                        self.settings.volume_db = Settings::default().volume_db;
                        self.settings.latency_profile = LatencyProfile::Normal;
                        pref.volume_db = Some(self.settings.volume_db);
                        pref.latency = Some(self.settings.latency_profile);
                        self.backend.send(Command::SetVolumeDb(self.settings.volume_db));
                        self.backend.send(Command::SetLatency(LatencyProfile::Normal));
                    }
                    changed = true;
                }
            });
            if changed {
                pref.name = name;
                if pref.alias.is_empty() && !pref.favorite && pref.volume_db.is_none() {
                    self.settings.speakers.remove(&key);
                } else {
                    self.settings.speakers.insert(key, pref);
                }
                self.mark_dirty();
                self.backend
                    .send(Command::SpeakerPreferences(self.settings.speakers.clone()));
            }
        }
    }

    fn room_order(&self, snap: &UiSnapshot) -> Vec<usize> {
        let mut order: Vec<_> = (0..snap.devices.len()).collect();
        order.sort_by_key(|&i| {
            !self
                .settings
                .speakers
                .get(&snap.devices[i].key())
                .is_some_and(|p| p.favorite)
        });
        order
    }

    fn ui_speakers(&mut self, ui: &mut egui::Ui, snap: &UiSnapshot, max_height: f32) {
        let connected = snap.status == AppStatus::Connected;
        // ── Speakers ─────────────────────────────────────────────────────
        ui.horizontal(|ui| {
            ui.label(egui::RichText::new("Speakers").size(16.0).strong().color(label()));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui
                    .add_enabled_ui(!snap.scanning, |ui| {
                        theme::control_button(ui, theme::ControlIcon::Refresh, false, true, "Refresh speakers")
                    })
                    .inner
                    .clicked()
                {
                    self.backend.send(Command::Discover);
                }
                if snap.scanning {
                    ui.spinner();
                }
            });
        });
        ui.add_space(8.0);

        egui::Frame::NONE.show(ui, |ui| {
            egui::ScrollArea::vertical()
                .id_salt("speaker_list")
                .max_height(max_height.min(ui.available_height()).max(16.0))
                .min_scrolled_height(16.0)
                .auto_shrink([false, true])
                .show(ui, |ui| {
                    if snap.devices.is_empty() {
                        ui.vertical_centered(|ui| {
                            ui.add_space(20.0);
                            if snap.status == AppStatus::Discovering {
                                ui.spinner();
                                ui.add_space(8.0);
                                ui.label(theme::callout("Looking for speakers…"));
                            } else {
                                ui.label(theme::callout("No speakers found"));
                                ui.label(theme::caption("Turn on your speaker and use the same Wi-Fi as this PC."));
                                ui.add_space(6.0);
                                ui.label(theme::caption("For a HomePod or Apple TV, allow AirPlay access in its settings. Guest Wi-Fi or a VPN can hide speakers."));
                                ui.add_space(10.0);
                                if theme::player_button(ui, "Search again", 140.0, false).clicked() {
                                    self.backend.send(Command::Discover);
                                }
                            }
                            ui.add_space(12.0);
                        });
                    } else {
                        let order = self.room_order(snap);
                        let mut scroll_to = None;
                        if !ui.ctx().wants_keyboard_input() {
                            let dir = ui.input_mut(|input| {
                                if input.consume_key(egui::Modifiers::NONE, egui::Key::ArrowDown) { 1 }
                                else if input.consume_key(egui::Modifiers::NONE, egui::Key::ArrowUp) { -1 }
                                else { 0 }
                            });
                            if dir != 0 {
                                let pos = order.iter().position(|i| Some(*i) == snap.selected);
                                let next = pos.map_or(0, |p| p.saturating_add_signed(dir).min(order.len()-1));
                                scroll_to = Some(order[next]);
                                self.backend.send(Command::Select(snap.devices[order[next]].key()));
                            } else if ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Enter)) {
                                if let Some(d) = snap.selected.and_then(|i| snap.devices.get(i)) {
                                    if !matches!(snap.status, AppStatus::Connecting | AppStatus::Discovering) && snap.target.as_ref().is_none_or(|t| !connected || t.key() != d.key()) {
                                        self.backend.send(Command::Connect(d.key()));
                                    }
                                }
                            }
                        }
                        for i in order {
                            let dev = &snap.devices[i];
                            let selected = snap.selected == Some(i);
                            let is_live = connected
                                && snap.connected_ip.as_deref() == Some(dev.ip_display.as_str())
                                && snap.connected_port == Some(dev.port);

                            let row_h = if ui.available_width() < 400.0 { 64.0 } else { 88.0 };
                            let (rect, resp) = ui.allocate_exact_size(
                                Vec2::new(ui.available_width(), row_h),
                                Sense::click(),
                            );
                            if scroll_to == Some(i) { resp.scroll_to_me(None); }
                            resp.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Button, true, &dev.name));
                            if resp.clicked() {
                                self.backend.send(Command::Select(dev.key()));
                            }
                            if resp.double_clicked() && !is_live {
                                self.backend.send(Command::Select(dev.key()));
                                self.backend.send(Command::Connect(dev.key()));
                            }

                            let bg = if selected {
                                theme::selected()
                            } else if resp.hovered() {
                                theme::surface_elevated()
                            } else {
                                theme::surface()
                            };
                            ui.painter().rect_filled(
                                rect,
                                egui::CornerRadius::same(theme::RADIUS_ROW as u8),
                                bg,
                            );

                            ui.painter().rect_stroke(
                                rect,
                                egui::CornerRadius::same(12),
                                egui::Stroke::new(
                                    if resp.has_focus() { 2.5 } else { 1.0 },
                                    if resp.has_focus() { label() } else if selected { accent() } else { theme::separator() },
                                ),
                                egui::StrokeKind::Inside,
                            );

                            let picture_rect = egui::Rect::from_center_size(egui::pos2(rect.left()+30.0,rect.center().y), Vec2::splat(48.0));
                            let kind = dev.kind_label.to_ascii_lowercase();
                            let name_key = dev.name.to_ascii_lowercase().replace('_', " ");
                            let picture = if kind.contains("homepod") { Some(0) }
                                else if kind.contains("apple") || name_key.contains("apple tv") { Some(1) }
                                else if kind.contains("tv") || name_key.contains("tv") { None }
                                else { Some(2) };
                            if let Some(texture) = picture.and_then(|i| self.device_tex.get(i)) {
                                egui::Image::new(texture).fit_to_exact_size(picture_rect.size()).paint_at(ui,picture_rect);
                            } else {
                                theme::paint_tv_picture(ui.painter(),picture_rect);
                            }

                            let display_name = self.settings.display_name(&dev.key(), &dev.name);
                            // Name
                            let name = if self.settings.developer_mode {
                                format!("{}  ·  {}:{}", display_name, dev.ip_display, dev.port)
                            } else {
                                display_name.to_owned()
                            };
                            let trailing = if is_live { 116.0 } else { 28.0 };
                            let mut name_job = egui::text::LayoutJob::simple(name, egui::FontId::proportional(15.0), theme::label(), (rect.width() - 62.0 - trailing).max(30.0));
                            name_job.wrap.max_rows = 1;
                            let name_g = ui.painter().layout_job(name_job);
                            let text_rect = egui::Rect::from_min_max(
                                egui::pos2(rect.left() + 62.0, rect.top()),
                                egui::pos2(rect.right() - trailing, rect.bottom()),
                            );
                            let text_painter = ui
                                .painter()
                                .with_clip_rect(text_rect.intersect(ui.clip_rect()));
                            resp.on_hover_text(format!("{} · {}", dev.name, dev.kind_label));
                            text_painter.galley(
                                egui::pos2(
                                    rect.left() + 62.0,
                                    rect.center().y - name_g.size().y * 0.5 - 7.0,
                                ),
                                name_g,
                                theme::label(),
                            );
                            let sub = if self.settings.developer_mode {
                                format!(
                                    "{} · {} · {}",
                                    dev.kind_label,
                                    dev.path_hint,
                                    dev.model.as_deref().unwrap_or("—")
                                )
                            } else {
                                format!("{} · AirPlay", dev.kind_label)
                            };
                            let sub_g = ui.painter().layout_no_wrap(
                                sub,
                                egui::FontId::proportional(12.0),
                                secondary(),
                            );
                            text_painter.galley(
                                egui::pos2(rect.left() + 62.0, rect.center().y + 4.0),
                                sub_g,
                                secondary(),
                            );

                            // Trailing
                            if is_live {
                                let badge = egui::Rect::from_center_size(egui::pos2(rect.right() - 65.0, rect.center().y), Vec2::new(86.0, 24.0));
                                ui.painter().rect_filled(badge, egui::CornerRadius::same(12), theme::bg());
                                ui.painter().circle_filled(egui::pos2(badge.left()+10.0,badge.center().y),3.0,success());
                                let text = ui.painter().layout_no_wrap("Connected".into(),egui::FontId::proportional(10.5),label());
                                ui.painter().galley(egui::pos2(badge.left()+18.0,badge.center().y-text.size().y*0.5),text,label());
                            }
                            if self.settings.speakers.get(&dev.key()).is_some_and(|p| p.favorite) {
                                let center = egui::pos2(rect.right()-15.0,rect.center().y);
                                let points = (0..10).map(|i| {
                                    let angle = i as f32 * std::f32::consts::PI / 5.0 - std::f32::consts::FRAC_PI_2;
                                    center + Vec2::angled(angle) * if i % 2 == 0 { 8.0 } else { 3.8 }
                                }).collect();
                                ui.painter().add(egui::Shape::closed_line(points, egui::Stroke::new(1.5, accent())));
                            }
                        }
                    }
                });
        });
    }

    fn ui_footer(&mut self, ui: &mut egui::Ui, snap: &UiSnapshot) {
        let line = ui.available_rect_before_wrap();
        ui.painter().hline(
            line.x_range(),
            ui.cursor().top() - theme::MARGIN,
            egui::Stroke::new(1.0, theme::separator()),
        );
        if snap.status == AppStatus::Connected {
            if let Some(room) = &snap.connected_name {
                let name = snap
                    .target
                    .as_ref()
                    .map(|r| self.settings.display_name(&r.key(), room))
                    .unwrap_or(room);
                let line = format!("Casting to {name} · {}", self.source_label());
                ui.add(egui::Label::new(theme::callout(&line)).truncate())
                    .on_hover_text(line);
            }
        }
        self.ui_connection_actions(ui, snap);
    }

    fn ui_connection_actions(&mut self, ui: &mut egui::Ui, snap: &UiSnapshot) {
        let connected = snap.status == AppStatus::Connected;
        let selected_is_live = snap.selected.and_then(|i| snap.devices.get(i)).is_some_and(|d| {
            connected
                && snap.connected_ip.as_deref() == Some(d.ip_display.as_str())
                && snap.connected_port == Some(d.port)
        });
        let can_connect = snap.selected.and_then(|index| snap.devices.get(index)).is_some()
            && !self
                .settings
                .capture_application
                .as_ref()
                .is_some_and(|path| path.is_empty())
            && !matches!(snap.status, AppStatus::Connecting | AppStatus::Discovering)
            && !selected_is_live;
        let width = ui.available_width();
        if connected && (selected_is_live || snap.selected.is_none()) {
            if theme::player_button(ui, "Stop casting", width, false).clicked() {
                self.backend.send(Command::Disconnect);
            }
        } else if connected {
            ui.horizontal(|ui| {
                let button_width = (width - ui.spacing().item_spacing.x) * 0.5;
                if ui
                    .add_enabled_ui(can_connect, |ui| {
                        let name = snap
                            .selected
                            .and_then(|i| snap.devices.get(i))
                            .map(|d| self.settings.display_name(&d.key(), &d.name))
                            .unwrap_or("speaker");
                        theme::player_button(ui, &format!("Switch to {}", truncate(name, 12)), button_width, true)
                    })
                    .inner
                    .clicked()
                {
                    if let Some(d) = snap.selected.and_then(|i| snap.devices.get(i)) {
                        self.backend.send(Command::Connect(d.key()));
                    }
                }
                if theme::player_button(ui, "Stop casting", button_width, false).clicked() {
                    self.backend.send(Command::Disconnect);
                }
            });
        } else {
            let label = if snap.status == AppStatus::Connecting {
                "Connecting…"
            } else {
                if snap.devices.is_empty() {
                    "Find a speaker first"
                } else if snap.selected.is_none() {
                    "Select a speaker first"
                } else if self
                    .settings
                    .capture_application
                    .as_ref()
                    .is_some_and(|path| path.is_empty())
                {
                    "Choose an app in Settings"
                } else {
                    "Connect to speaker"
                }
            };
            if ui
                .add_enabled_ui(can_connect, |ui| theme::player_button(ui, label, width, true))
                .inner
                .clicked()
            {
                if let Some(d) = snap.selected.and_then(|i| snap.devices.get(i)) {
                    self.backend.send(Command::Connect(d.key()));
                }
            }
        }
    }

    fn close_settings(&mut self) {
        self.page = Page::Main;
        self.draft = CaptureDraft::current(&self.settings);
        self.capture_error = None;
        self.receiver_name.clone_from(&self.settings.receive_name);
    }

    fn ui_settings(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, snap: &UiSnapshot) {
        ui.horizontal(|ui| {
            if theme::control_button(ui, theme::ControlIcon::Back, false, true, "Back to player").clicked() {
                self.close_settings();
            }
            ui.add_space(8.0);
            ui.label(theme::large_title("Settings"));
            if self.save_error {
                ui.label("Cannot save changes. Retrying…");
            }
        });
        ui.add_space(16.0);

        egui::ScrollArea::vertical().show(ui, |ui| {
            theme::settings_group(ui, "Layout", |ui| {
                ui.add_space(8.0);
                let selected = if self.settings.player_layout == PlayerLayout::Compact { 0 } else { 1 };
                if let Some(index) = theme::segmented(ui, "player_layout", &["Compact player", "Split view"], selected) {
                    let layout = if index == 0 { PlayerLayout::Compact } else { PlayerLayout::Split };
                    if layout != self.settings.player_layout {
                        self.settings.player_layout = layout;
                        self.mark_dirty();
                        ctx.send_viewport_cmd(ViewportCommand::InnerSize(layout.window_size().into()));
                    }
                }
                ui.add_space(8.0);
                ui.label(theme::caption("Split view places speakers beside the player when the window is wide enough."));
                if self.settings.player_layout != PlayerLayout::Compact && ui.small_button("Reset layout").clicked() {
                    self.settings.player_layout = PlayerLayout::Compact;
                    self.mark_dirty();
                    ctx.send_viewport_cmd(ViewportCommand::InnerSize(PlayerLayout::Compact.window_size().into()));
                }
                ui.add_space(8.0);
            });
            theme::settings_group(ui, "Speakers", |ui| self.speaker_preferences(ui, snap));
            theme::settings_group(ui, "Capture", |ui| {
                ui.add_space(8.0);
                let source_index = usize::from(self.draft.app.is_some());
                let supported = airplay_windows_capture::process_capture_supported();
                if let Some(index) = theme::segmented_available(ui, "audio_source", &["System audio", "One app"], source_index, |i| i == 0 || supported) {
                    if index == 0 { self.draft.app = None; self.draft.pid = None; }
                    else if supported && self.draft.app.is_none() { self.draft.app = Some(String::new()); }
                }
                ui.add_space(10.0);
                if self.draft.app.is_some() {
                    ui.label(theme::body("Audio app"));
                    if let Some(result) = take_listing(&mut self.audio_apps_rx) {
                        match result {
                            Ok(apps) => { self.audio_apps = apps; self.audio_apps_error = None; },
                            Err(error) => { self.audio_apps.clear(); self.audio_apps_error = Some(error); },
                        }
                    }
                    let stale = self.audio_apps_at.is_none_or(|at| at.elapsed() > std::time::Duration::from_secs(4));
                    if stale && self.audio_apps_rx.is_none() {
                        self.audio_apps_rx = Some(spawn_listing(ui.ctx(), || {
                            airplay_windows_capture::enumerate_audio_applications().map_err(|e| e.to_string())
                        }));
                        self.audio_apps_at = Some(std::time::Instant::now());
                    }
                    // Until the first list arrives, don't claim the saved app is missing.
                    let first_load = self.audio_apps_rx.is_some() && self.audio_apps.is_empty() && self.audio_apps_error.is_none();
                    let mut selected = self.draft.app.clone().unwrap_or_default();
                    let available = first_load || self.audio_apps.iter().any(|app| app.executable == selected && self.draft.pid.is_none_or(|pid| pid == app.process_id));
                    let label = if selected.is_empty() { "Choose an app".into() }
                        else if available { application_name(&selected) }
                        else { format!("{} · not available", application_name(&selected)) };
                    egui::ComboBox::from_id_salt("capture_application")
                        .selected_text(truncate(&label, 38)).width(ui.available_width())
                        .show_ui(ui, |ui| {
                            for app in &self.audio_apps {
                                let multiple = self.audio_apps.iter().filter(|other| other.executable == app.executable).count() > 1;
                                let name = if multiple { format!("{} · {}", app.name, app.process_id) } else { app.name.clone() };
                                let selected_row = selected == app.executable && self.draft.pid.is_none_or(|pid| pid == app.process_id);
                                if ui.selectable_label(selected_row, name).on_hover_text(&app.executable).clicked() {
                                    selected = app.executable.clone();
                                    self.draft.pid = Some(app.process_id);
                                }
                            }
                        });
                    self.draft.app = Some(selected);
                    ui.add_space(6.0);
                    if first_load {
                        ui.label(theme::caption("Looking for audio apps…"));
                    } else if self.audio_apps.is_empty() {
                        ui.label(theme::caption(if self.audio_apps_error.is_some() {
                            "Couldn't read audio apps. Try refreshing the list."
                        } else { "Open your music app or browser and play audio briefly so it appears here." }));
                    } else if !available && !label.starts_with("Choose") {
                        ui.label(theme::caption("Open this app and refresh, or choose another audio app."));
                    }
                    if ui.button("Refresh apps").clicked() { self.audio_apps_at = None; }
                    ui.add_space(6.0);
                    ui.label(theme::caption("Only this app's audio is cast. System alerts and other apps stay on the PC. A browser includes all of its tabs."));
                    ui.label(theme::caption("The app also keeps playing on the PC. Closing it stops capture; HomeCast won't switch to system audio."));
                } else {
                ui.label(theme::body("What you hear"));
                ui.add_space(6.0);
                let stale = self
                    .capture_list_at
                    .is_none_or(|t| t.elapsed() > std::time::Duration::from_secs(4));
                if let Some(list) = take_listing(&mut self.capture_list_rx) {
                    self.capture_list = list;
                }
                if stale && self.capture_list_rx.is_none() {
                    self.capture_list_rx = Some(spawn_listing(ui.ctx(), || {
                        airplay_windows_capture::enumerate_loopback_devices().unwrap_or_default()
                    }));
                    self.capture_list_at = Some(std::time::Instant::now());
                }
                let devices = self.capture_list.clone();
                let mut sel = self.draft.device.clone();
                let label = if sel.trim().is_empty() {
                    "Follow Windows default".to_string()
                } else {
                    sel.clone()
                };
                egui::ComboBox::from_id_salt("capture_device")
                    .selected_text(truncate(&label, 42))
                    .width(ui.available_width().max(180.0))
                    .show_ui(ui, |ui| {
                        if ui
                            .selectable_label(sel.is_empty(), "Follow Windows default")
                            .clicked()
                        {
                            sel.clear();
                        }
                        for d in &devices {
                            let mut name = format!("Always use {}", d.name);
                            if d.is_default {
                                name.push_str("  · default");
                            }
                            if d.is_virtual_cable {
                                name.push_str("  · cable");
                            }
                            if ui.selectable_label(sel == d.name, name).clicked() {
                                sel = d.name.clone();
                            }
                        }
                    });
                self.draft.device = sel;
                ui.add_space(6.0);
                ui.label(theme::caption(
                    "Cast everything playing through this output, including system sounds. Audio also keeps playing on the PC.",
                ));
                if !supported { ui.label(theme::caption("One-app capture needs Windows 11 or Windows build 20348 or later.")); }
                }
                let current = CaptureDraft::current(&self.settings);
                if self.draft != current {
                    ui.label(theme::caption(format!("Current source: {}", self.source_label())));
                    ui.horizontal(|ui| {
                        let valid = self.draft.app.as_ref().is_none_or(|a| !a.is_empty() && self.audio_apps.iter().any(|item| &item.executable == a && Some(item.process_id) == self.draft.pid));
                        if ui.add_enabled(valid, egui::Button::new("Switch source")).clicked() {
                            match self.draft.commit(&mut self.settings) {
                                Ok(()) => {
                                    self.mark_dirty();
                                    self.backend.send(Command::ApplySettings(self.settings.clone()));
                                    self.capture_error = None;
                                }
                                Err(_) => self.capture_error = Some("App unavailable. Refresh apps and try again.".into()),
                            }
                        }
                        if ui.button("Cancel").clicked() { self.draft = current; self.capture_error = None; }
                    });
                    if let Some(error) = &self.capture_error { ui.label(error); }
                }
                if self.draft != CaptureDraft::current(&Settings::default()) && ui.small_button("Reset to system default").clicked() {
                    self.draft = CaptureDraft::current(&Settings::default());
                }
                ui.add_space(8.0);
            });

            theme::settings_group(ui, "Playback", |ui| {
                ui.add_space(8.0);
                ui.label(theme::body("Latency"));
                ui.add_space(6.0);
                let labels = ["Low", "Normal", "Stable"];
                let sel = match self.settings.latency_profile {
                    LatencyProfile::Low => 0,
                    LatencyProfile::Normal => 1,
                    LatencyProfile::Stable => 2,
                };
                if let Some(i) = theme::segmented(ui, "latency", &labels, sel) {
                    let p = LatencyProfile::all()[i];
                    self.settings.latency_profile = p;
                    self.mark_dirty();
                    self.backend.send(Command::SetLatency(p));
                    ui.ctx().request_repaint();
                }
                ui.add_space(6.0);
                ui.label(theme::caption(format!(
                    "{} — {}",
                    self.settings.latency_profile.label(),
                    self.settings.latency_profile.hint()
                )));
                ui.label(theme::caption(
                    "Lower latency reduces delay. Choose Stable if audio breaks up. Incoming AirPlay follows the sender's timing.",
                ));
                ui.add_space(12.0);
                // Separator in card coordinates (not window x=0).
                let sep_rect = ui.available_rect_before_wrap();
                let y = ui.cursor().top();
                ui.painter().hline(
                    sep_rect.x_range(),
                    y,
                    egui::Stroke::new(1.0, theme::separator()),
                );
                ui.add_space(12.0);
                ui.label(theme::body("Receiver mode"));
                ui.add_space(6.0);
                let mut mode = self.settings.receiver_mode;
                egui::ComboBox::from_id_salt("receiver")
                    .width(ui.available_width()).selected_text(mode.label()).show_ui(ui, |ui| {
                        for &m in ReceiverMode::all().iter() {
                            if self.settings.developer_mode || m != ReceiverMode::Compatible {
                                ui.selectable_value(&mut mode, m, m.label());
                            }
                        }
                    });
                ui.add_space(6.0);
                ui.label(theme::caption(mode.hint()));
                ui.label(theme::caption("Latency and receiver changes take effect on the next connection."));
                ui.add_space(8.0);
                if ui.small_button("Reset playback").clicked() {
                    mode = ReceiverMode::Auto;
                    self.settings.latency_profile = LatencyProfile::Normal;
                    self.backend.send(Command::SetLatency(LatencyProfile::Normal));
                    self.mark_dirty();
                }
                if mode != self.settings.receiver_mode {
                    self.settings.receiver_mode = mode;
                    self.backend.send(Command::SetReceiverProfile(mode.to_core()));
                    self.mark_dirty();
                }
                ui.add_space(8.0);
            });

            // Receive (R0 classic RAOP speaker)
            theme::settings_group(ui, "Receive", |ui| {
                let mut rx = self.settings.receive_enabled;
                theme::settings_row(ui, "Advertise as AirPlay speaker", false, |ui| {
                    let r = theme::toggle(ui, &mut rx);
                    if r.changed() || r.clicked() {
                        self.settings.receive_enabled = rx;
                        self.mark_dirty();
                        self.commit_name();
                        self.backend.send(Command::SetReceiveEnabled(rx, self.settings.receive_name.clone()));
                        ui.ctx().request_repaint();
                    }
                });
                ui.add_space(6.0);
                ui.label(theme::caption(
                    "This PC becomes a speaker on the LAN. Another computer running HomeCast \
                     can pick this name and send its system audio here. An iPhone can also \
                     AirPlay here (Control Center > AirPlay). Pair with PIN 3939 if asked. \
                     This copy of HomeCast will not send to itself.",
                ));
                ui.add_space(8.0);
                ui.label(theme::body("Speaker name"));
                ui.add_space(4.0);
                let resp = ui.add(egui::TextEdit::singleline(&mut self.receiver_name)
                    .desired_width(f32::INFINITY).char_limit(48).hint_text("HomeCast"));
                if ui.small_button("Use default name").clicked() { self.receiver_name = Settings::default().receive_name; }
                if self.receiver_name != self.settings.receive_name {
                    if self.settings.receive_enabled { ui.label(theme::caption("Saving restarts incoming AirPlay.")); }
                    if ui.button("Save name").clicked() || (resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter))) {
                        self.commit_name();
                        self.backend.send(Command::ApplySettings(self.settings.clone()));
                    }
                }
                ui.add_space(8.0);
            });

            theme::settings_group(ui, "Speaker password", |ui| {
                ui.add_space(8.0);
                ui.label(theme::body("HomePod / AirPlay password"));
                ui.add_space(4.0);
                let mut pw = self.settings.airplay_password.clone();
                let resp = ui.add(
                    egui::TextEdit::singleline(&mut pw)
                        .password(true)
                        .desired_width(f32::INFINITY)
                        .hint_text("Leave empty if none"),
                );
                if self.settings.password_unavailable {
                    ui.label("Password protection failed. Enter it again or forget it.");
                }
                let forget = (!pw.is_empty() || self.settings.password_unavailable) && ui.button("Forget password").clicked();
                if resp.changed() || forget {
                    if forget { pw.clear(); }
                    self.settings.protected_password.clear();
                    self.settings.password_unavailable = false;
                    self.settings.airplay_password = pw;
                    self.mark_dirty();
                    self.backend
                        .send(Command::ApplySettings(self.settings.clone()));
                }
                ui.add_space(6.0);
                ui.label(theme::caption(
                    "For speakers that require a password. Protected by your Windows account. The pairing PIN is separate.",
                ));
                ui.add_space(8.0);
            });

            // General
            theme::settings_group(ui, "General", |ui| {
                let mut auto = self.settings.auto_connect;
                theme::settings_row(ui, "Auto-connect last speaker", false, |ui| {
                    let r = theme::toggle(ui, &mut auto);
                    if r.changed() || r.clicked() {
                        self.settings.auto_connect = auto;
                        self.mark_dirty();
                        ui.ctx().request_repaint();
                    }
                });
                ui.label(theme::caption("Connect on launch to the last successful destination."));
                if let Some(name) = &self.settings.last_device_name {
                    ui.add(egui::Label::new(theme::callout(format!("Last speaker: {name}"))).truncate());
                    if ui.small_button("Forget last speaker").clicked() {
                        self.settings.forget_last();
                        self.mark_dirty();
                    }
                }
                let mut auto_re = self.settings.auto_reconnect;
                theme::settings_row(ui, "Auto-reconnect", false, |ui| {
                    let r = theme::toggle(ui, &mut auto_re);
                    if r.changed() || r.clicked() {
                        self.settings.auto_reconnect = auto_re;
                        self.mark_dirty();
                        self.backend
                            .send(Command::ApplySettings(self.settings.clone()));
                        ui.ctx().request_repaint();
                    }
                });
                ui.label(theme::caption("Retry the same speaker if playback loses its connection."));
                if (!self.settings.auto_connect || !self.settings.auto_reconnect) && ui.small_button("Reset connection preferences").clicked() {
                    self.settings.auto_connect = true;
                    self.settings.auto_reconnect = true;
                    self.backend.send(Command::ApplySettings(self.settings.clone()));
                    self.mark_dirty();
                }
                theme::settings_row(ui, "Shortcuts", true, |ui| {
                    let has = crate::startup::start_menu_shortcut_exists();
                    let label = if has { "Repair shortcuts" } else { "Install shortcuts" };
                    if ui.button(label).clicked() {
                        match crate::startup::install_app_shortcuts() {
                            Ok(()) => self.notice = "Shortcuts ready.".into(),
                            Err(e) => self.notice = format!("Could not install shortcuts: {e}"),
                        }
                        ui.ctx().request_repaint();
                    }
                });
                ui.label(theme::caption(
                    "Adds HomeCast to your desktop and Start menu.",
                ));
                ui.add_space(6.0);
                let mut start_win = self.settings.start_with_windows;
                theme::settings_row(ui, "Start with Windows", true, |ui| {
                    let r = theme::toggle(ui, &mut start_win);
                    if r.changed() || r.clicked() {
                        match crate::startup::set_start_with_windows(start_win) {
                            Ok(()) => {
                                self.settings.start_with_windows = start_win;
                                self.mark_dirty();
                            }
                            Err(e) => {
                                // Keep previous setting; next frame redraws the old state.
                                self.notice = format!("Could not update startup: {e}");
                            }
                        }
                        ui.ctx().request_repaint();
                    }
                });
            });

            // Appearance
            theme::settings_group(ui, "Appearance", |ui| {
                ui.add_space(8.0);
                ui.label(theme::body("Theme"));
                ui.add_space(6.0);
                let themes = [Appearance::Dark, Appearance::Light, Appearance::System];
                let selected = themes.iter().position(|t| *t == self.settings.appearance).unwrap_or(0);
                if let Some(i) = theme::segmented(ui, "theme", &["Dark", "Light", "System"], selected) {
                    self.settings.appearance = themes[i];
                    self.mark_dirty();
                }
                ui.add_enabled_ui(self.tray.is_some(), |ui| {
                    let mut minimized = self.settings.ui_mode == UiMode::Tray;
                    theme::settings_row(ui, "Start minimized to tray", false, |ui| {
                        if theme::toggle(ui, &mut minimized).changed() {
                            self.settings.ui_mode = if minimized { UiMode::Tray } else { UiMode::Window };
                            self.mark_dirty();
                        }
                    });
                    theme::settings_row(ui, "Close to tray", true, |ui| {
                        if theme::toggle(ui, &mut self.settings.close_to_tray).changed() { self.mark_dirty(); }
                    });
                    if ui.button("Hide to tray now").clicked() {
                        self.flush_now();
                        crate::tray::native_hide_window();
                        ctx.send_viewport_cmd(ViewportCommand::Visible(false));
                    }
                });
                if self.tray.is_none() { ui.label(theme::caption("Tray unavailable. HomeCast will stay visible.")); }
                else { ui.label(theme::caption("Click the tray icon to return. Right-click it to quit.")); }
                ui.add_space(8.0);
                if ui.small_button("Reset appearance").clicked() {
                    self.settings.appearance = Appearance::Dark;
                    self.settings.ui_mode = UiMode::Window;
                    self.settings.close_to_tray = false;
                    self.mark_dirty();
                }
            });

            // Advanced
            theme::settings_group(ui, "Advanced", |ui| {
                let mut dev = self.settings.developer_mode;
                theme::settings_row(ui, "Developer mode", true, |ui| {
                    let r = theme::toggle(ui, &mut dev);
                    if r.changed() || r.clicked() {
                        self.settings.developer_mode = dev;
                        if !dev && self.settings.receiver_mode == ReceiverMode::Compatible {
                            self.settings.receiver_mode = ReceiverMode::Auto;
                            self.backend.send(Command::SetReceiverProfile(ReceiverMode::Auto.to_core()));
                        }
                        self.mark_dirty();
                        ui.ctx().request_repaint();
                    }
                });
                ui.add_space(6.0);
                ui.label(theme::caption("Developer mode shows addresses, packet counts and advanced receiver options."));
                if self.settings.developer_mode {
                    ui.label(theme::caption("Auto uses HAP for HomePod and FairPlay for AirServer. Legacy mode is for troubleshooting."));
                }
                ui.add_space(8.0);
                ui.horizontal_wrapped(|ui| {
                    if ui.button("Open logs folder").clicked() {
                        if Settings::log_dir().and_then(|dir| Ok(std::process::Command::new("explorer.exe").arg(dir).spawn()?)).is_err() {
                            self.notice = "Could not open logs.".into();
                        }
                    }
                    if ui.button("Copy version").clicked() {
                        ctx.copy_text(format!("HomeCast {}", env!("CARGO_PKG_VERSION")));
                        self.notice = "Version copied.".into();
                    }
                });
                ui.collapsing("Preview diagnostics", |ui| {
                    let report = diagnostics(snap, &self.settings);
                    ui.label(&report);
                    if ui.button("Copy diagnostics").clicked() {
                        ctx.copy_text(report);
                        self.notice = "Diagnostics copied.".into();
                    }
                });
                ui.label(theme::caption("Ctrl+, opens Settings. Esc returns. Use Up and Down to choose a speaker and Enter to connect."));
            });
            ui.label(theme::caption(format!(
                "HomeCast v{}",
                env!("CARGO_PKG_VERSION")
            )));
            ui.add_space(24.0);
        });
    }
}

// Percentage represents actual gain, rather than a percentage of the dB range.
/// Consume the wheel only over the volume row, so speaker scrolling stays independent.
fn volume_wheel_delta(ui: &mut egui::Ui, rect: egui::Rect) -> f32 {
    if !ui.rect_contains_pointer(rect) {
        return 0.0;
    }
    ui.input_mut(|input| {
        let mut amount = 0.0;
        let mut consumed = false;
        input.events.retain(|event| {
            if let egui::Event::MouseWheel { unit, delta, modifiers } = event {
                if delta.y != 0.0 && !modifiers.ctrl && !modifiers.command {
                    let step = if modifiers.shift { 1.0 } else { 3.0 };
                    amount += delta.y
                        * match unit {
                            egui::MouseWheelUnit::Line => step,
                            egui::MouseWheelUnit::Point => step / 50.0,
                            egui::MouseWheelUnit::Page => step * 3.0,
                        };
                    consumed = true;
                    return false;
                }
            }
            true
        });
        if consumed {
            input.raw_scroll_delta = egui::Vec2::ZERO;
            input.smooth_scroll_delta = egui::Vec2::ZERO;
        }
        amount
    })
}

fn diagnostics(snap: &UiSnapshot, settings: &Settings) -> String {
    format!(
        "HomeCast {} · {:?}\n{} speakers · {}\n{} latency · {} packets · {} underruns",
        env!("CARGO_PKG_VERSION"),
        snap.status,
        snap.devices.len(),
        if settings.capture_application.is_some() {
            "One app"
        } else {
            "System audio"
        },
        settings.latency_profile.label(),
        snap.packets,
        snap.underruns
    )
}

fn volume_percent(db: f32) -> f32 {
    if db <= -144.0 {
        0.0
    } else {
        (10.0_f32.powf(db.min(0.0) / 20.0) * 100.0).clamp(0.0, 100.0)
    }
}

fn volume_db(percent: f32) -> f32 {
    if percent <= 0.0 {
        -144.0
    } else {
        (20.0 * (percent.min(100.0) / 100.0).log10()).clamp(-144.0, 0.0)
    }
}

#[cfg(test)]
mod volume_tests {
    use super::*;

    fn room(name: &str, ip: &str) -> crate::backend::DeviceRow {
        crate::backend::device_row(airplay_sender_core::AirPlayDevice {
            name: name.into(),
            host: format!("{name}.local."),
            port: 7000,
            addresses: vec![ip.parse().unwrap()],
            model: None,
            txt_records: vec![],
            service_type: "_airplay._tcp.local.".into(),
        })
    }

    #[test]
    fn live_target_wins_over_highlight_and_forgetting_sticks() {
        let mut app = HomeCastApp::new(BackendHandle::for_ui_test(), Settings::default(), None);
        let a = room("Bedroom", "192.0.2.1");
        let b = room("Kitchen", "192.0.2.2");
        let mut snap = UiSnapshot {
            status: AppStatus::Connected,
            selected: Some(1),
            devices: std::sync::Arc::new(vec![a.clone(), b.clone()]),
            target: Some(a.clone()),
            volume_db: -9.0,
            latency: LatencyProfile::Stable,
            scanning: true,
            ..Default::default()
        };
        app.sync_room(&snap);
        assert_eq!(app.settings.last_device_host.as_ref(), Some(&a.host));
        assert_eq!(app.settings.last_device_ip.as_ref(), Some(&a.ip_display));
        assert_eq!(app.settings.last_device_name.as_ref(), Some(&a.name));
        assert_eq!(app.settings.last_device_port, Some(a.port));
        app.settings.forget_last();
        app.sync_room(&snap);
        assert!(app.settings.last_device_ip.is_none());
        snap.target = Some(b.clone());
        snap.volume_db = -18.0;
        snap.latency = LatencyProfile::Low;
        app.sync_room(&snap);
        let pref = app.settings.speakers.get_mut(&b.key()).unwrap();
        pref.favorite = true;
        pref.alias = "Downstairs".into();
        assert_eq!(app.room_order(&snap), vec![1, 0]);
        let saved: Settings = serde_json::from_str(&serde_json::to_string(&app.settings).unwrap()).unwrap();
        assert_eq!(saved.display_name(&b.key(), &b.name), "Downstairs");
        assert_eq!(saved.speakers[&a.key()].volume_db, Some(-9.0));
        assert_eq!(saved.speakers[&b.key()].volume_db, Some(-18.0));
        assert_eq!(saved.speakers[&a.key()].latency, Some(LatencyProfile::Stable));
        assert_eq!(saved.speakers[&b.key()].latency, Some(LatencyProfile::Low));
        assert_eq!(saved.last_device_host, Some(b.host));
    }

    #[test]
    fn volume_before_connect_only_edits_the_selected_room() {
        let mut app = HomeCastApp::new(BackendHandle::for_ui_test(), Settings::default(), None);
        let a = room("Bedroom", "192.0.2.1");
        let b = room("Kitchen", "192.0.2.2");
        let mut snap = UiSnapshot {
            selected: Some(0),
            devices: std::sync::Arc::new(vec![a.clone(), b.clone()]),
            ..Default::default()
        };
        app.sync_room(&snap);
        app.settings.volume_db = -24.0;
        app.save_room_controls(&snap);
        snap.selected = Some(1);
        app.sync_room(&snap);
        app.settings.volume_db = -18.0;
        app.save_room_controls(&snap);
        snap.selected = Some(0);
        app.sync_room(&snap);
        assert_eq!(app.settings.volume_db, -24.0);
        assert_eq!(app.settings.speakers[&b.key()].volume_db, Some(-18.0));
        assert!(app.settings.last_device_name.is_none());
    }

    #[test]
    fn capture_draft_never_commits_a_missing_app() {
        let mut app = HomeCastApp::new(BackendHandle::for_ui_test(), Settings::default(), None);
        app.draft.app = Some(String::new());
        assert!(app.draft.commit(&mut app.settings).is_err());
        app.draft.app = Some("missing-homecast-qa.exe".into());
        assert!(app.draft.commit(&mut app.settings).is_err());
        assert!(app.settings.capture_application.is_none());
        app.close_settings();
        assert!(app.draft.app.is_none());
    }

    #[test]
    fn diagnostics_exclude_identifiers_and_secrets() {
        let settings = Settings {
            airplay_password: "PRIVATE password".into(),
            capture_application: Some("PRIVATE.exe".into()),
            ..Default::default()
        };
        let snap = UiSnapshot {
            error_detail: "PRIVATE error".into(),
            connected_name: Some("PRIVATE room".into()),
            now_playing_title: Some("PRIVATE title".into()),
            ..Default::default()
        };
        assert!(!diagnostics(&snap, &settings).contains("PRIVATE"));
    }

    #[test]
    fn receiver_name_is_trimmed_only_on_commit() {
        let mut app = HomeCastApp::new(BackendHandle::for_ui_test(), Settings::default(), None);
        app.receiver_name = " Kitchen ".into();
        app.receiver_name.push_str("PC  ");
        app.commit_name();
        assert_eq!(app.settings.receive_name, "Kitchen PC");
        app.receiver_name.clear();
        app.commit_name();
        assert_eq!(app.settings.receive_name, "HomeCast");
    }

    #[test]
    fn settings_fit_both_themes_and_minimum_width() {
        for light in [false, true] {
            for width in [380.0, 420.0, 900.0] {
                let ctx = egui::Context::default();
                theme::install_fonts(&ctx);
                theme::apply_palette(&ctx, light);
                let mut app = HomeCastApp::new(
                    BackendHandle::for_ui_test(),
                    Settings {
                        developer_mode: true,
                        ..Default::default()
                    },
                    None,
                );
                app.capture_list_at = Some(std::time::Instant::now());
                app.audio_apps_at = Some(std::time::Instant::now());
                let snap = UiSnapshot {
                    devices: std::sync::Arc::new(vec![room(
                        "A very long speaker name that should be truncated",
                        "192.0.2.1",
                    )]),
                    ..Default::default()
                };
                for source in [None, Some(String::new())] {
                    app.draft.app = source;
                    let _ = ctx.run(
                        egui::RawInput {
                            screen_rect: Some(egui::Rect::from_min_size(
                                egui::Pos2::ZERO,
                                Vec2::new(width, 840.0),
                            )),
                            ..Default::default()
                        },
                        |ctx| {
                            egui::CentralPanel::default()
                                .frame(theme::page_frame())
                                .show(ctx, |ui| {
                                    let allowed = ui.available_rect_before_wrap();
                                    app.ui_settings(ui, ctx, &snap);
                                    assert!(
                                        ui.min_rect().right() <= allowed.right() + 1.0,
                                        "settings width {width}: {:?} vs {allowed:?}",
                                        ui.min_rect()
                                    );
                                });
                        },
                    );
                }
            }
        }
    }

    #[test]
    fn empty_player_gives_a_next_step_and_unsupported_controls_stay_disabled() {
        let mut snap = UiSnapshot::default();
        assert_eq!(player_copy(&snap).1, "Your audio, anywhere");
        snap.status = AppStatus::Discovering;
        assert_eq!(player_copy(&snap).1, "Finding speakers…");
        snap.status = AppStatus::Connected;
        assert_eq!(player_copy(&snap).1, "Ready for audio");
        assert!(player_copy(&snap).2.contains("any app"));
        assert!(!media_command_available(&snap, crate::media::MediaCommand::Play));
        snap.now_playing_title = Some("A paused track".into());
        snap.media_controls.play = true;
        assert_eq!(player_copy(&snap).0, "PAUSED");
        assert!(media_command_available(&snap, crate::media::MediaCommand::Play));
        assert!(!media_command_available(&snap, crate::media::MediaCommand::Next));
        snap.status = AppStatus::Disconnected;
        assert!(!media_command_available(&snap, crate::media::MediaCommand::Play));
    }

    #[test]
    fn connection_errors_give_plain_actions_without_leaking_raw_protocol_details() {
        assert!(
            user_facing_error("HomePod HAP + skip ANNOUNCE: TCP connect: Failed to connect")
                .contains("isn't responding")
        );
        assert!(user_facing_error("401 Unauthorized").contains("Settings > Speaker password"));
        assert!(user_facing_error("WASAPI capture device unavailable").contains("Audio source"));
        assert!(!user_facing_error("protocol failure with secret raw value").contains("secret"));
        assert!(!user_facing_error("HomePod HAP + skip ANNOUNCE — early eof").contains("refused pairing"));
        assert!(
            user_facing_error("HomePod HAP + skip ANNOUNCE — Buffered SETPEERS response failed: early eof")
                .contains("playback clock")
        );
        assert!(
            user_facing_error("HomePod HAP + skip ANNOUNCE — HAP pair-setup failed: peer rejected")
                .contains("refused pairing")
        );
    }

    #[test]
    fn wheel_adjusts_only_hovered_volume_and_clamps_at_silence() {
        for (hover, delta, shift, expected) in [
            (true, 1.0, false, 53.0),
            (true, -1.0, false, 47.0),
            (true, 1.0, true, 51.0),
            (false, 1.0, false, 50.0),
            (true, -100.0, false, 0.0),
            (true, 100.0, false, 100.0),
        ] {
            let mut app = HomeCastApp::new(
                BackendHandle::for_ui_test(),
                Settings {
                    volume_db: volume_db(50.0),
                    muted: true,
                    ..Settings::default()
                },
                None,
            );
            let ctx = egui::Context::default();
            theme::apply_style(&ctx);
            for frame in 0..2 {
                let _ = ctx.run(
                    egui::RawInput {
                        screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(400.0, 100.0))),
                        events: if frame == 1 {
                            vec![
                                egui::Event::PointerMoved(egui::pos2(120.0, if hover { 24.0 } else { 80.0 })),
                                egui::Event::MouseWheel {
                                    unit: egui::MouseWheelUnit::Line,
                                    delta: egui::vec2(0.0, delta),
                                    modifiers: egui::Modifiers {
                                        shift,
                                        ..Default::default()
                                    },
                                },
                            ]
                        } else {
                            vec![]
                        },
                        ..Default::default()
                    },
                    |ctx| {
                        egui::CentralPanel::default().show(ctx, |ui| app.ui_volume(ui));
                    },
                );
            }
            assert!(
                (volume_percent(app.settings.volume_db) - expected).abs() < 0.01,
                "hover={hover} delta={delta} shift={shift}"
            );
            assert_eq!(app.settings.muted, !hover);
        }
    }

    #[test]
    fn percentage_uses_audio_gain_and_handles_silence() {
        assert!((volume_percent(-6.0206) - 50.0).abs() < 0.01);
        assert!((volume_db(50.0) + 6.0206).abs() < 0.01);
        assert_eq!(volume_percent(-144.0), 0.0);
        assert_eq!(volume_db(0.0), -144.0);
        assert_eq!(volume_db(100.0), 0.0);
    }

    #[test]
    fn player_and_speaker_viewport_fit_without_page_scrolling() {
        for (layout, size) in [
            (PlayerLayout::Compact, [420.0, 840.0]),
            (PlayerLayout::Compact, [400.0, 720.0]),
            (PlayerLayout::Compact, [380.0, 560.0]),
            (PlayerLayout::Split, [900.0, 680.0]),
            (PlayerLayout::Split, [760.0, 640.0]),
            (PlayerLayout::Split, [760.0, 560.0]),
            (PlayerLayout::Split, [380.0, 560.0]),
        ] {
            for (receive, status) in [false, true].into_iter().flat_map(|receive| {
                [
                    AppStatus::Connected,
                    AppStatus::Disconnected,
                    AppStatus::Discovering,
                    AppStatus::Error,
                ]
                .into_iter()
                .map(move |status| (receive, status))
            }) {
                let settings = Settings {
                    player_layout: layout,
                    developer_mode: true,
                    receive_enabled: receive,
                    ..Settings::default()
                };
                let mut app = HomeCastApp::new(BackendHandle::for_ui_test(), settings, None);
                let mut snap = UiSnapshot {
                    status: AppStatus::Connected,
                    receive_running: receive,
                    connected_name: Some("Bedroom with a very long speaker name".into()),
                    now_playing_title: Some(
                        "A track title that wraps across several lines if it is not constrained to fit the player"
                            .into(),
                    ),
                    ..UiSnapshot::default()
                };
                for i in 0..8 {
                    let device = airplay_sender_core::AirPlayDevice {
                        name: format!("Speaker {i}"),
                        host: String::new(),
                        port: 7000,
                        addresses: vec![],
                        model: None,
                        txt_records: vec![],
                        service_type: String::new(),
                    };
                    std::sync::Arc::make_mut(&mut snap.devices).push(crate::backend::DeviceRow {
                        name: device.name.clone(),
                        host: String::new(),
                        model: None,
                        ip_display: String::new(),
                        kind_label: "HomePod".into(),
                        path_hint: String::new(),
                        port: 7000,
                        device,
                    });
                }
                snap.status = status;
                if status != AppStatus::Connected {
                    snap.devices = Default::default();
                    snap.error_code = crate::backend::ErrorCode::NoDevices;
                    snap.now_playing_title = None;
                }
                let ctx = egui::Context::default();
                theme::apply_style(&ctx);
                let _ = ctx.run(
                    egui::RawInput {
                        screen_rect: Some(egui::Rect::from_min_size(
                            egui::Pos2::ZERO,
                            Vec2::from(size),
                        )),
                        ..Default::default()
                    },
                    |ctx| {
                        egui::TopBottomPanel::bottom("test_footer")
                            .frame(theme::page_frame())
                            .show(ctx, |ui| app.ui_footer(ui, &snap));
                        egui::CentralPanel::default()
                            .frame(theme::page_frame())
                            .show(ctx, |ui| {
                                let allowed = ui.available_rect_before_wrap();
                                app.ui_main(ui, &snap);
                                assert!(
                                    ui.min_rect().bottom() <= allowed.bottom() + 1.0,
                                    "{layout:?} {size:?} receive={receive} status={status:?}: content {} exceeds {}",
                                    ui.min_rect().bottom(),
                                    allowed.bottom()
                                );
                                assert!(
                                    ui.min_rect().right() <= allowed.right() + 1.0,
                                    "{layout:?} {size:?}: horizontal overflow"
                                );
                            });
                    },
                );
            }
        }
    }
}

fn media_command_available(snap: &UiSnapshot, command: crate::media::MediaCommand) -> bool {
    if snap.status != AppStatus::Connected {
        return false;
    }
    match command {
        crate::media::MediaCommand::Play => snap.media_controls.play,
        crate::media::MediaCommand::Pause => snap.media_controls.pause,
        crate::media::MediaCommand::PlayPause => {
            if snap.media_playing {
                snap.media_controls.pause
            } else {
                snap.media_controls.play
            }
        }
        crate::media::MediaCommand::Previous => snap.media_controls.previous,
        crate::media::MediaCommand::Next => snap.media_controls.next,
    }
}

fn player_copy(snap: &UiSnapshot) -> (&'static str, String, String) {
    match snap.status {
        AppStatus::Connected => {
            let title = snap
                .now_playing_title
                .as_deref()
                .filter(|title| !title.trim().is_empty());
            if let Some(title) = title {
                (
                    if snap.media_playing { "NOW PLAYING" } else { "PAUSED" },
                    title.into(),
                    snap.now_playing_artist
                        .clone()
                        .filter(|artist| !artist.trim().is_empty())
                        .unwrap_or_else(|| "System audio from this PC".into()),
                )
            } else {
                ("", "Ready for audio".into(), "Play audio in any app on this PC.".into())
            }
        }
        AppStatus::Discovering => ("", "Finding speakers…".into(), String::new()),
        AppStatus::Connecting => (
            "",
            if snap.reconnecting {
                "Reconnecting…"
            } else {
                "Connecting…"
            }
            .into(),
            snap.selected
                .and_then(|i| snap.devices.get(i))
                .map(|d| d.name.clone())
                .unwrap_or_default(),
        ),
        AppStatus::Error if snap.error_code != crate::backend::ErrorCode::NoDevices => (
            "",
            if snap.error_code == crate::backend::ErrorCode::Capture {
                "Audio unavailable"
            } else {
                "Couldn't connect"
            }
            .into(),
            user_facing_error(&snap.error_detail),
        ),
        _ if snap.devices.is_empty() => (
            "",
            "Your audio, anywhere".into(),
            "Find an AirPlay speaker below.".into(),
        ),
        _ if snap.selected.and_then(|index| snap.devices.get(index)).is_some() => {
            ("", "Ready to cast".into(), "System audio from this PC".into())
        }
        _ => ("", "Choose a speaker".into(), "Your audio is ready.".into()),
    }
}

fn application_name(path: &str) -> String {
    if path.is_empty() {
        return "Choose an app".into();
    }
    let stem = std::path::Path::new(path)
        .file_stem()
        .unwrap_or_default()
        .to_string_lossy();
    match stem.to_ascii_lowercase().as_str() {
        "chrome" => "Google Chrome".into(),
        "msedge" => "Microsoft Edge".into(),
        "brave" => "Brave".into(),
        "spotify" => "Spotify".into(),
        "itunes" => "iTunes".into(),
        "vlc" => "VLC".into(),
        _ => stem.into_owned(),
    }
}

fn user_facing_error(detail: &str) -> String {
    let d = detail.to_lowercase();
    if d.contains("choose an audio app") {
        return "Choose an audio app in Settings > Capture.".into();
    }
    if d.contains("several copies") {
        return "Choose an app instance in Settings > Capture.".into();
    }
    if d.contains("audio app changed") {
        return "Choose your audio app again in Settings > Capture.".into();
    }
    if d.contains("audio app closed") {
        return "Choose a running app in Settings > Capture.".into();
    }
    if d.contains("audio app is not running") {
        return "Open your selected audio app, then reconnect.".into();
    }
    if d.contains("one-app capture requires") {
        return "One-app capture needs a newer version of Windows. Choose System audio in Settings.".into();
    }
    if d.contains("no airplay") || d.contains("no device") {
        return "No speakers found. Check the speaker's network, then search again.".into();
    }
    if d.contains("cannot send to itself") {
        return "Choose a speaker on another device. HomeCast can't cast back to this PC.".into();
    }
    if d.contains("capture") || d.contains("wasapi") || d.contains("loopback") {
        return "Windows audio capture couldn't start. Check Settings > Audio source, then reconnect.".into();
    }
    if d.contains("tcp connect")
        || d.contains("failed to connect")
        || d.contains("connection lost")
        || d.contains("timeout")
        || d.contains("timed out")
    {
        return "The speaker isn't responding. Check its network, then try Connect again.".into();
    }
    if d.contains("password") || d.contains("401") || d.contains("unauthorized") {
        return "This speaker needs a password. Add it in Settings > Speaker password.".into();
    }
    if d.contains("fairplay") || d.contains("fairplay_sap") {
        return "AirServer needs its audio helper. Place fairplay_sap.exe next to HomeCast.exe, then retry."
            .into();
    }
    if d.contains("buffered setpeers")
        || d.contains("buffered anchor")
        || d.contains("setrateanchorti")
        || d.contains("ptp delay probes")
    {
        return "The speaker couldn't start the playback clock. Reconnect, or use normal playback.".into();
    }
    if d.contains("early eof")
        || d.contains("peer closed")
        || d.contains("connection reset")
        || d.contains("broken pipe")
    {
        return "The speaker closed the connection during setup. Try Connect again.".into();
    }
    if d.contains("pair-setup failed")
        || d.contains("pair-verify failed")
        || d.contains("pairing failed")
        || d.contains("pairing rejected")
        || d.contains("pair-setup rejected")
        || d.contains("pair-verify rejected")
    {
        return "The speaker refused pairing. Check its AirPlay access settings, then reconnect.".into();
    }
    "Couldn't connect. Check that the speaker is available, then try again.".into()
}

fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        let t: String = s.chars().take(max.saturating_sub(1)).collect();
        format!("{t}…")
    }
}

impl eframe::App for HomeCastApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        let mode = self.settings.appearance;
        let light = mode == Appearance::Light
            || (mode == Appearance::System && ctx.system_theme() == Some(egui::Theme::Light));
        if self.appearance != Some((mode, light)) {
            theme::apply_palette(ctx, light);
            self.appearance = Some((mode, light));
        }
        if ctx.input_mut(|i| i.consume_key(egui::Modifiers::CTRL, egui::Key::Comma)) {
            self.page = Page::Settings;
        }
        if self.page == Page::Settings
            && !ctx.memory(|m| m.any_popup_open())
            && ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape))
        {
            self.close_settings();
        }
        let tray_msgs = crate::tray::take_pending();
        if crate::tray::quit_requested() {
            self.quit_requested = true;
        }

        for msg in tray_msgs {
            match msg {
                TrayMsg::ShowWindow => {
                    ctx.send_viewport_cmd(ViewportCommand::Visible(true));
                    ctx.send_viewport_cmd(ViewportCommand::Focus);
                    ctx.request_repaint();
                }
                TrayMsg::Quit => self.quit_requested = true,
            }
        }

        if self.quit_requested {
            self.teardown_session();
            ctx.send_viewport_cmd(ViewportCommand::Close);
            return;
        }

        let close_req = ctx.input(|i| i.viewport().close_requested());
        if close_req && !self.quit_requested {
            if self.settings.close_to_tray && self.tray.is_some() {
                self.flush_now();
                ctx.send_viewport_cmd(ViewportCommand::CancelClose);
                crate::tray::native_hide_window();
                ctx.send_viewport_cmd(ViewportCommand::Visible(false));
            }
        }

        ctx.request_repaint_after(std::time::Duration::from_millis(500));

        let snap = self.backend.snapshot();
        self.sync_art_texture(ctx, &snap);

        self.sync_room(&snap);
        let before = (self.settings.volume_db, self.settings.latency_profile);
        if matches!(self.page, Page::Main) {
            egui::TopBottomPanel::bottom("connection_actions")
                .resizable(false)
                .frame(theme::page_frame())
                .show(ctx, |ui| self.ui_footer(ui, &snap));
        }

        egui::CentralPanel::default()
            .frame(theme::page_frame())
            .show(ctx, |ui| match self.page {
                Page::Main => {
                    self.ui_main(ui, &snap);
                }
                Page::Settings => self.ui_settings(ui, ctx, &snap),
            });

        if before != (self.settings.volume_db, self.settings.latency_profile) {
            self.save_room_controls(&snap);
        }
        if !self.notice.is_empty() {
            egui::Area::new("feedback".into())
                .anchor(egui::Align2::CENTER_BOTTOM, [0.0, -10.0])
                .order(egui::Order::Foreground)
                .show(ctx, |ui| {
                    theme::card().show(ui, |ui| {
                        ui.horizontal_wrapped(|ui| {
                            ui.label(&self.notice);
                            if ui.small_button("OK").clicked() {
                                self.notice.clear();
                            }
                        });
                    });
                });
        }
        self.flush_settings_if_needed();
        if !self.first_frame_logged {
            self.first_frame_logged = true;
            tracing::info!("Startup: first frame built at {} ms", crate::ms_since_launch());
        }
        if matches!(
            snap.status,
            AppStatus::Connecting | AppStatus::Discovering | AppStatus::Connected
        ) {
            ctx.request_repaint_after(std::time::Duration::from_millis(250));
        }
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.teardown_session();
    }
}

impl HomeCastApp {
    fn teardown_session(&mut self) {
        if self.teardown_done {
            return;
        }
        self.teardown_done = true;
        self.sync_room(&self.backend.snapshot());
        let _ = self.settings.save();
        self.backend.shutdown_blocking(std::time::Duration::from_millis(1500));
    }
}
