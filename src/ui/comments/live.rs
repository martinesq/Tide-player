//! SoundCloud's Live comments, as Tide's: on Track time, each comment rises from a line
//! of the song as the playhead reaches it, stays a few seconds and drifts away.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use egui::{Color32, CornerRadius, Rect, Sense, Ui, pos2, vec2};

use super::{Act, Comment, Node, State};
use crate::theme;
use crate::ui::{App, widgets};

/// A jump further on than this (s) is a seek: what it skipped over isn't shown.
const SEEK: f32 = 3.0;
/// A comment's time on screen (s): it rises for the first `RISE` and leaves after `LEAVE`.
const LIFE: f32 = 9.0;
const RISE: f32 = 0.54;
const LEAVE: f32 = 7.2;
const MOST: usize = 5;
/// The next page is asked for when the song is this close (s) to the last comment in hand.
const AHEAD: f32 = 15.0;
const ORANGE: Color32 = Color32::from_rgb(0xff, 0x7a, 0x33);

/// The listener's choice, kept between launches.
static ON: AtomicBool = AtomicBool::new(false);

pub fn on() -> bool {
    ON.load(Ordering::Relaxed)
}

pub fn set_on(on: bool) {
    ON.store(on, Ordering::Relaxed);
}

#[derive(Default)]
pub struct Feed {
    /// Where the playhead was last seen (s).
    at: Option<f32>,
    /// On screen, oldest first, with when each appeared.
    shown: VecDeque<(Instant, Comment)>,
}

impl Feed {
    /// The playhead is at `t`: what it passed since last time appears.
    fn advance<'a>(&mut self, t: f32, now: Instant, comments: impl Iterator<Item = &'a Comment>) {
        self.shown.retain(|(born, _)| now.duration_since(*born).as_secs_f32() < LIFE);
        let from = match self.at {
            Some(at) if t >= at && t - at <= SEEK => at,
            // Just opened, or a seek: from here on, nothing replayed.
            _ => {
                self.shown.clear();
                t
            }
        };
        self.shown.extend(comments.filter(|c| c.at.is_some_and(|at| at > from && at <= t)).map(|c| (now, c.clone())));
        while self.shown.len() > MOST {
            self.shown.pop_front();
        }
        self.at = Some(t);
    }
}

/// Opacity, and how far below its place, of a comment `age` seconds on screen. `still`:
/// animations are off.
fn pose(age: f32, still: bool) -> (f32, f32) {
    if still {
        (1.0, 0.0)
    } else if age < RISE {
        let k = 1.0 - (1.0 - age / RISE).powi(4);
        (k, 26.0 * (1.0 - k))
    } else if age > LEAVE {
        let k = ((age - LEAVE) / (LIFE - LEAVE)).min(1.0);
        (1.0 - k, -18.0 * k)
    } else {
        (1.0, 0.0)
    }
}

