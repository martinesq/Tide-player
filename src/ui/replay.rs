//! Replay's story: the period told in a few scenes that move on by themselves, with what
//! was heard drawn as a tide, one point a day (or a stretch of days, for all time).

use egui::{Align2, Color32, Pos2, Rect, Sense, Stroke, Ui, pos2, vec2};

use super::{App, widgets};
use crate::theme::{self, icon};
use crate::tidelib::Summary;

/// How long a scene stays, and how long it takes to arrive.
const SCENE_SECS: f32 = 7.0;
const ENTER_SECS: f32 = 1.3;
const MARGIN: f32 = 28.0;
/// The water on a day with nothing heard: over the card's round corners.
const LOW_WATER: f32 = 34.0;

#[derive(Clone, Copy)]
enum Scene {
    Time,
    Song,
    Artist,
    Before,
}

pub(super) fn duration(seconds: u64) -> String {
    let minutes = (seconds + 30) / 60;
    if minutes < 60 { format!("{minutes}m") } else { format!("{}h {}m", minutes / 60, minutes % 60) }
}

/// The story, at the page's width. `s` has at least one play.
pub(super) fn story(app: &mut App, ui: &mut Ui, s: &Summary, now: f64) {
    let mut scenes = vec![Scene::Time, Scene::Song];
    if !s.artists.is_empty() {
        scenes.push(Scene::Artist);
    }
    if app.replay_days.is_some() {
        scenes.push(Scene::Before);
    }
    let last = scenes.len() - 1;
    app.recap_scene = app.recap_scene.min(last);

    let width = ui.available_width();
    let (rect, resp) = ui.allocate_exact_size(vec2(width, (width * 0.36).clamp(300.0, 380.0)), Sense::click());
    let resp = widgets::named(resp, tr!("tide-story-next"));
    let since = (now - app.recap_seen).clamp(0.0, 0.1) as f32;
    app.recap_seen = now;
    if !ui.is_rect_visible(rect) {
        return;
    }

    // The pointer on the story holds it, once the scene has arrived.
    let still = theme::anim_off();
    let held = resp.hovered() || !ui.input(|i| i.focused);
    if still {
        app.recap_secs = SCENE_SECS;
    } else if app.recap_secs < ENTER_SECS || !held {
        (app.recap_scene, app.recap_secs) = advance(app.recap_scene, app.recap_secs + since, last);
        if app.recap_secs < ENTER_SECS {
            ui.ctx().request_repaint();
        } else if app.recap_secs < SCENE_SECS {
            ui.ctx().request_repaint_after(std::time::Duration::from_millis(33));
        }
    }
    let t = if still { 1.0 } else { theme::ease_out((app.recap_secs / ENTER_SECS).min(1.0)) };

    let radius = theme::panel_radius() as f32;
    let accent = app.accent_color();
    let deep = theme::lerp_color(accent, Color32::BLACK, 0.82);
    ui.painter().rect_filled(rect, radius, deep);
    let mut play = false;
    match scenes[app.recap_scene] {
        Scene::Time => {
            let peak = s.tide.iter().copied().max().unwrap_or(0);
            tide(ui, rect, radius, &s.tide, peak, t, app.recap_secs, Some(accent));
            words(ui, rect, width * 0.7, false, tr!("tide-time"), &duration(s.seconds), &tr!("tide-story-days", n = s.days), t);
            // A point is one day only in a period of days.
            if let Some(day) = s.tide.iter().position(|v| *v == peak).filter(|_| app.replay_days.is_some() && peak > 0) {
                let at = surface(rect, &s.tide, peak, t, day as f32 / (s.tide.len() - 1) as f32);
                let p = ui.painter();
                p.circle_filled(at, 4.5, Color32::WHITE);
                let half = 34.0;
                let label = pos2(at.x.clamp(rect.left() + half, rect.right() - half), at.y - 10.0);
                p.text(label, Align2::CENTER_BOTTOM, duration(peak), theme::semibold(14.0), white(t));
            }
        }
        Scene::Song => {
            let (song, plays) = &s.tracks[0];
            backdrop(ui, rect, radius, &song.thumbs);
            let size = (rect.height() * 0.62).min(width * 0.3);
            let sleeve = Rect::from_min_size(pos2(rect.right() - MARGIN - size * 1.42, rect.center().y - size / 2.0 + 8.0), vec2(size, size));
            record(ui, pos2(sleeve.right() - size * 0.5 + size * 0.44 * t, sleeve.center().y), size * 0.47, song, app.recap_secs);
            widgets::soft_shadow(ui, sleeve, theme::card_radius().min(10.0), 24.0, 0.5);
            widgets::paint_cover_px(ui, sleeve, &song.thumbs, theme::card_radius().min(10.0), 1.0, 544);
            let by = song.artists.iter().map(|a| a.name.as_str()).collect::<Vec<_>>().join(", ");
            words(ui, rect, sleeve.left() - rect.left() - MARGIN * 2.0, true, tr!("tide-story-song"), &song.title, &by, t);
            // Play, on the sleeve's corner.
            let at = pos2(sleeve.left() + 34.0, sleeve.bottom() - 34.0);
            let hit = ui.interact(Rect::from_center_size(at, vec2(46.0, 46.0)), ui.scope_id().with("story-play"), Sense::click());
            let hit = widgets::named(hit, tr!("tide-play-top"));
            ui.painter().circle_filled(at, 22.0 + 1.5 * theme::anim_bool(ui.ctx(), hit.id, hit.hovered(), 0.12), Color32::WHITE);
            widgets::play_triangle(ui, at, 8.0, Color32::BLACK);
            widgets::focus_ring(ui, &hit, hit.rect, 23.0);
            play = hit.clicked();
            count(ui, sleeve, *plays, accent, t);
        }
        Scene::Artist => {
            let (artist, plays) = &s.artists[0];
            // Their covers, one behind the other as they were played most.
            let mut covers: Vec<&crate::model::Track> = Vec::new();
            for (song, _) in s.tracks.iter().filter(|(song, _)| song.artists.iter().any(|a| a.name == *artist)) {
                if covers.len() < 4 && !song.thumbs.is_empty() && covers.iter().all(|c| c.thumbs[0].url != song.thumbs[0].url) {
                    covers.push(song);
                }
            }
            if let Some(first) = covers.first() {
                backdrop(ui, rect, radius, &first.thumbs);
            }
            let size = (rect.height() * 0.6).min(width * 0.26);
            let step = size * 0.3;
            let left = rect.right() - MARGIN - size - step * (covers.len().max(1) - 1) as f32;
            for (i, song) in covers.iter().enumerate().rev() {
                let side = size * (1.0 - 0.13 * i as f32);
                let x = left + (size - side) + step * i as f32 * t;
                let r = Rect::from_min_size(pos2(x, rect.center().y - side / 2.0 + 8.0), vec2(side, side));
                widgets::soft_shadow(ui, r, theme::card_radius().min(10.0), 20.0, 0.45);
                widgets::paint_cover_px(ui, r, &song.thumbs, theme::card_radius().min(10.0), 1.0, 544);
            }
            let room = if covers.is_empty() { width - MARGIN * 2.0 } else { left - rect.left() - MARGIN * 2.0 };
            words(ui, rect, room, true, tr!("tide-story-artist"), artist, &tr!("tide-story-plays", n = *plays), t);
        }
        Scene::Before => {
            let before: u64 = s.before.iter().sum();
            let peak = s.tide.iter().chain(&s.before).copied().max().unwrap_or(0);
            tide(ui, rect, radius, &s.tide, peak, t, app.recap_secs, Some(accent));
            tide(ui, rect, radius, &s.before, peak, t, 0.0, None);
            let pct = s.seconds.abs_diff(before) * 100 / before.max(1);
            let text = if before == 0 {
                tr!("tide-story-new").to_owned()
            } else if pct == 0 {
                tr!("tide-story-same").to_owned()
            } else if s.seconds > before {
                tr!("tide-story-more", pct = pct)
            } else {
                tr!("tide-story-less", pct = pct)
            };
            let note = if before == 0 { String::new() } else { tr!("tide-story-before", time = duration(before).as_str()) };
            words(ui, rect, width * 0.7, false, "", &text, &note, t);
        }
    }
    marks(app, ui, rect, scenes.len());

    if play {
        app.play_list(s.tracks.iter().map(|(t, _)| t.clone()).collect(), 0);
    } else if resp.clicked() {
        // The left third goes back, as in any story; past the last it starts over.
        let back = resp.interact_pointer_pos().is_some_and(|p| p.x < rect.left() + width / 3.0);
        app.recap_scene = if back { app.recap_scene.saturating_sub(1) } else { (app.recap_scene + 1) % scenes.len() };
        app.recap_secs = 0.0;
        ui.ctx().request_repaint();
    }
    // Which way a click goes, while the pointer is there.
    if let Some(p) = resp.hover_pos() {
        let back = p.x < rect.left() + width / 3.0;
        if !(back && app.recap_scene == 0) {
            let (x, glyph) = if back { (rect.left() + 14.0, icon::CHEVRON_LEFT) } else { (rect.right() - 14.0, icon::CHEVRON_RIGHT) };
            widgets::icon_at(ui, pos2(x, rect.center().y), glyph, 18.0, Color32::from_white_alpha(200));
        }
    }
    widgets::focus_ring(ui, &resp, rect, radius);
}

