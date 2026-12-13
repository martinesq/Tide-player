//! Listen together: the page (start, join, the room), the host sending its playback
//! to the room, and guests following it. The connection itself is `crate::jam`.

use std::hash::{Hash, Hasher};
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use egui::{Align2, RichText, Sense, Ui, pos2, vec2};

use super::pages::{divider, page_title, section_label, setting_row, settings_card, toggle};
use super::queue::Entry;
use super::widgets::{icon_at, pill};
use super::{Action, App, Page};
use crate::audio::AudioCmd;
use crate::jam::{Cmd, Event, HISTORY_MAX, Jam, Member, QUEUE_MAX, QueueEntry, RoomState, Tick};
use crate::model::{Target, Track};
use crate::theme::{self, icon};

/// Guests further than this from the host jump to where the host is.
const MAX_DRIFT: Duration = Duration::from_millis(350);
/// The host sends its queue and position this often, as Tide does.
const STATE_EVERY: Duration = Duration::from_secs(1);

/// How the host keeps the jam's queue in order (#510).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Order {
    /// As songs come in: people's after the current song, ahead of autoplay's.
    #[default]
    Added,
    /// People's songs take turns, and new ones join the turns as they come in.
    ByListener,
}

#[derive(Default)]
pub struct Session {
    conn: Option<Jam>,
    /// We started the room (until the server says who the host is).
    created: bool,
    welcomed: bool,
    reconnecting: bool,
    you: String,
    host: String,
    control: bool,
    /// Guests may add songs.
    queue: bool,
    members: Vec<Member>,
    /// Host: how the queue is kept in order.
    pub order: Order,
    /// Host: the latest Play next, which By listener leaves next.
    next: Option<String>,
    /// The code typed on the page.
    code_input: String,
    /// The name others see (saved); empty: the account's name.
    pub name: String,
    error: Option<String>,

    // host
    /// Fingerprint of the last state sent, and where playback was then.
    sent_sig: u64,
    sent: Option<(Tick, Instant)>,
    /// A guest asked for the state: the next one says so.
    sync: bool,

    // guest
    /// The host's latest position.
    last: Option<(Tick, Instant)>,
    /// The song we started for the room, and when we asked for it.
    loaded: Option<String>,
    /// The song last shown paused, without loading it.
    shown: String,
    /// The last song reported to YouTube as played, so pauses don't count it twice.
    reported: Option<String>,
    load_started: Option<Instant>,
    /// How long songs take to start here, so they're opened that far ahead.
    load_ms: u64,
    /// Steps of the YTM_JAM_SCRIPT dev hook already run.
    script_done: usize,
}

impl Session {
    pub fn active(&self) -> bool {
        self.conn.is_some()
    }

    pub fn is_host(&self) -> bool {
        self.active() && if self.welcomed { self.you == self.host } else { self.created }
    }

    /// In a room someone else hosts: playback follows the host.
    pub fn guest(&self) -> bool {
        self.active() && !self.is_host()
    }

    /// A guest the host hasn't let control playback.
    pub fn guest_without_control(&self) -> bool {
        self.guest() && !self.control
    }

    /// The room's invite link, once it has let you in.
    pub fn link(&self) -> Option<&str> {
        self.conn.as_ref().filter(|_| self.welcomed).and_then(|c| c.link.as_deref())
    }

    pub fn member_count(&self) -> usize {
        self.members.len()
    }

    fn leave(&mut self) {
        // is_host() depends on conn still being present.
        let host = self.is_host();
        if let Some(c) = self.conn.take() {
            if host {
                c.end();
            }
            c.leave();
        }
    }
}

fn my_name(app: &App) -> String {
    [Some(app.jam.name.clone()), app.account_name.clone()]
        .into_iter()
        .flatten()
        .map(|n| n.trim().to_owned())
        .find(|n| !n.is_empty())
        .unwrap_or_else(|| crate::tr!("jam-guest").to_owned())
}

/// A new session, keeping what the page holds (the typed code, the name).
fn fresh(app: &mut App, created: bool) {
    let code_input = std::mem::take(&mut app.jam.code_input);
    let name = std::mem::take(&mut app.jam.name);
    app.jam = Session { created, code_input, name, control: true, queue: true, load_ms: 800, ..Default::default() };
}

pub fn start(app: &mut App) {
    leave(app);
    fresh(app, true);
    app.jam.conn = Some(Jam::start(&app.backend, None, my_name(app)));
    // Guests get the host's exact upload: a song version standing in for a music video
    // goes back to the video, from the same point.
    app.play_listed_upload();
}

/// `code`: the room's code, or its invite link.
pub fn join(app: &mut App, code: &str) {
    let Some(code) = crate::deeplink::parse(code).or_else(|| crate::jam::normalize_code(code)) else {
        app.jam.error = Some(crate::tr!("jam-code-length").into());
        return;
    };
    if app.jam.conn.as_ref().is_some_and(|c| c.code == code) {
        return;
    }
    leave(app);
    // A guest plays at the host's position: where the track playing here was left is noted now.
    app.note_where_left();
    app.left_from = None;
    fresh(app, false);
    app.jam.conn = Some(Jam::start(&app.backend, Some(code), my_name(app)));
    app.play_listed_upload();
}

/// Leave the room (the host ends it for everyone). Playback carries on locally.
pub fn leave(app: &mut App) {
    let active = app.jam.active();
    app.jam.leave();
    fresh(app, false);
    if active {
        for entry in &mut app.queue.entries {
            entry.jam = None;
        }
        forget_queue_actions(app);
    }
    // A guest's queue was the host's: hidden explicit songs leave it.
    app.queue.drop_explicit();
}

/// Dev hooks: YTM_JAM_HOST=1 starts a room, YTM_JAM_JOIN=<code> joins one.
pub fn dev_hooks(app: &mut App) {
    if super::dev_var("YTM_JAM_HOST").is_some() {
        app.go(Page::Jam);
        start(app);
    } else if let Some(code) = super::dev_var("YTM_JAM_JOIN") {
        app.go(Page::Jam);
        join(app, code);
    }
}

