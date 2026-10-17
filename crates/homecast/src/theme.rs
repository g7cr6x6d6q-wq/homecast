//! Apple-adjacent design tokens and widgets for HomeCast (egui).

use eframe::egui::{self, Color32, CornerRadius, Frame, Margin, RichText, Sense, Stroke, Vec2};
use egui::{pos2, Rect, Ui};

// ── Color tokens (dark, Music / Control Center–adjacent) ────────────────────

pub const BG: Color32 = Color32::from_rgb(0x13, 0x19, 0x23);
pub const SURFACE: Color32 = Color32::from_rgb(0x20, 0x2A, 0x38);
pub const SURFACE_ELEVATED: Color32 = Color32::from_rgb(0x2A, 0x37, 0x49);
pub const SELECTED: Color32 = Color32::from_rgb(0x24, 0x3C, 0x5D);
/// Soft hairline (approx white @ 11%).
pub const SEPARATOR: Color32 = Color32::from_rgb(0x37, 0x47, 0x5B);
pub const LABEL: Color32 = Color32::from_rgb(0xF1, 0xF4, 0xFB);
pub const SECONDARY: Color32 = Color32::from_rgb(0xA4, 0xAD, 0xC1);
pub const TERTIARY: Color32 = SECONDARY;
pub const ACCENT: Color32 = Color32::from_rgb(0x55, 0x9C, 0xFF);
pub const ACCENT_PRESSED: Color32 = Color32::from_rgb(0x00, 0x6E, 0xD6);
pub const SUCCESS: Color32 = Color32::from_rgb(0x30, 0xD1, 0x58);
/// Subtle fill (approx white @ 10%).
pub const FILL: Color32 = Color32::from_rgb(0x29, 0x36, 0x48);
pub const FILL_STRONG: Color32 = Color32::from_rgb(0x36, 0x49, 0x62);

pub const RADIUS_CARD: f32 = 12.0;
pub const RADIUS_ROW: f32 = 12.0;
pub const RADIUS_PILL: f32 = 100.0;
pub const MARGIN: f32 = 20.0;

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

/// Tactile Soft Fluent modules share padding and a restrained outline.
pub fn player_panel() -> Frame {
    Frame::new().fill(SURFACE)
        .corner_radius(CornerRadius::same(12))
        .inner_margin(Margin::same(12))
        .stroke(Stroke::new(1.0, SEPARATOR))
}

/// A recessed corner keeps Settings outside the player's surface, as in the concept.
pub fn player_with_settings(ui: &mut Ui, contents: impl FnOnce(&mut Ui)) -> bool {
    let panel = player_panel().show(ui, contents);
    let rect = panel.response.rect;
    let corner = Rect::from_min_max(pos2(rect.right()-44.0,rect.top()-1.0),pos2(rect.right()+1.0,rect.top()+37.0));
    ui.painter().rect_filled(corner, CornerRadius { nw: 0, ne: 0, sw: 14, se: 0 }, BG);
    // Clear the original top/right stroke and restore the curved panel corners.
    let upper = Rect::from_min_max(pos2(rect.right()-56.0,rect.top()-1.0),pos2(rect.right()-44.0,rect.top()+12.0));
    ui.painter().rect_filled(upper,CornerRadius::ZERO,BG);
    ui.painter().with_clip_rect(upper).circle_filled(pos2(rect.right()-56.0,rect.top()+12.0),12.0,SURFACE);
    let lower = Rect::from_min_max(pos2(rect.right()-12.0,rect.top()+37.0),pos2(rect.right()+1.0,rect.top()+49.0));
    ui.painter().rect_filled(lower,CornerRadius::ZERO,BG);
    ui.painter().with_clip_rect(lower).circle_filled(pos2(rect.right()-12.0,rect.top()+49.0),12.0,SURFACE);
    let mut points = vec![pos2(rect.right()-56.0,rect.top())];
    for i in 0..=10 { let a=-std::f32::consts::FRAC_PI_2+i as f32/10.0*std::f32::consts::FRAC_PI_2; points.push(pos2(rect.right()-56.0+12.0*a.cos(),rect.top()+12.0+12.0*a.sin())); }
    points.push(pos2(rect.right()-44.0,rect.top()+23.0));
    for i in 0..=10 { let a=std::f32::consts::PI-i as f32/10.0*std::f32::consts::FRAC_PI_2; points.push(pos2(rect.right()-30.0+14.0*a.cos(),rect.top()+23.0+14.0*a.sin())); }
    points.push(pos2(rect.right()-12.0,rect.top()+37.0));
    for i in 0..=10 { let a=-std::f32::consts::FRAC_PI_2+i as f32/10.0*std::f32::consts::FRAC_PI_2; points.push(pos2(rect.right()-12.0+12.0*a.cos(),rect.top()+49.0+12.0*a.sin())); }
    ui.painter().add(egui::Shape::line(points, Stroke::new(1.0, SEPARATOR)));
    let mut gear = ui.new_child(egui::UiBuilder::new().id_salt("player_settings").max_rect(Rect::from_min_size(pos2(rect.right()-34.0,rect.top()),Vec2::splat(32.0))));
    control_button(&mut gear,ControlIcon::Settings,false,true,"Settings").clicked()
}