/// The scene after `secs` of `scene`: the next one once its time is up, except past the last.
fn advance(scene: usize, secs: f32, last: usize) -> (usize, f32) {
    if secs >= SCENE_SECS && scene < last { (scene + 1, 0.0) } else { (scene, secs.min(SCENE_SECS)) }
}

fn white(alpha: f32) -> Color32 {
    Color32::from_white_alpha((alpha * 255.0) as u8)
}

/// One mark a scene along the top, the one showing filling up as it goes. Each is a button.
fn marks(app: &mut App, ui: &mut Ui, rect: Rect, n: usize) {
    let (gap, inside) = (6.0, rect.shrink2(vec2(MARGIN, 16.0)));
    let w = (inside.width() - gap * (n - 1) as f32) / n as f32;
    for i in 0..n {
        let bar = Rect::from_min_size(inside.left_top() + vec2((w + gap) * i as f32, 0.0), vec2(w, 4.0));
        let hit = ui.interact(bar.expand2(vec2(0.0, 12.0)), ui.scope_id().with(("story-mark", i)), Sense::click());
        let hit = widgets::named(hit, &format!("{} / {n}", i + 1));
        let done = match i.cmp(&app.recap_scene) {
            std::cmp::Ordering::Less => 1.0,
            std::cmp::Ordering::Equal => app.recap_secs / SCENE_SECS,
            std::cmp::Ordering::Greater => 0.0,
        };
        ui.painter().rect_filled(bar, 2.0, Color32::from_white_alpha(if hit.hovered() { 120 } else { 70 }));
        ui.painter().rect_filled(bar.with_max_x(bar.left() + w * done), 2.0, Color32::WHITE);
        widgets::focus_ring(ui, &hit, bar, 2.0);
        if hit.clicked() {
            (app.recap_scene, app.recap_secs) = (i, 0.0);
        }
    }
}

