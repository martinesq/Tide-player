//! Tide Connect in the app (see `crate::connect`): Settings › Connections shows the QR
//! and approves and revokes phones, and what an approved one asks for happens here.

use std::sync::Arc;
use std::time::{Duration, Instant};

use crossbeam_channel::Receiver;
use egui::{Color32, RichText, Sense, Ui, pos2, vec2};
use serde_json::{Value, json};

use crate::audio::eq;
use crate::connect::{Event, Hub, PairingInfo};
use crate::model::{Link, Target, Thumb, Track};
use crate::theme;

use super::pages::{divider, filtering, setting_row, settings_section, toggle};
use super::widgets::pill;
use super::{Action, App, Repeat};

/// How often connected phones hear what's playing, as the original.
const PUBLISH_EVERY: Duration = Duration::from_millis(500);

pub(super) struct State {
    pub hub: Arc<Hub>,
    events: Receiver<Event>,
    /// Listening on the network: only when switched on.
    pub enabled: bool,
    error: Option<String>,
    published: Option<Instant>,
    /// The links shown, and when they were read (finding the addresses isn't free).
    pairing: Option<(Instant, PairingInfo)>,
    /// The QR code of a link: its modules, row by row, and how many a row has.
    qr: Option<(String, Vec<bool>, usize)>,
    show_qr: bool,
    show_alt: bool,
}

impl State {
    pub fn new(data_dir: &std::path::Path, enabled: bool, wake: impl Fn() + Send + Sync + 'static) -> Self {
        let (hub, events) = Hub::new(data_dir.join("orchard-connect-devices.json"), wake);
        Self { hub, events, enabled, error: None, published: None, pairing: None, qr: None, show_qr: false, show_alt: false }
    }
}

/// Every frame: listen while switched on, do what phones asked, and tell them what's
/// playing.
pub(super) fn tick(app: &mut App, ctx: &egui::Context) {
    let hub = app.connect.hub.clone();
    if !app.connect.enabled {
        app.connect.error = None;
        app.connect.pairing = None;
        if hub.running() {
            hub.stop();
        }
    } else if !hub.running()
        && app.connect.error.is_none()
        && let Err(e) = hub.start(std::net::Ipv4Addr::UNSPECIFIED, crate::connect::PORT)
    {
        log::warn!("connect: {e}");
        app.connect.error = Some(e.to_string());
    }
    let events: Vec<Event> = app.connect.events.try_iter().collect();
    if !hub.running() {
        return;
    }
    for e in events {
        match e {
            Event::PairingRequest(name) => app.toast(crate::tr!("connect-wants-control", name = name.as_str())),
            Event::Command(c) => command(app, &c),
            Event::Search { device, query, request_id } => {
                let (hub, hide) = (hub.clone(), app.hide_explicit);
                app.backend.connect_search(query, move |mut tracks| {
                    tracks.retain(|t| !(hide && t.explicit));
                    hub.search_results(&device, request_id, tracks);
                });
            }
            Event::Library { device, request_id } => hub.library_results(&device, request_id, library(app)),
        }
    }
    if hub.has_phones() {
        if app.connect.published.is_none_or(|at| at.elapsed() >= PUBLISH_EVERY) {
            app.connect.published = Some(Instant::now());
            hub.publish(snapshot(app));
        }
        // The window may be hidden, and nothing else would move the position along.
        ctx.request_repaint_after(PUBLISH_EVERY);
    }
}

// ------------------------------------------------------------------------ to phones

fn brief(t: &Track) -> Value {
    json!({
        "id": t.id, "title": t.title, "artist": t.artist_line(),
        "album": t.album.as_ref().map(|a| a.name.as_str()).unwrap_or_default(),
        "thumbnail": crate::backend::art_url(t).unwrap_or_default(),
    })
}

