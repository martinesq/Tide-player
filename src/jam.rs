//! Listening Party: Tide's own (its interface's `ListeningPartyDialog` and party client).
//! A small server (party.sfg545.dev) makes the room and relays messages over a WebSocket;
//! the UI and the code call it a jam, after the tide-rust page it took over.
//!
//! No audio goes through it: everyone streams the song on their own. The host is the
//! authority: it sends its queue and position every second, and guests follow them.
//! Guests' requests go to the host, which applies them.
//!
//! Tide also opens a WebRTC data channel between members, only to compare clocks. Here the
//! clocks are compared through the server, with the `sync` request Tide's guests send.
//!
//! The socket lives on the backend's tokio runtime; the UI talks to it through
//! channels and is woken when something arrives.

use std::sync::Arc;
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, Sender, unbounded};
use futures_util::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::protocol::{CloseFrame, frame::coding::CloseCode};

use crate::model::{Link, Thumb, Track};

/// Tide's party server. `TIDE_PARTY_SERVER` overrides it (e.g. a local fake).
const SERVER: &str = "https://party.sfg545.dev";
/// Songs sent and taken after / before the current one, as Tide's guests keep them.
pub const QUEUE_MAX: usize = 100;
pub const HISTORY_MAX: usize = 30;
/// Room codes are at most this long (Tide's field).
pub const CODE_MAX: usize = 8;

/// `code` cleaned up (case, spaces, dashes) if it can be a room code.
pub fn normalize_code(code: &str) -> Option<String> {
    let c: String = code.chars().filter(|c| !c.is_whitespace() && *c != '-').collect::<String>().to_ascii_uppercase();
    (!c.is_empty() && c.len() <= CODE_MAX && c.bytes().all(|b| b.is_ascii_uppercase() || (b'2'..=b'9').contains(&b))).then_some(c)
}

#[derive(Clone, Debug)]
pub struct Member {
    pub id: String,
    pub name: String,
}

/// An added occurrence of a song in the room's queue (the host's own bookkeeping).
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct QueueEntry {
    pub id: String,
    pub owner: String,
    pub by: Option<String>,
}

impl QueueEntry {
    pub fn new(owner: String, by: Option<String>) -> Self {
        Self { id: uuid::Uuid::new_v4().to_string(), owner, by }
    }
}

/// The host's queue and playback.
#[derive(Clone, Debug, Default)]
pub struct RoomState {
    /// Played songs (oldest first), the current one at `index`, then what's next.
    pub queue: Vec<Track>,
    pub index: usize,
    pub vid: String,
    /// Position in ms.
    pub pos: u64,
    pub playing: bool,
    /// What guests may do: control playback and the queue, add songs. Sent on top of
    /// Tide's fields; a Tide host says nothing and allows both.
    pub control: bool,
    pub add: bool,
    /// Answers a guest's `sync`.
    pub sync: bool,
}

/// Where playback is.
#[derive(Clone, Debug)]
pub struct Tick {
    pub vid: String,
    pub pos: u64,
    pub playing: bool,
}

impl Tick {
    /// Position now, given when (locally) it was at `pos`.
    pub fn position_at(&self, at: Instant) -> Duration {
        let pos = Duration::from_millis(self.pos);
        if self.playing { pos + at.elapsed() } else { pos }
    }
}

/// What a guest asks the host to do (Tide's `party:request` actions).
#[derive(Clone, Debug, PartialEq)]
pub enum Cmd {
    Add { track: Track },
    /// Play next.
    Next { track: Track },
    /// Play now, with the list it was picked from (it first), if any.
    PlayTrack { track: Track, list: Vec<Track> },
    Play,
    Pause,
    Skip,
    Prev,
    Seek { pos: u64 },
    /// A song in the history (`index` 0 is the latest) or in what's next (0 is the first).
    Jump { previous: bool, index: usize, id: String },
    /// Indexes into what's next.
    Remove { index: usize },
    Move { from: usize, to: usize },
    Clear,
    Shuffle,
    Repeat,
    /// Send the state now.
    Sync,
}

impl Cmd {
    /// Only allowed while the host lets everyone control playback.
    pub fn is_control(&self) -> bool {
        !matches!(self, Cmd::Add { .. } | Cmd::Next { .. } | Cmd::Sync)
    }

    /// The song it brings in.
    pub fn track(&self) -> Option<&Track> {
        match self {
            Cmd::Add { track } | Cmd::Next { track } | Cmd::PlayTrack { track, .. } => Some(track),
            _ => None,
        }
    }