/// A scene's words at its left: at the top over a tide, at the foot beside covers. The main
/// line takes the biggest size at which it fits on two lines.
#[allow(clippy::too_many_arguments)]
fn words(ui: &Ui, rect: Rect, width: f32, foot: bool, head: &str, main: &str, note: &str, t: f32) {
    let lay = |text: &str, font, color, rows| widgets::galley_wrapped(ui, text, font, color, width, rows);
    let main = [60.0, 48.0, 38.0, 30.0]
        .into_iter()
        .map(|size| lay(main, theme::bold(size), white(t), 2))
        .find(|g| !g.elided && g.size().x <= width + 1.0)
        .unwrap_or_else(|| lay(main, theme::bold(24.0), white(t), 3));
    let head = (!head.is_empty()).then(|| lay(head, theme::semibold(16.0), white(0.8 * t), 1));
    let note = (!note.is_empty()).then(|| lay(note, theme::regular(17.0), white(0.8 * t), 2));
    let lines: Vec<_> = head.into_iter().chain([main]).chain(note).collect();
    let height: f32 = lines.iter().map(|g| g.size().y).sum::<f32>() + 4.0 * (lines.len() - 1) as f32;
    let mut y = if foot { rect.bottom() - MARGIN - height } else { rect.top() + 38.0 };
    for g in lines {
        let h = g.size().y;
        ui.painter().galley(pos2(rect.left() + MARGIN, y), g, Color32::WHITE);
        y += h + 4.0;
    }
}