/// Dev hook: YTM_JAM_SCRIPT="<secs>:<action>,…" presses buttons at those app times, as
/// whoever this instance is (a guest's go to the host as requests). Actions: skip, prev,
/// toggle, seek=<secs>, add=<videoId> (titled with it), control=on|off, queue=on|off, and
/// the host's order=added|listener and shuffle.
pub fn dev_script(app: &mut App, ctx: &egui::Context, now: f64) {
    let Some(script) = super::dev_var("YTM_JAM_SCRIPT") else { return };
    for (i, step) in script.split(',').enumerate() {
        let Some((t, act)) = step.split_once(':') else { continue };
        let Ok(t) = t.parse::<f64>() else { continue };
        if i < app.jam.script_done {
            continue;
        }
        if now < t {
            // A paused app doesn't redraw on its own.
            ctx.request_repaint_after(Duration::from_secs_f64(t - now));
            break;
        }
        app.jam.script_done = i + 1;
        log::info!("jam: script {act}");
        match act {
            "skip" => app.next(),
            "prev" => app.prev(),
            "toggle" => app.toggle(),
            "control=on" => set_control(app, true, app.jam.queue),
            "control=off" => set_control(app, false, app.jam.queue),
            "queue=on" => set_control(app, app.jam.control, true),
            "queue=off" => set_control(app, app.jam.control, false),
            "order=added" => set_order(app, Order::Added),
            "order=listener" => set_order(app, Order::ByListener),
            "shuffle" => shuffle_once(app),
            a if a.starts_with("add=") => {
                let track = crate::model::Track { id: a[4..].to_owned(), title: a[4..].to_owned(), artists: vec![], ..Default::default() };
                app.apply(Action::Enqueue(track));
            }
            a if a.starts_with("seek=") => {
                if let Ok(s) = a[5..].parse() {
                    app.apply(Action::Seek(s));
                }
            }
            _ => {}
        }
    }
}

/// A link (or a code from another launch) asked to join a room: its code is filled in on
/// the page, and joining waits for Join, so a web page can't put anyone in a room.
pub fn open_link(app: &mut App, code: String) {
    app.go(Page::Jam);
    let normalized = crate::jam::normalize_code(&code);
    if normalized.is_some() && app.jam.conn.as_ref().map(|c| Some(&c.code)) == Some(normalized.as_ref()) {
        return;
    }
    app.jam.code_input = normalized.unwrap_or(code);
    app.jam.error = None;
    if app.jam.conn.is_some() {
        app.toast(crate::tr!("jam-leave-before-joining"));
    }
}

/// Every frame: handle what arrived, then (host) send changes or (guest) catch up.
pub fn tick(app: &mut App) {
    let Some(conn) = &mut app.jam.conn else { return };
    let mut events = Vec::new();
    while let Some(e) = conn.try_recv() {
        events.push(e);
    }
    for e in events {
        on_event(app, e);
    }
    if !app.jam.welcomed || app.jam.reconnecting {
        return;
    }
    if app.jam.is_host() {
        host_send(app);
    } else {
        guest_follow(app);
    }
}

fn on_event(app: &mut App, e: Event) {
    let s = &mut app.jam;
    match e {
        Event::Welcome { you, host, members, .. } => {
            let rejoin = s.welcomed;
            s.welcomed = true;
            s.reconnecting = false;
            s.error = None;
            s.you = you;
            s.host = host;
            s.members = members;
            // Send our state straight away when hosting.
            s.sent_sig = 0;
            if !rejoin && s.created {
                app.toast(crate::tr!("jam-started"));
            } else if !rejoin {
                app.toast(crate::tr!("jam-joined"));
            }
        }
        Event::Members { host, members } => {
            let promoted = s.you != s.host && host == s.you;
            s.host = host;
            s.members = members;
            if promoted {
                s.sent_sig = 0;
                // The queue is ours now: hidden explicit songs leave it.
                app.queue.drop_explicit();
                app.toast(crate::tr!("jam-became-host"));
            }
        }
        Event::State(state, at) => {
            if s.is_host() {
                return;
            }
            s.control = state.control;
            s.queue = state.add;
            apply_state(app, state, at);
        }
        Event::Req { from, name, cmd } => {
            log::info!("jam: {name} asks {cmd:?}");
            host_request(app, from, name, cmd);
        }
        Event::Notice(m) => {
            log::info!("jam: {m}");
            app.toast(m);
        }
        Event::Reconnecting => s.reconnecting = true,
        Event::Closed(msg) => {
            let first = !s.welcomed;
            leave(app);
            if first {
                app.jam.error = Some(msg);
            } else {
                app.toast(msg);
            }
        }
    }
}

// ------------------------------------------------------------------------ host

/// The part of the queue the room sees, the playing song's position, and a signature
/// of what would be sent: it runs every frame, so the state itself is only built
/// (`host_state`) when the signature changed.
fn host_tick(app: &App) -> (std::ops::Range<usize>, Tick, u64) {
    let len = app.queue.entries.len();
    let range = app.queue.index.map_or(0..0, |i| i.saturating_sub(HISTORY_MAX)..(i + 1 + QUEUE_MAX).min(len));
    let vid = app.current().map(|t| t.id.clone()).unwrap_or_default();
    let (pos, playing) = match app.resume_at {
        Some(at) => (at, false),
        None => (app.audio.status.position(), app.playing()),
    };
    let mut h = std::collections::hash_map::DefaultHasher::new();
    for entry in app.queue.entries.get(range.clone()).unwrap_or_default() {
        entry.track.id.hash(&mut h);
        entry.jam.hash(&mut h);
    }
    app.queue.index.map(|i| i - range.start).hash(&mut h);
    vid.hash(&mut h);
    playing.hash(&mut h);
    app.generation.hash(&mut h);
    (app.jam.control, app.jam.queue).hash(&mut h);
    (range, Tick { vid, pos: pos.as_millis() as u64, playing }, h.finish() | 1)
}

