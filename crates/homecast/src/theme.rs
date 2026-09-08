//! Apple-adjacent design tokens and widgets for HomeCast (egui).

use eframe::egui::{self, Color32, CornerRadius, Frame, Margin, RichText, Sense, Stroke, Vec2};
use egui::{pos2, Rect, Ui};

// ── Color tokens (dark, Music / Control Center–adjacent) ────────────────────

pub const BG: Color32 = Color32::from_rgb(0x0B, 0x0B, 0x0F);
pub const SURFACE: Color32 = Color32::from_rgb(0x1C, 0x1C, 0x1E);
pub const SURFACE_ELEVATED: Color32 = Color32::from_rgb(0x2C, 0x2C, 0x2E);
/// Soft hairline (approx white @ 11%).
pub const SEPARATOR: Color32 = Color32::from_rgb(0x3A, 0x3A, 0x3C);
pub const LABEL: Color32 = Color32::from_rgb(0xF5, 0xF5, 0xF7);
pub const SECONDARY: Color32 = Color32::from_rgb(0x8E, 0x8E, 0x93);
pub const TERTIARY: Color32 = Color32::from_rgb(0x63, 0x63, 0x66);
pub const ACCENT: Color32 = Color32::from_rgb(0x0A, 0x84, 0xFF);
pub const ACCENT_PRESSED: Color32 = Color32::from_rgb(0x00, 0x6E, 0xD6);
pub const SUCCESS: Color32 = Color32::from_rgb(0x30, 0xD1, 0x58);
pub const WARNING: Color32 = Color32::from_rgb(0xFF, 0xD6, 0x0A);
pub const DANGER: Color32 = Color32::from_rgb(0xFF, 0x45, 0x3A);
/// Subtle fill (approx white @ 10%).
pub const FILL: Color32 = Color32::from_rgb(0x2A, 0x2A, 0x2E);
pub const FILL_STRONG: Color32 = Color32::from_rgb(0x3A, 0x3A, 0x3E);

pub const RADIUS_CARD: f32 = 16.0;
pub const RADIUS_ROW: f32 = 12.0;
pub const RADIUS_PILL: f32 = 100.0;
pub const MARGIN: f32 = 20.0;
pub const BTN_H: f32 = 46.0;

// ── Global style ────────────────────────────────────────────────────────────

pub fn apply_style(ctx: &egui::Context) {
    let mut style = (*ctx.style()).clone();
    let mut v = egui::Visuals::dark();
    v.dark_mode = true;
    v.panel_fill = BG;
    v.window_fill = BG;
    v.extreme_bg_color = SURFACE;
    v.faint_bg_color = SURFACE_ELEVATED;
    v.widgets.noninteractive.bg_fill = SURFACE;
    v.widgets.inactive.bg_fill = FILL;
    v.widgets.hovered.bg_fill = FILL_STRONG;
    v.widgets.active.bg_fill = ACCENT_PRESSED;
    v.widgets.open.bg_fill = SURFACE_ELEVATED;
    v.selection.bg_fill = Color32::from_rgba_unmultiplied(10, 132, 255, 60);
    v.selection.stroke = Stroke::new(1.0, ACCENT);
    v.widgets.inactive.fg_stroke = Stroke::new(1.0, LABEL);
    v.widgets.hovered.fg_stroke = Stroke::new(1.0, LABEL);
    v.widgets.active.fg_stroke = Stroke::new(1.0, LABEL);
    v.widgets.noninteractive.fg_stroke = Stroke::new(1.0, SECONDARY);
    v.override_text_color = Some(LABEL);
    v.window_stroke = Stroke::NONE;
    v.widgets.noninteractive.corner_radius = CornerRadius::same(RADIUS_ROW as u8);
    v.widgets.inactive.corner_radius = CornerRadius::same(RADIUS_ROW as u8);
    v.widgets.hovered.corner_radius = CornerRadius::same(RADIUS_ROW as u8);
    v.widgets.active.corner_radius = CornerRadius::same(RADIUS_ROW as u8);
    style.visuals = v;
    style.spacing.item_spacing = Vec2::new(8.0, 8.0);
    style.spacing.button_padding = Vec2::new(14.0, 8.0);
    style.spacing.window_margin = Margin::same(0);
    style.interaction.selectable_labels = false;
    ctx.set_style(style);
}