/// `n×` on the top right corner of a cover.
fn count(ui: &Ui, cover: Rect, n: usize, accent: Color32, t: f32) {
    let ink = widgets::contrast(accent);
    let g = ui.painter().layout_no_wrap(format!("{n}×"), theme::bold(18.0), ink);
    let tag = Rect::from_center_size(cover.right_top() + vec2(-6.0, 6.0), g.size() + vec2(20.0, 10.0));
    ui.painter().rect_filled(tag, tag.height() / 2.0, theme::with_alpha(accent, t));
    ui.painter().galley_with_override_text_color(tag.center() - g.size() / 2.0, g, theme::with_alpha(ink, t));
}

/// The cover filling the scene, dark enough for white words on any of it.
fn backdrop(ui: &Ui, rect: Rect, radius: f32, thumbs: &[crate::model::Thumb]) {
    widgets::paint_cover_soft(ui, rect, thumbs, Color32::from_gray(90), radius);
}

/// The song's record: its cover as the label, turning while the scene runs.
fn record(ui: &Ui, center: Pos2, r: f32, song: &crate::model::Track, secs: f32) {
    let p = ui.painter();
    p.circle_filled(center, r, Color32::from_gray(16));
    for i in 0..6 {
        p.circle_stroke(center, r * (0.5 + 0.08 * i as f32), Stroke::new(1.0, Color32::from_white_alpha(18)));
    }
    widgets::paint_disc(ui, center, r * 0.4, &song.thumbs, secs * 0.9, Color32::WHITE, 226);
    p.circle_filled(center, r * 0.045, Color32::from_gray(16));
}

/// Where the water stands at `x` (0 to 1 across), `values` spread evenly and eased between.
fn surface(rect: Rect, values: &[u64], peak: u64, t: f32, x: f32) -> Pos2 {
    let at = x.clamp(0.0, 1.0) * (values.len() - 1) as f32;
    let i = (at as usize).min(values.len().saturating_sub(2));
    let of = |i: usize| values.get(i).map_or(0.0, |v| *v as f32 / peak.max(1) as f32);
    let level = egui::lerp(of(i)..=of(i + 1), theme::ease_in_out(at - i as f32));
    pos2(rect.left() + rect.width() * x, rect.bottom() - LOW_WATER - level * rect.height() * 0.36 * t)
}