fn host_state(rows: &[Entry], index: usize, tick: &Tick) -> RoomState {
    let queue = rows.iter().map(|e| e.track.clone()).collect();
    RoomState { queue, index, vid: tick.vid.clone(), pos: tick.pos, playing: tick.playing, ..Default::default() }
}

fn host_send(app: &mut App) {
    // A song still loading has no real position yet: send once it plays.
    if app.buffering {
        return;
    }
    let (range, tick, sig) = host_tick(app);
    let now = Instant::now();
    // Sent on any change, on a seek (the position moved from where it should be) and,
    // for guests to stay in line, every second.
    let same = !app.jam.sync && sig == app.jam.sent_sig && app.jam.sent.as_ref().is_some_and(|(sent, at)| {
        at.elapsed() < STATE_EVERY && sent.position_at(*at).as_millis().abs_diff(tick.pos.into()) <= 1500
    });
    if same {
        return;
    }
    let index = app.queue.index.map_or(0, |i| i - range.start);
    let mut state = host_state(app.queue.entries.get(range).unwrap_or_default(), index, &tick);
    let s = &mut app.jam;
    let Some(conn) = &s.conn else { return };
    (state.control, state.add, state.sync) = (s.control, s.queue, std::mem::take(&mut s.sync));
    log::debug!("jam: sending state ({} songs, {} at {} ms, playing {})", state.queue.len(), state.vid, state.pos, state.playing);
    conn.send_state(&state);
    s.sent_sig = sig;
    s.sent = Some((tick, now));
}

fn host_request(app: &mut App, from: String, name: String, cmd: Cmd) {
    if !app.jam.is_host() {
        return;
    }
    if cmd == Cmd::Sync {
        app.jam.sync = true;
        return;
    }
    if if cmd.is_control() { !app.jam.control } else { !app.jam.queue } {
        log::info!("jam: {name} isn't allowed {cmd:?}");
        return;
    }
    // The host's setting decides what the jam plays.
    if app.hide_explicit && cmd.track().is_some_and(|t| t.explicit) {
        app.toast(crate::tr!("jam-explicit-skipped", name = name.as_str()));
        return;
    }
    let current = app.queue.index;
    match cmd {
        Cmd::Add { track } => {
            app.toast(crate::tr!("jam-guest-added", name = name.as_str(), title = track.title.as_str()));
            let entry = Entry::new(track, Some(QueueEntry::new(from, Some(name))));
            let Some(i) = app.queue.index else {
                app.queue.enqueue(entry);
                app.play_current();
                return;
            };
            // After the current song and the other songs people added, ahead of autoplay. In
            // By listener at the end, after their other songs, for the turns to place it.
            let mut at = if app.jam.order == Order::ByListener { app.queue.entries.len() } else { i + 1 };
            while app.queue.entries.get(at).is_some_and(|e| e.jam.as_ref().is_some_and(|j| j.by.is_some())) {
                at += 1;
            }
            app.queue.insert_at(at, entry);
            app.prefetch_next();
            reorder(app);
        }
        Cmd::Next { track } => {
            app.toast(crate::tr!("jam-guest-queued-next", name = name.as_str(), title = track.title.as_str()));
            let jam = QueueEntry::new(from, Some(name));
            app.jam.next = Some(jam.id.clone());
            if app.queue.play_next(Entry::new(track, Some(jam))) {
                app.play_current();
            } else {
                app.prefetch_next();
            }
            reorder(app);
        }
        // Picked from a list: that list becomes the queue, as in Tide.
        Cmd::PlayTrack { track, list } => match list.iter().position(|t| t.id == track.id) {
            Some(i) if list.len() > 1 => {
                app.queue_source = None;
                app.play_list(list, i);
            }
            _ => {
                app.queue.play_now(Entry::new(track, Some(QueueEntry::new(from, Some(name)))));
                reorder(app);
                app.play_current();
            }
        },
        Cmd::Play if !app.playing() => app.toggle(),
        Cmd::Pause if app.playing() => app.toggle(),
        Cmd::Play | Cmd::Pause | Cmd::Sync => {}
        Cmd::Skip => app.next(),
        Cmd::Prev => app.prev(),
        Cmd::Seek { pos } => app.apply(Action::Seek(pos as f32 / 1000.0)),
        Cmd::Jump { previous, index, id } => {
            if let Some(i) = current.and_then(|c| jump_target(&app.queue.entries, c, previous, index, &id)) {
                app.queue.index = Some(i);
                app.queue.drop_explicit();
                app.play_current();
            }
        }
        Cmd::Remove { index } => {
            if let Some(i) = current.and_then(|c| next_row(c, index, app.queue.entries.len())) {
                app.apply(Action::QueueRemove(i));
            }
        }
        Cmd::Move { from, to } => {
            let len = app.queue.entries.len();
            let row = |i| current.and_then(|c| next_row(c, i, len));
            if let (Some(f), Some(t)) = (row(from), row(to))
                && app.queue.move_track(f, if t > f { t + 1 } else { t })
            {
                app.jam.order = Order::Added;
                app.prefetch_next();
            }
        }
        Cmd::Clear => app.apply(Action::QueueClear),
        Cmd::Shuffle => app.toggle_shuffle(),
        Cmd::Repeat => app.queue.repeat = app.queue.repeat.next(),
    }
}

/// Songs the host adds have their own turn even if a guest queued the same song.
pub fn host_entry(app: &mut App, track: Track, next: bool) -> Entry {
    if !app.jam.is_host() || app.jam.you.is_empty() {
        return track.into();
    }
    let jam = QueueEntry::new(app.jam.you.clone(), None);
    if next {
        app.jam.next = Some(jam.id.clone());
    }
    Entry::new(track, Some(jam))
}

