//! Picking the client (YT Music, SoundCloud, Spotify). Two looks, F9 switches: a record
//! in the middle of the title bar, or a capsule with a drop of color.

use egui::{Align2, Color32, Id, Key, Pos2, Rect, Response, Sense, Stroke, Ui, pos2, vec2};

use super::*;
use crate::soundcloud::{self, Mode};
use crate::theme;

/// 0: the record. 1: the capsule, the default.
pub const STYLES: u8 = 2;

pub fn color(mode: Mode) -> Color32 {
    match mode {
        Mode::Ytm => Color32::from_rgb(0xff, 0x00, 0x33),
        Mode::Sc => Color32::from_rgb(0xff, 0x7a, 0x00),
        Mode::Spotify => Color32::from_rgb(0x1e, 0xd7, 0x60),
        Mode::All => Color32::from_rgb(0xa7, 0x8b, 0xfa),
    }
}

/// Text on a client's color.
fn ink(mode: Mode) -> Color32 {
    if mode == Mode::Ytm { Color32::WHITE } else { Color32::from_rgb(0x12, 0x12, 0x12) }
}

fn clickable(ui: &Ui, rect: Rect, id: impl std::hash::Hash + std::fmt::Debug, name: &str) -> Response {
    let resp = ui.interact(rect, Id::unique(("client", id)), Sense::click_and_drag());
    super::widgets::named(resp, name).on_hover_cursor(egui::CursorIcon::PointingHand)
}

/// Each client's own sign, about `2r` across: a play ring, a cloud, three waves.
fn glyph(p: &egui::Painter, c: Pos2, r: f32, mode: Mode, color: Color32) {
    let u = r / 10.0;
    let at = |x: f32, y: f32| c + vec2(x, y) * u;
    match mode {
        Mode::Ytm => {
            p.circle_stroke(c, 8.5 * u, Stroke::new(1.8 * u, color));
            p.add(egui::Shape::convex_polygon(vec![at(-2.6, -4.2), at(4.6, 0.0), at(-2.6, 4.2)], color, Stroke::NONE));
        }
        Mode::Sc => {
            for (x, top) in [(-10.0, 1.0), (-7.2, -1.0), (-4.4, -2.5)] {
                p.line_segment([at(x, top), at(x, 6.0)], Stroke::new(1.5 * u, color));
            }
            p.circle_filled(at(1.0, 0.5), 5.5 * u, color);
            p.circle_filled(at(6.2, 2.6), 3.6 * u, color);
            p.rect_filled(Rect::from_min_max(at(-2.0, 1.5), at(6.2, 6.2)), 0.0, color);
        }
        Mode::Spotify => {
            for (i, (w, y)) in [(9.0, -4.0), (7.4, 0.6), (5.8, 4.8)].into_iter().enumerate() {
                let arc: Vec<Pos2> = (0..=12).map(|k| {
                    let t = k as f32 / 6.0 - 1.0;
                    at(t * w, y - 2.4 * (1.0 - t * t) + 0.9 * t)
                }).collect();
                p.add(egui::Shape::line(arc, Stroke::new((2.5 - 0.4 * i as f32) * u, color)));
            }
        }
        Mode::All => {
            for (x, y) in [(0.0, -4.4), (-4.2, 3.0), (4.2, 3.0)] {
                p.circle_stroke(at(x, y), 4.8 * u, Stroke::new(1.6 * u, color));
            }
        }
    }
}

/// Which player a song comes from, small enough to sit on its cover.
pub fn badge(p: &egui::Painter, c: Pos2, r: f32, mode: Mode) {
    p.circle_filled(c, r + 1.5, Color32::from_black_alpha(200));
    p.circle_filled(c, r, color(mode));
    glyph(p, c, r * 0.68, mode, ink(mode));
}

/// `value` on its way to `target` with a bounce.
fn spring(ui: &Ui, id: Id, target: f32, animate: bool) -> f32 {
    let (mut value, mut speed) = ui.data(|d| d.get_temp::<(f32, f32)>(id)).unwrap_or((target, 0.0));
    if !animate {
        (value, speed) = (target, 0.0);
    } else if (value - target).abs() > 0.002 || speed.abs() > 0.02 {
        let dt = ui.input(|i| i.stable_dt).min(1.0 / 30.0);
        speed += (260.0 * (target - value) - 19.0 * speed) * dt;
        value += speed * dt;
        ui.ctx().request_repaint();
    } else {
        (value, speed) = (target, 0.0);
    }
    ui.data_mut(|d| d.insert_temp(id, (value, speed)));
    value
}