    fn wire(&self) -> Value {
        match self {
            Cmd::Add { track } => json!({ "action": "add-queue", "track": tide_track(track) }),
            Cmd::Next { track } => json!({ "action": "play-next", "track": tide_track(track) }),
            Cmd::PlayTrack { track, list } => {
                let mut v = json!({ "action": "play-track", "track": tide_track(track), "options": {} });
                if !list.is_empty() {
                    v["options"]["queueSource"] = list.iter().take(QUEUE_MAX).map(tide_track).collect();
                }
                v
            }
            Cmd::Play => json!({ "action": "play" }),
            Cmd::Pause => json!({ "action": "pause" }),
            Cmd::Skip => json!({ "action": "next" }),
            Cmd::Prev => json!({ "action": "previous" }),
            Cmd::Seek { pos } => json!({ "action": "seek", "currentTime": *pos as f64 / 1000.0 }),
            Cmd::Jump { previous, index, id } => {
                let (section, key) = if *previous { ("previous", "historyIndex") } else { ("next", "queueIndex") };
                let mut v = json!({ "action": "play-continuous-entry", "section": section, "trackId": id });
                v[key] = (*index).into();
                v
            }
            Cmd::Remove { index } => json!({ "action": "remove-queue", "index": index }),
            Cmd::Move { from, to } => json!({ "action": "move-queue", "fromIndex": from, "toIndex": to }),
            Cmd::Clear => json!({ "action": "clear-queue" }),
            Cmd::Shuffle => json!({ "action": "toggle-shuffle" }),
            Cmd::Repeat => json!({ "action": "cycle-repeat" }),
            Cmd::Sync => json!({ "action": "sync" }),
        }
    }

    /// A request from another member, who could send anything. `state` (a guest setting
    /// the host's playback outright) isn't taken.
    fn parse(p: &Value) -> Option<Cmd> {
        let n = |key: &str| p[key].as_u64().and_then(|v| usize::try_from(v).ok());
        Some(match p["action"].as_str()? {
            "add-queue" => Cmd::Add { track: peer_track(&p["track"])? },
            "play-next" => Cmd::Next { track: peer_track(&p["track"])? },
            "play-track" => Cmd::PlayTrack { track: peer_track(&p["track"])?, list: peer_tracks(&p["options"]["queueSource"], QUEUE_MAX) },
            "play" => Cmd::Play,
            "pause" => Cmd::Pause,
            "next" => Cmd::Skip,
            "previous" => Cmd::Prev,
            "seek" => Cmd::Seek { pos: millis(&p["currentTime"]) },
            "play-continuous-entry" => {
                let previous = match p["section"].as_str()? {
                    "previous" => true,
                    "next" => false,
                    _ => return None,
                };
                Cmd::Jump { previous, index: n(if previous { "historyIndex" } else { "queueIndex" }).unwrap_or(0), id: p["trackId"].as_str()?.to_owned() }
            }
            "remove-queue" => Cmd::Remove { index: n("index")? },
            "move-queue" => Cmd::Move { from: n("fromIndex")?, to: n("toIndex")? },
            "clear-queue" => Cmd::Clear,
            "toggle-shuffle" => Cmd::Shuffle,
            "cycle-repeat" => Cmd::Repeat,
            "sync" => Cmd::Sync,
            _ => return None,
        })
    }
}

/// Seconds as Tide sends them, in ms, within a day.
fn millis(v: &Value) -> u64 {
    (v.as_f64().unwrap_or(0.0).clamp(0.0, 86_400.0) * 1000.0) as u64
}

/// A song as Tide's interface has them.
fn tide_track(t: &Track) -> Value {
    let secs = t.duration.unwrap_or(0);
    let sc = t.id.starts_with("sc:");
    let kind = match () {
        _ if sc => "",
        _ if t.music_video => "MUSIC_VIDEO_TYPE_OMV",
        _ if t.video => "MUSIC_VIDEO_TYPE_UGC",
        _ => "MUSIC_VIDEO_TYPE_ATV",
    };
    let mut v = json!({
        "id": t.id,
        "type": if t.video || t.music_video { "video" } else { "song" },
        "musicVideoType": kind,
        "isAudioOnly": !(t.video || t.music_video),
        "title": t.title,
        "subtitle": t.artist_line(),
        "artists": t.artists.iter().map(|a| a.name.as_str()).collect::<Vec<_>>(),
        "artistBrowseIds": t.artists.iter().filter_map(|a| a.id.as_deref()).collect::<Vec<_>>(),
        "album": t.album.as_ref().map_or("", |a| a.name.as_str()),
        "albumId": t.album.as_ref().and_then(|a| a.id.as_deref()),
        "duration": if secs > 0 { format!("{}:{:02}", secs / 60, secs % 60) } else { String::new() },
        "durationSeconds": secs,
        "explicit": t.explicit,
        "thumbnail": t.thumbs.iter().max_by_key(|th| th.width).map_or("", |th| th.url.as_str()),
    });
    if sc {
        v["source"] = "soundcloud".into();
    }
    v
}