/// Host: keep the queue in `order` from now on. As added keeps the order it has. By
/// listener turns the player's Shuffle off (keeping the order), which would reshuffle
/// the playlist's next pages and, turned off, put back the order from before.
pub fn set_order(app: &mut App, order: Order) {
    app.jam.order = order;
    if order == Order::ByListener {
        app.queue.clear_shuffle();
    }
    reorder(app);
}

/// Host: the songs after the current one shuffled, once, the player's Shuffle off as for
/// By listener. New songs then go in as added (By listener would only put its turns back).
pub fn shuffle_once(app: &mut App) {
    let from = app.queue.index.map_or(0, |i| i + 1).min(app.queue.entries.len());
    let (done, rest) = app.queue.entries.split_at_mut(from);
    super::shuffle(rest, done, |e| &e.track);
    app.queue.clear_shuffle();
    app.jam.order = Order::Added;
    app.jam.next = None;
    app.prefetch_next();
}

/// By listener: the songs after the current one, and after the latest Play next, put in
/// turns (`by_listener`) from the one after whoever added the song playing.
pub fn reorder(app: &mut App) {
    let (s, q) = (&mut app.jam, &mut app.queue);
    if s.order != Order::ByListener || !s.is_host() {
        return;
    }
    let mut from = q.index.map_or(0, |i| i + 1);
    let after = q.current_entry().and_then(|e| e.jam.as_ref()).map(|j| j.owner.as_str());
    if s.next.is_some() && s.next.as_deref() == q.entries.get(from).and_then(Entry::jam_id) {
        from += 1;
    } else {
        s.next = None;
    }
    let Some(rest) = q.entries.get(from..) else { return };
    let owners: Vec<Option<&str>> = rest.iter().map(|e| e.jam.as_ref().map(|j| j.owner.as_str())).collect();
    let listeners: Vec<&str> = s.members.iter().map(|m| m.id.as_str()).collect();
    let order = by_listener(&owners, &listeners, after);
    if order.iter().enumerate().all(|(i, &j)| i == j) {
        return;
    }
    let mut rest: Vec<Option<_>> = q.entries.drain(from..).map(Some).collect();
    q.entries.extend(order.into_iter().filter_map(|j| rest[j].take()));
    app.prefetch_next();
}

/// Host: a new queue replaced all or part of the old one.
pub fn queue_replaced(app: &mut App) {
    if app.jam.is_host() {
        forget_queue_actions(app);
    }
}

fn forget_queue_actions(app: &mut App) {
    app.jam.next = None;
    // An undo of the queue from before would bring back songs no one added now.
    if matches!(app.undo, Some(super::undo::Undo::Queue(_))) {
        app.undo = None;
    }
}

/// Host: the queue came back shuffled or not (a playlist's Shuffle, an undo). The player's
/// Shuffle is an order of the host's own, which By listener would undo, so then the order
/// goes back to As added; otherwise By listener puts it in turns again.
pub fn queue_came_back(app: &mut App) {
    if app.queue.shuffled() {
        app.jam.order = Order::Added;
    }
    reorder(app);
}

/// By listener's order for songs added by `owners` (member IDs; None for the playlist's
/// and autoplay's): one song from each listener in turn, each one's in the order they
/// were, skipping anyone with none left, then the songs no one added, as they were. The
/// turns go in `listeners`' order, from the one after `after` (whose song plays now);
/// people who left keep a turn, after them (by ID, so in the same order each time),
/// `after` too if they left.
/// Indexes into `owners`.
fn by_listener(owners: &[Option<&str>], listeners: &[&str], after: Option<&str>) -> Vec<usize> {
    let mut left: Vec<&str> = owners.iter().flatten().copied().chain(after).filter(|o| !listeners.contains(o)).collect();
    left.sort_unstable();
    left.dedup();
    let mut turns: Vec<&str> = listeners.to_vec();
    turns.extend(left);
    if let Some(p) = after.and_then(|a| turns.iter().position(|t| *t == a)) {
        turns.rotate_left(p + 1);
    }
    let mut songs = vec![std::collections::VecDeque::new(); turns.len()];
    let mut unowned = Vec::new();
    for (i, o) in owners.iter().enumerate() {
        match o.and_then(|o| turns.iter().position(|t| *t == o)) {
            Some(t) => songs[t].push_back(i),
            None => unowned.push(i),
        }
    }
    let mut out = Vec::with_capacity(owners.len());
    while out.len() + unowned.len() < owners.len() {
        out.extend(songs.iter_mut().filter_map(|s| s.pop_front()));
    }
    out.extend(unowned);
    out
}

/// Host, above the queue: how it's kept in order, and Shuffle once.
pub fn order_row(app: &mut App, ui: &mut Ui, pad: f32) {
    ui.horizontal(|ui| {
        ui.add_space(pad);
        let modes = [
            (Order::Added, crate::tr!("jam-order-added"), crate::tr!("jam-order-added-desc")),
            (Order::ByListener, crate::tr!("jam-order-by-listener"), crate::tr!("jam-order-by-listener-desc")),
        ];
        for (order, label, desc) in modes {
            if super::widgets::chip(ui, label, app.jam.order == order).on_hover_text(desc).clicked() {
                set_order(app, order);
            }
        }
        if super::widgets::icon_button(ui, icon::SHUFFLE, 14.0, crate::tr!("jam-shuffle-once"), false).clicked() {
            shuffle_once(app);
        }
    });
}

/// The queue row of what's `index` songs after the next one; `None` past the end,
/// including for an index too large to add, which a guest's app can send as it likes.
fn next_row(current: usize, index: usize, len: usize) -> Option<usize> {
    current.checked_add(1)?.checked_add(index).filter(|&i| i < len)
}