// ── Typography ──────────────────────────────────────────────────────────────

pub fn large_title(text: impl Into<String>) -> RichText {
    RichText::new(text).size(26.0).strong().color(LABEL)
}

pub fn title2(text: impl Into<String>) -> RichText {
    RichText::new(text).size(17.0).strong().color(LABEL)
}

pub fn body(text: impl Into<String>) -> RichText {
    RichText::new(text).size(15.0).color(LABEL)
}

pub fn callout(text: impl Into<String>) -> RichText {
    RichText::new(text).size(13.0).color(SECONDARY)
}

pub fn caption(text: impl Into<String>) -> RichText {
    RichText::new(text).size(11.5).color(TERTIARY)
}

// ── Frames ──────────────────────────────────────────────────────────────────

pub fn page_frame() -> Frame {
    Frame::new()
        .fill(BG)
        .inner_margin(Margin::same(MARGIN as i8))
}

pub fn card() -> Frame {
    Frame::new()
        .fill(SURFACE)
        .corner_radius(CornerRadius::same(RADIUS_CARD as u8))
        .inner_margin(Margin::symmetric(16, 14))
        .stroke(Stroke::new(1.0, SEPARATOR))
}

// ── Widgets ─────────────────────────────────────────────────────────────────

pub fn status_pill(ui: &mut Ui, text: &str, color: Color32) {
    let galley = ui.painter().layout_no_wrap(
        text.to_string(),
        egui::FontId::proportional(11.5),
        color,
    );
    let pad = Vec2::new(10.0, 4.0);
    let size = galley.size() + pad * 2.0;
    let (rect, _) = ui.allocate_exact_size(size, Sense::hover());
    let bg = Color32::from_rgba_unmultiplied(color.r(), color.g(), color.b(), 36);
    ui.painter()
        .rect_filled(rect, CornerRadius::same(RADIUS_PILL as u8), bg);
    ui.painter().galley(
        pos2(rect.min.x + pad.x, rect.min.y + pad.y),
        galley,
        color,
    );
}

/// Filled primary CTA (Connect / Switch).
pub fn primary_button(ui: &mut Ui, label: &str, enabled: bool) -> egui::Response {
    let w = ui.available_width().max(120.0);
    let size = Vec2::new(w, BTN_H);
    let (rect, mut resp) = ui.allocate_exact_size(size, Sense::click());
    if !enabled {
        resp = resp.on_disabled_hover_text("");
    }
    let hovered = resp.hovered() && enabled;
    let pressed = resp.is_pointer_button_down_on() && enabled;
    let fill = if !enabled {
        Color32::from_rgba_unmultiplied(10, 132, 255, 70)
    } else if pressed {
        ACCENT_PRESSED
    } else if hovered {
        Color32::from_rgb(0x1A, 0x8F, 0xFF)
    } else {
        ACCENT
    };
    let text_c = if enabled {
        Color32::WHITE
    } else {
        Color32::from_rgba_unmultiplied(255, 255, 255, 120)
    };
    ui.painter()
        .rect_filled(rect, CornerRadius::same(RADIUS_ROW as u8), fill);
    let galley = ui.painter().layout_no_wrap(
        label.to_string(),
        egui::FontId::proportional(16.0),
        text_c,
    );
    let pos = pos2(
        rect.center().x - galley.size().x * 0.5,
        rect.center().y - galley.size().y * 0.5,
    );
    ui.painter().galley(pos, galley, text_c);
    if enabled && resp.clicked() {
        // keep click
    } else if !enabled {
        // swallow: re-create non-click sense already allocated; filter in caller via enabled
    }
    resp
}