pub fn volume_slider(ui: &mut Ui, percent: &mut f32, width: f32) -> egui::Response {
    let (rect, mut response) = ui.allocate_exact_size(Vec2::new(width,32.0),Sense::click_and_drag());
    response.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Slider,ui.is_enabled(),"Volume"));
    let track = Rect::from_center_size(rect.center(),Vec2::new((width-12.0).max(1.0),6.0));
    let before = *percent;
    if response.clicked() || response.dragged() {
        if let Some(pointer) = response.interact_pointer_pos() { *percent=((pointer.x-track.left())/track.width()*100.0).clamp(0.0,100.0); response.request_focus(); }
    }
    if response.has_focus() {
        let step = ui.input(|input| {
            if input.key_pressed(egui::Key::ArrowRight) || input.key_pressed(egui::Key::ArrowUp) { 1.0 }
            else if input.key_pressed(egui::Key::ArrowLeft) || input.key_pressed(egui::Key::ArrowDown) { -1.0 } else { 0.0 }
        });
        *percent=(*percent+step).clamp(0.0,100.0);
    }
    let x=track.left()+track.width()* *percent/100.0;
    ui.painter().rect_filled(track,CornerRadius::same(3),Color32::from_rgb(0x32,0x41,0x54));
    if *percent>0.0 { ui.painter().rect_filled(Rect::from_min_max(track.min,pos2(x,track.bottom())),CornerRadius::same(3),ACCENT); }
    ui.painter().circle_filled(pos2(x,track.center().y),6.0,Color32::WHITE);
    if response.has_focus() { ui.painter().circle_stroke(pos2(x,track.center().y),8.0,Stroke::new(1.0,ACCENT)); }
    if *percent!=before { response.mark_changed(); }
    response
}

#[derive(Clone, Copy)]
pub enum ControlIcon { Previous, Play, Pause, Next, Refresh, Settings, Back }

/// Geometric graphics avoid platform-dependent missing glyphs.
pub fn control_button(ui: &mut Ui, icon: ControlIcon, primary: bool, small: bool, label: &str) -> egui::Response {
    let size = if small { 32.0 } else { 40.0 };
    let (rect, response) = ui.allocate_exact_size(Vec2::splat(size), Sense::click());
    response.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Button, ui.is_enabled(), label));
    let enabled = ui.is_enabled();
    let color = if enabled { LABEL } else { SECONDARY.gamma_multiply(0.5) };
    let fill = if primary && enabled { if response.is_pointer_button_down_on() { ACCENT_PRESSED } else { ACCENT } }
        else if response.hovered() { FILL_STRONG } else { FILL };
    let painter = ui.painter();
    if !small || response.hovered() || response.has_focus() { painter.rect_filled(rect, CornerRadius::same(10), fill); }
    if (!small && !primary) || response.has_focus() {
        painter.rect_stroke(rect, CornerRadius::same(10), Stroke::new(1.0, if response.has_focus() { ACCENT } else { SEPARATOR }), egui::StrokeKind::Inside);
    }
    let c = rect.center();
    let stroke = Stroke::new(1.7, color);
    match icon {
        ControlIcon::Back => {
            painter.add(egui::Shape::line(vec![c+Vec2::new(3.0,-6.0), c+Vec2::new(-3.0,0.0), c+Vec2::new(3.0,6.0)],stroke));
        }
        ControlIcon::Play | ControlIcon::Previous | ControlIcon::Next => {
            let previous = matches!(icon, ControlIcon::Previous);
            let sign = if previous { -1.0 } else { 1.0 };
            let offset = if matches!(icon, ControlIcon::Play) { 1.0 } else { 0.0 };
            painter.add(egui::Shape::convex_polygon(vec![c+Vec2::new(sign*(-5.0)+offset,-7.0), c+Vec2::new(sign*7.0+offset,0.0), c+Vec2::new(sign*(-5.0)+offset,7.0)],color,Stroke::NONE));
            if !matches!(icon, ControlIcon::Play) { painter.line_segment([c+Vec2::new(sign*8.0,-7.0),c+Vec2::new(sign*8.0,7.0)],Stroke::new(2.5,color)); }
        }
        ControlIcon::Pause => {
            for x in [-4.0,4.0] { painter.rect_filled(Rect::from_center_size(c+Vec2::new(x,0.0),Vec2::new(4.0,14.0)),CornerRadius::same(1),color); }
        }
        ControlIcon::Refresh => {
            let end = std::f32::consts::TAU - 0.7;
            let points = (0..=24).map(|i| { let a= 0.15 + i as f32 /24.0*(end-0.15); c+Vec2::angled(a)*8.0 }).collect();
            painter.add(egui::Shape::line(points,stroke));
            let radial = Vec2::angled(end);
            let tangent = Vec2::new(-radial.y, radial.x);
            let tip = c + radial * 8.0;
            painter.add(egui::Shape::line(vec![tip-tangent*4.0+radial*3.0,tip,tip-tangent*4.0-radial*3.0],stroke));
        }
        ControlIcon::Settings => {
            painter.circle_stroke(c,6.0,stroke); painter.circle_stroke(c,2.0,stroke);
            for i in 0..8 { let d=Vec2::angled(i as f32*std::f32::consts::TAU/8.0); painter.line_segment([c+d*6.0,c+d*9.0],Stroke::new(2.5,color)); }
        }
    }
    response.on_hover_text(label)
}