/// The tide: water up to its surface in `water`'s color, or only the surface's line.
#[allow(clippy::too_many_arguments)]
fn tide(ui: &Ui, rect: Rect, radius: f32, values: &[u64], peak: u64, t: f32, secs: f32, water: Option<Color32>) {
    if values.len() < 2 {
        return;
    }
    let n = (rect.width() / 3.0) as usize;
    let line: Vec<Pos2> = (0..=n)
        .map(|i| {
            let p = surface(rect, values, peak, t, i as f32 / n as f32);
            p + vec2(0.0, (p.x * 0.035 + secs * 1.8).sin() * 1.6)
        })
        .collect();
    if let Some(color) = water {
        let mut mesh = egui::Mesh::default();
        for (i, p) in line.iter().enumerate() {
            // The water keeps to the card's round corners.
            let side = (radius - (p.x - rect.left()).min(rect.right() - p.x)).max(0.0);
            let floor = rect.bottom() - (radius - (radius * radius - side * side).max(0.0).sqrt());
            mesh.colored_vertex(pos2(p.x, p.y.min(floor)), theme::with_alpha(color, 0.9));
            mesh.colored_vertex(pos2(p.x, floor), theme::with_alpha(color, 0.35));
            if i > 0 {
                let v = 2 * i as u32;
                mesh.add_triangle(v - 2, v - 1, v);
                mesh.add_triangle(v - 1, v, v + 1);
            }
        }
        ui.painter().add(egui::Shape::mesh(mesh));
    }
    let stroke = if water.is_some() { Stroke::new(2.0, Color32::from_white_alpha(210)) } else { Stroke::new(1.5, Color32::from_white_alpha(120)) };
    ui.painter().add(egui::Shape::line(line, stroke));
}

/// The most heard artists and albums, side by side where they fit, each row filled as far
/// as it was played next to the first.
pub(super) fn rankings(app: &App, ui: &mut Ui, lists: [(&str, &[(String, usize)]); 2]) {
    let accent = app.accent_color();
    let gap = 28.0;
    let side_by_side = ui.available_width() > 640.0;
    let width = if side_by_side { (ui.available_width() - gap) / 2.0 } else { ui.available_width() };
    let draw = |ui: &mut Ui| {
        for (title, rows) in lists.into_iter().filter(|(_, rows)| !rows.is_empty()) {
            ui.vertical(|ui| {
                ui.set_width(width);
                ui.label(egui::RichText::new(title).font(theme::bold(20.0)).color(theme::text()));
                ui.add_space(6.0);
                let most = rows[0].1.max(1) as f32;
                for (name, plays) in rows.iter().take(10) {
                    let (row, _) = ui.allocate_exact_size(vec2(width, 34.0), Sense::hover());
                    let r = theme::thumb_radius().min(8.0);
                    ui.painter().rect_filled(row.with_max_x(row.left() + (width * *plays as f32 / most).max(r * 2.0)), r, theme::with_alpha(accent, 0.22));
                    let number = ui.painter().layout_no_wrap(plays.to_string(), theme::semibold(14.0), theme::text_dim());
                    let y = row.center().y;
                    ui.painter().galley(pos2(row.right() - 12.0 - number.size().x, y - number.size().y / 2.0), number.clone(), theme::text_dim());
                    let name = widgets::galley(ui, name, theme::regular(15.0), theme::text(), width - 36.0 - number.size().x);
                    ui.painter().galley(pos2(row.left() + 12.0, y - name.size().y / 2.0), name, theme::text());
                }
            });
            ui.add_space(if side_by_side { gap - ui.spacing().item_spacing.x } else { 20.0 });
        }
    };
    if side_by_side { ui.horizontal_top(draw); } else { draw(ui); }
}

#[cfg(test)]
mod tests {
    use super::{SCENE_SECS, advance};

    #[test]
    fn scenes_move_on_and_stop_at_the_last() {
        assert_eq!(advance(0, 1.0, 2), (0, 1.0));
        assert_eq!(advance(0, SCENE_SECS, 2), (1, 0.0));
        assert_eq!(advance(2, SCENE_SECS + 1.0, 2), (2, SCENE_SECS));
    }
}