fn snapshot(app: &App) -> Value {
    let track = app.playing_track().map(|t| {
        let mut v = brief(t);
        for (key, value) in [("artwork", v["thumbnail"].clone()), ("animatedArtwork", json!("")), ("animatedArtworkVertical", json!("")), ("bpm", json!(0)), ("musicalKey", json!(""))] {
            v[key] = value;
        }
        v
    });
    let lyrics = app.lyrics.as_ref().filter(|(id, _)| Some(id.as_str()) == app.playing_id());
    let shown = lyrics.and_then(|_| app.lyric_choice());
    let status = match (app.playing_track(), lyrics, shown) {
        (None, ..) => "idle",
        (_, None, _) => "loading",
        (_, _, None) => "unavailable",
        _ => "ready",
    };
    let mode = match shown {
        Some(l) if l.sync != crate::lyrics::Sync::None => "synced",
        Some(_) => "plain",
        None => "",
    };
    let lines: Vec<Value> = shown.into_iter().flat_map(|l| l.lines.iter().take(120)).map(|l| json!({ "startTime": f64::from(l.start) / 1000.0, "text": l.text })).collect();
    let queue: Vec<Value> = app.queue.entries.iter().skip(app.queue.index.map_or(0, |i| i + 1)).take(30).map(|e| brief(&e.track)).collect();
    let duration = app.audio.status.duration().map(|d| d.as_secs_f64()).or_else(|| app.current().and_then(|t| t.duration).map(f64::from)).unwrap_or(0.0);
    json!({
        "status": "connected",
        "protocolVersion": 3,
        "track": track,
        "playback": {
            "isPlaying": app.playing(),
            "buffering": app.buffering,
            "currentTime": app.audio.status.position().as_secs_f64(),
            "duration": duration,
            "volume": app.audio.volume(),
            "shuffle": app.queue.shuffled(),
            "repeatMode": match app.queue.repeat { Repeat::Off => "off", Repeat::All => "queue", Repeat::One => "one" },
        },
        "lyrics": { "status": status, "mode": mode, "lines": lines },
        "queue": queue,
        "audioEngine": {
            "config": { "enabled": app.eq_on, "eqEnabled": app.eq_on, "autoEqEnabled": false, "gains": app.eq_gains },
            "activePreset": eq::preset_name(&app.eq_gains).unwrap_or_default(),
            "presets": eq::PRESETS.iter().map(|(n, g)| json!({ "value": n, "label": n, "gains": g })).collect::<Vec<_>>(),
            "manualEqEnabled": app.eq_on,
            "autoEqEnabled": false,
        },
    })
}

/// The account's saved playlists and albums.
fn library(app: &App) -> Vec<Value> {
    let Some(l) = &app.library else { return Vec::new() };
    l.playlists
        .iter()
        .chain(&l.albums)
        .filter_map(|c| {
            let (id, kind) = match &c.target {
                Target::Playlist(id) => (id, "playlist"),
                Target::Album(id) => (id, "album"),
                _ => return None,
            };
            let thumbnail = crate::model::pick(&c.thumbs, 120).unwrap_or_default();
            let mut item = json!({ "id": id, "title": c.title, "artist": c.subtitle, "album": "", "thumbnail": thumbnail, "type": kind });
            item["playbackItem"] = item.clone();
            Some(item)
        })
        .collect()
}

// ---------------------------------------------------------------------- from phones

/// A song or list id as the app's are: nothing that could be a path or a link.
fn valid_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 128 && id.chars().all(|c| c.is_ascii_alphanumeric() || "_-:.".contains(c))
}

/// The song a phone names: the one it was listed, else one made of its id and words. Its
/// links aren't taken, so a phone can't have this computer fetch an address of its choosing.
fn track_from(app: &App, v: &Value) -> Option<Track> {
    let id = v["id"].as_str().or_else(|| v["videoId"].as_str()).filter(|id| valid_id(id))?;
    if let Some(t) = app.connect.hub.known(id) {
        return Some(t);
    }
    if let Some(e) = app.queue.entries.iter().find(|e| e.track.id == id) {
        return Some(e.track.clone());
    }
    let text = |key: &str| v[key].as_str().unwrap_or_default().chars().take(300).collect::<String>();
    let artist = text("artist");
    let thumbs = if id.contains(':') { Vec::new() } else { vec![Thumb { url: format!("https://i.ytimg.com/vi/{id}/hqdefault.jpg"), width: 480, height: 360 }] };
    Some(Track {
        id: id.to_owned(),
        title: text("title"),
        artists: if artist.is_empty() { Vec::new() } else { vec![Link { name: artist, id: None }] },
        thumbs,
        ..Default::default()
    })
}

/// Where the `n`th song to come is in the queue.
fn upcoming(index: Option<usize>, len: usize, n: &Value) -> Option<usize> {
    let n = usize::try_from(n.as_u64()?).ok()?;
    index.map_or(0, |i| i + 1).checked_add(n).filter(|i| *i < len)
}