/// Where a guest's jump goes: the row they counted to, or, the queue having moved since,
/// the nearest one with that song on the same side of the current song.
fn jump_target(entries: &[Entry], current: usize, previous: bool, index: usize, id: &str) -> Option<usize> {
    let is = |&i: &usize| entries.get(i).is_some_and(|e| e.track.id == id);
    let counted = if previous { index.checked_add(1).and_then(|n| current.checked_sub(n)) } else { next_row(current, index, entries.len()) };
    counted.filter(is).or_else(|| {
        if previous { (0..current.min(entries.len())).rev().find(is) } else { (current.saturating_add(1)..entries.len()).find(is) }
    })
}

/// Host: what guests may do (control playback, add songs). The next state tells them.
fn set_control(app: &mut App, on: bool, queue: bool) {
    app.jam.control = on;
    app.jam.queue = queue;
}

// ----------------------------------------------------------------------- guest

fn apply_state(app: &mut App, state: RoomState, at: Instant) {
    let tick = Tick { vid: state.vid.clone(), pos: state.pos, playing: state.playing };
    app.queue_source = None;
    app.queue.fill = None;
    // The host's queue, in the host's order.
    app.queue.clear_shuffle();
    app.play_pending = None;
    app.queue.index = Some(state.index);
    // A state arrives every second: the queue is only replaced when its songs change.
    if !app.queue.entries.iter().map(|e| &e.track.id).eq(state.queue.iter().map(|t| &t.id)) {
        app.queue.entries = state.queue.into_iter().map(Entry::from).collect();
    }
    app.jam.last = Some((tick, at));
    sync(app);
}

/// Get playback to where the host is.
fn sync(app: &mut App) {
    let Some((tick, at)) = app.jam.last.clone() else { return };
    if tick.vid.is_empty() {
        return;
    }
    if app.current_id() != Some(tick.vid.as_str()) {
        match app.queue.entries.iter().position(|e| e.track.id == tick.vid) {
            Some(i) => app.queue.index = Some(i),
            None => return,
        }
    }
    let target = tick.position_at(at);
    if app.jam.loaded.as_deref() != Some(tick.vid.as_str()) || app.resume_at.is_some() {
        if tick.playing {
            // Opened a little ahead: by the time it starts, the host is there.
            let ahead = Duration::from_millis(app.jam.load_ms);
            // Joining a song counts as a play; catching up on the same one doesn't.
            let report = app.jam.reported.as_deref() != Some(tick.vid.as_str());
            app.jam.reported = Some(tick.vid.clone());
            app.jam.loaded = Some(tick.vid.clone());
            app.jam.load_started = Some(Instant::now());
            app.play_current_at(target + ahead, report);
        } else if app.jam.loaded.is_some() || app.jam.shown != tick.vid || app.resume_at != Some(target) {
            // Paused: show the song at the host's position without loading it.
            app.audio.send(AudioCmd::Stop);
            app.jam.loaded = None;
            app.jam.shown.clone_from(&tick.vid);
            app.resume_at = Some(target);
            app.audio.status.position_ms.store(target.as_millis() as u64, Ordering::Relaxed);
            app.audio.status.duration_ms.store(app.current().and_then(|t| t.duration).map_or(0, |d| d as u64 * 1000), Ordering::Relaxed);
            app.request_art();
            if let Some(t) = app.current().cloned() {
                app.show_in_media(&t);
            }
        }
        return;
    }
    if app.buffering {
        return;
    }
    if tick.playing != app.playing() {
        app.audio.send(if tick.playing { AudioCmd::Resume } else { AudioCmd::Pause });
    }
    let pos = app.audio.status.position_smooth();
    let off = pos.as_millis() as i64 - target.as_millis() as i64;
    log::debug!("jam: {off:+} ms from the host (at {} ms, host {} ms)", pos.as_millis(), target.as_millis());
    if off.unsigned_abs() > MAX_DRIFT.as_millis() as u64 {
        log::info!("jam: {off:+} ms from the host, seeking");
        app.audio.send(if tick.playing { AudioCmd::SeekLive { pos: target, at: Instant::now() } } else { AudioCmd::Seek(target) });
    }
}

fn guest_follow(app: &mut App) {
    // A song we started for the room just began: learn how long that took, and
    // line up with the host.
    if let Some(t) = app.jam.load_started
        && !app.buffering
        && app.playing()
    {
        app.jam.load_started = None;
        let took = t.elapsed().as_millis() as u64;
        app.jam.load_ms = ((app.jam.load_ms + took.min(8000)) / 2).max(200);
        if let Some((tick, at)) = &app.jam.last {
            let off = app.audio.status.position().as_millis() as i64 - tick.position_at(*at).as_millis() as i64;
            log::info!("jam: song started after {took} ms, {off:+} ms from the host");
        }
        sync(app);
    }
}

/// Ask the host to do something (as a guest).
pub fn request(app: &mut App, cmd: Cmd) {
    if cmd.is_control() && !app.jam.control {
        app.toast(crate::tr!("jam-host-only-playback"));
        return;
    }
    if !cmd.is_control() && !app.jam.queue {
        app.toast(crate::tr!("jam-adding-off"));
        return;
    }
    if cmd.track().is_some_and(|t| app.explicit_hidden(t)) {
        return;
    }
    match &cmd {
        Cmd::Add { .. } => app.toast(crate::tr!("jam-added")),
        Cmd::Next { .. } => app.toast(crate::tr!("jam-next")),
        _ => app.toast(crate::tr!("jam-sent-to-host")),
    }
    if let Some(c) = &app.jam.conn {
        c.request(&cmd);
    }
}

/// A guest's play/pause button.
pub fn request_toggle(app: &mut App) {
    let cmd = if app.playing() { Cmd::Pause } else { Cmd::Play };
    request(app, cmd);
}