/// Secondary / stop button.
pub fn secondary_button(ui: &mut Ui, label: &str, danger: bool) -> egui::Response {
    let w = ui.available_width().max(120.0);
    let size = Vec2::new(w, BTN_H);
    let (rect, resp) = ui.allocate_exact_size(size, Sense::click());
    let hovered = resp.hovered();
    let fill = if danger {
        if hovered {
            Color32::from_rgba_unmultiplied(255, 69, 58, 50)
        } else {
            Color32::from_rgba_unmultiplied(255, 69, 58, 28)
        }
    } else if hovered {
        FILL_STRONG
    } else {
        FILL
    };
    let text_c = if danger { DANGER } else { LABEL };
    ui.painter()
        .rect_filled(rect, CornerRadius::same(RADIUS_ROW as u8), fill);
    let galley = ui.painter().layout_no_wrap(
        label.to_string(),
        egui::FontId::proportional(16.0),
        text_c,
    );
    let pos = pos2(
        rect.center().x - galley.size().x * 0.5,
        rect.center().y - galley.size().y * 0.5,
    );
    ui.painter().galley(pos, galley, text_c);
    resp
}

/// Circular icon button (transport / refresh / gear).
pub fn icon_circle_button(ui: &mut Ui, icon: &str, diameter: f32) -> egui::Response {
    let size = Vec2::splat(diameter);
    let (rect, resp) = ui.allocate_exact_size(size, Sense::click());
    let fill = if resp.is_pointer_button_down_on() {
        FILL_STRONG
    } else if resp.hovered() {
        FILL
    } else {
        Color32::from_rgba_unmultiplied(255, 255, 255, 18)
    };
    ui.painter()
        .circle_filled(rect.center(), diameter * 0.5, fill);
    let galley = ui.painter().layout_no_wrap(
        icon.to_string(),
        egui::FontId::proportional(diameter * 0.38),
        LABEL,
    );
    let pos = pos2(
        rect.center().x - galley.size().x * 0.5,
        rect.center().y - galley.size().y * 0.5,
    );
    ui.painter().galley(pos, galley, LABEL);
    resp
}

/// iOS-style capsule toggle.
pub fn toggle(ui: &mut Ui, on: &mut bool) -> egui::Response {
    let w = 51.0_f32;
    let h = 31.0_f32;
    let (rect, mut resp) = ui.allocate_exact_size(Vec2::new(w, h), Sense::click());
    if resp.clicked() {
        *on = !*on;
        resp.mark_changed();
    }
    let t = ui.ctx().animate_bool_with_time(resp.id, *on, 0.15);
    let track = if *on { ACCENT } else { FILL_STRONG };
    ui.painter()
        .rect_filled(rect, CornerRadius::same(RADIUS_PILL as u8), track);
    let knob_r = (h - 6.0) * 0.5;
    let x = rect.left() + 3.0 + t * (w - 6.0 - knob_r * 2.0) + knob_r;
    ui.painter()
        .circle_filled(pos2(x, rect.center().y), knob_r, Color32::WHITE);
    // Keep animating while the knob is in motion.
    if (t - if *on { 1.0 } else { 0.0 }).abs() > 0.01 {
        ui.ctx().request_repaint();
    }
    resp
}

/// Segmented control; returns index of newly selected segment if any.
/// `id_salt` must be unique per control on the page (e.g. "latency", "receiver").
pub fn segmented(ui: &mut Ui, id_salt: &str, labels: &[&str], selected: usize) -> Option<usize> {
    let n = labels.len().max(1);
    let full_w = ui.available_width();
    let h = 36.0;
    let (rect, _) = ui.allocate_exact_size(Vec2::new(full_w, h), Sense::hover());
    ui.painter()
        .rect_filled(rect, CornerRadius::same(9), FILL);

    let mut clicked = None;
    let seg_w = rect.width() / n as f32;
    for (i, label) in labels.iter().enumerate() {
        let r = Rect::from_min_size(
            pos2(rect.left() + i as f32 * seg_w + 2.0, rect.top() + 2.0),
            Vec2::new(seg_w - 4.0, h - 4.0),
        );
        let id = ui.id().with(id_salt).with(i);
        let resp = ui.interact(r, id, Sense::click());
        if resp.clicked() {
            clicked = Some(i);
        }
        let is_sel = i == selected;
        if is_sel {
            ui.painter()
                .rect_filled(r, CornerRadius::same(7), SURFACE_ELEVATED);
        } else if resp.hovered() {
            ui.painter().rect_filled(
                r,
                CornerRadius::same(7),
                Color32::from_rgb(0x33, 0x33, 0x36),
            );
        }
        let color = if is_sel { LABEL } else { SECONDARY };
        let galley = ui.painter().layout_no_wrap(
            (*label).to_string(),
            egui::FontId::proportional(13.0),
            color,
        );
        let pos = pos2(
            r.center().x - galley.size().x * 0.5,
            r.center().y - galley.size().y * 0.5,
        );
        ui.painter().galley(pos, galley, color);
    }
    if clicked.is_some() {
        ui.ctx().request_repaint();
    }
    clicked
}