fn command(app: &mut App, c: &Value) {
    let value = &c["value"];
    let place = |app: &App, n: &Value| upcoming(app.queue.index, app.queue.entries.len(), n);
    let kind = c["type"].as_str().unwrap_or_default();
    match kind {
        "play-pause" => app.toggle(),
        "play" if !app.playing() => app.toggle(),
        "pause" if app.playing() => app.toggle(),
        "next" => app.next(),
        "previous" => app.prev(),
        "volume" => {
            if let Some(v) = value.as_f64() {
                app.audio.set_volume(v.clamp(0.0, 1.0) as f32);
            }
        }
        "seek" => {
            if let Some(v) = value.as_f64() {
                // Bounded: a huge number would be infinite as an f32.
                app.apply(Action::Seek(v.clamp(0.0, 604_800.0) as f32));
            }
        }
        "play-queue-index" => {
            if let Some(i) = place(app, value) {
                app.apply(Action::QueueJump(i));
            }
        }
        "remove-queue-index" => {
            if let Some(i) = place(app, value) {
                app.apply(Action::QueueRemove(i));
            }
        }
        "move-queue-index" => {
            if let (Some(from), Some(to)) = (place(app, &value["from"]), place(app, &value["to"])) {
                let e = &app.queue.entries[from];
                let (id, entry) = (e.track.id.clone(), e.jam_id().map(str::to_owned));
                app.apply(Action::QueueMove { from, gap: if to > from { to + 1 } else { to }, id, entry });
            }
        }
        "clear-upcoming" => app.apply(Action::QueueClear),
        "toggle-shuffle" => app.toggle_shuffle(),
        "cycle-repeat" => app.queue.repeat = app.queue.repeat.next(),
        "play-track" | "play-next" | "add-to-queue" => {
            let item = if value["playbackItem"].is_object() { &value["playbackItem"] } else { value };
            let list = match item["type"].as_str() {
                Some("playlist") => Some(Target::Playlist as fn(String) -> Target),
                Some("album") => Some(Target::Album as fn(String) -> Target),
                _ => None,
            };
            if let Some(list) = list {
                if let Some(id) = item["id"].as_str().filter(|id| kind == "play-track" && valid_id(id)) {
                    app.apply(Action::PlayCollection(list(id.to_owned()), false));
                }
                return;
            }
            let Some(t) = track_from(app, item) else { return };
            match kind {
                "play-next" if app.current().is_none_or(|c| c.id != t.id) => app.apply(Action::PlayNext(t)),
                "add-to-queue" => {
                    let from = app.queue.index.unwrap_or(0);
                    if app.queue.entries.iter().skip(from).all(|e| e.track.id != t.id) {
                        app.apply(Action::Enqueue(t));
                    }
                }
                // In someone else's jam it's a request to its host.
                "play-track" if app.jam.guest() => app.apply(Action::PlayNext(t)),
                "play-track" if !app.explicit_hidden(&t) => {
                    let entry = super::jam::host_entry(app, t, false);
                    app.queue.play_now(entry);
                    super::jam::reorder(app);
                    app.play_current();
                }
                _ => {}
            }
        }
        "audio-engine-preset" => {
            if let Some((_, gains)) = eq::PRESETS.iter().find(|(n, _)| value.as_str() == Some(*n)) {
                (app.eq_on, app.eq_gains) = (true, *gains);
                app.set_eq();
            }
        }
        "audio-engine-manual-eq" => {
            if let Some(on) = value.as_bool() {
                app.eq_on = on;
                app.set_eq();
            }
        }
        _ => {}
    }
}

// ------------------------------------------------------------------------- settings

fn qr(ui: &mut Ui, cache: &mut Option<(String, Vec<bool>, usize)>, link: &str) {
    if cache.as_ref().is_none_or(|(l, ..)| l != link) {
        let Ok(code) = qrcode::QrCode::new(link.as_bytes()) else { return };
        let dark = code.to_colors().into_iter().map(|c| c == qrcode::Color::Dark).collect();
        *cache = Some((link.to_owned(), dark, code.width()));
    }
    let Some((_, dark, width)) = cache else { return };
    // Whole points a module, with the margin scanners need.
    let module = (220 / (*width + 8)).max(2) as f32;
    let side = module * (*width + 8) as f32;
    let (rect, resp) = ui.allocate_exact_size(vec2(side, side), Sense::hover());
    resp.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Image, true, crate::tr!("connect-qr")));
    ui.painter().rect_filled(rect, 4.0, Color32::WHITE);
    let origin = rect.min + vec2(module * 4.0, module * 4.0);
    for (i, _) in dark.iter().enumerate().filter(|(_, d)| **d) {
        let at = pos2(origin.x + (i % *width) as f32 * module, origin.y + (i / *width) as f32 * module);
        ui.painter().rect_filled(egui::Rect::from_min_size(at, vec2(module, module)), 0.0, Color32::BLACK);
    }
}

fn dim(ui: &mut Ui, text: &str) {
    ui.label(RichText::new(text).font(theme::regular(12.5)).color(theme::text_dim()));
}