/// A guest's action: things that would change the room's playback go to the host
/// instead. Returns the action if it should run locally.
pub fn guest_action(app: &mut App, a: Action) -> Option<Action> {
    // Where the current song is in the queue: what's after it is what the host has next.
    let current = app.queue.index;
    let next = |i: usize| current.and_then(|c| i.checked_sub(c + 1));
    match a {
        Action::Play(mut tracks, i) | Action::PlayFound(mut tracks, i) | Action::PlayOffline(mut tracks, i) => {
            if i < tracks.len() {
                let mut list = tracks.split_off(i);
                list.truncate(QUEUE_MAX);
                let track = list[0].clone();
                if app.current_id() == Some(track.id.as_str()) {
                    request_toggle(app);
                } else {
                    request(app, Cmd::PlayTrack { track, list });
                }
            }
        }
        Action::Open(Target::Song(track)) | Action::Radio(track) | Action::Mix(track, _) => request(app, Cmd::PlayTrack { track, list: Vec::new() }),
        Action::Enqueue(t) | Action::QueueInsert { track: t, .. } => request(app, Cmd::Add { track: t }),
        Action::PlayNext(t) => request(app, Cmd::Next { track: t }),
        Action::PlayCollection(..) | Action::Shuffle(_) => app.toast(crate::tr!("jam-add-one")),
        Action::QueueJump(i) => {
            if let (Some(c), Some(e)) = (current, app.queue.entries.get(i))
                && i != c
            {
                let (previous, id) = (i < c, e.track.id.clone());
                request(app, Cmd::Jump { previous, index: if previous { c - i - 1 } else { i - c - 1 }, id });
            }
        }
        Action::QueueRemove(i) => match next(i) {
            Some(index) => request(app, Cmd::Remove { index }),
            None => app.toast(crate::tr!("jam-host-only-queue")),
        },
        Action::QueueClear => request(app, Cmd::Clear),
        Action::QueueMove { from, gap, .. } => {
            let to = if gap > from { gap - 1 } else { gap };
            match (next(from), next(to)) {
                (Some(from), Some(to)) if from != to => request(app, Cmd::Move { from, to }),
                (Some(_), Some(_)) => {}
                _ => app.toast(crate::tr!("jam-host-only-queue")),
            }
        }
        Action::Seek(secs) => request(app, Cmd::Seek { pos: (secs.max(0.0) * 1000.0) as u64 }),
        Action::TogglePlay => request_toggle(app),
        a => return Some(a),
    }
    None
}

// ------------------------------------------------------------------------ page

pub fn page(app: &mut App, ui: &mut Ui) {
    let avail = ui.available_width();
    let w = avail.min(720.0);
    ui.horizontal(|ui| {
        ui.add_space(((avail - w) / 2.0).max(0.0));
        ui.vertical(|ui| {
            ui.set_width(w);
            page_title(ui, crate::tr!("nav-listen-together"));
            if app.jam.active() {
                room(app, ui);
            } else {
                lobby(app, ui);
            }
        });
    });
}

fn dim(ui: &mut Ui, text: &str) {
    ui.label(RichText::new(text).font(theme::regular(13.5)).color(theme::text_dim()));
}

fn lobby(app: &mut App, ui: &mut Ui) {
    dim(ui, crate::tr!("jam-intro"));
    section_label(ui, crate::tr!("jam-start"), None);
    settings_card(ui, |ui| {
        let hint = app.account_name.clone().unwrap_or_else(|| crate::tr!("jam-guest").to_owned());
        setting_row(ui, crate::tr!("jam-name"), Some(crate::tr!("jam-name-desc")), |ui| {
            let (rect, _) = ui.allocate_exact_size(vec2(200.0, 36.0), Sense::hover());
            ui.painter().rect_filled(rect, 10.0, theme::glass(0.08));
            let inner = rect.shrink2(vec2(12.0, 4.0));
            ui.put(
                inner,
                egui::TextEdit::singleline(&mut app.jam.name)
                    .hint_text(RichText::new(hint).color(theme::text_faint()))
                    .font(theme::regular(14.0))
                    .char_limit(32)
                    .frame(egui::Frame::NONE)
                    .align(egui::Align2::LEFT_CENTER)
                    .desired_width(inner.width()),
            );
        });
        divider(ui);
        setting_row(ui, crate::tr!("jam-host-session"), Some(crate::tr!("jam-host-desc")), |ui| {
            if pill(ui, crate::tr!("jam-start-button"), Some(icon::USERS), true).clicked() {
                start(app);
            }
        });
    });
    section_label(ui, crate::tr!("jam-join-session"), None);
    settings_card(ui, |ui| {
        ui.add_space(12.0);
        dim(ui, crate::tr!("jam-join-desc"));
        ui.add_space(10.0);
        let mut join_now = false;
        // Button on the right edge, the field filling the rest, both one height.
        ui.allocate_ui_with_layout(vec2(ui.available_width(), 42.0), egui::Layout::right_to_left(egui::Align::Center), |ui| {
            join_now |= pill(ui, crate::tr!("jam-join-button"), None, true).clicked();
            ui.add_space(10.0);
            let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), 42.0), Sense::hover());
            ui.painter().rect_filled(rect, 10.0, theme::glass(0.08));
            let inner = rect.shrink2(vec2(14.0, 4.0));
            let edit = ui.put(
                inner,
                egui::TextEdit::singleline(&mut app.jam.code_input)
                    .hint_text(RichText::new(crate::tr!("jam-room-code")).color(theme::text_faint()))
                    .font(theme::semibold(16.0))
                    .char_limit(crate::jam::CODE_MAX)
                    .frame(egui::Frame::NONE)
                    .align(egui::Align2::LEFT_CENTER)
                    .desired_width(inner.width()),
            );
            if edit.changed() {
                app.jam.error = None;
            }
            join_now |= edit.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
        });
        if join_now {
            let code = app.jam.code_input.clone();
            join(app, &code);
        }
        if let Some(e) = &app.jam.error {
            ui.add_space(8.0);
            ui.label(RichText::new(e).font(theme::regular(13.0)).color(theme::RED));
        }
        ui.add_space(14.0);
    });
}

