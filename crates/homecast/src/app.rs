//! HomeCast main window — Apple-adjacent product UI (egui).

use eframe::egui::{self, Color32, TextureHandle, TextureOptions, ViewportCommand};
use egui::{ColorImage, Sense, Vec2};

use crate::backend::{AppStatus, BackendHandle, Command, UiSnapshot};
use crate::settings::{LatencyProfile, ReceiverMode, Settings, UiMode};
use crate::theme::{self, ACCENT, DANGER, LABEL, SECONDARY, SUCCESS, WARNING};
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
    art_fp: String,
    capture_list: Vec<airplay_windows_capture::AudioDevice>,
    capture_list_at: Option<std::time::Instant>,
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
            art_fp: String::new(),
            capture_list: Vec::new(),
            capture_list_at: None,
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

    fn status_pill_label(status: AppStatus, reconnecting: bool) -> (&'static str, Color32) {
        if reconnecting {
            return ("Reconnecting", WARNING);
        }
        match status {
            AppStatus::Disconnected => ("Ready", SECONDARY),
            AppStatus::Discovering => ("Searching", WARNING),
            AppStatus::Connecting => ("Connecting", WARNING),
            AppStatus::Connected => ("Live", SUCCESS),
            AppStatus::Error => ("Error", DANGER),
        }
    }

    fn ui_main(&mut self, ui: &mut egui::Ui, snap: &UiSnapshot) {
        // Content scrolls independently of the always-visible connection footer.
        egui::ScrollArea::vertical()
            .auto_shrink([false, false])
            .show(ui, |ui| {
                self.ui_main_inner(ui, snap);
            });
    }

    fn ui_main_inner(&mut self, ui: &mut egui::Ui, snap: &UiSnapshot) {
        let connected = snap.status == AppStatus::Connected;
        // Slightly smaller art so more of the page fits without scrolling.
        let art_size = 168.0;

        // ── Hero card ────────────────────────────────────────────────────
        theme::card().show(ui, |ui| {
            ui.vertical_centered(|ui| {
                // Artwork
                if let Some(tex) = &self.art_tex {
                    theme::paint_art_texture(ui, tex, art_size);
                } else {
                    theme::paint_art_placeholder(ui, art_size);
                }
                ui.add_space(16.0);

                // Title / artist
                if connected {
                    let title = snap
                        .now_playing_title
                        .as_deref()
                        .filter(|s| !s.is_empty())
                        .unwrap_or("System Audio");
                    let artist = snap
                        .now_playing_artist
                        .as_deref()
                        .filter(|s| !s.is_empty())
                        .unwrap_or("HomeCast");
                    ui.label(theme::large_title(truncate(title, 48)));
                    ui.add_space(4.0);
                    ui.label(theme::callout(truncate(artist, 56)));
                } else {
                    ui.label(theme::large_title("Choose a speaker"));
                    ui.add_space(4.0);
                    ui.label(theme::callout("System audio → AirPlay"));
                }

                ui.add_space(10.0);

                // Destination + status pill
                ui.horizontal(|ui| {
                    let (pill_text, pill_color) =
                        Self::status_pill_label(snap.status, snap.reconnecting);
                    theme::status_pill(ui, pill_text, pill_color);
                    if let Some(name) = &snap.connected_name {
                        ui.add_space(8.0);
                        ui.label(theme::callout(format!("Playing on {name}")));
                    } else if snap.status == AppStatus::Error && self.settings.developer_mode {
                        let short = snap.error_detail.lines().next().unwrap_or("Error");
                        ui.label(theme::caption(truncate(short, 40)));
                    }
                });

                // Transport (only when connected)
                if connected {
                    ui.add_space(16.0);
                    ui.horizontal(|ui| {
                        let gap = (ui.available_width() - 3.0 * 56.0).max(0.0) / 2.0;
                        ui.add_space(gap);
                        if theme::icon_circle_button(ui, "⏮", 56.0)
                            .on_hover_text("Previous")
                            .clicked()
                        {
                            self.backend.send(Command::MediaControl(
                                crate::media::MediaCommand::Previous,
                            ));
                        }
                        ui.add_space(12.0);
                        let play_icon = if snap.media_playing { "⏸" } else { "▶" };
                        if theme::icon_circle_button(ui, play_icon, 56.0)
                            .on_hover_text(if snap.media_playing {
                                "Pause"
                            } else {
                                "Play"
                            })
                            .clicked()
                        {
                            self.backend.send(Command::MediaControl(
                                crate::media::MediaCommand::PlayPause,
                            ));
                        }
                        ui.add_space(12.0);
                        if theme::icon_circle_button(ui, "⏭", 56.0)
                            .on_hover_text("Next")
                            .clicked()
                        {
                            self.backend
                                .send(Command::MediaControl(crate::media::MediaCommand::Next));
                        }
                    });

                    ui.add_space(14.0);
                    // Volume
                    ui.horizontal(|ui| {
                        ui.label(theme::body("🔊"));
                        let mut slider_val = self.settings.volume_db.clamp(-30.0, 0.0);
                        let resp = ui.add(
                            egui::Slider::new(&mut slider_val, -30.0..=0.0)
                                .show_value(false)
                                .trailing_fill(true),
                        );
                        if resp.changed() {
                            self.settings.volume_db = slider_val;
                            self.mark_dirty();
                            self.backend.send(Command::SetVolumeDb(slider_val));
                        }
                        let mut muted = self.settings.muted;
                        if ui.selectable_label(muted, if muted { "Muted" } else { "Mute" }).clicked()
                        {
                            muted = !muted;
                            self.settings.muted = muted;
                            self.mark_dirty();
                            self.backend.send(Command::SetMuted(muted));
                        }
                    });
                }

                // Developer stats
                if self.settings.developer_mode && connected {
                    ui.add_space(8.0);
                    let path = snap
                        .connect_path
                        .as_deref()
                        .unwrap_or("—");
                    ui.label(theme::caption(format!(
                        "{:.0} pkt/s · total {} · underruns {} · ctrl_udp {} · delay {} ms",
                        snap.packets_per_sec,
                        snap.packets,
                        snap.underruns,
                        snap.control_pkts,
                        snap.render_delay_ms
                    )));
                    ui.label(theme::caption(truncate(path, 64)));
                }
            });
        });

        ui.add_space(16.0);

        // ── Receive (R0 speaker) ──────────────────────────────────────────
        if snap.receive_running || self.settings.receive_enabled {
            theme::card().show(ui, |ui| {
                ui.horizontal(|ui| {
                    let (label, color) = if snap.receive_session_active {
                        ("Receiving", SUCCESS)
                    } else if snap.receive_hap_paired {
                        ("Paired", SUCCESS)
                    } else if snap.receive_advertising {
                        ("Advertising", ACCENT)
                    } else if snap.receive_running {
                        ("Receiver", WARNING)
                    } else {
                        ("Receive off", SECONDARY)
                    };
                    theme::status_pill(ui, label, color);
                    ui.add_space(8.0);
                    ui.label(theme::body(if snap.receive_name.is_empty() {
                        self.settings.receive_name.as_str()
                    } else {
                        snap.receive_name.as_str()
                    }));
                });
                ui.add_space(4.0);
                ui.label(theme::caption(format!(
                    "RAOP :{} · AirPlay :{} · RTP {} · PIN {}",
                    snap.receive_port,
                    if snap.receive_airplay_port == 0 {
                        7000
                    } else {
                        snap.receive_airplay_port
                    },
                    snap.receive_rtp_packets,
                    if snap.receive_setup_pin.is_empty() {
                        "3939"
                    } else {
                        snap.receive_setup_pin.as_str()
                    }
                )));
                ui.label(theme::caption(if snap.receive_last_event.is_empty() {
                    "waiting — other PC: HomeCast → this name · iPhone: Control Center → AirPlay"
                } else {
                    snap.receive_last_event.as_str()
                }));
                if let Some(c) = &snap.receive_last_client {
                    ui.label(theme::caption(format!("Client {c}")));
                }
            });
            ui.add_space(16.0);
        }

        // ── Speakers ─────────────────────────────────────────────────────
        ui.horizontal(|ui| {
            ui.label(theme::title2("Speakers"));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if theme::icon_circle_button(ui, "↻", 32.0)
                    .on_hover_text("Refresh")
                    .clicked()
                {
                    self.backend.send(Command::Discover);
                }
            });
        });
        ui.add_space(8.0);

        theme::card().show(ui, |ui| {
            egui::ScrollArea::vertical()
                .max_height(180.0)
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
                                ui.label(theme::caption("Tap refresh to search again"));
                            }
                            ui.add_space(20.0);
                        });
                    } else {
                        let n = snap.devices.len();
                        for (i, dev) in snap.devices.iter().enumerate() {
                            let selected = snap.selected == Some(i);
                            let is_live = connected
                                && snap.connected_ip.as_deref() == Some(dev.ip_display.as_str())
                                && snap.connected_port == Some(dev.port);

                            let row_h = 52.0;
                            let (rect, resp) =
                                ui.allocate_exact_size(Vec2::new(ui.available_width(), row_h), Sense::click());
                            if resp.clicked() {
                                self.backend.send(Command::Select(i));
                            }
                            if resp.double_clicked() && !is_live {
                                self.backend.send(Command::Select(i));
                                self.backend.send(Command::Connect);
                            }

                            let bg = if selected {
                                Color32::from_rgba_unmultiplied(10, 132, 255, 40)
                            } else if resp.hovered() {
                                theme::FILL
                            } else {
                                Color32::TRANSPARENT
                            };
                            ui.painter().rect_filled(
                                rect,
                                egui::CornerRadius::same(theme::RADIUS_ROW as u8),
                                bg,
                            );

                            // Glyph
                            let glyph = theme::kind_glyph(&dev.kind_label);
                            let galley = ui.painter().layout_no_wrap(
                                glyph.into(),
                                egui::FontId::proportional(18.0),
                                if selected { ACCENT } else { SECONDARY },
                            );
                            ui.painter().galley(
                                egui::pos2(rect.left() + 12.0, rect.center().y - galley.size().y * 0.5),
                                galley,
                                if selected { ACCENT } else { SECONDARY },
                            );

                            // Name
                            let name = if self.settings.developer_mode {
                                format!("{}  ·  {}:{}", dev.name, dev.ip_display, dev.port)
                            } else {
                                dev.name.clone()
                            };
                            let name_g = ui.painter().layout_no_wrap(
                                name,
                                egui::FontId::proportional(15.0),
                                LABEL,
                            );
                            ui.painter().galley(
                                egui::pos2(rect.left() + 40.0, rect.center().y - name_g.size().y * 0.5 - 7.0),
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
                                dev.kind_label.clone()
                            };
                            let sub_g = ui.painter().layout_no_wrap(
                                sub,
                                egui::FontId::proportional(12.0),
                                SECONDARY,
                            );
                            ui.painter().galley(
                                egui::pos2(rect.left() + 40.0, rect.center().y + 4.0),
                                sub_g,
                                SECONDARY,
                            );

                            // Trailing
                            if is_live {
                                let live = ui.painter().layout_no_wrap(
                                    "Live".into(),
                                    egui::FontId::proportional(12.0),
                                    SUCCESS,
                                );
                                ui.painter().galley(
                                    egui::pos2(
                                        rect.right() - live.size().x - 14.0,
                                        rect.center().y - live.size().y * 0.5,
                                    ),
                                    live,
                                    SUCCESS,
                                );
                            } else if selected {
                                let chk = ui.painter().layout_no_wrap(
                                    "✓".into(),
                                    egui::FontId::proportional(16.0),
                                    ACCENT,
                                );
                                ui.painter().galley(
                                    egui::pos2(
                                        rect.right() - chk.size().x - 14.0,
                                        rect.center().y - chk.size().y * 0.5,
                                    ),
                                    chk,
                                    ACCENT,
                                );
                            }

                            if i + 1 < n {
                                let y = rect.bottom();
                                ui.painter().hline(
                                    (rect.left() + 40.0)..=rect.right(),
                                    y,
                                    egui::Stroke::new(1.0, theme::SEPARATOR),
                                );
                            }
                        }
                    }
                });
        });

    }

    fn ui_connection_actions(&mut self, ui: &mut egui::Ui, snap: &UiSnapshot) {
        let connected = snap.status == AppStatus::Connected;
        let selected_is_live = snap.selected.and_then(|i| snap.devices.get(i)).is_some_and(|d| {
            connected && snap.connected_ip.as_deref() == Some(d.ip_display.as_str())
                && snap.connected_port == Some(d.port)
        });
        let can_connect = snap.selected.is_some()
            && !matches!(
                snap.status,
                AppStatus::Connecting | AppStatus::Discovering
            )
            && !selected_is_live;

        if connected && selected_is_live {
            if theme::secondary_button(ui, "Stop", true).clicked() {
                self.backend.send(Command::Disconnect);
            }
        } else if connected && !selected_is_live {
            let r = theme::primary_button(ui, "Switch", can_connect);
            if can_connect && r.clicked() {
                self.backend.send(Command::Connect);
            }
            ui.add_space(8.0);
            if theme::secondary_button(ui, "Stop", true).clicked() {
                self.backend.send(Command::Disconnect);
            }
        } else {
            let label = if snap.status == AppStatus::Connecting {
                "Connecting…"
            } else {
                "Connect"
            };
            let r = theme::primary_button(ui, label, can_connect);
            if can_connect && r.clicked() {
                self.backend.send(Command::Connect);
            }
        }

        if snap.status == AppStatus::Error {
            ui.add_space(8.0);
            if self.settings.developer_mode {
                ui.label(theme::caption(format!(
                    "{} — {}",
                    snap.error_code.dev_label(),
                    truncate(&snap.error_detail, 120)
                )));
            } else {
                ui.label(theme::caption(user_facing_error(&snap.error_detail)));
            }
        }
    }

    fn ui_settings(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        ui.horizontal(|ui| {
            if theme::icon_circle_button(ui, "‹", 32.0).clicked() {
                self.page = Page::Main;
            }
            ui.add_space(8.0);
            ui.label(theme::large_title("Settings"));
        });
        ui.add_space(16.0);

        egui::ScrollArea::vertical().show(ui, |ui| {
            // Playback
            theme::settings_group(ui, "Capture", |ui| {
                ui.add_space(8.0);
                ui.label(theme::body("What you hear"));
                ui.add_space(6.0);
                let stale = self
                    .capture_list_at
                    .is_none_or(|t| t.elapsed() > std::time::Duration::from_secs(4));
                if stale {
                    self.capture_list =
                        airplay_windows_capture::enumerate_loopback_devices().unwrap_or_default();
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
                    "Loopback of this output. Switching while connected swaps capture \
                     without dropping the speaker session. PC speakers still play — that mix \
                     is what gets sent. Use headphones or turn the amp down if you only want \
                     the AirPlay speaker.",
                ));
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
                     Incoming AirPlay (phone → this PC) always follows the sender clock \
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
                     AirPlay here (Control Center → AirPlay). Pair with PIN 3939 if asked. \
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

fn user_facing_error(detail: &str) -> String {
    let d = detail.to_lowercase();
    if d.contains("password") || d.contains("401") || d.contains("unauthorized") {
        return "This speaker needs a password. Add it under Settings → Speaker password."
            .into();
    }
    if d.contains("pair") || d.contains("3939") || d.contains("hap") {
        return "Pairing failed. Home app → Speakers & TV → Anyone on the Same Network \
                (or set the speaker password in Settings)."
            .into();
    }
    if d.contains("fairplay") || d.contains("fairplay_sap") {
        return "Xbox / AirServer needs fairplay_sap.exe next to HomeCast.exe.".into();
    }
    if d.contains("timeout") || d.contains("timed out") {
        return "The speaker did not respond. Check Wi‑Fi and try Connect again.".into();
    }
    if d.contains("cannot send to itself") {
        return "HomeCast cannot send to this PC. Use another computer or an iPhone.".into();
    }
    let first = detail.lines().next().unwrap_or(detail).trim();
    if first.is_empty() {
        "Couldn’t connect. Check the speaker and try again.".into()
    } else {
        truncate(first, 140)
    }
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
                .show(ctx, |ui| self.ui_connection_actions(ui, &snap));
        }

        egui::CentralPanel::default()
            .frame(theme::page_frame())
            .show(ctx, |ui| match self.page {
                Page::Main => {
                    ui.horizontal(|ui| {
                        ui.label(theme::title2("HomeCast"));
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if theme::icon_circle_button(ui, "⚙", 34.0)
                                .on_hover_text("Settings")
                                .clicked()
                            {
                                self.page = Page::Settings;
                            }
                        });
                    });
                    ui.add_space(12.0);
                    self.ui_main(ui, &snap);
                }
                Page::Settings => self.ui_settings(ui, ctx),
            });

        self.flush_settings_if_needed();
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
