//! HomeCast main window — Apple-adjacent product UI (egui).

use eframe::egui::{self, TextureHandle, TextureOptions, ViewportCommand};
use egui::{ColorImage, Sense, Vec2};

use crate::backend::{AppStatus, BackendHandle, Command, UiSnapshot};
use crate::settings::{LatencyProfile, PlayerLayout, ReceiverMode, Settings, UiMode};
use crate::theme::{self, ACCENT, LABEL, SECONDARY, SUCCESS};
use crate::tray::{TrayHandle, TrayMsg};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Page {
    Main,
    Settings,
}

pub struct HomeCastApp {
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
        Ok(value) => { *slot = None; Some(value) }
        Err(std::sync::mpsc::TryRecvError::Empty) => None,
        Err(std::sync::mpsc::TryRecvError::Disconnected) => { *slot = None; None }
    }
}

impl HomeCastApp {
    pub fn new(backend: BackendHandle, settings: Settings, tray: Option<TrayHandle>) -> Self {
        Self {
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

    fn mark_dirty(&mut self) {
        self.settings_dirty = true;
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
            tracing::warn!("Failed to save settings: {e}");
        } else {
            self.settings_dirty = false;
        }
    }

    fn sync_art_texture(&mut self, ctx: &egui::Context, snap: &UiSnapshot) {
        if self.fallback_tex.is_none() {
            if let Ok(icon) = image::load_from_memory(include_bytes!("../assets/default-art.png")) {
                let rgba = icon.to_rgba8();
                self.fallback_tex = Some(ctx.load_texture("default_art", ColorImage::from_rgba_unmultiplied([rgba.width() as usize, rgba.height() as usize], rgba.as_raw()), TextureOptions::LINEAR));
            }
        }
        if self.device_tex.is_empty() {
            for (name, bytes) in [
                ("device_homepod", include_bytes!("../assets/device-homepod.png").as_slice()),
                ("device_apple_tv", include_bytes!("../assets/device-apple-tv.png").as_slice()),
                ("device_speaker", include_bytes!("../assets/device-speaker.png").as_slice()),
            ] {
                let rgba = image::load_from_memory(bytes).expect("embedded device picture").to_rgba8();
                self.device_tex.push(ctx.load_texture(name, ColorImage::from_rgba_unmultiplied([rgba.width() as usize,rgba.height() as usize],rgba.as_raw()),TextureOptions::LINEAR));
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
                self.art_tex =
                    Some(ctx.load_texture("now_playing_art", color, TextureOptions::LINEAR));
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
                ui.allocate_ui_with_layout(Vec2::new(player_width, height), egui::Layout::top_down(egui::Align::Min), |ui| {
                    if theme::player_with_settings(ui, |ui| {
                        ui.set_min_width(player_width - 26.0);
                        ui.set_min_height(height - 34.0);
                        self.ui_player(ui, snap, false);
                    }) { self.page = Page::Settings; }
                });
                ui.allocate_ui_with_layout(Vec2::new(width - player_width - 16.0, height), egui::Layout::top_down(egui::Align::Min), |ui| {
                    let panel_width = ui.available_width();
                    theme::player_panel().show(ui, |ui| {
                        ui.set_min_width(panel_width - 26.0);
                        ui.set_min_height(height - 34.0);
                        self.ui_speakers(ui, snap, height - 26.0);
                    });
                });
            });
        } else {
            let width = ui.available_width();
            if theme::player_with_settings(ui, |ui| {
                ui.set_min_width(width - 26.0);
                self.ui_player(ui, snap, true);
            }) { self.page = Page::Settings; }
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
            } else { (ui.available_height() - 270.0).clamp(80.0, 256.0).min(ui.available_width() - 40.0) };
            if !compact { ui.add_space(((ui.available_height() - art_size - 240.0) * 0.5).max(0.0)); }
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
                ("Previous", theme::ControlIcon::Previous, false, crate::media::MediaCommand::Previous),
                (if snap.media_playing { "Pause" } else { "Play" },
                    if snap.media_playing { theme::ControlIcon::Pause } else { theme::ControlIcon::Play }, true,
                    if snap.media_playing { crate::media::MediaCommand::Pause } else { crate::media::MediaCommand::Play }),
                ("Next", theme::ControlIcon::Next, false, crate::media::MediaCommand::Next),
            ] {
                let enabled = media_command_available(snap, command);
                let response = ui.add_enabled_ui(enabled, |ui| theme::control_button(ui, icon, primary, false, label)).inner;
                let response = if enabled { response } else {
                    response.on_disabled_hover_text(if !connected { "Connect a speaker to use playback controls." }
                        else { "This control isn't available. Use your media app on the PC." })
                };
                if response.clicked() { self.backend.send(Command::MediaControl(command)); }
            }
        });
        ui.add_space(8.0);
        self.ui_volume(ui);
        if self.settings.developer_mode && connected {
            ui.add_space(8.0);
            ui.add(
                egui::Label::new(theme::caption(format!(
                    "{:.0} pkt/s · total {} · underruns {} · ctrl_udp {} · delay {} ms",
                    snap.packets_per_sec,
                    snap.packets,
                    snap.underruns,
                    snap.control_pkts,
                    snap.render_delay_ms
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
                let (speaker_rect, label) = ui.allocate_exact_size(egui::vec2(24.0,32.0), Sense::hover());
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
        });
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
        if !caption.is_empty() { ui.label(theme::caption(caption)); }
        theme::track_title(ui, &title);
        let subtitle = if snap.status == AppStatus::Connected && snap.now_playing_title.is_none() {
            self.settings.capture_application.as_ref().map(|path| format!("Play audio in {}.", application_name(path))).unwrap_or(subtitle)
        } else if snap.status == AppStatus::Disconnected && snap.selected.is_some() {
            self.settings.capture_application.as_ref().map(|path| format!("{} · One app", application_name(path))).unwrap_or_else(|| "System audio from this PC".into())
        } else { subtitle };
        if !subtitle.is_empty() {
            let tooltip = if self.settings.developer_mode && snap.status == AppStatus::Error {
                format!("{} — {}", snap.error_code.dev_label(), snap.error_detail)
            } else { subtitle.clone() };
            ui.add(egui::Label::new(theme::callout(&subtitle)).truncate()).on_hover_text(tooltip);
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

    fn ui_speakers(&mut self, ui: &mut egui::Ui, snap: &UiSnapshot, max_height: f32) {
        let connected = snap.status == AppStatus::Connected;
        // ── Speakers ─────────────────────────────────────────────────────
        ui.horizontal(|ui| {
            ui.label(egui::RichText::new("Speakers").size(16.0).strong().color(LABEL));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.add_enabled_ui(snap.status != AppStatus::Discovering, |ui| theme::control_button(ui, theme::ControlIcon::Refresh, false, true, "Refresh speakers")).inner
                    .clicked()
                {
                    self.backend.send(Command::Discover);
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
                        for (i, dev) in snap.devices.iter().enumerate() {
                            let selected = snap.selected == Some(i);
                            let is_live = connected
                                && snap.connected_ip.as_deref() == Some(dev.ip_display.as_str())
                                && snap.connected_port == Some(dev.port);

                            let row_h = if ui.available_width() < 400.0 { 64.0 } else { 88.0 };
                            let (rect, resp) = ui.allocate_exact_size(
                                Vec2::new(ui.available_width(), row_h),
                                Sense::click(),
                            );
                            if resp.clicked() {
                                self.backend.send(Command::Select(i));
                            }
                            if resp.double_clicked() && !is_live {
                                self.backend.send(Command::Select(i));
                                self.backend.send(Command::Connect);
                            }

                            let bg = if selected || is_live {
                                theme::SELECTED
                            } else if resp.hovered() {
                                theme::SURFACE_ELEVATED
                            } else {
                                theme::SURFACE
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
                                    1.0,
                                    if selected { ACCENT } else { theme::SEPARATOR },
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

                            // Name
                            let name = if self.settings.developer_mode {
                                format!("{}  ·  {}:{}", dev.name, dev.ip_display, dev.port)
                            } else {
                                dev.name.clone()
                            };
                            let trailing = if is_live { 116.0 } else { 28.0 };
                            let mut name_job = egui::text::LayoutJob::simple(name, egui::FontId::proportional(15.0), LABEL, (rect.width() - 62.0 - trailing).max(30.0));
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
                                LABEL,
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
                                SECONDARY,
                            );
                            text_painter.galley(
                                egui::pos2(rect.left() + 62.0, rect.center().y + 4.0),
                                sub_g,
                                SECONDARY,
                            );

                            // Trailing
                            if is_live {
                                let badge = egui::Rect::from_center_size(egui::pos2(rect.right() - 65.0, rect.center().y), Vec2::new(86.0, 24.0));
                                ui.painter().rect_filled(badge, egui::CornerRadius::same(12), theme::BG);
                                ui.painter().circle_filled(egui::pos2(badge.left()+10.0,badge.center().y),3.0,SUCCESS);
                                let text = ui.painter().layout_no_wrap("Connected".into(),egui::FontId::proportional(10.5),LABEL);
                                ui.painter().galley(egui::pos2(badge.left()+18.0,badge.center().y-text.size().y*0.5),text,LABEL);
                            }
                            theme::paint_chevron(ui.painter(),egui::pos2(rect.right()-16.0,rect.center().y),if selected { LABEL } else { SECONDARY });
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
            egui::Stroke::new(1.0, theme::SEPARATOR),
        );
        self.ui_connection_actions(ui, snap);
    }

    fn ui_connection_actions(&mut self, ui: &mut egui::Ui, snap: &UiSnapshot) {
        let connected = snap.status == AppStatus::Connected;
        let selected_is_live = snap
            .selected
            .and_then(|i| snap.devices.get(i))
            .is_some_and(|d| {
                connected
                    && snap.connected_ip.as_deref() == Some(d.ip_display.as_str())
                    && snap.connected_port == Some(d.port)
            });
        let can_connect = snap.selected.and_then(|index| snap.devices.get(index)).is_some()
            && !self.settings.capture_application.as_ref().is_some_and(|path| path.is_empty())
            && !matches!(snap.status, AppStatus::Connecting | AppStatus::Discovering)
            && !selected_is_live;
        let width = ui.available_width();
        if connected && selected_is_live {
            if theme::player_button(ui, "Stop casting", width, false).clicked() {
                self.backend.send(Command::Disconnect);
            }
        } else if connected {
            ui.horizontal(|ui| {
                let button_width = (width - ui.spacing().item_spacing.x) * 0.5;
                if ui
                    .add_enabled_ui(can_connect, |ui| {
                        theme::player_button(ui, "Switch", button_width, true)
                    })
                    .inner
                    .clicked()
                {
                    self.backend.send(Command::Connect);
                }
                if theme::player_button(ui, "Stop casting", button_width, false).clicked() {
                    self.backend.send(Command::Disconnect);
                }
            });
        } else {
            let label = if snap.status == AppStatus::Connecting {
                "Connecting…"
            } else {
                if snap.devices.is_empty() { "Find a speaker first" }
                else if snap.selected.is_none() { "Select a speaker first" }
                else if self.settings.capture_application.as_ref().is_some_and(|path| path.is_empty()) { "Choose an app in Settings" }
                else { "Connect to speaker" }
            };
            if ui
                .add_enabled_ui(can_connect, |ui| {
                    theme::player_button(ui, label, width, true)
                })
                .inner
                .clicked()
            {
                self.backend.send(Command::Connect);
            }
        }
    }

    fn ui_settings(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        ui.horizontal(|ui| {
            if theme::control_button(ui, theme::ControlIcon::Back, false, true, "Back to player").clicked() {
                self.page = Page::Main;
            }
            ui.add_space(8.0);
            ui.label(theme::large_title("Settings"));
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
                ui.label(theme::caption("Compact player keeps several speakers in view. Split view puts speakers beside the player and adapts when the window is narrow."));
                ui.add_space(8.0);
            });
            // Playback
            theme::settings_group(ui, "Capture", |ui| {
                ui.add_space(8.0);
                let before_source = self.settings.capture_application.clone();
                let before_pid = self.settings.capture_application_pid;
                let source_index = usize::from(before_source.is_some());
                let supported = airplay_windows_capture::process_capture_supported();
                if let Some(index) = theme::segmented_available(ui, "audio_source", &["System audio", "One app"], source_index, |i| i == 0 || supported) {
                    if index == 0 { self.settings.capture_application = None; self.settings.capture_application_pid = None; }
                    else if supported && before_source.is_none() { self.settings.capture_application = Some(String::new()); }
                }
                ui.add_space(10.0);
                if self.settings.capture_application.is_some() {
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
                    let mut selected = self.settings.capture_application.clone().unwrap_or_default();
                    let available = first_load || self.audio_apps.iter().any(|app| app.executable == selected);
                    let label = if selected.is_empty() { "Choose an app".into() }
                        else if available { application_name(&selected) }
                        else { format!("{} · not available", application_name(&selected)) };
                    egui::ComboBox::from_id_salt("capture_application")
                        .selected_text(truncate(&label, 38)).width(ui.available_width())
                        .show_ui(ui, |ui| {
                            for app in &self.audio_apps {
                                let multiple = self.audio_apps.iter().filter(|other| other.executable == app.executable).count() > 1;
                                let name = if multiple { format!("{} · {}", app.name, app.process_id) } else { app.name.clone() };
                                let selected_row = selected == app.executable && self.settings.capture_application_pid.is_none_or(|pid| pid == app.process_id);
                                if ui.selectable_label(selected_row, name).on_hover_text(&app.executable).clicked() {
                                    selected = app.executable.clone();
                                    self.settings.capture_application_pid = Some(app.process_id);
                                }
                            }
                        });
                    self.settings.capture_application = Some(selected);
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
                let mut sel = self.settings.capture_device.clone();
                let label = if sel.trim().is_empty() {
                    "Windows default (recommended)".to_string()
                } else {
                    sel.clone()
                };
                egui::ComboBox::from_id_salt("capture_device")
                    .selected_text(truncate(&label, 42))
                    .width(ui.available_width().max(180.0))
                    .show_ui(ui, |ui| {
                        if ui
                            .selectable_label(sel.is_empty(), "Windows default (recommended)")
                            .clicked()
                        {
                            sel.clear();
                        }
                        for d in &devices {
                            let mut name = d.name.clone();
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
                if sel != self.settings.capture_device {
                    self.settings.capture_device = sel;
                    self.mark_dirty();
                    self.backend
                        .send(Command::ApplySettings(self.settings.clone()));
                }
                ui.add_space(6.0);
                ui.label(theme::caption(
                    "Cast everything playing through this output, including system sounds. Audio also keeps playing on the PC.",
                ));
                if !supported { ui.label(theme::caption("One-app capture needs Windows 11 or Windows build 20348 or later.")); }
                }
                if self.settings.capture_application != before_source || self.settings.capture_application_pid != before_pid {
                    self.mark_dirty();
                    self.backend.send(Command::ApplySettings(self.settings.clone()));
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
                    "Applies on next Connect when this PC sends to a HomePod or Xbox. \
                     Incoming AirPlay (phone > this PC) always follows the sender clock \
                     so Apple Music lyrics stay lined up.",
                ));
                ui.add_space(12.0);
                // Separator in card coordinates (not window x=0).
                let sep_rect = ui.available_rect_before_wrap();
                let y = ui.cursor().top();
                ui.painter().hline(
                    sep_rect.x_range(),
                    y,
                    egui::Stroke::new(1.0, theme::SEPARATOR),
                );
                ui.add_space(12.0);
                ui.label(theme::body("Receiver mode"));
                ui.add_space(6.0);
                let modes: Vec<&str> = if self.settings.developer_mode {
                    ReceiverMode::all().iter().map(|m| m.label()).collect()
                } else {
                    ReceiverMode::all()
                        .iter()
                        .filter(|m| **m != ReceiverMode::Compatible)
                        .map(|m| m.label())
                        .collect()
                };
                let mode_list: Vec<ReceiverMode> = if self.settings.developer_mode {
                    ReceiverMode::all().to_vec()
                } else {
                    ReceiverMode::all()
                        .iter()
                        .copied()
                        .filter(|m| *m != ReceiverMode::Compatible)
                        .collect()
                };
                let sel = mode_list
                    .iter()
                    .position(|m| *m == self.settings.receiver_mode)
                    .unwrap_or(0);
                let label_refs: Vec<&str> = modes.clone();
                if let Some(i) = theme::segmented(ui, "receiver", &label_refs, sel) {
                    if let Some(m) = mode_list.get(i).copied() {
                        self.settings.receiver_mode = m;
                        self.mark_dirty();
                        self.backend
                            .send(Command::SetReceiverProfile(m.to_core()));
                        ui.ctx().request_repaint();
                    }
                }
                ui.add_space(6.0);
                ui.label(theme::caption(self.settings.receiver_mode.hint()));
                ui.label(theme::caption(
                    "Tip: leave on Auto — Xbox always uses FairPlay; HomePod uses HAP.",
                ));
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
                        self.backend.send(Command::SetReceiveEnabled(rx));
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
                let mut name = self.settings.receive_name.clone();
                let resp = ui.add(
                    egui::TextEdit::singleline(&mut name)
                        .desired_width(f32::INFINITY)
                        .hint_text("HomeCast"),
                );
                if resp.changed() {
                    self.settings.receive_name = name.trim().to_string();
                    if self.settings.receive_name.is_empty() {
                        self.settings.receive_name = "HomeCast".into();
                    }
                    self.mark_dirty();
                }
                if resp.lost_focus() && self.settings.receive_enabled {
                    // Restart advertise with new name.
                    self.backend
                        .send(Command::ApplySettings(self.settings.clone()));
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
                if resp.changed() {
                    self.settings.airplay_password = pw;
                    self.mark_dirty();
                    self.backend
                        .send(Command::ApplySettings(self.settings.clone()));
                }
                ui.add_space(6.0);
                ui.label(theme::caption(
                    "Used when Home app has Require Password on. Stored only in \
                     %AppData%\\HomeCast. Pairing PIN 3939 is separate (open-network).",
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
                theme::settings_row(ui, "Desktop + Start Menu", true, |ui| {
                    let has = crate::startup::start_menu_shortcut_exists();
                    let label = if has { "Refresh" } else { "Install" };
                    if ui.button(label).clicked() {
                        match crate::startup::install_app_shortcuts() {
                            Ok(()) => tracing::info!("Desktop + Start Menu shortcuts ready"),
                            Err(e) => tracing::warn!("Shortcuts: {e:#}"),
                        }
                        ui.ctx().request_repaint();
                    }
                });
                ui.label(theme::caption(
                    "Install once, then open HomeCast from the Desktop or Start Menu \
                     (no command window).",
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
                                tracing::warn!("Start with Windows: {e}");
                            }
                        }
                        ui.ctx().request_repaint();
                    }
                });
            });

            // Appearance
            theme::settings_group(ui, "Appearance", |ui| {
                ui.add_space(8.0);
                ui.label(theme::body("Presentation"));
                ui.add_space(6.0);
                let sel = if self.settings.ui_mode == UiMode::Window {
                    0
                } else {
                    1
                };
                if let Some(i) = theme::segmented(ui, "presentation", &["Window", "Tray"], sel) {
                    if i == 0 {
                        self.settings.ui_mode = UiMode::Window;
                        self.mark_dirty();
                        crate::tray::native_show_window();
                        ctx.send_viewport_cmd(ViewportCommand::Visible(true));
                    } else {
                        self.settings.ui_mode = UiMode::Tray;
                        self.mark_dirty();
                        crate::tray::native_hide_window();
                        ctx.send_viewport_cmd(ViewportCommand::Visible(false));
                    }
                    ui.ctx().request_repaint();
                }
                ui.add_space(8.0);
                if self.tray.is_none() {
                    ui.label(theme::caption("Tray icon unavailable on this system"));
                }
                ui.add_space(4.0);
            });

            // Advanced
            theme::settings_group(ui, "Advanced", |ui| {
                let mut dev = self.settings.developer_mode;
                theme::settings_row(ui, "Developer mode", true, |ui| {
                    let r = theme::toggle(ui, &mut dev);
                    if r.changed() || r.clicked() {
                        self.settings.developer_mode = dev;
                        self.mark_dirty();
                        ui.ctx().request_repaint();
                    }
                });
                ui.add_space(6.0);
                if let Ok(dir) = Settings::log_dir() {
                    ui.label(theme::caption(format!("Logs: {}", dir.display())));
                }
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
    if !ui.rect_contains_pointer(rect) { return 0.0; }
    ui.input_mut(|input| {
        let mut amount = 0.0;
        let mut consumed = false;
        input.events.retain(|event| {
            if let egui::Event::MouseWheel { unit, delta, modifiers } = event {
                if delta.y != 0.0 && !modifiers.ctrl && !modifiers.command {
                    let step = if modifiers.shift { 1.0 } else { 3.0 };
                    amount += delta.y * match unit {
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
        assert!(user_facing_error("HomePod HAP + skip ANNOUNCE: TCP connect: Failed to connect").contains("isn't responding"));
        assert!(user_facing_error("401 Unauthorized").contains("Settings > Speaker password"));
        assert!(user_facing_error("WASAPI capture device unavailable").contains("Audio source"));
        assert!(!user_facing_error("protocol failure with secret raw value").contains("secret"));
        assert!(!user_facing_error("HomePod HAP + skip ANNOUNCE — early eof").contains("refused pairing"));
        assert!(user_facing_error("HomePod HAP + skip ANNOUNCE — Buffered SETPEERS response failed: early eof").contains("playback clock"));
        assert!(user_facing_error("HomePod HAP + skip ANNOUNCE — HAP pair-setup failed: peer rejected").contains("refused pairing"));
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
            let mut app = HomeCastApp::new(BackendHandle::for_ui_test(), Settings {
                volume_db: volume_db(50.0), muted: true, ..Settings::default()
            }, None);
            let ctx = egui::Context::default();
            theme::apply_style(&ctx);
            for frame in 0..2 {
                let _ = ctx.run(egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(400.0, 100.0))),
                    events: if frame == 1 { vec![
                        egui::Event::PointerMoved(egui::pos2(120.0, if hover { 24.0 } else { 80.0 })),
                        egui::Event::MouseWheel { unit: egui::MouseWheelUnit::Line, delta: egui::vec2(0.0, delta), modifiers: egui::Modifiers { shift, ..Default::default() } },
                    ] } else { vec![] }, ..Default::default()
                }, |ctx| { egui::CentralPanel::default().show(ctx, |ui| app.ui_volume(ui)); });
            }
            assert!((volume_percent(app.settings.volume_db) - expected).abs() < 0.01, "hover={hover} delta={delta} shift={shift}");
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
                [AppStatus::Connected, AppStatus::Disconnected, AppStatus::Discovering, AppStatus::Error].into_iter().map(move |status| (receive, status))
            }) {
                let settings = Settings {
                    player_layout: layout,
                    developer_mode: true,
                    receive_enabled: receive,
                    ..Settings::default()
                };
                let mut app = HomeCastApp::new(BackendHandle::for_ui_test(), settings, None);
                let mut snap = UiSnapshot { status: AppStatus::Connected, receive_running: receive, connected_name: Some("Bedroom with a very long speaker name".into()), now_playing_title: Some("A track title that wraps across several lines if it is not constrained to fit the player".into()), ..UiSnapshot::default() };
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
    if snap.status != AppStatus::Connected { return false; }
    match command {
        crate::media::MediaCommand::Play => snap.media_controls.play,
        crate::media::MediaCommand::Pause => snap.media_controls.pause,
        crate::media::MediaCommand::PlayPause => if snap.media_playing { snap.media_controls.pause } else { snap.media_controls.play },
        crate::media::MediaCommand::Previous => snap.media_controls.previous,
        crate::media::MediaCommand::Next => snap.media_controls.next,
    }
}

fn player_copy(snap: &UiSnapshot) -> (&'static str, String, String) {
    match snap.status {
        AppStatus::Connected => {
            let title = snap.now_playing_title.as_deref().filter(|title| !title.trim().is_empty());
            if let Some(title) = title {
                (if snap.media_playing { "NOW PLAYING" } else { "PAUSED" }, title.into(),
                 snap.now_playing_artist.clone().filter(|artist| !artist.trim().is_empty()).unwrap_or_else(|| "System audio from this PC".into()))
            } else {
                ("", "Ready for audio".into(), "Play audio in any app on this PC.".into())
            }
        }
        AppStatus::Discovering => ("", "Finding speakers…".into(), String::new()),
        AppStatus::Connecting => ("", if snap.reconnecting { "Reconnecting…" } else { "Connecting…" }.into(),
            snap.selected.and_then(|i| snap.devices.get(i)).map(|d| d.name.clone()).unwrap_or_default()),
        AppStatus::Error if snap.error_code != crate::backend::ErrorCode::NoDevices =>
            ("", if snap.error_code == crate::backend::ErrorCode::Capture { "Audio unavailable" } else { "Couldn't connect" }.into(), user_facing_error(&snap.error_detail)),
        _ if snap.devices.is_empty() => ("", "Your audio, anywhere".into(), "Find an AirPlay speaker below.".into()),
        _ if snap.selected.and_then(|index| snap.devices.get(index)).is_some() =>
            ("", "Ready to cast".into(), "System audio from this PC".into()),
        _ => ("", "Choose a speaker".into(), "Your audio is ready.".into()),
    }
}

fn application_name(path: &str) -> String {
    if path.is_empty() { return "Choose an app".into(); }
    let stem = std::path::Path::new(path).file_stem().unwrap_or_default().to_string_lossy();
    match stem.to_ascii_lowercase().as_str() {
        "chrome" => "Google Chrome".into(), "msedge" => "Microsoft Edge".into(), "brave" => "Brave".into(),
        "spotify" => "Spotify".into(), "itunes" => "iTunes".into(), "vlc" => "VLC".into(), _ => stem.into_owned(),
    }
}

fn user_facing_error(detail: &str) -> String {
    let d = detail.to_lowercase();
    if d.contains("choose an audio app") { return "Choose an audio app in Settings > Capture.".into(); }
    if d.contains("several copies") { return "Choose an app instance in Settings > Capture.".into(); }
    if d.contains("audio app changed") { return "Choose your audio app again in Settings > Capture.".into(); }
    if d.contains("audio app is not running") || d.contains("audio app closed") { return "Open your selected audio app, then reconnect.".into(); }
    if d.contains("one-app capture requires") { return "One-app capture needs a newer version of Windows. Choose System audio in Settings.".into(); }
    if d.contains("no airplay") || d.contains("no device") {
        return "No speakers found. Check the speaker's network, then search again.".into();
    }
    if d.contains("cannot send to itself") {
        return "Choose a speaker on another device. HomeCast can't cast back to this PC.".into();
    }
    if d.contains("capture") || d.contains("wasapi") || d.contains("loopback") {
        return "Windows audio capture couldn't start. Check Settings > Audio source, then reconnect.".into();
    }
    if d.contains("tcp connect") || d.contains("failed to connect") || d.contains("connection lost") || d.contains("timeout") || d.contains("timed out") {
        return "The speaker isn't responding. Check its network, then try Connect again.".into();
    }
    if d.contains("password") || d.contains("401") || d.contains("unauthorized") {
        return "This speaker needs a password. Add it in Settings > Speaker password.".into();
    }
    if d.contains("fairplay") || d.contains("fairplay_sap") {
        return "AirServer needs its audio helper. Place fairplay_sap.exe next to HomeCast.exe, then retry.".into();
    }
    if d.contains("buffered setpeers") || d.contains("buffered anchor") || d.contains("setrateanchorti") || d.contains("ptp delay probes") {
        return "The speaker couldn't start the playback clock. Reconnect, or use normal playback.".into();
    }
    if d.contains("early eof") || d.contains("peer closed") || d.contains("connection reset") || d.contains("broken pipe") {
        return "The speaker closed the connection during setup. Try Connect again.".into();
    }
    if d.contains("pair-setup failed") || d.contains("pair-verify failed") || d.contains("pairing failed")
        || d.contains("pairing rejected") || d.contains("pair-setup rejected") || d.contains("pair-verify rejected") {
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
        let mut tray_msgs = crate::tray::take_pending();
        if let Some(tray) = &self.tray {
            while let Ok(msg) = tray.rx.try_recv() {
                tray_msgs.push(msg);
            }
        }
        if crate::tray::quit_requested() {
            self.quit_requested = true;
        }

        for msg in tray_msgs {
            match msg {
                TrayMsg::ShowWindow => {
                    self.settings.ui_mode = UiMode::Window;
                    self.mark_dirty();
                    ctx.send_viewport_cmd(ViewportCommand::Visible(true));
                    ctx.send_viewport_cmd(ViewportCommand::Focus);
                    ctx.request_repaint();
                }
                TrayMsg::Connect => self.backend.send(Command::Connect),
                TrayMsg::Disconnect => self.backend.send(Command::Disconnect),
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
            if self.settings.ui_mode == UiMode::Tray && self.tray.is_some() {
                ctx.send_viewport_cmd(ViewportCommand::CancelClose);
                crate::tray::native_hide_window();
                ctx.send_viewport_cmd(ViewportCommand::Visible(false));
            }
        }

        ctx.request_repaint_after(std::time::Duration::from_millis(500));

        let snap = self.backend.snapshot();
        self.sync_art_texture(ctx, &snap);

        // Persist last device when connected
        if snap.status == AppStatus::Connected {
            if let Some(ref name) = snap.connected_name {
                let mut changed = false;
                if self.settings.last_device_name.as_deref() != Some(name.as_str()) {
                    self.settings.last_device_name = Some(name.clone());
                    changed = true;
                }
                if let Some(idx) = snap.selected {
                    if let Some(d) = snap.devices.get(idx) {
                        if self.settings.last_device_host.as_deref() != Some(d.host.as_str()) {
                            self.settings.last_device_host = Some(d.host.clone());
                            changed = true;
                        }
                        if self.settings.last_device_ip.as_deref() != Some(d.ip_display.as_str()) {
                            self.settings.last_device_ip = Some(d.ip_display.clone());
                            changed = true;
                        }
                        if self.settings.last_device_port != Some(d.port) {
                            self.settings.last_device_port = Some(d.port);
                            changed = true;
                        }
                    }
                }
                if changed {
                    self.mark_dirty();
                }
            }
        }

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
                Page::Settings => self.ui_settings(ui, ctx),
            });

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
        let _ = self.settings.save();
        self.backend
            .shutdown_blocking(std::time::Duration::from_millis(1500));
    }
}