/// Rounded controls used by the player mockups.
pub fn player_button(ui: &mut Ui, label: &str, width: f32, primary: bool) -> egui::Response {
    ui.add_sized(
        [width, 42.0],
        egui::Button::new(RichText::new(label).size(14.0).color(if !ui.is_enabled() {
            SECONDARY
        } else if primary {
            Color32::WHITE
        } else {
            LABEL
        }))
        .fill(if primary && ui.is_enabled() { ACCENT } else { SURFACE })
        .stroke(if primary {
            Stroke::NONE
        } else {
            Stroke::new(1.0, SEPARATOR)
        })
        .corner_radius(10),
    )
}

/// A constrained title that can use two lines without growing the whole page.
pub fn track_title(ui: &mut Ui, text: &str) {
    let mut job = egui::text::LayoutJob::simple(
        text.to_owned(),
        egui::FontId::proportional(17.0),
        LABEL,
        ui.available_width(),
    );
    job.wrap.max_rows = 2;
    job.wrap.break_anywhere = false;
    let galley = ui.painter().layout_job(job);
    ui.add(egui::Label::new(galley)).on_hover_text(text);
}

// ── Widgets ─────────────────────────────────────────────────────────────────

/// Speaker crescents morph into a mute cross without relying on an icon font.
pub fn mute_button(ui: &mut Ui, muted: bool) -> egui::Response {
    let (rect, response) = ui.allocate_exact_size(Vec2::splat(32.0), Sense::click());
    let label = if muted { "Unmute" } else { "Mute" };
    response.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Button, ui.is_enabled(), label));
    let response = response.on_hover_text(label);
    let progress = ui.ctx().animate_bool_with_time(response.id.with("muted"), muted, 0.18);
    if ui.is_rect_visible(rect) {
        let painter = ui.painter();
        if response.hovered() || response.has_focus() {
            painter.rect_filled(rect, CornerRadius::same(8), FILL);
        }
        let color = if response.hovered() || response.has_focus() { LABEL } else { SECONDARY };
        let stroke = Stroke::new(1.7, color);
        let center = rect.center();
        painter.add(egui::Shape::closed_line(
            vec![
                center + Vec2::new(-11.0, -3.0),
                center + Vec2::new(-7.0, -3.0),
                center + Vec2::new(-2.0, -7.0),
                center + Vec2::new(-2.0, 7.0),
                center + Vec2::new(-7.0, 3.0),
                center + Vec2::new(-11.0, 3.0),
            ], stroke,
        ));
        // Both crescents smoothly straighten into the two strokes of an X.
        for (radius, reverse) in [(5.0_f32, false), (9.0_f32, true)] {
            let points = (0..=16).map(|index| {
                let fraction = index as f32 / 16.0;
                let angle = -0.9 + fraction * 1.8;
                let wave = Vec2::new(-2.0 + radius * angle.cos(), radius * angle.sin());
                let cross = Vec2::new(3.0 + fraction * 6.0,
                    if reverse { 4.0 - fraction * 8.0 } else { -4.0 + fraction * 8.0 });
                center + wave * (1.0 - progress) + cross * progress
            }).collect();
            painter.add(egui::Shape::line(points, stroke));
        }
    }
    if (progress - if muted { 1.0 } else { 0.0 }).abs() > 0.001 {
        ui.ctx().request_repaint();
    }
    response
}