/// In the list's place: the comments rising, over the song as a line with a tick where each
/// one was left.
pub(super) fn show(app: &App, ui: &mut Ui, st: &mut State, acts: &mut Vec<Act>) {
    let area = ui.available_rect_before_wrap();
    ui.allocate_rect(area, Sense::hover());
    let t = app.current_at().as_secs_f32();
    let duration = app.audio.status.duration_ms.load(Ordering::Relaxed) as f32 / 1000.0;
    let now = Instant::now();
    let State { root, live, pending, failed, .. } = st;
    let comments = || root.iter().filter_map(|n| if let Node::Comment(c, _) = n { Some(&**c) } else { None });
    // A song still loading reports the last one's position.
    if !app.buffering {
        live.advance(t, now, comments());
    }
    // Comments come a page at a time, in the song's order.
    if let Some(Node::More { token, .. }) = root.last() {
        if pending.contains(token) {
            ui.ctx().request_repaint_after(Duration::from_millis(100));
        } else if !failed.contains(token) && comments().filter_map(|c| c.at).next_back().is_none_or(|at| at < t + AHEAD) {
            // shortcut: a page that failed isn't asked for again here (the order chips load
            // afresh); retry on a timer if it turns out to matter.
            acts.push(Act::Fetch(token.clone()));
        }
    }

    let line = Rect::from_min_max(pos2(area.left() + 8.0, area.bottom() - 30.0), pos2(area.right() - 8.0, area.bottom() - 4.0));
    let y = line.center().y;
    let painter = ui.painter();
    painter.hline(line.x_range(), y, egui::Stroke::new(2.0, theme::glass(0.14)));
    if duration > 0.0 {
        let x = |at: f32| line.left() + (at / duration).clamp(0.0, 1.0) * line.width();
        for at in comments().filter_map(|c| c.at) {
            painter.rect_filled(Rect::from_center_size(pos2(x(at), y), vec2(2.0, 14.0)), 1.0, if at <= t { ORANGE } else { theme::glass(0.28) });
        }
        painter.circle_filled(pos2(x(t), y), 12.0, ORANGE.gamma_multiply(0.35));
        painter.circle_filled(pos2(x(t), y), 8.0, theme::text());
    }

    let stage = Rect::from_min_max(area.min, pos2(area.right(), line.top()));
    let still = theme::anim_off();
    // Until something next changes on screen (s).
    let mut next = if app.playing() { 0.25 } else { f32::INFINITY };
    let mut bottom = stage.bottom() - 18.0;
    for (born, c) in live.shown.iter().rev() {
        let age = now.duration_since(*born).as_secs_f32();
        // Not cleared out while a song is loading.
        if age >= LIFE {
            continue;
        }
        next = next.min(if still {
            LIFE - age
        } else if age < RISE || age >= LEAVE {
            0.0
        } else {
            LEAVE - age
        });
        let text_w = (stage.width().min(520.0) - 66.0).max(60.0);
        let name = widgets::galley(ui, &c.author, theme::semibold(13.0), theme::text(), text_w * 0.7);
        let time = widgets::galley(ui, &crate::ui::fmt_time(c.at.unwrap_or_default() as u32), theme::semibold(11.5), ORANGE, 64.0);
        let body = ui.painter().layout(c.text.clone(), theme::regular(14.5), theme::text(), text_w);
        let size = vec2(66.0 + (name.size().x + 8.0 + time.size().x).max(body.size().x), 20.0 + (20.0 + body.size().y).max(32.0));
        let (alpha, drop) = pose(age, still);
        let rect = Rect::from_min_size(pos2(stage.left() + 4.0, bottom - size.y + drop), size);
        // They fade out toward the top.
        let fade = ((rect.center().y - stage.top()) / (stage.height() * 0.3).max(1.0)).clamp(0.0, 1.0);
        let mut child = ui.new_child(egui::UiBuilder::new().max_rect(stage));
        child.set_clip_rect(stage.intersect(ui.clip_rect()));
        child.multiply_opacity(alpha * fade);
        child.painter().rect_filled(rect, CornerRadius { nw: 16, ne: 16, sw: 4, se: 16 }, theme::glass(0.08));
        let avatar = Rect::from_min_size(rect.min + vec2(10.0, 10.0), vec2(32.0, 32.0));
        child.painter().circle_filled(avatar.center(), 16.0, theme::glass(0.10));
        if !c.avatar.is_empty() {
            widgets::paint_remote(&child, &c.avatar, avatar, 16.0, Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)), Color32::WHITE);
        }
        let x = avatar.right() + 10.0;
        let time_at = pos2(x + name.size().x + 8.0, rect.top() + 11.0);
        child.painter().galley(pos2(x, rect.top() + 10.0), name, theme::text());
        child.painter().galley(time_at, time, ORANGE);
        child.painter().galley(pos2(x, rect.top() + 30.0), body, theme::text());
        bottom -= size.y + 10.0;
        if bottom <= stage.top() {
            break;
        }
    }
    if next.is_finite() {
        ui.ctx().request_repaint_after(Duration::from_secs_f32(next.max(0.016)));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn comment(id: &str, at: f32) -> Comment {
        Comment {
            id: id.into(),
            at: Some(at),
            author: String::new(),
            avatar: String::new(),
            published: String::new(),
            text: String::new(),
            likes: String::new(),
            likes_liked: String::new(),
            replies: String::new(),
            creator: false,
            hearted: false,
            liked: false,
            replies_token: None,
            reply_params: None,
            like_action: None,
            unlike_action: None,
            mention: 0,
        }
    }

    #[test]
    fn comments_appear_as_the_playhead_passes_them() {
        let all: Vec<Comment> = (1..=8).map(|i| comment(&i.to_string(), i as f32)).chain([comment("late", 60.0)]).collect();
        let shown = |f: &Feed| f.shown.iter().map(|(_, c)| c.id.clone()).collect::<Vec<_>>();
        let (mut f, start) = (Feed::default(), Instant::now());
        // Opening the panel mid-song replays nothing.
        f.advance(0.5, start, all.iter());
        assert!(shown(&f).is_empty());
        f.advance(2.5, start, all.iter());
        assert_eq!(shown(&f), ["1", "2"]);
        // Only the newest few stay.
        f.advance(5.0, start, all.iter());
        f.advance(7.5, start, all.iter());
        assert_eq!(shown(&f), ["3", "4", "5", "6", "7"]);
        // Each leaves after its time.
        f.advance(7.6, start + Duration::from_secs(10), all.iter());
        assert!(shown(&f).is_empty());
        // A seek, on or back, starts over from there.
        f.advance(59.0, start, all.iter());
        assert!(shown(&f).is_empty());
        f.advance(61.0, start, all.iter());
        assert_eq!(shown(&f), ["late"]);
        f.advance(3.0, start, all.iter());
        assert!(shown(&f).is_empty());
    }
}