fn room(app: &mut App, ui: &mut Ui) {
    // Empty while the server is still making the room.
    let code = app.jam.conn.as_ref().map(|c| c.code.clone()).unwrap_or_default();
    let link = app.jam.link().map(str::to_owned);
    let host = app.jam.is_host();
    let status = if !app.jam.welcomed {
        Some(crate::tr!("jam-connecting"))
    } else if app.jam.reconnecting {
        Some(crate::tr!("jam-reconnecting"))
    } else {
        None
    };
    settings_card(ui, |ui| {
        ui.add_space(16.0);
        dim(ui, if host { crate::tr!("jam-share-code") } else { crate::tr!("jam-you-joined") });
        ui.add_space(6.0);
        let spaced: String = code.chars().map(|c| c.to_string()).collect::<Vec<_>>().join(" ");
        ui.label(RichText::new(spaced).font(theme::bold(40.0)).color(theme::text()));
        dim(ui, &crate::tr!("jam-role", role = if host { crate::tr!("jam-role-host") } else { crate::tr!("jam-role-guest") }));
        if let Some(s) = status {
            ui.horizontal(|ui| {
                super::widgets::loader(ui);
                dim(ui, s);
            });
        }
        ui.add_space(10.0);
        ui.horizontal(|ui| {
            if code.is_empty() {
                return;
            }
            if pill(ui, crate::tr!("ui-copy-link"), Some(icon::LINK), true).clicked() {
                app.share_pending = Some(link.unwrap_or_else(|| code.clone()));
                app.toast(crate::tr!("status-link-copied"));
            }
            ui.add_space(8.0);
            if pill(ui, crate::tr!("jam-copy-code"), Some(icon::COPY), false).clicked() {
                app.share_pending = Some(code.clone());
                app.toast(crate::tr!("jam-code-copied"));
            }
        });
        ui.add_space(16.0);
    });

    section_label(ui, crate::tr!("settings-playback"), None);
    settings_card(ui, |ui| {
        if host {
            let (mut queue, mut on) = (app.jam.queue, app.jam.control);
            setting_row(ui, crate::tr!("jam-allow-add"), Some(crate::tr!("jam-allow-add-desc")), |ui| {
                if toggle(ui, &mut queue, crate::tr!("jam-allow-add")).changed() {
                    set_control(app, on, queue);
                }
            });
            divider(ui);
            setting_row(ui, crate::tr!("jam-allow-control"), Some(crate::tr!("jam-allow-control-desc")), |ui| {
                if toggle(ui, &mut on, crate::tr!("jam-allow-control")).changed() {
                    set_control(app, on, queue);
                }
            });
        } else {
            let desc = match (app.jam.queue, app.jam.control) {
                (true, true) => crate::tr!("jam-guest-can-do-both"),
                (true, false) => crate::tr!("jam-guest-can-add"),
                (false, true) => crate::tr!("jam-guest-can-control"),
                (false, false) => crate::tr!("jam-host-controls"),
            };
            setting_row(ui, crate::tr!("jam-follow-host"), Some(desc), |_| {});
        }
        divider(ui);
        let (title, desc, label) = if host {
            (crate::tr!("jam-end"), crate::tr!("jam-end-desc"), crate::tr!("jam-end-button"))
        } else {
            (crate::tr!("jam-leave"), crate::tr!("jam-leave-desc"), crate::tr!("jam-leave-button"))
        };
        setting_row(ui, title, Some(desc), |ui| {
            if pill(ui, label, Some(icon::LOG_OUT), false).clicked() {
                leave(app);
            }
        });
    });

    let n = app.jam.members.len();
    section_label(ui, crate::tr!("jam-people"), Some(&crate::tr!("jam-listening-count", count = n)));
    settings_card(ui, |ui| {
        ui.add_space(6.0);
        for m in &app.jam.members {
            let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), 40.0), Sense::hover());
            let is_host = m.id == app.jam.host;
            icon_at(ui, pos2(rect.left() + 12.0, rect.center().y), if is_host { icon::CROWN } else { icon::HEADPHONES }, 17.0, if is_host { app.accent } else { theme::text_dim() });
            let you = if m.id == app.jam.you { " (you)" } else { "" };
            ui.painter().text(pos2(rect.left() + 34.0, rect.center().y), Align2::LEFT_CENTER, format!("{}{you}", m.name), theme::semibold(14.5), theme::text());
            if is_host {
                ui.painter().text(pos2(rect.right() - 4.0, rect.center().y), Align2::RIGHT_CENTER, crate::tr!("jam-host"), theme::regular(12.5), theme::text_dim());
            }
        }
        if n <= 1 {
            dim(ui, crate::tr!("jam-waiting-friends"));
        }
        ui.add_space(6.0);
    });
}

#[cfg(test)]
mod order_tests {
    use super::{Entry, QueueEntry, Track, by_listener, jump_target, next_row};

    fn waiting_entries(entries: &[Entry], member: &str) -> usize {
        entries.iter().filter(|e| e.jam.as_ref().is_some_and(|j| j.owner == member)).count()
    }

    #[test]
    fn moving_and_playing_a_duplicate_only_changes_its_own_listener_count() {
        let mut queue = super::super::queue::Queue::new(super::super::queue::Repeat::Off);
        let song = Track { id: "same-song".into(), ..Default::default() };
        queue.enqueue(song.clone());
        for (owner, name) in [("a", "Alice"), ("b", "Bob")] {
            queue.enqueue(Entry::new(song.clone(), Some(QueueEntry::new(owner.into(), Some(name.into())))));
        }
        queue.enqueue(song);
        assert!(queue.move_track(2, 1));
        assert_eq!(waiting_entries(&queue.entries[1..], "a"), 1);
        assert_eq!(waiting_entries(&queue.entries[1..], "b"), 1);
        assert!(queue.advance());
        assert_eq!(queue.current_entry().and_then(|e| e.jam.as_ref()).unwrap().by.as_deref(), Some("Bob"));
        assert_eq!(queue.entries[2].jam.as_ref().unwrap().by.as_deref(), Some("Alice"));
        assert_eq!(waiting_entries(&queue.entries[2..], "a"), 1);
        assert_eq!(waiting_entries(&queue.entries[2..], "b"), 0);
        assert!(queue.entries[3].jam.is_none());
    }