/// Settings › Connections › Tide Connect.
pub(super) fn settings(app: &mut App, ui: &mut Ui) {
    let hub = app.connect.hub.clone();
    let mut enabled = app.connect.enabled;
    let mut toast = None;
    settings_section(ui, crate::tr!("connect-title"), None, None, |ui| {
        setting_row(ui, crate::tr!("connect-enable"), Some(crate::tr!("connect-desc")), |ui| {
            toggle(ui, &mut enabled, crate::tr!("connect-enable"));
        });
        // A search shows the switch only.
        if filtering() {
            return;
        }
        let state = &mut app.connect;
        if let Some(e) = &state.error {
            divider(ui);
            dim(ui, &crate::tr!("connect-start-failed", error = e.as_str()));
        }
        if state.pairing.as_ref().is_none_or(|(at, _)| at.elapsed() > Duration::from_secs(2)) {
            state.pairing = hub.pairing().map(|p| (Instant::now(), p));
        }
        let mut stale = false;
        if let Some((_, pairing)) = &state.pairing {
            divider(ui);
            ui.add_space(10.0);
            ui.label(RichText::new(crate::tr!("connect-pairing-link")).font(theme::semibold(14.5)).color(theme::text()));
            dim(ui, &pairing.server_url);
            ui.add_space(8.0);
            ui.horizontal_wrapped(|ui| {
                if pill(ui, if state.show_qr { crate::tr!("connect-hide-qr") } else { crate::tr!("connect-show-qr") }, None, !state.show_qr).clicked() {
                    state.show_qr = !state.show_qr;
                }
                if pill(ui, crate::tr!("connect-new-qr"), None, false).clicked() {
                    hub.refresh_pairing();
                    stale = true;
                }
                if pill(ui, crate::tr!("connect-copy-app"), None, false).clicked() {
                    ui.ctx().copy_text(pairing.app_url.clone());
                    toast = Some(crate::tr!("connect-app-copied"));
                }
                if pill(ui, crate::tr!("connect-copy-web"), None, false).clicked() {
                    ui.ctx().copy_text(pairing.web_url.clone());
                    toast = Some(crate::tr!("connect-web-copied"));
                }
            });
            if state.show_qr {
                ui.add_space(8.0);
                qr(ui, &mut state.qr, &pairing.app_url);
            }
            if !pairing.alt_urls.is_empty() {
                ui.add_space(8.0);
                if pill(ui, crate::tr!("connect-unreachable"), None, false).clicked() {
                    state.show_alt = !state.show_alt;
                }
                if state.show_alt {
                    dim(ui, crate::tr!("connect-unreachable-desc"));
                    for link in &pairing.alt_urls {
                        // Without its token: that's a key, not for showing.
                        let shown = link.split('?').next().unwrap_or(link);
                        if pill(ui, shown, None, false).clicked() {
                            ui.ctx().copy_text(link.clone());
                            toast = Some(crate::tr!("connect-alt-copied"));
                        }
                    }
                }
            }
            ui.add_space(10.0);
        }
        let pending = hub.pending();
        for p in &pending {
            divider(ui);
            let from = p.ip.to_string();
            let desc = crate::tr!("connect-approve-desc", address = from.as_str());
            setting_row(ui, &p.name, Some(&desc), |ui| {
                // Right to left.
                if pill(ui, crate::tr!("connect-reject"), None, false).clicked() {
                    hub.reject(&p.id);
                    toast = Some(crate::tr!("connect-rejected"));
                    stale = true;
                }
                if pill(ui, crate::tr!("connect-approve"), None, true).clicked() && hub.approve(&p.id) {
                    toast = Some(crate::tr!("connect-approved"));
                    stale = true;
                }
            });
        }
        let devices = hub.devices();
        for d in &devices {
            divider(ui);
            setting_row(ui, &d.name, Some(if d.connected { crate::tr!("connect-connected") } else { crate::tr!("connect-offline") }), |ui| {
                if pill(ui, crate::tr!("connect-revoke"), None, false).clicked() {
                    hub.revoke(&d.id);
                    toast = Some(crate::tr!("connect-revoked"));
                }
            });
        }
        if devices.is_empty() && pending.is_empty() {
            divider(ui);
            ui.add_space(10.0);
            dim(ui, crate::tr!("connect-none"));
            ui.add_space(10.0);
        }
        if stale {
            app.connect.pairing = None;
        }
    });
    app.connect.enabled = enabled;
    if let Some(t) = toast {
        app.toast(t);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_phones_numbers_and_ids_stay_in_bounds() {
        // The queue: one playing (index 1) of five.
        assert_eq!(upcoming(Some(1), 5, &json!(0)), Some(2));
        assert_eq!(upcoming(Some(1), 5, &json!(2)), Some(4));
        assert_eq!(upcoming(Some(1), 5, &json!(3)), None);
        assert_eq!(upcoming(Some(1), 5, &json!(u64::MAX)), None);
        assert_eq!(upcoming(None, 0, &json!(0)), None);
        assert_eq!(upcoming(Some(0), 2, &json!(-1)), None);
        assert!(valid_id("dQw4w9WgXcQ") && valid_id("sc:playlist:12"));
        assert!(!valid_id("") && !valid_id("../x") && !valid_id("a/b") && !valid_id("a?b=1"));
    }
}