/// A song from another member of the room, who could send anything: only a YouTube video
/// ID, a SoundCloud one or a Spotify one (they end up in file names and addresses), and only
/// pictures from their own image hosts over https (fetched, and handed to the media controls).
fn peer_track(v: &Value) -> Option<Track> {
    let text = |v: &Value| v.as_str().unwrap_or_default().chars().take(300).collect::<String>();
    let id = v["id"].as_str()?;
    let sc = id.strip_prefix("sc:").is_some_and(|n| !n.is_empty() && n.len() <= 20 && n.bytes().all(|b| b.is_ascii_digit()));
    // The same check as Spotify's own songs (`sp:` and a 22-character id).
    let spotify = id.strip_prefix("sp:").is_some_and(|n| n.len() == 22 && n.bytes().all(|b| b.is_ascii_alphanumeric()));
    if !sc && !spotify && !is_video_id(id) {
        return None;
    }
    let ids = &v["artistBrowseIds"];
    let mut artists: Vec<Link> = v["artists"]
        .as_array()
        .into_iter()
        .flatten()
        .take(20)
        .enumerate()
        .map(|(i, a)| Link { name: text(if a.is_string() { a } else { &a["name"] }), id: ids[i].as_str().map(str::to_owned) })
        .filter(|a| !a.name.is_empty())
        .collect();
    if artists.is_empty() {
        artists.extend([text(&v["artist"])].into_iter().filter(|n| !n.is_empty()).map(|name| Link { name, id: None }));
    }
    let album = text(if v["album"].is_string() { &v["album"] } else { &v["album"]["name"] });
    let duration = v["durationSeconds"]
        .as_u64()
        .filter(|&s| s > 0)
        .or_else(|| v["duration"].as_str()?.split(':').try_fold(0u64, |total, part| total.checked_mul(60)?.checked_add(part.trim().parse().ok()?)))
        .and_then(|s| u32::try_from(s).ok());
    let kind = v["musicVideoType"].as_str().unwrap_or_default();
    let thumbs = v["thumbnail"]
        .as_str()
        .filter(|url| picture(url))
        .map(|url| {
            let (width, height) = if url.contains("ytimg.com/vi") { (480, 270) } else { (544, 544) };
            Thumb { url: url.to_owned(), width, height }
        })
        .into_iter()
        .collect();
    Some(Track {
        id: id.to_owned(),
        title: text(&v["title"]),
        artists,
        album: (!album.is_empty()).then(|| Link { name: album, id: v["albumId"].as_str().map(str::to_owned) }),
        duration,
        thumbs,
        music_video: kind == "MUSIC_VIDEO_TYPE_OMV",
        video: !kind.is_empty() && kind != "MUSIC_VIDEO_TYPE_ATV",
        explicit: v["explicit"].as_bool().unwrap_or(false),
        ..Default::default()
    })
}

/// The songs of a list that pass `peer_track`, at most `max`.
fn peer_tracks(v: &Value, max: usize) -> Vec<Track> {
    v.as_array().into_iter().flatten().filter_map(peer_track).take(max).collect()
}