/// How far a record has turned; it turns only while `spinning` (nothing redraws otherwise).
fn turned(ui: &Ui, id: Id, spinning: bool) -> f32 {
    let mut angle = ui.data(|d| d.get_temp::<f32>(id)).unwrap_or(-0.7);
    if spinning {
        angle += ui.input(|i| i.stable_dt).min(1.0 / 30.0) * 3.5;
        ui.data_mut(|d| d.insert_temp(id, angle));
        ui.ctx().request_repaint();
    }
    angle
}

/// A vinyl record with the client's label.
fn record(p: &egui::Painter, c: Pos2, r: f32, angle: f32, mode: Mode) {
    p.circle_filled(c, r, Color32::from_rgb(0x10, 0x10, 0x12));
    p.circle_stroke(c, r - 0.75, Stroke::new(1.5, color(mode).gamma_multiply(0.75)));
    for ring in [0.86, 0.74, 0.62] {
        p.circle_stroke(c, r * ring, Stroke::new(0.8, Color32::from_white_alpha(14)));
    }
    // The light on the grooves, which is what shows it turning.
    for (side, ring) in [(0.0, 0.80), (std::f32::consts::PI, 0.68)] {
        let arc: Vec<Pos2> = (0..=8).map(|k| angle + side + k as f32 * 0.11).map(|a| c + vec2(a.cos(), a.sin()) * r * ring).collect();
        p.add(egui::Shape::line(arc, Stroke::new(r * 0.07, Color32::from_white_alpha(46))));
    }
    p.circle_filled(c, r * 0.48, color(mode));
    glyph(p, c, r * 0.30, mode, ink(mode));
}

/// A soft light of the client's color.
fn glow(p: &egui::Painter, c: Pos2, r: f32, color: Color32, strength: f32) {
    for k in 1..=4 {
        p.circle_filled(c, r + k as f32 * 3.0, color.gamma_multiply(0.07 * strength));
    }
}

/// Tide's mark: a ring with a bite out of its top right.
fn mark(painter: &egui::Painter, c: Pos2, r: f32, color: Color32) {
    let points: Vec<Pos2> = (0..=24).map(|i| (20.0 + i as f32 * 12.5).to_radians()).map(|a| pos2(c.x + r * a.cos(), c.y + r * a.sin())).collect();
    painter.add(egui::Shape::line(points, Stroke::new(r * 0.58, color)));
}

impl App {
    /// What a client was last playing.
    fn left_playing(&self, mode: Mode) -> Option<String> {
        // Spotify's song sits in the queue of the client on show.
        if mode == Mode::Spotify {
            return self.queue.current().filter(|t| crate::spotify_player::is_id(&t.id)).map(|t| t.title.clone());
        }
        let track = match mode == soundcloud::mode() {
            true => self.queue.current(),
            false => self.aside.get(&mode).and_then(|(queue, _)| queue.current()),
        };
        track.map(|t| t.title.clone())
    }

    fn pick_client(&mut self, mode: Mode) {
        if mode != soundcloud::mode() {
            self.set_source(mode);
        }
    }
}

/// The title row's part: the mark in the middle, and the pill at `right`.
pub fn title(app: &mut App, ui: &mut Ui, center: Pos2, right: f32) {
    if ui.input(|i| i.key_pressed(Key::F9)) {
        app.selector_style = (app.selector_style + 1) % STYLES;
        app.toast([crate::tr!("clients-selector-record"), crate::tr!("clients-selector-capsule")][app.selector_style as usize]);
    }
    match app.selector_style {
        0 => disc(app, ui, center),
        _ => {
            mark(ui.painter(), center, 6.0, theme::text());
            liquid(app, ui, Rect::from_min_size(pos2(right - 246.0, center.y - 18.0), vec2(238.0, 36.0)));
        }
    }
}