/// Settings inset group: title + body rows.
pub fn settings_group(ui: &mut Ui, title: &str, add_contents: impl FnOnce(&mut Ui)) {
    ui.label(caption(title.to_ascii_uppercase()));
    ui.add_space(6.0);
    card().show(ui, |ui| {
        ui.spacing_mut().item_spacing.y = 0.0;
        add_contents(ui);
    });
    ui.add_space(18.0);
}

/// One settings row with optional trailing control; draws separator below unless last.
pub fn settings_row(
    ui: &mut Ui,
    label: &str,
    is_last: bool,
    trailing: impl FnOnce(&mut Ui),
) {
    let full_w = ui.available_width();
    ui.horizontal(|ui| {
        ui.set_min_height(48.0);
        ui.set_min_width(full_w);
        ui.label(body(label));
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            trailing(ui);
        });
    });
    if !is_last {
        let rect = ui.max_rect();
        let y = ui.cursor().top();
        // Inset hairline across the card (screen coords via max_rect).
        ui.painter().hline(
            (rect.left() + 0.0)..=rect.right(),
            y,
            Stroke::new(1.0, SEPARATOR),
        );
        ui.add_space(1.0);
    }
}

pub fn kind_glyph(kind: &str) -> &'static str {
    let k = kind.to_ascii_lowercase();
    if k.contains("homepod") {
        "⌂"
    } else if k.contains("airserver") || k.contains("xbox") {
        "▣"
    } else if k.contains("tv") || k.contains("apple") {
        "▤"
    } else {
        "♪"
    }
}

/// Placeholder art monogram when no cover.
pub fn paint_art_placeholder(ui: &mut Ui, size: f32) {
    let (rect, _) = ui.allocate_exact_size(Vec2::splat(size), Sense::hover());
    // Soft shadow
    let shadow = rect.translate(Vec2::new(0.0, 4.0));
    ui.painter().rect_filled(
        shadow,
        CornerRadius::same(18),
        Color32::from_rgba_unmultiplied(0, 0, 0, 80),
    );
    ui.painter()
        .rect_filled(rect, CornerRadius::same(16), SURFACE_ELEVATED);
    let galley = ui.painter().layout_no_wrap(
        "H".into(),
        egui::FontId::proportional(size * 0.32),
        TERTIARY,
    );
    let pos = pos2(
        rect.center().x - galley.size().x * 0.5,
        rect.center().y - galley.size().y * 0.5,
    );
    ui.painter().galley(pos, galley, TERTIARY);
}

pub fn paint_art_texture(ui: &mut Ui, tex: &egui::TextureHandle, size: f32) {
    let (rect, _) = ui.allocate_exact_size(Vec2::splat(size), Sense::hover());
    let shadow = rect.translate(Vec2::new(0.0, 6.0));
    ui.painter().rect_filled(
        shadow,
        CornerRadius::same(18),
        Color32::from_rgba_unmultiplied(0, 0, 0, 100),
    );
    // egui rounded image via uv rect
    let rounding = CornerRadius::same(16);
    egui::Image::new(tex)
        .fit_to_exact_size(Vec2::splat(size))
        .corner_radius(rounding)
        .paint_at(ui, rect);
}