/// 11 letters, digits, `-` or `_`.
pub fn is_video_id(id: &str) -> bool {
    id.len() == 11 && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// An https link to one of the hosts YouTube's, SoundCloud's or Spotify's pictures come from.
fn picture(url: &str) -> bool {
    let Some(rest) = url.strip_prefix("https://") else { return false };
    let host = rest.split(['/', '?', '#']).next().unwrap_or_default();
    let ours = |domain: &str| host == domain || host.strip_suffix(domain).is_some_and(|sub| sub.ends_with('.'));
    host.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-') && ["ytimg.com", "googleusercontent.com", "ggpht.com", "sndcdn.com", "scdn.co"].into_iter().any(ours)
}

/// A `party:update` payload, as Tide's host sends it.
fn payload(s: &RoomState) -> Value {
    let i = s.index.min(s.queue.len());
    let current = s.queue.get(i);
    let mut v = json!({
        "reason": if s.sync { "request:sync" } else { "playback" },
        "track": current.map(tide_track),
        "queue": s.queue.iter().skip(i + 1).take(QUEUE_MAX).map(tide_track).collect::<Vec<_>>(),
        "history": s.queue[..i].iter().rev().take(HISTORY_MAX).map(tide_track).collect::<Vec<_>>(),
        "mediaKind": "audio",
        "isPlaying": s.playing,
        "currentTime": s.pos as f64 / 1000.0,
        "duration": current.and_then(|t| t.duration).unwrap_or(0),
        "sentAt": crate::unix_ms(),
    });
    v["guestControl"] = s.control.into();
    v["guestQueue"] = s.add.into();
    v
}

/// A host's payload: `None` without a song we can play.
fn room_state(v: &Value) -> Option<RoomState> {
    let track = peer_track(&v["track"])?;
    let vid = track.id.clone();
    let mut queue = peer_tracks(&v["history"], HISTORY_MAX);
    queue.reverse();
    let index = queue.len();
    queue.push(track);
    queue.extend(peer_tracks(&v["queue"], QUEUE_MAX));
    Some(RoomState {
        queue,
        index,
        vid,
        pos: millis(&v["currentTime"]),
        playing: v["isPlaying"].as_bool().unwrap_or(false),
        control: v["guestControl"].as_bool().unwrap_or(true),
        add: v["guestQueue"].as_bool().unwrap_or(true),
        sync: false,
    })
}

#[derive(Debug)]
pub enum Event {
    /// Joined (or rejoined after a dropped connection).
    Welcome { code: String, link: Option<String>, you: String, host: String, members: Vec<Member> },
    Members { host: String, members: Vec<Member> },
    /// The host's state; `Instant` is when (locally) playback was at `state.pos`.
    State(RoomState, Instant),
    /// For the host: a guest's request.
    Req { from: String, name: String, cmd: Cmd },
    /// An error from the server, the room keeps going.
    Notice(String),
    /// The connection is gone for good: a reason to show.
    Closed(String),
    Reconnecting,
}

enum Out {
    Text(String),
    Leave,
}

pub struct Jam {
    /// Empty until the server has made the room.
    pub code: String,
    /// The server's invite link.
    pub link: Option<String>,
    out: mpsc::UnboundedSender<Out>,
    events: Receiver<Event>,
}

impl Jam {
    /// Channel-backed connection for checking the UI's outbound commands without a server.
    #[cfg(test)]
    pub(crate) fn test_connection() -> (Jam, impl FnMut() -> Vec<Value>) {
        let (out, mut commands) = mpsc::unbounded_channel();
        let (_, events) = unbounded();
        let conn = Jam { code: "ABC234".into(), link: None, out, events };
        let read = move || {
            std::iter::from_fn(|| commands.try_recv().ok())
                .map(|m| match m { Out::Text(t) => serde_json::from_str(&t).unwrap(), Out::Leave => json!({ "type": "bye" }) })
                .collect()
        };
        (conn, read)
    }

    /// Join room `code`, or without one start a room (we're the host).
    pub fn start(backend: &crate::backend::Backend, code: Option<String>, name: String) -> Jam {
        let base = std::env::var("TIDE_PARTY_SERVER").unwrap_or_else(|_| SERVER.to_owned());
        let wake = backend.clone();
        let (jam, conn, out) = Self::open(base, code, name, Arc::new(move || wake.wake()));
        backend.spawn(conn.run(out));
        jam
    }

    fn open(base: String, join: Option<String>, name: String, wake: Arc<dyn Fn() + Send + Sync>) -> (Jam, Conn, mpsc::UnboundedReceiver<Out>) {
        let (out_tx, out_rx) = mpsc::unbounded_channel();
        let (ev_tx, ev_rx) = unbounded();
        let jam = Jam { code: join.clone().unwrap_or_default(), link: None, out: out_tx, events: ev_rx };
        let conn = Conn { base: base.trim_end_matches('/').to_owned(), join, name, events: ev_tx, wake, room: Room::default() };
        (jam, conn, out_rx)
    }

    pub fn try_recv(&mut self) -> Option<Event> {
        let e = self.events.try_recv().ok()?;
        if let Event::Welcome { code, link, .. } = &e {
            self.code.clone_from(code);
            self.link.clone_from(link);
        }
        Some(e)
    }

    fn send(&self, v: Value) {
        let _ = self.out.send(Out::Text(v.to_string()));
    }

    pub fn send_state(&self, s: &RoomState) {
        self.send(json!({ "type": "party:update", "payload": payload(s) }));
    }

    pub fn request(&self, cmd: &Cmd) {
        self.send(json!({ "type": "party:request", "payload": cmd.wire() }));
    }

    /// Host: close the room for everyone.
    pub fn end(&self) {
        self.send(json!({ "type": "party:close" }));
    }

    pub fn leave(&self) {
        let _ = self.out.send(Out::Leave);
    }
}

impl Drop for Jam {
    fn drop(&mut self) {
        self.leave();
    }
}

/// Why a connection ended.
enum End {
    /// Left, or the room ended: nothing to retry.
    Done(Option<String>),
    /// The network dropped: try again.
    Dropped(String),
}

/// What the server told us about the room.
#[derive(Default)]
struct Room {
    code: String,
    link: Option<String>,
    socket: String,
    you: String,
    host: String,
    members: Vec<Member>,
    /// (round trip, host's clock minus ours) of the latest syncs, in ms.
    clock: Vec<(i64, i64)>,
    /// When the unanswered `sync` went out.
    asked: Option<i64>,
}

impl Room {
    fn hosting(&self) -> bool {
        self.you == self.host
    }

    /// The quickest round trip wins, as in Tide.
    fn offset(&self) -> i64 {
        self.clock.iter().min_by_key(|s| s.0).map_or(0, |s| s.1)
    }

    // shortcut: another guest's sync can be answered between ours and its own answer,
    // which counts it early by up to one trip; a data channel like Tide's avoids it.
    fn synced(&mut self, sent_at: i64) {
        let Some(t0) = self.asked.take() else { return };
        let rtt = crate::unix_ms() as i64 - t0;
        if (0..5000).contains(&rtt) {
            if self.clock.len() == 8 {
                self.clock.remove(0);
            }
            self.clock.push((rtt, sent_at.saturating_sub(t0 + rtt / 2)));
        }
    }

    /// When (locally) the host's time `ts` was.
    fn local_instant(&self, ts: i64) -> Instant {
        let age = (crate::unix_ms() as i64).saturating_add(self.offset()).saturating_sub(ts).clamp(0, 600_000);
        Instant::now() - Duration::from_millis(age as u64)
    }

    fn state(&mut self, payload: &Value) -> Option<Event> {
        if self.hosting() {
            return None;
        }
        let sent_at = payload["sentAt"].as_f64().map_or_else(|| crate::unix_ms() as i64, |t| t as i64);
        if payload["reason"] == "request:sync" {
            self.synced(sent_at);
        }
        let state = room_state(payload)?;
        Some(Event::State(state, self.local_instant(sent_at)))
    }

    fn welcome(&self) -> Event {
        Event::Welcome { code: self.code.clone(), link: self.link.clone(), you: self.you.clone(), host: self.host.clone(), members: self.members.clone() }
    }

    fn roster(&self) -> Event {
        Event::Members { host: self.host.clone(), members: self.members.clone() }
    }

    fn add(&mut self, peer: &Value) {
        let Some(id) = peer["id"].as_str().filter(|&id| id != self.you) else { return };
        let name: String = peer["name"].as_str().unwrap_or_default().chars().take(40).collect();
        let name = if name.is_empty() { format!("{} {}", crate::tr!("jam-guest"), id.chars().take(4).collect::<String>()) } else { name };
        self.members.retain(|m| m.id != id);
        self.members.push(Member { id: id.to_owned(), name });
        if peer["role"] == "host" {
            self.host = id.to_owned();
        }
    }

    /// A server message: what to tell the UI, or that it's over.
    fn on_message(&mut self, m: &Value) -> Result<Vec<Event>, End> {
        let mut out = Vec::new();
        match m["type"].as_str().unwrap_or_default() {
            "party:welcome" => {
                self.members.retain(|p| p.id == self.you);
                for peer in m["peers"].as_array().into_iter().flatten() {
                    self.add(peer);
                }
                out.push(self.welcome());
                out.extend(self.state(&m["lastState"]["payload"]));
            }
            "peer:joined" => {
                self.add(&m["peer"]);
                out.push(self.roster());
            }
            "peer:left" => {
                self.members.retain(|p| Some(p.id.as_str()) != m["participantId"].as_str() || p.id == self.you);
                out.push(self.roster());
            }
            "party:host-changed" => {
                if let Some(id) = m["hostId"].as_str() {
                    self.host = id.to_owned();
                    self.clock.clear();
                    self.asked = None;
                    out.push(self.roster());
                }
            }
            "party:state" | "party:update" => out.extend(self.state(&m["payload"])),
            "party:request" => {
                if self.hosting()
                    && let Some(cmd) = Cmd::parse(&m["payload"])
                    && let Some(from) = m["from"].as_str()
                {
                    let name = self.members.iter().find(|p| p.id == from).map_or_else(|| crate::tr!("jam-guest").to_owned(), |p| p.name.clone());
                    out.push(Event::Req { from: from.to_owned(), name, cmd });
                }
            }
            "party:closed" => return Err(End::Done((!self.hosting()).then(|| crate::tr!("jam-host-ended").to_owned()))),
            "error" => out.extend(m["error"].as_str().map(|e| Event::Notice(e.chars().take(200).collect()))),
            // `signal`: WebRTC offers, which we don't answer.
            _ => {}
        }
        Ok(out)
    }
}

struct Conn {
    base: String,
    /// The code to join; `None` starts a room.
    join: Option<String>,
    name: String,
    events: Sender<Event>,
    wake: Arc<dyn Fn() + Send + Sync>,
    room: Room,
}

impl Conn {
    fn emit(&self, e: Event) {
        let _ = self.events.send(e);
        (self.wake)();
    }

    /// Start or join the room over HTTP.
    async fn enter(&mut self) -> Result<(), String> {
        let (path, body) = match &self.join {
            Some(code) => (format!("/rooms/{code}/join"), json!({ "name": self.name })),
            None => ("/rooms".to_owned(), json!({ "hostName": self.name })),
        };
        let res = crate::proxy::http().post(format!("{}{path}", self.base)).timeout(Duration::from_secs(10)).json(&body).send().await.map_err(|e| {
            log::warn!("party: {e}");
            crate::tr!("jam-connection-lost").to_owned()
        })?;
        let status = res.status().as_u16();
        let v: Value = res.json().await.unwrap_or_default();
        let (room, me) = (&v["data"]["room"], &v["data"]["participant"]);
        let field = |v: &Value| v.as_str().filter(|s| !s.is_empty()).map(str::to_owned);
        let code = field(&room["id"]).filter(|id| normalize_code(id).as_ref() == Some(id));
        let (true, Some(code), Some(you), Some(token)) = (v["ok"] == true && (200..300).contains(&status), code, field(&me["id"]), field(&me["token"])) else {
            return Err(match status {
                404 => crate::tr!("jam-not-found").to_owned(),
                429 => crate::tr!("jam-slow-down").to_owned(),
                _ => v["error"].as_str().map_or_else(|| crate::tr!("jam-request-failed", status = status), |e| e.chars().take(200).collect()),
            });
        };
        let socket = field(&room["socketUrl"]).unwrap_or_else(|| format!("{}/rooms/{code}/socket", self.base.replacen("http", "ws", 1)));
        let mut socket = url::Url::parse(&socket).map_err(|e| e.to_string())?;
        // The token goes with it: never in the clear from an https server.
        if socket.scheme() != "wss" && !(socket.scheme() == "ws" && self.base.starts_with("http://")) {
            return Err(crate::tr!("jam-request-failed", status = status));
        }
        socket.query_pairs_mut().append_pair("participantId", &you).append_pair("token", &token);
        self.room = Room {
            host: if me["role"] == "host" { you.clone() } else { String::new() },
            link: field(&room["shareUrl"]).filter(|l| l.starts_with("https://") || l.starts_with("http://")),
            members: vec![Member { id: you.clone(), name: self.name.clone() }],
            socket: socket.into(),
            code,
            you,
            ..Default::default()
        };
        Ok(())
    }

    async fn run(mut self, mut out: mpsc::UnboundedReceiver<Out>) {
        if let Err(e) = self.enter().await {
            self.emit(Event::Closed(e));
            return;
        }
        let mut retries = 0;
        loop {
            let started = Instant::now();
            let end = self.session(&mut out).await;
            // Drops spread over a long party shouldn't add up to giving up.
            if started.elapsed() > Duration::from_secs(120) {
                retries = 0;
            }
            match end {
                End::Done(msg) => {
                    if let Some(m) = msg {
                        self.emit(Event::Closed(m));
                    }
                    return;
                }
                End::Dropped(e) => {
                    log::warn!("party: connection dropped: {e}");
                    retries += 1;
                    if retries > 6 {
                        self.emit(Event::Closed(crate::tr!("jam-connection-lost").to_owned()));
                        return;
                    }
                    self.emit(Event::Reconnecting);
                    tokio::time::sleep(Duration::from_secs(2 * retries)).await;
                    // Leaving while reconnecting.
                    if matches!(out.try_recv(), Ok(Out::Leave)) || out.is_closed() {
                        return;
                    }
                }
            }
        }
    }

    async fn session(&mut self, out: &mut mpsc::UnboundedReceiver<Out>) -> End {
        // Through the proxy setting, like everything else.
        let connect = async {
            let u = url::Url::parse(&self.room.socket)?;
            let host = u.host_str().unwrap_or_default().to_owned();
            let port = u.port_or_known_default().unwrap_or(443);
            let tcp = crate::proxy::connect(&host, port).await?;
            anyhow::Ok(tokio_tungstenite::client_async_tls(u.as_str(), tcp).await?)
        };
        let ws = match tokio::time::timeout(Duration::from_secs(10), connect).await {
            Ok(Ok((ws, _))) => ws,
            Ok(Err(e)) => return End::Dropped(e.to_string()),
            Err(_) => return End::Dropped("timed out".into()),
        };
        let (mut tx, mut rx) = ws.split();
        let mut keepalive = tokio::time::interval(Duration::from_secs(25));
        keepalive.tick().await;
        // The host sends its state on this beat: the app may not be drawing on its own.
        let mut second = tokio::time::interval(Duration::from_secs(1));
        second.tick().await;
        let mut seconds = 0u64;
        let mut last_rx = Instant::now();
        loop {
            tokio::select! {
                msg = out.recv() => match msg {
                    Some(Out::Text(t)) => {
                        if let Err(e) = tx.send(Message::text(t)).await {
                            return End::Dropped(e.to_string());
                        }
                    }
                    Some(Out::Leave) | None => {
                        let bye = CloseFrame { code: CloseCode::Normal, reason: "client_disconnect".into() };
                        let _ = tx.send(Message::Close(Some(bye))).await;
                        let _ = tx.close().await;
                        return End::Done(None);
                    }
                },
                _ = keepalive.tick() => {
                    // Pings are answered; silence means the connection is dead.
                    if last_rx.elapsed() > Duration::from_secs(60) {
                        return End::Dropped("no reply from the server".into());
                    }
                    if let Err(e) = tx.send(Message::Ping(Default::default())).await {
                        return End::Dropped(e.to_string());
                    }
                }
                _ = second.tick() => {
                    (self.wake)();
                    seconds += 1;
                    // Guests compare clocks: a few times after connecting, then now and then.
                    if !self.room.host.is_empty() && !self.room.hosting() && (seconds <= 3 || seconds.is_multiple_of(10)) {
                        self.room.asked = Some(crate::unix_ms() as i64);
                        let ask = json!({ "type": "party:request", "payload": Cmd::Sync.wire() });
                        let _ = tx.send(Message::text(ask.to_string())).await;
                    }
                }
                msg = rx.next() => {
                    last_rx = Instant::now();
                    let text = match msg {
                        Some(Ok(Message::Text(t))) => t,
                        Some(Ok(Message::Close(_))) | None => return End::Dropped("closed by server".into()),
                        Some(Ok(_)) => continue,
                        Some(Err(e)) => return End::Dropped(e.to_string()),
                    };
                    let Ok(m) = serde_json::from_str::<Value>(&text) else {
                        log::warn!("party: unreadable message");
                        continue;
                    };
                    match self.room.on_message(&m) {
                        Ok(events) => events.into_iter().for_each(|e| self.emit(e)),
                        Err(end) => return end,
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn song(id: &str) -> Track {
        Track {
            id: id.into(),
            title: format!("Song {id}"),
            artists: vec![Link { name: "Artist".into(), id: Some("UCx".into()) }],
            album: Some(Link { name: "Album".into(), id: Some("MPx".into()) }),
            duration: Some(205),
            thumbs: vec![Thumb { url: "https://lh3.googleusercontent.com/a=w544".into(), width: 544, height: 544 }],
            ..Default::default()
        }
    }

    const A: &str = "aaaaaaaaaaa";
    const B: &str = "bbbbbbbbbbb";
    const C: &str = "ccccccccccc";

    #[test]
    fn codes() {
        assert_eq!(normalize_code(" abc-234 ").as_deref(), Some("ABC234"));
        assert_eq!(normalize_code("qrstuv23").as_deref(), Some("QRSTUV23"));
        for bad in ["", "ABC230", "ABC231", "ABCDEFGH2", "AB/CD", "../X"] {
            assert_eq!(normalize_code(bad), None, "{bad}");
        }
    }

    #[test]
    fn reads_tides_own_tracks_and_checks_them() {
        // electron/soundcloud/soundcloudService.js normalizeTrack
        let t = peer_track(&json!({
            "id": "sc:123", "type": "song", "musicVideoType": "", "title": "T", "artists": ["U"],
            "artistBrowseIds": ["sc:user:9"], "duration": "3:25", "thumbnail": "https://i1.sndcdn.com/a.jpg", "source": "soundcloud"
        }))
        .unwrap();
        assert_eq!((t.duration, t.thumbs.len(), t.video, t.artists[0].id.as_deref()), (Some(205), 1, false, Some("sc:user:9")));
        assert_eq!(peer_track(&tide_track(&song(A))), Some(song(A)));
        // A Spotify song from a guest, as Tide's own `sp:` id, is kept.
        assert_eq!(peer_track(&json!({ "id": "sp:6UwmwaI4r2vydvOxzqTJc3", "title": "T" })).map(|t| t.id), Some("sp:6UwmwaI4r2vydvOxzqTJc3".to_owned()));
        for id in ["../../../../x", r"C:\Windows\x", r"\\host\share\x", "/tmp/poc-x", "sc:../x", "sc:", "short", "", "sp:../x", "sp:short", "sp:now:Title"] {
            assert!(peer_track(&json!({ "id": id })).is_none(), "{id}");
        }
        for url in [r"file://\\host\share\a.jpg", "http://i.ytimg.com/a.jpg", "https://evil.example/a.jpg", "https://ytimg.com.evil.example/a.jpg", "https://evilsndcdn.com/a.jpg", "https://user@i.ytimg.com/a.jpg", "https://127.0.0.1/a.jpg"] {
            assert!(peer_track(&json!({ "id": A, "thumbnail": url })).is_some_and(|t| t.thumbs.is_empty()), "{url}");
        }
        assert!(peer_track(&json!({ "id": A, "duration": "99999999999999999999:00" })).is_some_and(|t| t.duration.is_none()));
    }

    #[test]
    fn states_go_and_come_back_as_tides() {
        let state = RoomState { queue: vec![song(A), song(B), song(C)], index: 1, vid: B.into(), pos: 1500, playing: true, control: false, add: true, sync: false };
        let v = payload(&state);
        assert_eq!((v["track"]["id"].as_str(), v["history"][0]["id"].as_str(), v["queue"][0]["id"].as_str()), (Some(B), Some(A), Some(C)));
        assert_eq!((v["currentTime"].as_f64(), v["isPlaying"].as_bool()), (Some(1.5), Some(true)));
        let back = room_state(&v).unwrap();
        assert_eq!((back.queue, back.index, back.pos, back.control, back.add), (state.queue, 1, 1500, false, true));
        // A Tide host says nothing of permissions, and history is latest first.
        let tide = room_state(&json!({ "track": { "id": C }, "history": [{ "id": B }, { "id": A }], "queue": [{ "id": "bad" }] })).unwrap();
        assert_eq!(tide.queue.iter().map(|t| t.id.as_str()).collect::<Vec<_>>(), [A, B, C]);
        assert!(tide.control && tide.add);
        assert!(room_state(&json!({ "track": null })).is_none());
    }

    #[test]
    fn requests_go_and_come_back() {
        let all = [
            Cmd::Add { track: song(A) },
            Cmd::Next { track: song(A) },
            Cmd::PlayTrack { track: song(A), list: vec![song(A), song(B)] },
            Cmd::Play,
            Cmd::Pause,
            Cmd::Skip,
            Cmd::Prev,
            Cmd::Seek { pos: 3500 },
            Cmd::Jump { previous: true, index: 2, id: A.into() },
            Cmd::Jump { previous: false, index: 0, id: B.into() },
            Cmd::Remove { index: 1 },
            Cmd::Move { from: 2, to: 0 },
            Cmd::Clear,
            Cmd::Shuffle,
            Cmd::Repeat,
            Cmd::Sync,
        ];
        for cmd in all {
            assert_eq!(Cmd::parse(&cmd.wire()), Some(cmd));
        }
        assert_eq!(Cmd::parse(&json!({ "action": "state", "state": {} })), None);
        assert_eq!(Cmd::parse(&json!({ "action": "add-queue", "track": { "id": "../x" } })), None);
    }

    #[test]
    fn the_clock_offset_comes_from_the_quickest_sync() {
        let mut room = Room { you: "g".into(), host: "h".into(), ..Default::default() };
        let now = crate::unix_ms() as i64;
        room.asked = Some(now - 1000);
        room.synced(now + 60_000);
        room.asked = Some(now - 20);
        room.synced(now + 5_000);
        assert!((room.offset() - 5_010).abs() < 500, "{}", room.offset());
        // Sent just now by a host 5 s ahead: no age.
        assert!(room.local_instant(crate::unix_ms() as i64 + 5_010).elapsed() < Duration::from_millis(500));
    }

    /// A stand-in for the party server on this computer: rooms over HTTP, the relay over
    /// WebSocket, as Tide's client expects them.
    async fn fake_server() -> String {
        use std::collections::HashMap;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let peers = Arc::new(std::sync::Mutex::new(HashMap::<&'static str, mpsc::UnboundedSender<String>>::new()));
        tokio::spawn(async move {
            loop {
                let (mut tcp, _) = listener.accept().await.unwrap();
                let peers = peers.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let n = tcp.peek(&mut buf).await.unwrap();
                    let head = String::from_utf8_lossy(&buf[..n]).into_owned();
                    if head.starts_with("POST ") {
                        let mut req = Vec::new();
                        // Headers and a JSON body, which ends the request.
                        while !req.ends_with(b"}") {
                            let n = tcp.read(&mut buf).await.unwrap();
                            req.extend_from_slice(&buf[..n]);
                        }
                        let (id, role) = if head.starts_with("POST /rooms ") { ("h", "host") } else { ("g", "guest") };
                        let (status, body) = if head.starts_with("POST /rooms/NQPE/") {
                            ("404 Not Found", json!({ "ok": false, "error": "Room not found" }))
                        } else {
                            let data = json!({ "room": { "id": "ABC234", "shareUrl": "https://party.example/rooms/ABC234" }, "participant": { "id": id, "token": "t", "role": role } });
                            ("200 OK", json!({ "ok": true, "data": data }))
                        };
                        let body = body.to_string();
                        let res = format!("HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}", body.len());
                        tcp.write_all(res.as_bytes()).await.unwrap();
                        return;
                    }
                    assert!(head.starts_with("GET /rooms/ABC234/socket?"), "{head}");
                    let me: &'static str = if head.contains("participantId=h") { "h" } else { "g" };
                    let mut ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
                    let (tx, mut rx) = mpsc::unbounded_channel::<String>();
                    let to = |id: &str, v: Value| {
                        if let Some(p) = peers.lock().unwrap().get(id) {
                            let _ = p.send(v.to_string());
                        }
                    };
                    let other = if me == "h" { "g" } else { "h" };
                    let others: Vec<Value> = peers.lock().unwrap().keys().map(|&id| json!({ "id": id, "name": "Hal", "role": "host" })).collect();
                    peers.lock().unwrap().insert(me, tx);
                    to(me, json!({ "type": "party:welcome", "room": { "id": "ABC234" }, "iceServers": [], "peers": others }));
                    to(other, json!({ "type": "peer:joined", "peer": { "id": me, "name": "Gus", "role": "guest" } }));
                    loop {
                        tokio::select! {
                            Some(text) = rx.recv() => ws.send(Message::text(text)).await.unwrap(),
                            msg = ws.next() => {
                                let Some(Ok(Message::Text(text))) = msg else { break };
                                let m: Value = serde_json::from_str(&text).unwrap();
                                match m["type"].as_str().unwrap() {
                                    "party:update" => to("g", m),
                                    "party:request" => to("h", json!({ "type": "party:request", "from": me, "payload": m["payload"] })),
                                    "party:close" => ["h", "g"].into_iter().for_each(|id| to(id, json!({ "type": "party:closed" }))),
                                    other => panic!("unexpected {other}"),
                                }
                            }
                        }
                    }
                    peers.lock().unwrap().remove(me);
                });
            }
        });
        base
    }

    async fn next(jam: &mut Jam, mut wanted: impl FnMut(&Event) -> bool) -> Event {
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                match jam.try_recv() {
                    Some(e) if wanted(&e) => return e,
                    Some(_) => {}
                    None => tokio::time::sleep(Duration::from_millis(10)).await,
                }
            }
        })
        .await
        .expect("the event never came")
    }

    #[tokio::test]
    async fn a_party_on_a_local_server() {
        let base = fake_server().await;
        let open = |code: Option<&str>, name: &str| {
            let (jam, conn, out) = Jam::open(base.clone(), code.map(str::to_owned), name.into(), Arc::new(|| {}));
            tokio::spawn(conn.run(out));
            jam
        };

        let mut wrong = open(Some("NQPE"), "Gus");
        let Event::Closed(why) = next(&mut wrong, |_| true).await else { panic!() };
        assert_eq!(why, crate::tr!("jam-not-found"));

        let mut host = open(None, "Hal");
        next(&mut host, |e| matches!(e, Event::Welcome { .. })).await;
        assert_eq!((host.code.as_str(), host.link.as_deref()), ("ABC234", Some("https://party.example/rooms/ABC234")));

        let mut guest = open(Some("ABC234"), "Gus");
        let Event::Welcome { you, host: hid, members, .. } = next(&mut guest, |e| matches!(e, Event::Welcome { .. })).await else { panic!() };
        assert_eq!((you.as_str(), hid.as_str(), members.len()), ("g", "h", 2));
        let Event::Members { members, .. } = next(&mut host, |e| matches!(e, Event::Members { .. })).await else { panic!() };
        assert_eq!(members.iter().map(|m| m.name.as_str()).collect::<Vec<_>>(), ["Hal", "Gus"]);

        host.send_state(&RoomState { queue: vec![song(A)], vid: A.into(), pos: 900, playing: true, control: true, add: true, ..Default::default() });
        let Event::State(state, _) = next(&mut guest, |e| matches!(e, Event::State(..))).await else { panic!() };
        assert_eq!((state.vid.as_str(), state.pos, state.playing), (A, 900, true));

        guest.request(&Cmd::Next { track: song(B) });
        let Event::Req { from, name, cmd } = next(&mut host, |e| matches!(e, Event::Req { cmd: Cmd::Next { .. }, .. })).await else { panic!() };
        assert_eq!((from.as_str(), name.as_str(), cmd), ("g", "Gus", Cmd::Next { track: song(B) }));
        // The guest asks for the state by itself, to compare clocks.
        next(&mut host, |e| matches!(e, Event::Req { cmd: Cmd::Sync, .. })).await;

        host.end();
        let Event::Closed(why) = next(&mut guest, |e| matches!(e, Event::Closed(_))).await else { panic!() };
        assert_eq!(why, crate::tr!("jam-host-ended"));
    }
}