/// A record in the middle of the title bar: the three clients fan out under it.
fn disc(app: &mut App, ui: &mut Ui, center: Pos2) {
    let mode = soundcloud::mode();
    let animate = app.anim_speed != theme::ANIM_OFF;
    let rect = Rect::from_center_size(center, vec2(96.0, 40.0));
    let resp = clickable(ui, rect, "disc", mode.label());
    let open_id = egui::Popup::default_response_id(&resp);
    let open = egui::Popup::is_id_open(ui.ctx(), open_id);
    let hover = spring(ui, resp.id.with("h"), if resp.hovered() || open { 1.0 } else { 0.0 }, animate);
    let painter = ui.painter();
    painter.rect_filled(rect.expand(hover * 3.0), 23.0, theme::glass(0.06 + 0.07 * hover));
    painter.rect_stroke(rect.expand(hover * 3.0), 23.0, Stroke::new(1.0, color(mode).gamma_multiply(0.35 + 0.4 * hover.clamp(0.0, 1.0))), egui::StrokeKind::Inside);
    let c = pos2(rect.left() + 20.0, rect.center().y);
    glow(painter, c, 13.0, color(mode), 0.6 + hover);
    let angle = turned(ui, resp.id.with("spin"), animate && (resp.hovered() || open));
    record(ui.painter(), c, 16.0 + hover, angle, mode);
    ui.painter().text(pos2(rect.left() + 43.0, rect.center().y), Align2::LEFT_CENTER, ["YT", "SC", "SP", "MIX"][mode as usize], theme::bold(14.0), theme::text());
    super::widgets::chevron(ui.painter(), pos2(rect.right() - 16.0, rect.center().y), open);
    super::widgets::focus_ring(ui, &resp, rect, 20.0);

    let mut picked = None;
    let frame = egui::Frame::popup(ui.style()).corner_radius(26.0).inner_margin(14.0);
    egui::Popup::menu(&resp).align(egui::RectAlign::BOTTOM).gap(10.0).frame(frame).show(|ui| {
        let (area, _) = ui.allocate_exact_size(vec2(600.0, 168.0), Sense::hover());
        let since = Id::unique("client-fan");
        // Restarted each time it opens (see below).
        for (i, m) in Mode::ALL.into_iter().enumerate() {
            let cell = Rect::from_min_size(area.left_top() + vec2(150.0 * i as f32, 0.0), vec2(150.0, 168.0));
            let r = clickable(ui, cell, m.key(), m.label());
            let out = spring(ui, since.with(i), 1.0, animate);
            let lift = spring(ui, r.id.with("lift"), if r.hovered() || r.has_focus() { 1.0 } else { 0.0 }, animate);
            let on = m == mode;
            // They drop out of the button, the outer ones tilting in on an arc.
            let arc = if i == 1 || i == 2 { 8.0 } else { 0.0 };
            let c = pos2(cell.center().x, area.top() + 60.0 + arc - 6.0 * lift - 46.0 * (1.0 - out));
            let size = (38.0 + 6.0 * lift) * (0.6 + 0.4 * out);
            if r.hovered() || on {
                ui.painter().rect_filled(cell.shrink(5.0), 18.0, color(m).gamma_multiply(if r.hovered() { 0.16 } else { 0.09 }));
            }
            glow(ui.painter(), c, size - 6.0, color(m), lift + if on { 1.0 } else { 0.0 });
            let angle = turned(ui, r.id.with("spin"), animate && r.hovered());
            record(ui.painter(), c, size, angle, m);
            ui.painter().text(pos2(c.x, area.top() + 122.0), Align2::CENTER_CENTER, m.label(), theme::bold(14.0), if on { color(m) } else { theme::text() });
            let was = app.left_playing(m).unwrap_or_else(|| crate::tr!("clients-nothing-playing").into());
            let mut job = egui::text::LayoutJob::simple_singleline(was, theme::regular(11.5), theme::text_dim());
            job.wrap = egui::text::TextWrapping::truncate_at_width(132.0);
            let galley = ui.painter().layout_job(job);
            ui.painter().galley(pos2(c.x - galley.size().x / 2.0, area.top() + 140.0), galley, theme::text_dim());
            if r.clicked() {
                picked = Some(m);
                ui.close();
            }
        }
    });
    if !egui::Popup::is_id_open(ui.ctx(), open_id) {
        ui.data_mut(|d| (0..Mode::ALL.len()).for_each(|i| { d.insert_temp(Id::unique("client-fan").with(i), (0.0f32, 0.0f32)); }));
    }
    if let Some(m) = picked {
        app.pick_client(m);
    }
}