pub fn paint_volume_speaker(painter: &egui::Painter, c: egui::Pos2) {
    let stroke = Stroke::new(1.5, LABEL);
    painter.add(egui::Shape::closed_line(vec![c+Vec2::new(-9.0,-3.0),c+Vec2::new(-5.0,-3.0),c+Vec2::new(0.0,-7.0),c+Vec2::new(0.0,7.0),c+Vec2::new(-5.0,3.0),c+Vec2::new(-9.0,3.0)],stroke));
    for radius in [4.0,7.0] { painter.add(egui::Shape::line((0..=12).map(|i| { let a=-0.85+i as f32/12.0*1.7; c+Vec2::new(radius*a.cos(),radius*a.sin()) }).collect(),stroke)); }
}

pub fn paint_chevron(painter: &egui::Painter, c: egui::Pos2, color: Color32) {
    painter.add(egui::Shape::line(vec![c+Vec2::new(-2.0,-5.0),c+Vec2::new(3.0,0.0),c+Vec2::new(-2.0,5.0)],Stroke::new(1.5,color)));
}

pub fn paint_tv_picture(painter: &egui::Painter, rect: Rect) {
    let tile = rect.shrink(3.0);
    painter.rect_filled(tile,CornerRadius::same(8),BG);
    painter.rect_stroke(tile,CornerRadius::same(8),Stroke::new(1.0,SEPARATOR),egui::StrokeKind::Inside);
    let screen = Rect::from_center_size(tile.center()-Vec2::new(0.0,2.0),Vec2::new(28.0,18.0));
    painter.rect_filled(screen,CornerRadius::same(3),SELECTED);
    painter.rect_stroke(screen,CornerRadius::same(3),Stroke::new(1.5,SECONDARY),egui::StrokeKind::Inside);
    painter.line_segment([tile.center()+Vec2::new(-8.0,11.0),tile.center()+Vec2::new(8.0,11.0)],Stroke::new(2.0,SECONDARY));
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
    segmented_available(ui, id_salt, labels, selected, |_| true)
}

pub fn segmented_available(ui: &mut Ui, id_salt: &str, labels: &[&str], selected: usize, available: impl Fn(usize) -> bool) -> Option<usize> {
    let n = labels.len().max(1);
    let full_w = ui.available_width();
    let h = 36.0;
    let (rect, _) = ui.allocate_exact_size(Vec2::new(full_w, h), Sense::hover());
    ui.painter().rect_filled(rect, CornerRadius::same(9), FILL);

    let mut clicked = None;
    let seg_w = rect.width() / n as f32;
    for (i, label) in labels.iter().enumerate() {
        let r = Rect::from_min_size(
            pos2(rect.left() + i as f32 * seg_w + 2.0, rect.top() + 2.0),
            Vec2::new(seg_w - 4.0, h - 4.0),
        );
        let id = ui.id().with(id_salt).with(i);
        let enabled = available(i) && ui.is_enabled();
        let resp = ui.interact(r, id, if enabled { Sense::click() } else { Sense::hover() });
        if enabled && resp.clicked() {
            clicked = Some(i);
        }
        let is_sel = i == selected;
        if is_sel {
            ui.painter()
                .rect_filled(r, CornerRadius::same(7), SURFACE_ELEVATED);
        } else if enabled && resp.hovered() {
            ui.painter().rect_filled(
                r,
                CornerRadius::same(7),
                Color32::from_rgb(0x33, 0x33, 0x36),
            );
        }
        let color = if !enabled { SECONDARY.gamma_multiply(0.5) } else if is_sel { LABEL } else { SECONDARY };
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
pub fn settings_row(ui: &mut Ui, label: &str, is_last: bool, trailing: impl FnOnce(&mut Ui)) {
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

/// Placeholder art monogram when no cover.
pub fn paint_art_placeholder(ui: &mut Ui, size: f32) {
    let (rect, _) = ui.allocate_exact_size(Vec2::splat(size), Sense::hover());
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
    // egui rounded image via uv rect
    let rounding = CornerRadius::same(16);
    egui::Image::new(tex)
        .fit_to_exact_size(Vec2::splat(size))
        .corner_radius(rounding)
        .paint_at(ui, rect);
}

#[cfg(test)]
mod layout_tests {
    use super::*;

    #[test]
    fn settings_cutout_does_not_move_following_content_into_player() {
        let ctx = egui::Context::default();
        apply_style(&ctx);
        for _ in 0..2 {
            let _ = ctx.run(egui::RawInput {
                screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO,Vec2::new(400.0,600.0))),
                ..Default::default()
            }, |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    let start = ui.cursor().top();
                    player_with_settings(ui, |ui| {
                        ui.set_min_height(240.0);
                        ui.set_min_width(300.0);
                        ui.label("Player content");
                    });
                    let following = ui.label("Speakers").rect;
                    assert!(following.top() >= start+240.0, "Settings overlay displaced normal layout flow");
                });
            });
        }
    }
}