    #[test]
    fn a_jump_lands_on_its_song_or_nowhere() {
        let entries: Vec<Entry> = ["a", "b", "a", "c", "a"].map(|id| Entry::from(Track { id: id.into(), ..Default::default() })).into();
        assert_eq!(jump_target(&entries, 2, false, 1, "a"), Some(4));
        assert_eq!(jump_target(&entries, 2, true, 0, "b"), Some(1));
        // The queue moved since: the song is found on the same side.
        assert_eq!(jump_target(&entries, 2, false, 0, "a"), Some(4));
        assert_eq!(jump_target(&entries, 2, true, 7, "a"), Some(0));
        assert_eq!(jump_target(&entries, 2, false, usize::MAX, "b"), None);
        assert_eq!(jump_target(&entries, 2, true, usize::MAX, "c"), None);
        assert_eq!(next_row(3, 0, 5), Some(4));
        assert_eq!(next_row(3, 1, 5), None);
        assert_eq!(next_row(3, usize::MAX, 5), None);
    }

    /// The owners in By listener's order.
    fn turns<'a>(owners: &[Option<&'a str>], listeners: &[&str], after: Option<&str>) -> Vec<Option<&'a str>> {
        by_listener(owners, listeners, after).into_iter().map(|i| owners[i]).collect()
    }

    #[test]
    fn listeners_take_turns_and_those_out_of_songs_are_skipped() {
        let (a, b, c) = (Some("a"), Some("b"), Some("c"));
        assert_eq!(turns(&[a, a, a, b, c, c], &["a", "b", "c"], None), [a, b, c, a, c, a]);
        // Each one's songs stay in their order.
        assert_eq!(by_listener(&[a, a, b, a], &["a", "b"], None), [0, 2, 1, 3]);
    }

    #[test]
    fn turns_start_after_whoever_added_the_song_playing() {
        let (a, b, c) = (Some("a"), Some("b"), Some("c"));
        assert_eq!(turns(&[a, b, c], &["a", "b", "c"], Some("a")), [b, c, a]);
        // Also when they have nothing waiting.
        assert_eq!(turns(&[a, c], &["a", "b", "c"], Some("b")), [c, a]);
        // Someone who left, with nothing waiting: from the one after them.
        assert_eq!(turns(&[b, a], &["a", "b"], Some("x")), [a, b]);
        let y = Some("y");
        assert_eq!(turns(&[y, a, b], &["a", "b"], Some("x")), [y, a, b]);
    }

    #[test]
    fn songs_no_one_added_go_after_in_their_order() {
        let (a, b) = (Some("a"), Some("b"));
        assert_eq!(by_listener(&[None, a, None, a, b, None], &["a", "b"], None), [1, 4, 3, 0, 2, 5]);
        assert_eq!(by_listener(&[None, None], &["a"], None), [0, 1]);
        assert!(by_listener(&[], &["a"], None).is_empty());
    }

    #[test]
    fn someone_who_left_keeps_a_turn_after_those_here() {
        let (a, b, gone) = (Some("a"), Some("b"), Some("gone"));
        assert_eq!(turns(&[gone, gone, a, b], &["a", "b"], None), [a, b, gone, gone]);
        // Those who left go by ID, however their songs are placed now.
        let (x, y) = (Some("x"), Some("y"));
        assert_eq!(turns(&[y, x, a], &["a", "b"], None), [a, x, y]);
        assert_eq!(turns(&[x, y, a], &["a", "b"], None), [a, x, y]);
        assert_eq!(turns(&[y, a, x], &["a", "b"], Some("x")), [y, a, x]);
    }
}

#[cfg(test)]
mod leave_tests {
    use super::*;
    use serde_json::{Value, json};

    fn connected(created: bool, welcomed: bool, host: &str) -> (Session, impl FnMut() -> Vec<Value>) {
        let (conn, commands) = Jam::test_connection();
        (Session { conn: Some(conn), created, welcomed, you: "me".into(), host: host.into(), ..Default::default() }, commands)
    }

    #[test]
    fn a_host_ends_the_room_before_leaving_including_after_promotion() {
        for created in [false, true] {
            let (mut session, mut commands) = connected(created, true, "me");
            session.leave();
            let commands = commands();
            assert!(!session.active());
            assert_eq!(commands.first(), Some(&json!({ "type": "party:close" })));
            assert!(commands.len() > 1);
            assert!(commands[1..].iter().all(|m| m == &json!({ "type": "bye" })));
        }
    }

    #[test]
    fn a_guest_only_leaves_even_if_they_originally_created_the_room() {
        for created in [false, true] {
            let (mut session, mut commands) = connected(created, true, "other");
            session.leave();
            let commands = commands();
            assert!(!session.active());
            assert!(!commands.is_empty());
            assert!(commands.iter().all(|m| m == &json!({ "type": "bye" })));
        }
    }

    #[test]
    fn leaving_before_welcome_uses_the_created_role() {
        for created in [false, true] {
            let (mut session, mut commands) = connected(created, false, "");
            session.leave();
            let commands = commands();
            assert_eq!(commands.iter().any(|m| m["type"] == "party:close"), created);
            assert_eq!(commands.last(), Some(&json!({ "type": "bye" })));
        }
    }

    #[test]
    fn leaving_an_inactive_session_does_not_send_more_commands() {
        let (mut session, mut commands) = connected(true, true, "me");
        session.leave();
        assert!(!commands().is_empty());
        session.leave();
        assert!(commands().is_empty());
        Session::default().leave();
    }

    #[test]
    fn dropping_a_connection_does_not_end_the_room() {
        let (session, mut commands) = connected(true, true, "me");
        drop(session);
        assert_eq!(commands(), vec![json!({ "type": "bye" })]);
    }
}