/// A capsule with the four signs and a drop of color that stretches from one to the next.
fn liquid(app: &mut App, ui: &mut Ui, rect: Rect) {
    let mode = soundcloud::mode();
    let animate = app.anim_speed != theme::ANIM_OFF;
    let id = Id::unique("client-liquid");
    ui.painter().rect_filled(rect, 18.0, Color32::from_black_alpha(90));
    ui.painter().rect_stroke(rect, 18.0, Stroke::new(1.0, Color32::from_white_alpha(28)), egui::StrokeKind::Inside);
    // The one picked is wide enough for its name.
    let names = ["YT Music", "SoundCloud", "Spotify", "Tide Mix"];
    let widths: Vec<f32> = Mode::ALL.iter().map(|m| if *m == mode { 118.0 } else { 40.0 }).collect();
    let mut x = rect.left();
    let slots: Vec<Rect> = widths.iter().map(|w| {
        let slot = Rect::from_min_size(pos2(x, rect.top()), vec2(*w, rect.height()));
        x = slot.right();
        slot
    }).collect();
    let to = slots[mode as usize].shrink(3.0);
    // Two springs, one stiffer: the drop stretches on the way.
    let left = spring(ui, id.with("l"), to.left() - rect.left(), animate);
    let right = spring(ui, id.with("r"), to.right() - rect.left(), animate);
    let tint = ui.ctx().animate_value_with_time(id.with("tint"), mode as u8 as f32, if animate { 0.25 } else { 0.0 });
    let from = Mode::ALL[tint.floor() as usize];
    let next = Mode::ALL[(tint.ceil() as usize).min(3)];
    let fill = theme::lerp_color(color(from), color(next), tint.fract());
    let drop = Rect::from_min_max(pos2(rect.left() + left.min(right - 24.0), to.top()), pos2(rect.left() + right.max(left + 24.0), to.bottom()));
    for k in 1..=3 {
        ui.painter().rect_filled(drop.expand(k as f32 * 2.5), 16.0 + k as f32 * 2.5, fill.gamma_multiply(0.09));
    }
    ui.painter().rect_filled(drop, 15.0, fill);

    let mut picked = None;
    for (i, m) in Mode::ALL.into_iter().enumerate() {
        let slot = slots[i];
        let r = clickable(ui, slot, m.key(), m.label());
        let on = m == mode;
        let pop = spring(ui, r.id.with("pop"), if r.hovered() { 1.0 } else { 0.0 }, animate);
        let c = if on { pos2(slot.left() + 21.0, slot.center().y) } else { slot.center() };
        glyph(ui.painter(), c, 8.0 + 2.0 * pop, m, if on { ink(m) } else { theme::lerp_color(theme::text_dim(), color(m), pop.clamp(0.0, 1.0)) });
        if on {
            ui.painter().text(pos2(c.x + 14.0, slot.center().y), Align2::LEFT_CENTER, names[i], theme::bold(12.5), ink(m));
        }
        super::widgets::focus_ring(ui, &r, slot, 16.0);
        if r.clicked() && !on {
            picked = Some(m);
        }
        // ← and → move between them; the wheel does too, one step per notch.
        if r.has_focus() {
            let step = ui.input(|i| i.key_pressed(Key::ArrowRight) as i32 - i.key_pressed(Key::ArrowLeft) as i32);
            if step != 0 {
                picked = Some(Mode::ALL[(mode as i32 + step).rem_euclid(4) as usize]);
            }
        }
    }
    if ui.rect_contains_pointer(rect) {
        let dy = ui.input(|i| i.events.iter().find_map(|e| match e {
            egui::Event::MouseWheel { delta, .. } if delta.y != 0.0 => Some(delta.y),
            _ => None,
        }));
        let now = ui.input(|i| i.time);
        if let Some(dy) = dy
            && now - ui.data(|d| d.get_temp::<f64>(id.with("wheel"))).unwrap_or_default() > 0.35
        {
            ui.data_mut(|d| d.insert_temp(id.with("wheel"), now));
            picked = Some(Mode::ALL[(mode as i32 + if dy < 0.0 { 1 } else { -1 }).rem_euclid(4) as usize]);
        }
    }
    if let Some(m) = picked {
        app.pick_client(m);
    }
}
