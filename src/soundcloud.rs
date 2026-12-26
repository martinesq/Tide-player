//! SoundCloud through api-v2, the API soundcloud.com itself uses; a port of Tide's
//! `electron/soundcloud/soundcloudService.js`. Results are the app's own types, so the
//! pages draw them as they draw YouTube Music's. Ids are namespaced: tracks `sc:<id>`,
//! lists `sc:playlist:<id>`, users (shown as artists) `sc:user:<id>`.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Mutex};

use futures_util::StreamExt;
use serde_json::{Value, json};

use crate::model::{Card, Link, Shelf, ShelfKind, Target, Thumb, Track};

const API: &str = "https://api-v2.soundcloud.com";
const WEB: &str = "https://soundcloud.com";
/// Where soundcloud.com sends its likes.
const GRAPH: &str = "https://graph.soundcloud.com/graphql";
pub const UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/141.0.0.0 Safari/537.36";
/// soundcloud.com's own `drm_license_host` + "/playback/widevine".
pub const LICENSE: &str = "https://license.media-streaming.soundcloud.cloud/playback/widevine";
const VAULT: &str = "soundcloud-cookie";

pub fn is_id(id: &str) -> bool {
    id.starts_with("sc:")
}

/// The number at the end of any of our ids.
fn num(id: &str) -> &str {
    id.rsplit(':').next().unwrap_or(id)
}

/// Where music comes from: the selector at the top of the sidebar.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default, Hash)]
pub enum Mode {
    #[default]
    Ytm,
    Sc,
    Spotify,
    /// The three together (see `ui::mix`).
    All,
}

impl Mode {
    pub const ALL: [Mode; 4] = [Mode::Ytm, Mode::Sc, Mode::Spotify, Mode::All];

    pub fn key(self) -> &'static str {
        match self {
            Mode::Ytm => "ytm",
            Mode::Sc => "sc",
            Mode::Spotify => "spotify",
            Mode::All => "all",
        }
    }

    pub fn from_key(key: &str) -> Mode {
        Mode::ALL.into_iter().find(|m| m.key() == key).unwrap_or_default()
    }

    pub fn label(self) -> &'static str {
        match self {
            Mode::Ytm => "YT Music",
            Mode::Sc => "SoundCloud",
            Mode::Spotify => "Spotify",
            Mode::All => "Tide Mix",
        }
    }
}

static MODE: AtomicU8 = AtomicU8::new(0);

pub fn mode() -> Mode {
    Mode::ALL[MODE.load(Ordering::Relaxed) as usize]
}

pub fn set_mode(mode: Mode) {
    MODE.store(mode as u8, Ordering::Relaxed);
}

/// A SoundCloud page of its own in the sidebar.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
pub enum Tab {
    Feed,
    Playlists,
    Albums,
    Stations,
    Following,
}

/// The lists shown as playlist pages: your likes and your listening history.
pub const LIKES: &str = "sc:likes";
pub const HISTORY: &str = "sc:history";

#[derive(Clone, Debug)]
pub struct Account {
    pub id: u64,
    pub name: String,
    pub avatar: Option<String>,
}

/// A playlist, album, station or an artist's list.
#[derive(Default)]
pub struct List {
    pub title: String,
    pub subtitle: String,
    pub owner: Option<Link>,
    pub description: Option<String>,
    pub thumbs: Vec<Thumb>,
    pub tracks: Vec<Track>,
    pub is_album: bool,
    /// A playlist of the signed-in account's: its songs can be taken out.
    pub owned: bool,
}

pub struct Artist {
    pub name: String,
    pub followers: Option<u64>,
    pub description: Option<String>,
    pub thumbs: Vec<Thumb>,
    pub top: Vec<Track>,
    /// "All tracks" and their playlists.
    pub lists: Vec<Card>,
    /// "All likes" and the latest songs they liked; then the playlists they liked.
    pub likes: Vec<Card>,
    pub liked_lists: Vec<Card>,
}

#[derive(Default)]
pub struct Found {
    pub tracks: Vec<Track>,
    pub artists: Vec<Card>,
    pub playlists: Vec<Card>,
}

/// What a track plays from.
pub enum Audio {
    /// One MP3 (or MP4) file.
    File { url: String, duration_ms: u64 },
    /// An HLS stream's segments (its init segment first, if it has one) with their starts (s).
    Hls { segments: Vec<(f64, String)>, duration_ms: u64 },
    /// Widevine only: the hidden player takes it (see `crate::drm`).
    Protected { duration_ms: u64 },
}

pub struct Client {
    dir: PathBuf,
    /// The signed-in browser's cookies for soundcloud.com, empty signed out.
    cookie: Mutex<String>,
    client_id: tokio::sync::Mutex<String>,
    me: Mutex<Option<Account>>,
    tracks: Mutex<HashMap<String, (std::time::Instant, Value)>>,
}

/* ---------------------------------------------------------------- parsers */

fn text(v: &Value) -> String {
    v.as_str().unwrap_or_default().to_owned()
}

fn opt(v: &Value) -> Option<String> {
    v.as_str().filter(|s| !s.is_empty()).map(str::to_owned)
}

fn items(v: &Value) -> &[Value] {
    v.as_array().or_else(|| v["collection"].as_array()).map(Vec::as_slice).unwrap_or_default()
}

/// The first of `urls` there is, at 500×500 where SoundCloud has sizes.
fn artwork(urls: &[&Value]) -> Vec<Thumb> {
    let Some(url) = urls.iter().find_map(|u| u.as_str().filter(|s| !s.is_empty())) else { return Vec::new() };
    let mut url = url.to_owned();
    for size in ["-large.", "-t300x300.", "-crop.", "-badge.", "-small.", "-tiny.", "-mini."] {
        url = url.replace(size, "-t500x500.");
    }
    vec![Thumb { url, width: 500, height: 500 }]
}

fn compact(n: u64) -> String {
    let short = |x: f64, unit: &str| format!("{}{unit}", format!("{x:.1}").trim_end_matches(".0"));
    match n {
        1_000_000.. => short(n as f64 / 1e6, "M"),
        1_000.. => short(n as f64 / 1e3, "K"),
        _ => n.to_string(),
    }
}

fn user_link(user: &Value) -> Option<Link> {
    let name = opt(&user["username"])?;
    Some(Link { name, id: user["id"].as_u64().map(|id| format!("sc:user:{id}")) })
}

pub fn track(v: &Value) -> Option<Track> {
    let id = v["id"].as_u64()?;
    let title = opt(&v["title"])?;
    let ms = v["full_duration"].as_u64().or_else(|| v["duration"].as_u64()).unwrap_or(0);
    Some(Track {
        id: format!("sc:{id}"),
        title,
        artists: user_link(&v["user"]).into_iter().collect(),
        album: None,
        duration: (ms > 0).then(|| ((ms + 500) / 1000) as u32),
        thumbs: artwork(&[&v["artwork_url"], &v["user"]["avatar_url"]]),
        track_nr: None,
        plays: v["playback_count"].as_u64(),
        music_video: false,
        video: false,
        explicit: false,
        stands_for: None,
    })
}

/// The tracks in a collection, whether listed bare or as `{ track }` entries.
fn tracks(v: &Value) -> Vec<Track> {
    items(v).iter().filter_map(|e| track(if e["track"].is_object() { &e["track"] } else { e })).collect()
}

pub fn playlist_card(v: &Value) -> Option<Card> {
    let id = v["id"].as_u64().map(|n| n.to_string()).or_else(|| opt(&v["id"]))?;
    // System playlists (stations, "Mixed for …", charts) go by a URN, not a number.
    let system = v["kind"] == "system-playlist" || id.starts_with("soundcloud:");
    let id = if system { format!("sc:system:{}", opt(&v["urn"]).unwrap_or(id)) } else { format!("sc:playlist:{id}") };
    let user = &v["user"];
    let count = v["track_count"].as_u64().or_else(|| v["tracks"].as_array().map(|t| t.len() as u64)).unwrap_or(0);
    let cover = v["tracks"].as_array().and_then(|t| t.iter().find(|t| t["artwork_url"].is_string()));
    Some(Card {
        title: opt(&v["title"]).or_else(|| opt(&v["short_title"])).unwrap_or_else(|| "Untitled".into()),
        subtitle: [opt(&user["username"]), (count > 0).then(|| format!("{count} tracks"))].into_iter().flatten().collect::<Vec<_>>().join(" • "),
        thumbs: artwork(&[&v["artwork_url"], &v["calculated_artwork_url"], cover.map_or(&Value::Null, |t| &t["artwork_url"]), &user["avatar_url"]]),
        target: Target::Playlist(id),
        round: false,
        links: user_link(user).into_iter().collect(),
        album: None,
    })
}

pub fn user_card(v: &Value) -> Option<Card> {
    let id = v["id"].as_u64()?;
    Some(Card {
        title: opt(&v["username"]).or_else(|| opt(&v["full_name"]))?,
        subtitle: v["followers_count"].as_u64().filter(|&n| n > 0).map_or_else(|| "SoundCloud".into(), |n| format!("{} followers", compact(n))),
        thumbs: artwork(&[&v["avatar_url"]]),
        target: Target::Artist(format!("sc:user:{id}")),
        round: true,
        links: Vec::new(),
        album: None,
    })
}

/// A song as a card, under `subtitle`.
fn song_card(t: Track, subtitle: String) -> Card {
    Card { title: t.title.clone(), subtitle, thumbs: t.thumbs.clone(), links: t.artists.clone(), round: false, album: None, target: Target::Song(t) }
}

/// Anything a mixed row holds: a user, a track or a playlist.
fn any_card(v: &Value) -> Option<Card> {
    match v["kind"].as_str() {
        Some("user") => user_card(v),
        Some("track") => track(v).map(|t| {
            let by = t.artist_line();
            song_card(t, by)
        }),
        _ => playlist_card(v),
    }
}

fn card_key(c: &Card) -> String {
    match &c.target {
        Target::Song(t) => t.id.clone(),
        Target::Album(id) | Target::Playlist(id) | Target::Artist(id) => id.clone(),
    }
}

fn unique(cards: impl IntoIterator<Item = Card>) -> Vec<Card> {
    let mut seen = HashSet::new();
    cards.into_iter().filter(|c| seen.insert(card_key(c))).collect()
}

/// Seconds since 1970 of an ISO date (`2026-03-01T10:20:30Z`), 0 when it isn't one.
fn epoch(iso: &str) -> i64 {
    let part = |from: usize, len: usize| iso.get(from..from + len).and_then(|s| s.parse::<i64>().ok());
    let (Some(y), Some(m), Some(d)) = (part(0, 4), part(5, 2), part(8, 2)) else { return 0 };
    let (h, min, s) = (part(11, 2).unwrap_or(0), part(14, 2).unwrap_or(0), part(17, 2).unwrap_or(0));
    // Days from civil date (Howard Hinnant's algorithm).
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * ((m + 9) % 12) + 2) / 5 + d - 1;
    let days = era * 146_097 + yoe * 365 + yoe / 4 - yoe / 100 + doy - 719_468;
    days * 86_400 + h * 3600 + min * 60 + s
}

fn ago(iso: &str) -> String {
    let then = epoch(iso);
    if then == 0 {
        return String::new();
    }
    let secs = (std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64) - then).max(0);
    for (size, unit) in [(31_536_000, "y"), (2_592_000, "mo"), (604_800, "w"), (86_400, "d"), (3600, "h"), (60, "min")] {
        if secs >= size {
            return format!("{} {unit} ago", secs / size);
        }
    }
    "just now".into()
}

/// A feed entry: what was posted or reposted, by whom and when. Newest first.
fn feed_cards(mut entries: Vec<Value>) -> Vec<Card> {
    entries.sort_by_key(|e| -epoch(e["created_at"].as_str().unwrap_or_default()));
    unique(entries.iter().filter_map(|e| {
        let mut card = if e["track"].is_object() {
            let t = track(&e["track"])?;
            song_card(t, String::new())
        } else {
            playlist_card(&e["playlist"])?
        };
        let who = opt(&e["user"]["username"]).map(|name| {
            let verb = if e["type"].as_str().is_some_and(|t| t.contains("repost")) { "reposted" } else { "posted" };
            format!("{name} {verb} • {}", ago(e["created_at"].as_str().unwrap_or_default()))
        });
        card.subtitle = who.unwrap_or(card.subtitle);
        Some(card)
    }))
}

/// A card for each account in the feed, latest active first: all it posted and reposted.
fn people_cards(entries: &[Value]) -> Vec<Card> {
    let mut newest: Vec<&Value> = entries.iter().filter(|e| e["track"].is_object()).collect();
    newest.sort_by_key(|e| -epoch(e["created_at"].as_str().unwrap_or_default()));
    unique(newest.iter().filter_map(|e| {
        let mut card = user_card(&e["user"])?;
        card.target = Target::Playlist(format!("sc:user-feed:{}", e["user"]["id"].as_u64()?));
        card.subtitle = "Posts and reposts".into();
        card.round = false;
        Some(card)
    }))
}

/// The first page of a track's comments, newest first or (`timed`) in the order of the song.
pub fn comments_token(track_id: &str, timed: bool) -> String {
    let sort = if timed { "track-timestamp" } else { "newest" };
    format!("sc:/tracks/{}/comments?threaded=1&filter_replies=0&limit=20&offset=0&linked_partitioning=1&sort={sort}", num(track_id))
}

/// Comments in the shape `ui/comments.rs` reads YouTube's, without replies or buttons.
pub fn comments_page(data: &Value, first: bool) -> Value {
    let (mut list, mut mutations) = (Vec::new(), Vec::new());
    for c in items(data) {
        let id = c["id"].as_u64().map(|n| n.to_string()).unwrap_or_default();
        let mark = c["timestamp"].as_u64().map(|ms| format!(" · at {}:{:02}", ms / 60_000, ms / 1000 % 60)).unwrap_or_default();
        list.push(json!({ "commentViewModel": { "commentId": id, "commentKey": id } }));
        mutations.push(json!({ "entityKey": id, "payload": { "commentEntityPayload": {
            // Seconds into the track, for Live comments.
            "at": c["timestamp"].as_u64().map(|ms| ms as f64 / 1000.0),
            "author": { "displayName": text(&c["user"]["username"]), "avatarThumbnailUrl": text(&c["user"]["avatar_url"]) },
            "properties": { "publishedTime": format!("{}{mark}", ago(c["created_at"].as_str().unwrap_or_default())), "content": { "content": text(&c["body"]) } },
        } } }));
    }
    if let Some(next) = opt(&data["next_href"]) {
        list.push(json!({ "continuationItemRenderer": { "continuationEndpoint": { "continuationCommand": { "token": format!("sc:{next}") } } } }));
    }
    let key = if first { "reloadContinuationItemsCommand" } else { "appendContinuationItemsAction" };
    json!({
        "onResponseReceivedEndpoints": [{ key: { "continuationItems": list } }],
        "frameworkUpdates": { "entityBatchUpdate": { "mutations": mutations } },
    })
}

/// The transcodings worth asking for, best first: a plain MP3 file, then HLS AAC, then other
/// HLS. Encrypted ones (Widevine, FairPlay) and Opus segments don't play here.
fn ranked(track: &Value) -> Vec<&Value> {
    let mut all: Vec<(u8, &Value)> = track["media"]["transcodings"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|t| {
            let protocol = t["format"]["protocol"].as_str().unwrap_or_default();
            let mime = t["format"]["mime_type"].as_str().unwrap_or_default();
            let mpeg = mime.contains("mpeg") && !mime.contains("mpegurl");
            let rank = match protocol {
                "progressive" => u8::from(!mpeg),
                "hls" if mime.contains("mp4") || mime.contains("aac") => 2,
                "hls" if mpeg => 3,
                _ => return None,
            };
            Some((rank, t))
        })
        .collect();
    all.sort_by_key(|(rank, _)| *rank);
    all.into_iter().map(|(_, t)| t).collect()
}

/// What soundcloud.com's player sends its event gateway when a track plays.
fn play_event(data: &Value, me: u64, anonymous: &str, token: &str, now_ms: u64) -> Value {
    let mut payload = json!({
        "action": "play",
        "trigger": "manual",
        "track": format!("soundcloud:tracks:{}", data["id"].as_u64().unwrap_or_default()),
        "track_owner": format!("soundcloud:users:{}", data["user"]["id"].as_u64().or_else(|| data["user_id"].as_u64()).unwrap_or_default()),
        "user": format!("soundcloud:users:{me}"),
        "track_length": data["full_duration"].as_u64().or_else(|| data["duration"].as_u64()).unwrap_or_default(),
        "playhead_position": 0,
        "anonymous_id": anonymous,
        "client_id": 46941,
        "url": "https://soundcloud.com/",
        "ts": now_ms,
    });
    // The site leaves out what a track doesn't have.
    for key in ["policy", "monetization_model", "track_authorization"] {
        if data[key].is_string() {
            payload[key] = data[key].clone();
        }
    }
    json!({ "events": [{ "event": "audio", "version": "v1.27.47", "payload": payload }], "sent_at": iso_time(now_ms), "auth_token": token })
}

/// Unix milliseconds as "2026-01-31T23:59:59.000Z".
fn iso_time(ms: u64) -> String {
    let (secs, millis) = (ms / 1000, ms % 1000);
    // Days since 1970 to a calendar date (Howard Hinnant's civil_from_days).
    let days = secs / 86400 + 719_468;
    let (era, day) = (days / 146_097, days % 146_097);
    let year = (day - day / 1460 + day / 36524 - day / 146_096) / 365;
    let of_year = day - (365 * year + year / 4 - year / 100);
    let month = (5 * of_year + 2) / 153;
    let date = of_year - (153 * month + 2) / 5 + 1;
    let month = if month < 10 { month + 3 } else { month - 9 };
    let year = year + era * 400 + u64::from(month <= 2);
    format!("{year:04}-{month:02}-{date:02}T{:02}:{:02}:{:02}.{millis:03}Z", secs / 3600 % 24, secs / 60 % 60, secs % 60)
}

/// `ranked`, but a long track comes in pieces when it can: a jump in one large file can wait
/// seconds on the download.
fn best_for(track: &Value, duration_ms: u64) -> Vec<&Value> {
    let mut all = ranked(track);
    if duration_ms > 20 * 60 * 1000 {
        all.sort_by_key(|t| t["format"]["protocol"] == "progressive");
    }
    all
}

/// The Widevine transcoding, AAC if there's one. ("cbc-encrypted-hls" is Apple's FairPlay.)
fn encrypted(track: &Value) -> Option<&Value> {
    let mut all: Vec<&Value> = track["media"]["transcodings"].as_array().into_iter().flatten().filter(|t| t["format"]["protocol"] == "ctr-encrypted-hls").collect();
    all.sort_by_key(|t| !t["format"]["mime_type"].as_str().is_some_and(|m| m.contains("mp4")));
    all.first().copied()
}

/// An HLS playlist's files in order (an fMP4 one's init segment first), each with its start
/// (s), made absolute.
fn hls_files(playlist: &str, base: &str) -> anyhow::Result<Vec<(f64, String)>> {
    let base = reqwest::Url::parse(base)?;
    let (mut files, mut at, mut length) = (Vec::new(), 0.0, 0.0);
    for line in playlist.lines().map(str::trim) {
        if let Some(map) = line.strip_prefix("#EXT-X-MAP:") {
            let uri = map.split("URI=\"").nth(1).and_then(|s| s.split('"').next()).ok_or_else(|| anyhow::anyhow!("an init segment without a URI"))?;
            files.push((0.0, base.join(uri)?.into()));
        } else if let Some(info) = line.strip_prefix("#EXTINF:") {
            length = info.split(',').next().and_then(|s| s.parse().ok()).unwrap_or(0.0);
        } else if line.starts_with("#EXT-X-KEY:") && !line.contains("METHOD=NONE") {
            anyhow::bail!("this SoundCloud stream is encrypted");
        } else if !line.is_empty() && !line.starts_with('#') {
            files.push((at, base.join(line)?.into()));
            at += length;
        }
    }
    anyhow::ensure!(!files.is_empty(), "SoundCloud returned an empty playlist");
    Ok(files)
}

/// As far as a list of songs is followed (Tide's own limit).
const EVERY_TRACK: usize = 10_000;

/// Where "every result" stops: a common word has thousands.
pub const MOST_RESULTS: usize = 300;

fn cookie_value<'a>(cookie: &'a str, name: &str) -> Option<&'a str> {
    cookie.split(';').filter_map(|c| c.trim().split_once('=')).find(|(n, _)| *n == name).map(|(_, v)| v)
}

/* ------------------------------------------------------------ transport */

#[derive(Debug)]
struct Status(u16, String);

impl std::fmt::Display for Status {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(f, "SoundCloud request failed ({}) {}", self.0, self.1)
    }
}

impl std::error::Error for Status {}

fn refused(e: &anyhow::Error) -> bool {
    e.downcast_ref::<Status>().is_some_and(|s| matches!(s.0, 401 | 403))
}

impl Client {
    pub fn new(dir: &Path) -> Arc<Self> {
        let cookie = crate::vault::get(VAULT, dir).and_then(|b| String::from_utf8(b).ok()).unwrap_or_default();
        let client_id = std::fs::read_to_string(dir.join("soundcloud-client-id")).unwrap_or_default().trim().to_owned();
        Arc::new(Self { dir: dir.to_owned(), cookie: Mutex::new(cookie), client_id: client_id.into(), me: Mutex::new(None), tracks: Default::default() })
    }

    pub fn signed_in(&self) -> bool {
        self.token().is_some()
    }

    fn token(&self) -> Option<String> {
        let cookie = self.cookie.lock().unwrap();
        cookie_value(&cookie, "oauth_token").filter(|t| !t.is_empty()).map(|t| t.replace("%7C", "|").replace("%2D", "-"))
    }

    pub fn set_cookie(&self, cookie: &str) -> anyhow::Result<()> {
        *self.me.lock().unwrap() = None;
        *self.cookie.lock().unwrap() = cookie.to_owned();
        crate::vault::set(VAULT, &self.dir, cookie.as_bytes())
    }

    pub fn sign_out(&self) {
        *self.me.lock().unwrap() = None;
        self.cookie.lock().unwrap().clear();
        crate::vault::delete(VAULT, &self.dir);
    }

    fn http() -> reqwest::Client {
        crate::proxy::http()
    }

    async fn page(url: &str) -> anyhow::Result<String> {
        Ok(Self::http().get(url).header("User-Agent", UA).send().await?.error_for_status()?.text().await?)
    }

    /// The web player's client id, read from its scripts; `stale`: the one that was refused.
    async fn client_id(&self, stale: Option<&str>) -> anyhow::Result<String> {
        let mut id = self.client_id.lock().await;
        if !id.is_empty() && Some(id.as_str()) != stale {
            return Ok(id.clone());
        }
        let home = Self::page(WEB).await?;
        let scripts: Vec<&str> = home.split("src=\"").skip(1).filter_map(|s| s.split('"').next()).filter(|s| s.starts_with("https://a-v2.sndcdn.com/assets/")).collect();
        for src in scripts.into_iter().rev() {
            let Ok(body) = Self::page(src).await else { continue };
            if let Some(found) = find_client_id(&body) {
                *id = found.clone();
                let _ = std::fs::write(self.dir.join("soundcloud-client-id"), &found);
                return Ok(found);
            }
        }
        anyhow::bail!("could not find a SoundCloud client id")
    }

    async fn send(&self, method: reqwest::Method, url: &str, params: &[(&str, &str)], body: Option<&Value>, id: &str) -> anyhow::Result<Value> {
        let url = if url.starts_with("https://") { url.to_owned() } else { format!("{API}{url}") };
        // The token only ever goes to SoundCloud's API.
        anyhow::ensure!(url.strip_prefix(API).is_some_and(|rest| rest.starts_with('/')), "unexpected SoundCloud address");
        let mut url = reqwest::Url::parse(&url)?;
        {
            let keys: HashSet<&str> = params.iter().map(|(k, _)| *k).chain(["client_id"]).collect();
            let kept: Vec<(String, String)> = url.query_pairs().filter(|(k, _)| !keys.contains(&**k)).map(|(k, v)| (k.into_owned(), v.into_owned())).collect();
            url.query_pairs_mut().clear().extend_pairs(kept).extend_pairs(params).append_pair("client_id", id);
        }
        let what = format!("{method} {}", url.path());
        // The bot check's id, as the site sends it. Only here: other writes work without.
        let checked = (method == reqwest::Method::POST && matches!(url.path(), "/me/play-history" | "/me")).then(|| cookie_value(&self.cookie.lock().unwrap(), "datadome").map(str::to_owned)).flatten();
        let mut request = Self::http().request(method, url).header("User-Agent", UA).header("Accept", "application/json").header("Origin", WEB).header("Referer", "https://soundcloud.com/");
        if let Some(token) = self.token() {
            request = request.header("Authorization", format!("OAuth {token}"));
        }
        if let Some(body) = body {
            request = request.json(body);
        }
        if let Some(datadome) = checked {
            request = request.header("x-datadome-clientid", datadome);
        }
        let response = request.send().await?;
        let status = response.status();
        if !status.is_success() {
            return Err(Status(status.as_u16(), what).into());
        }
        let text = response.text().await?;
        Ok(if text.is_empty() { Value::Null } else { serde_json::from_str(&text).unwrap_or(Value::String(text)) })
    }

    /// A GET; a refusal fetches a fresh client id and asks once more.
    async fn get(&self, url: &str, params: &[(&str, &str)]) -> anyhow::Result<Value> {
        let id = self.client_id(None).await?;
        match self.send(reqwest::Method::GET, url, params, None, &id).await {
            Err(e) if refused(&e) => {
                let id = self.client_id(Some(&id)).await?;
                self.send(reqwest::Method::GET, url, params, None, &id).await
            }
            other => other,
        }
    }

    /// A GET that's an empty answer when it fails, for the parts a page does without.
    async fn soft(&self, url: &str, params: &[(&str, &str)]) -> Value {
        self.get(url, params).await.unwrap_or_else(|e| {
            log::warn!("{e:#}");
            Value::Null
        })
    }

    /// Every entry of a paged collection, up to `max`.
    /// A GET that waits and tries again: SoundCloud refuses a burst of pages for a moment.
    async fn patient(&self, url: &str, params: &[(&str, &str)]) -> anyhow::Result<Value> {
        for wait in [1, 3] {
            match self.get(url, params).await {
                Ok(v) => return Ok(v),
                Err(e) => log::info!("retrying in {wait} s: {e:#}"),
            }
            tokio::time::sleep(std::time::Duration::from_secs(wait)).await;
        }
        self.get(url, params).await
    }

    async fn all(&self, url: &str, max: usize) -> anyhow::Result<Vec<Value>> {
        self.all_with(url, &[], max).await
    }

    async fn all_with(&self, url: &str, extra: &[(&str, &str)], max: usize) -> anyhow::Result<Vec<Value>> {
        let mut out = Vec::new();
        let params = [extra, &[("limit", "200"), ("linked_partitioning", "1")]].concat();
        let mut data = self.patient(url, &params).await?;
        for _ in 0..200 {
            out.extend(items(&data).iter().cloned());
            let Some(next) = opt(&data["next_href"]).filter(|_| out.len() < max) else { break };
            data = self.patient(&next, &[]).await?;
        }
        out.truncate(max);
        Ok(out)
    }

    async fn all_soft(&self, url: &str, max: usize) -> Vec<Value> {
        self.all(url, max).await.unwrap_or_else(|e| {
            log::warn!("{e:#}");
            Vec::new()
        })
    }

    /* ------------------------------------------------------------ account */

    pub async fn me(&self) -> anyhow::Result<Account> {
        anyhow::ensure!(self.signed_in(), "sign in to SoundCloud first");
        if let Some(me) = self.me.lock().unwrap().clone() {
            return Ok(me);
        }
        let v = match self.get("/me", &[]).await {
            Err(e) if refused(&e) && self.refresh_token().await => self.get("/me", &[]).await?,
            other => other?,
        };
        let me = Account {
            id: v["id"].as_u64().ok_or_else(|| anyhow::anyhow!("SoundCloud didn't say who is signed in"))?,
            name: opt(&v["username"]).or_else(|| opt(&v["full_name"])).unwrap_or_else(|| "SoundCloud".into()),
            avatar: artwork(&[&v["avatar_url"]]).pop().map(|t| t.url),
        };
        *self.me.lock().unwrap() = Some(me.clone());
        Ok(me)
    }

    /// A new access token from the refresh cookie, as soundcloud.com does when one expires.
    async fn refresh_token(&self) -> bool {
        // One at a time: a refresh token is good once, and several requests are refused
        // together when the app opens.
        static TURN: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
        let stale = self.token();
        let _turn = TURN.lock().await;
        if self.token() != stale {
            return self.signed_in();
        }
        let cookie = self.cookie.lock().unwrap().clone();
        // soundcloud.com's own route: it answers with the token and sets the new cookies.
        let mut request = Self::http().post(format!("{WEB}/n/api/refresh-token")).header("User-Agent", UA).header("Origin", WEB).header("Referer", "https://soundcloud.com/").header("Cookie", &cookie);
        if let Some(datadome) = cookie_value(&cookie, "datadome") {
            request = request.header("x-datadome-clientid", datadome);
        }
        let Ok(response) = request.send().await else { return false };
        let status = response.status();
        let mut sent: Vec<String> = response.headers().get_all("set-cookie").iter().filter_map(|h| h.to_str().ok()).map(str::to_owned).collect();
        if !sent.iter().any(|c| c.starts_with("oauth_token=")) {
            let body: Value = response.json().await.unwrap_or_default();
            sent.extend(body["authToken"].as_str().filter(|t| !t.is_empty()).map(|t| format!("oauth_token={t}")));
        }
        if let Some(fresh) = renewed(&cookie, sent.iter().map(String::as_str)) {
            if let Err(e) = self.set_cookie(&fresh) {
                log::warn!("saving the SoundCloud sign-in: {e:#}");
            }
            return true;
        }
        log::warn!("SoundCloud sign-in not renewed ({status}, refresh cookie kept: {})", cookie_value(&cookie, "oauth_refresh_token").is_some());
        false
    }

    /* -------------------------------------------------------------- pages */

    pub async fn search(&self, query: &str) -> anyhow::Result<Found> {
        let q = [("q", query), ("limit", "20")];
        let (songs, lists, users) = tokio::join!(self.get("/search/tracks", &q), self.get("/search/playlists_without_albums", &q), self.get("/search/users", &q));
        Ok(Found {
            tracks: tracks(&songs?),
            playlists: items(&lists.unwrap_or_default()).iter().filter_map(playlist_card).collect(),
            artists: items(&users.unwrap_or_default()).iter().filter_map(user_card).collect(),
        })
    }

    /// Every result of one kind: 1 songs, 2 playlists, 3 artists.
    pub async fn search_kind(&self, query: &str, kind: u8, max: usize) -> anyhow::Result<(Vec<Track>, Vec<Card>)> {
        let path = match kind {
            1 => "/search/tracks",
            2 => "/search/playlists_without_albums",
            _ => "/search/users",
        };
        let found = Value::Array(self.all_with(path, &[("q", query)], max).await?);
        Ok(match kind {
            1 => (tracks(&found), Vec::new()),
            2 => (Vec::new(), items(&found).iter().filter_map(playlist_card).collect()),
            _ => (Vec::new(), items(&found).iter().filter_map(user_card).collect()),
        })
    }

    pub async fn suggestions(&self, query: &str) -> anyhow::Result<Vec<String>> {
        let data = self.get("/search/queries", &[("q", query), ("limit", "8")]).await?;
        Ok(items(&data).iter().filter_map(|e| opt(&e["output"]).or_else(|| opt(&e["query"]))).collect())
    }

    /// A list's tracks often come as bare ids: fills them in, 30 at a time.
    async fn hydrate(&self, stubs: &Value) -> anyhow::Result<Vec<Track>> {
        let stubs = items(stubs);
        let missing: Vec<String> = stubs.iter().filter(|t| t["title"].is_null()).filter_map(|t| t["id"].as_u64()).map(|id| id.to_string()).collect();
        let mut full: HashMap<u64, Value> = HashMap::new();
        for chunk in missing.chunks(30) {
            // A batch that fails fails the list: one with holes in it looks complete.
            let loaded = self.patient("/tracks", &[("ids", &chunk.join(","))]).await?;
            full.extend(items(&loaded).iter().filter_map(|t| Some((t["id"].as_u64()?, t.clone()))));
        }
        Ok(stubs.iter().filter_map(|s| track(s["id"].as_u64().and_then(|id| full.get(&id)).unwrap_or(s))).collect())
    }

    /// Any of the lists an id can name (see the module's note).
    pub async fn list(&self, id: &str) -> anyhow::Result<List> {
        let mine = |title: &str, me: Account, tracks: Vec<Track>| List {
            title: title.into(),
            subtitle: me.name,
            thumbs: me.avatar.map(|url| Thumb { url, width: 500, height: 500 }).into_iter().collect(),
            tracks,
            ..List::default()
        };
        if id == LIKES {
            let me = self.me().await?;
            let likes = self.all(&format!("/users/{}/track_likes", me.id), EVERY_TRACK).await?;
            return Ok(mine("Likes", me, tracks(&Value::Array(likes))));
        }
        if id == HISTORY {
            let me = self.me().await?;
            let played = self.all("/me/play-history/tracks", 1000).await?;
            let mut seen = HashSet::new();
            let played = tracks(&Value::Array(played)).into_iter().filter(|t| seen.insert(t.id.clone())).collect();
            return Ok(mine("History", me, played));
        }
        if let Some(urn) = id.strip_prefix("sc:system:") {
            let data = self.get(&format!("/system-playlists/{urn}"), &[]).await?;
            let tracks = self.hydrate(&data["tracks"]).await?;
            return Ok(List {
                title: opt(&data["title"]).or_else(|| opt(&data["short_title"])).unwrap_or_else(|| "Station".into()),
                subtitle: opt(&data["made_for"]["username"]).unwrap_or_else(|| "SoundCloud".into()),
                description: opt(&data["description"]),
                thumbs: artwork(&[&data["artwork_url"], &data["calculated_artwork_url"]]),
                tracks,
                ..List::default()
            });
        }
        if let Some(urn) = id.strip_prefix("sc:stories:") {
            let data = self.get(&format!("/me/artist-shortcuts/stories/{urn}"), &[]).await?;
            let stories = items(&data["stories"]);
            let user = stories.first().map(|s| s["snippeted_track"]["user"].clone()).unwrap_or_default();
            return Ok(List {
                title: format!("New from {}", opt(&user["username"]).unwrap_or_else(|| "SoundCloud".into())),
                owner: user_link(&user),
                thumbs: artwork(&[&user["avatar_url"]]),
                tracks: stories.iter().filter_map(|s| track(&s["snippeted_track"])).collect(),
                ..List::default()
            });
        }
        if let Some(user) = id.strip_prefix("sc:user-feed:") {
            let found = self.get(&format!("/users/{user}"), &[]).await?;
            let all = self.all(&format!("/stream/users/{user}"), 500).await?;
            let mut seen = HashSet::new();
            return Ok(List {
                title: format!("{} - Posts and reposts", opt(&found["username"]).unwrap_or_else(|| "Artist".into())),
                owner: user_link(&found),
                thumbs: artwork(&[&found["avatar_url"]]),
                tracks: all.iter().filter_map(|e| track(&e["track"])).filter(|t| seen.insert(t.id.clone())).collect(),
                ..List::default()
            });
        }
        let user_list = id.strip_prefix("sc:user-tracks:").map(|n| (n, "tracks", "All tracks")).or_else(|| id.strip_prefix("sc:user-likes:").map(|n| (n, "track_likes", "Likes")));
        if let Some((user, path, what)) = user_list {
            let found = self.get(&format!("/users/{user}"), &[]).await?;
            let name = opt(&found["username"]).unwrap_or_else(|| "Artist".into());
            let all = self.all(&format!("/users/{user}/{path}"), EVERY_TRACK).await?;
            return Ok(List {
                title: format!("{name} - {what}"),
                owner: user_link(&found),
                thumbs: artwork(&[&found["avatar_url"]]),
                tracks: tracks(&Value::Array(all)),
                ..List::default()
            });
        }
        let data = self.get(&format!("/playlists/{}", num(id)), &[("representation", "full")]).await?;
        let tracks = self.hydrate(&data["tracks"]).await?;
        Ok(List {
            title: opt(&data["title"]).unwrap_or_else(|| "Playlist".into()),
            owner: user_link(&data["user"]),
            description: opt(&data["description"]),
            thumbs: playlist_card(&data).map(|c| c.thumbs).unwrap_or_default(),
            is_album: data["is_album"].as_bool().unwrap_or(false),
            owned: self.me().await.is_ok_and(|me| data["user"]["id"].as_u64() == Some(me.id)),
            tracks,
            ..List::default()
        })
    }

    pub async fn artist(&self, id: &str) -> anyhow::Result<Artist> {
        let id = num(id);
        let (top, liked, lists, own) = (
            format!("/users/{id}/toptracks"),
            format!("/users/{id}/track_likes"),
            format!("/users/{id}/playlist_likes"),
            format!("/users/{id}/playlists_without_albums"),
        );
        let user = self.get(&format!("/users/{id}"), &[]).await?;
        let limit = [("limit", "20")];
        let (top, liked, lists, own) = tokio::join!(self.soft(&top, &limit), self.all_soft(&liked, 200), self.all_soft(&lists, 600), self.all_soft(&own, 600));
        let (liked, lists, own) = (Value::Array(liked), Value::Array(lists), Value::Array(own));
        let name = opt(&user["username"]).unwrap_or_else(|| "Artist".into());
        let thumbs = artwork(&[&user["avatar_url"]]);
        let see = |kind: &str, what: &str| Card {
            title: what.into(),
            subtitle: name.clone(),
            thumbs: thumbs.clone(),
            target: Target::Playlist(format!("sc:{kind}:{id}")),
            round: false,
            links: Vec::new(),
            album: None,
        };
        let mut cards = vec![see("user-tracks", "All tracks")];
        cards.extend(items(&own).iter().filter_map(playlist_card));
        let mut likes: Vec<Card> = tracks(&liked).into_iter().map(|t| {
            let by = t.artist_line();
            song_card(t, by)
        }).collect();
        if !likes.is_empty() {
            likes.insert(0, see("user-likes", "Likes"));
        }
        Ok(Artist {
            followers: user["followers_count"].as_u64(),
            description: opt(&user["description"]),
            top: tracks(&top),
            lists: unique(cards),
            likes,
            liked_lists: unique(items(&lists).iter().filter_map(|e| playlist_card(&e["playlist"])).collect::<Vec<_>>()),
            name,
            thumbs,
        })
    }

    /// One artist's stories, as feed entries.
    async fn story(&self, user: Value) -> Vec<Value> {
        let Some(urn) = opt(&user["urn"]) else { return Vec::new() };
        let data = self.soft(&format!("/me/artist-shortcuts/stories/{urn}"), &[]).await;
        items(&data["stories"])
            .iter()
            .map(|story| {
                let kind = story["type"].as_str().unwrap_or_default();
                json!({
                    "type": kind, "created_at": story["created_at"], "user": user,
                    "track": if kind.starts_with("track") { &story["snippeted_track"] } else { &Value::Null },
                    "playlist": if kind.starts_with("playlist") { &story["playlist"] } else { &Value::Null },
                })
            })
            .collect()
    }

    /// Every story of the artists you follow: reposted playlists and albums only reach the
    /// feed this way (`/stream` carries tracks).
    async fn stories(&self, shortcuts: &Value) -> Vec<Value> {
        let mut asked = Vec::new();
        for e in items(shortcuts) {
            asked.push(self.story(if e["user"].is_object() { e["user"].clone() } else { e.clone() }));
        }
        let lists: Vec<Vec<Value>> = futures_util::stream::iter(asked).buffered(6).collect().await;
        lists.into_iter().flatten().collect()
    }

    async fn feed(&self) -> anyhow::Result<Vec<Card>> {
        self.me().await?;
        let shortcuts = self.soft("/me/artist-shortcuts", &[("limit", "20")]).await;
        let (stream, stories) = tokio::join!(self.all("/stream", 100), self.stories(&shortcuts));
        let mut entries = stream?;
        entries.extend(stories);
        let mut cards = people_cards(&entries);
        cards.extend(feed_cards(entries));
        Ok(cards)
    }

    /// Home: what's new from the artists you follow, soundcloud.com's own rows, your feed and
    /// what's trending. Signed out, the rows and the charts.
    pub async fn home(&self) -> anyhow::Result<Vec<Shelf>> {
        let signed_in = self.me().await.is_ok();
        let limit = [("limit", "20")];
        let chart = [("kind", "trending"), ("genre", "soundcloud:genres:all-music"), ("limit", "30")];
        let (charts, selections, shortcuts, follow, stream) = tokio::join!(
            self.soft("/charts", &chart),
            self.soft("/mixed-selections", &limit),
            async { if signed_in { self.soft("/me/artist-shortcuts", &limit).await } else { Value::Null } },
            async { if signed_in { self.soft("/me/suggested/users/who_to_follow", &[("view", "recommended-first"), ("limit", "20")]).await } else { Value::Null } },
            async { if signed_in { self.soft("/stream", &[("limit", "40")]).await } else { Value::Null } },
        );
        let mut shelves = Vec::new();
        let new = items(&shortcuts)
            .iter()
            .filter_map(|e| {
                let user = if e["user"].is_object() { &e["user"] } else { e };
                let urn = opt(&user["urn"])?;
                let mut card = user_card(user)?;
                card.target = Target::Playlist(format!("sc:stories:{urn}"));
                card.subtitle = "New".into();
                Some(card)
            })
            .collect();
        shelf(&mut shelves, "New tracks · from people you follow", new);
        for row in items(&selections) {
            let title = opt(&row["title"]).unwrap_or_else(|| "SoundCloud".into());
            // Tide has its own history.
            if !title.to_lowercase().contains("recently played") {
                shelf(&mut shelves, &title, items(&row["items"]).iter().filter_map(any_card).collect());
            }
        }
        let feed = feed_cards(items(&stream).to_vec());
        shelf(&mut shelves, "SoundCloud · Your feed", feed);
        shelf(&mut shelves, "Artists to follow", items(&follow).iter().filter_map(|e| user_card(if e["user"].is_object() { &e["user"] } else { e })).collect());
        let trending = tracks(&charts);
        if !trending.is_empty() {
            shelves.push(Shelf { title: "SoundCloud · Trending".into(), strapline: None, strap_thumb: None, own: false, kind: ShelfKind::Songs { tracks: trending, rows: 4 } });
        }
        anyhow::ensure!(!shelves.is_empty(), "SoundCloud sent nothing to show");
        Ok(shelves)
    }

    /// One of the sidebar's SoundCloud pages.
    pub async fn tab(&self, tab: Tab) -> anyhow::Result<Vec<Card>> {
        let me = self.me().await?;
        let user = |path: &str| format!("/users/{}/{path}", me.id);
        let of = |list: Vec<Value>| list.iter().filter_map(|e| playlist_card(if e["playlist"].is_object() { &e["playlist"] } else { e })).collect::<Vec<_>>();
        let albums = |list: &[Value], want: bool| list.iter().filter(|e| e["playlist"]["is_album"].as_bool().unwrap_or(false) == want).cloned().collect::<Vec<_>>();
        Ok(match tab {
            Tab::Feed => self.feed().await?,
            Tab::Playlists => {
                let (own_url, liked_url) = (user("playlists_without_albums"), user("playlist_likes"));
                let (own, liked) = tokio::join!(self.all_soft(&own_url, 2000), self.all_soft(&liked_url, 2000));
                unique(of(own).into_iter().chain(of(albums(&liked, false))))
            }
            Tab::Albums => {
                let (own_url, liked_url, albums_url) = (user("albums"), user("playlist_likes"), user("albums_likes"));
                let (own, liked, more) = tokio::join!(self.all_soft(&own_url, 2000), self.all_soft(&liked_url, 2000), self.all_soft(&albums_url, 2000));
                unique(of(own).into_iter().chain(of(albums(&liked, true))).chain(of(more)))
            }
            Tab::Stations => {
                let library = self.all("/me/library/all", 2000).await?;
                unique(library.iter().filter_map(|e| playlist_card(&e["system_playlist"])))
            }
            Tab::Following => unique(self.all(&user("followings"), 5000).await?.iter().filter_map(user_card)),
        })
    }

    /// Whether the signed-in account likes this track.
    pub async fn liked(&self, track_id: &str) -> anyhow::Result<bool> {
        self.me().await?;
        let ids = self.all("/me/track_likes/ids", EVERY_TRACK).await?;
        Ok(ids.iter().filter_map(Value::as_u64).any(|id| id.to_string() == num(track_id)))
    }

    pub async fn related(&self, track_id: &str) -> anyhow::Result<Vec<Track>> {
        Ok(tracks(&self.get(&format!("/tracks/{}/related", num(track_id)), &[("limit", "25")]).await?))
    }

    /// `token`: `sc:<a page's address>` (`comments_token`'s, or the next one from the page
    /// before); `None` for the newest.
    pub async fn comments(&self, track_id: &str, token: Option<&str>) -> anyhow::Result<Value> {
        let address = token.map_or_else(|| comments_token(track_id, false), str::to_owned);
        let data = self.get(address.strip_prefix("sc:").unwrap_or(&address), &[]).await?;
        Ok(comments_page(&data, token.is_none()))
    }

    /* ----------------------------------------------------------- playback */

    /// A track's record, kept a few minutes: one play asks for it more than once.
    async fn track_data(&self, track_id: &str) -> anyhow::Result<Value> {
        const KEPT: std::time::Duration = std::time::Duration::from_secs(4 * 60);
        let id = num(track_id).to_owned();
        if let Some((at, data)) = self.tracks.lock().unwrap().get(&id)
            && at.elapsed() < KEPT
        {
            return Ok(data.clone());
        }
        let data = self.get(&format!("/tracks/{id}"), &[]).await?;
        let mut kept = self.tracks.lock().unwrap();
        kept.retain(|_, (at, _)| at.elapsed() < KEPT);
        kept.insert(id, (std::time::Instant::now(), data.clone()));
        Ok(data)
    }

    pub async fn audio(&self, track_id: &str) -> anyhow::Result<Audio> {
        let data = self.track_data(track_id).await?;
        let duration_ms = data["full_duration"].as_u64().or_else(|| data["duration"].as_u64()).unwrap_or(0);
        let authorization = text(&data["track_authorization"]);
        let mut failed = None;
        for transcoding in best_for(&data, duration_ms) {
            let url = text(&transcoding["url"]);
            // Some transcodings 404 for a given track; the next one may still stream.
            let url = match self.get(&url, &[("track_authorization", &authorization)]).await {
                Ok(v) => match opt(&v["url"]) {
                    Some(url) => url,
                    None => continue,
                },
                Err(e) => {
                    failed = Some(e);
                    continue;
                }
            };
            if transcoding["format"]["protocol"] == "progressive" {
                return Ok(Audio::File { url, duration_ms });
            }
            let segments = hls_files(&Self::page(&url).await?, &url)?;
            return Ok(Audio::Hls { segments, duration_ms });
        }
        if encrypted(&data).is_some() {
            return Ok(Audio::Protected { duration_ms });
        }
        Err(failed.unwrap_or_else(|| anyhow::anyhow!("this SoundCloud track isn't available for streaming")))
    }

    /// A protected track's stream address and license token. Both expire within minutes.
    pub async fn license(&self, track_id: &str) -> anyhow::Result<(String, String)> {
        let data = self.track_data(track_id).await?;
        let transcoding = encrypted(&data).ok_or_else(|| anyhow::anyhow!("this SoundCloud track has no Widevine stream"))?;
        let authorization = text(&data["track_authorization"]);
        let answer = self.get(&text(&transcoding["url"]), &[("track_authorization", &authorization)]).await?;
        let token = opt(&answer["licenseAuthToken"]).ok_or_else(|| anyhow::anyhow!("SoundCloud did not return a license for this track"))?;
        Ok((opt(&answer["url"]).ok_or_else(|| anyhow::anyhow!("SoundCloud did not return a stream address"))?, token))
    }

    /* ------------------------------------------------------------- writes */

    /// One of soundcloud.com's own actions (like, add to playlist, new playlist): a Next.js
    /// server action, whose id comes from the current web build. api-v2 refuses these writes
    /// from outside the site.
    async fn web_action(&self, name: &str, track: &Value, args: Value) -> anyhow::Result<String> {
        let page = format!("{WEB}/n/{}/{}", text(&track["user"]["permalink"]), text(&track["permalink"]));
        let html = Self::page(&page).await?;
        let deployment = html.split("dpl=").nth(1).and_then(|s| s.get(..40)).unwrap_or_default().to_owned();
        let chunks: HashSet<String> = html
            .split(['"', '\'', ' '])
            .filter(|s| s.starts_with("https://") && s.contains("/_next/static/chunks/") && s.contains(".js"))
            .map(|s| s.replace("&amp;", "&"))
            .collect();
        let mut asked = Vec::new();
        for url in chunks {
            asked.push(async move { Self::page(&url).await.unwrap_or_default() });
        }
        let mut bodies = futures_util::stream::iter(asked).buffer_unordered(8);
        let mut action = None;
        while let Some(body) = bodies.next().await {
            if let Some(id) = find_action(&body, name) {
                action = Some(id);
                break;
            }
        }
        let action = action.ok_or_else(|| anyhow::anyhow!("could not find SoundCloud's {name} action"))?;
        let cookie = self.cookie.lock().unwrap().clone();
        let mut request = Self::http()
            .post(&page)
            .header("User-Agent", UA)
            .header("Accept", "text/x-component")
            .header("Content-Type", "text/plain;charset=UTF-8")
            .header("next-action", action)
            .header("Origin", WEB)
            .header("Referer", "https://soundcloud.com/")
            .header("Cookie", &cookie)
            .body(args.to_string());
        if !deployment.is_empty() {
            request = request.header("x-deployment-id", deployment);
        }
        if let Some(datadome) = cookie_value(&cookie, "datadome") {
            request = request.header("x-datadome-clientid", datadome);
        }
        let response = request.send().await?;
        let status = response.status();
        let answer = response.text().await.unwrap_or_default();
        let lower = answer.to_lowercase();
        anyhow::ensure!(status.is_success() && !lower.contains("\"error\"") && !lower.contains("unauthorized") && !lower.contains("forbidden"), "SoundCloud {name} returned {status}");
        Ok(answer)
    }

    /// A write on api-v2; a refusal renews the token and asks once more.
    async fn write(&self, method: reqwest::Method, path: &str, body: Option<&Value>) -> anyhow::Result<Value> {
        let id = self.client_id(None).await?;
        match self.send(method.clone(), path, &[], body, &id).await {
            Err(e) if refused(&e) && self.refresh_token().await => self.send(method, path, &[], body, &id).await,
            other => other,
        }
    }

    /// One query on soundcloud.com's GraphQL; a refusal renews the token and asks once more.
    async fn graph(&self, body: &Value) -> anyhow::Result<Value> {
        let id = self.client_id(None).await?;
        let mut retried = false;
        loop {
            let mut request = Self::http()
                .post(GRAPH)
                .query(&[("client_id", &id)])
                .header("User-Agent", UA)
                .header("Origin", WEB)
                .header("Referer", "https://soundcloud.com/")
                .header("apollographql-client-name", "webi")
                .json(body);
            if let Some(token) = self.token() {
                request = request.header("Authorization", format!("OAuth {token}"));
            }
            if let Some(datadome) = cookie_value(&self.cookie.lock().unwrap(), "datadome") {
                request = request.header("x-datadome-clientid", datadome);
            }
            let response = request.send().await?;
            let status = response.status().as_u16();
            if matches!(status, 401 | 403) && !retried && self.refresh_token().await {
                retried = true;
                continue;
            }
            anyhow::ensure!(response.status().is_success(), Status(status, "POST /graphql".into()));
            return Ok(response.json().await?);
        }
    }

    /// What soundcloud.com's History lists (and `sc:history` here).
    pub async fn report_play(&self, track_id: &str) -> anyhow::Result<()> {
        let body = json!({ "track_urn": format!("soundcloud:tracks:{}", num(track_id)) });
        self.write(reqwest::Method::POST, "/me/play-history", Some(&body)).await?;
        // And the event its player sends, which is what counts the play.
        let me = self.me().await?.id;
        let data = self.track_data(track_id).await?;
        let token = self.token().ok_or_else(|| anyhow::anyhow!("sign in to SoundCloud first"))?;
        let anonymous = cookie_value(&self.cookie.lock().unwrap(), "sc_anonymous_id").map(str::to_owned);
        let anonymous = match anonymous {
            Some(id) => id,
            None => {
                let part = || anyhow::Ok(getrandom::u32().map_err(|e| anyhow::anyhow!("{e}"))? % 1_000_000);
                format!("{}-{}-{}-{}", part()?, part()?, part()?, part()?)
            }
        };
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?;
        let body = play_event(&data, me, &anonymous, &token, now.as_millis() as u64);
        self.write(reqwest::Method::POST, "/me", Some(&body)).await.map(drop)
    }

    pub async fn set_like(&self, track_id: &str, like: bool) -> anyhow::Result<()> {
        let me = self.me().await?;
        let id = num(track_id);
        let body = like_query(id, like);
        let web = self.graph(&body).await.and_then(|answer| liked_answer(&answer, like));
        if let Err(web) = web {
            log::warn!("SoundCloud web like failed: {web:#}");
            let method = if like { reqwest::Method::PUT } else { reqwest::Method::DELETE };
            self.write(method, &format!("/users/{}/track_likes/{id}", me.id), None).await.map_err(|api| anyhow::anyhow!("{web:#}; {api:#}"))?;
        }
        Ok(())
    }

    pub async fn add_to_playlist(&self, playlist_id: &str, track_ids: &[String]) -> anyhow::Result<()> {
        let me = self.me().await?;
        let playlist = num(playlist_id);
        let data = self.get(&format!("/playlists/{playlist}"), &[]).await?;
        anyhow::ensure!(data["user"]["id"].as_u64() == Some(me.id), "this playlist can't be edited");
        let mut all: Vec<u64> = items(&data["tracks"]).iter().filter_map(|t| t["id"].as_u64()).collect();
        let fresh: Vec<u64> = track_ids.iter().filter_map(|id| num(id).parse().ok()).filter(|id| !all.contains(id)).collect();
        let Some(&first) = fresh.first() else { anyhow::bail!("already in that playlist") };
        all.extend(&fresh);
        let track = self.get(&format!("/tracks/{first}"), &[]).await?;
        let urns: Vec<String> = fresh.iter().map(|id| format!("soundcloud:tracks:{id}")).collect();
        let args = json!([{ "trackUrns": urns, "playlistUrn": format!("soundcloud:playlists:{playlist}") }]);
        if let Err(web) = self.web_action("addToPlaylistAction", &track, args).await {
            log::warn!("SoundCloud web add failed: {web:#}");
            let body = json!({ "playlist": { "tracks": all.iter().map(|id| json!({ "id": id })).collect::<Vec<_>>() } });
            self.write(reqwest::Method::PUT, &format!("/playlists/{playlist}"), Some(&body)).await.map_err(|api| anyhow::anyhow!("{web:#}; {api:#}"))?;
        }
        Ok(())
    }

    pub async fn remove_from_playlist(&self, playlist_id: &str, track_ids: &[&str]) -> anyhow::Result<()> {
        let me = self.me().await?;
        let playlist = num(playlist_id);
        let data = self.get(&format!("/playlists/{playlist}"), &[]).await?;
        anyhow::ensure!(data["user"]["id"].as_u64() == Some(me.id), "this playlist can't be edited");
        let gone: Vec<u64> = track_ids.iter().filter_map(|id| num(id).parse().ok()).collect();
        let Some(&first) = gone.first() else { return Ok(()) };
        let track = self.get(&format!("/tracks/{first}"), &[]).await?;
        let urns: Vec<String> = gone.iter().map(|id| format!("soundcloud:tracks:{id}")).collect();
        let args = json!([{ "trackUrns": urns, "playlistUrn": format!("soundcloud:playlists:{playlist}") }]);
        if let Err(web) = self.web_action("deleteTracksFromPlaylistAction", &track, args).await {
            log::warn!("SoundCloud web remove failed: {web:#}");
            let left: Vec<Value> = items(&data["tracks"]).iter().filter_map(|t| t["id"].as_u64()).filter(|id| !gone.contains(id)).map(|id| json!({ "id": id })).collect();
            let body = json!({ "playlist": { "tracks": left } });
            self.write(reqwest::Method::PUT, &format!("/playlists/{playlist}"), Some(&body)).await.map_err(|api| anyhow::anyhow!("{web:#}; {api:#}"))?;
        }
        Ok(())
    }

    /// A new private playlist of `track_ids`; its id.
    pub async fn create_playlist(&self, title: &str, track_ids: &[String]) -> anyhow::Result<String> {
        self.me().await?;
        let ids: Vec<u64> = track_ids.iter().filter_map(|id| num(id).parse().ok()).collect();
        let Some(&first) = ids.first() else { anyhow::bail!("SoundCloud playlists start with a song") };
        let track = self.get(&format!("/tracks/{first}"), &[]).await?;
        let urns: Vec<String> = ids.iter().map(|id| format!("soundcloud:tracks:{id}")).collect();
        let args = json!([{ "title": title, "isPublic": false, "description": "", "urns": urns }]);
        let made = match self.web_action("createPlaylist", &track, args).await {
            Ok(answer) => answer
                .split("soundcloud:playlists:")
                .nth(1)
                .map(|s| s.chars().take_while(char::is_ascii_digit).collect::<String>())
                .filter(|n| !n.is_empty())
                .ok_or_else(|| anyhow::anyhow!("SoundCloud didn't return the new playlist"))?,
            Err(web) => {
                log::warn!("SoundCloud web create failed: {web:#}");
                let body = json!({ "playlist": { "title": title, "sharing": "private", "tracks": ids.iter().map(|id| json!({ "id": id })).collect::<Vec<_>>() } });
                let made = self.write(reqwest::Method::POST, "/playlists", Some(&body)).await.map_err(|api| anyhow::anyhow!("{web:#}; {api:#}"))?;
                made["id"].as_u64().map(|n| n.to_string()).ok_or_else(|| anyhow::anyhow!("SoundCloud didn't create the playlist"))?
            }
        };
        Ok(format!("sc:playlist:{made}"))
    }
}

fn shelf(shelves: &mut Vec<Shelf>, title: &str, cards: Vec<Card>) {
    if !cards.is_empty() {
        shelves.push(Shelf { title: title.into(), strapline: None, strap_thumb: None, own: false, kind: ShelfKind::Cards(cards) });
    }
}

/// `client_id:"…32 letters and digits…"` (or `client_id=…`) in one of the web's scripts.
fn find_client_id(script: &str) -> Option<String> {
    script.match_indices("client_id").find_map(|(i, _)| {
        let rest = script[i + 9..].strip_prefix([':', '='])?.trim_start_matches('"');
        let id: String = rest.chars().take_while(char::is_ascii_alphanumeric).collect();
        (id.len() == 32).then_some(id)
    })
}

/// `cookie` with what a refresh sent back, `None` without a new token. All of it is kept:
/// the refresh token is replaced too, and the old one no longer works.
fn renewed<'a>(cookie: &str, sent: impl Iterator<Item = &'a str>) -> Option<String> {
    let new: Vec<(&str, &str)> = sent.filter_map(|h| h.split(';').next()?.trim().split_once('=')).filter(|(_, v)| !v.is_empty()).collect();
    new.iter().find(|(n, _)| *n == "oauth_token")?;
    let kept = cookie.split(';').map(str::trim).filter(|c| !c.is_empty() && !new.iter().any(|(n, _)| c.split('=').next() == Some(*n)));
    Some(kept.map(str::to_owned).chain(new.iter().map(|(n, v)| format!("{n}={v}"))).collect::<Vec<_>>().join("; "))
}

/// soundcloud.com's own like and unlike.
fn like_query(id: &str, like: bool) -> Value {
    json!({
        "operationName": "ToggleTrackLike",
        "query": "mutation ToggleTrackLike($trackUrn: ID!, $like: Boolean!) { __typename likeTrack(payload: {trackUrn: $trackUrn}) @include(if: $like) { __typename } unlikeTrack(payload: {trackUrn: $trackUrn}) @skip(if: $like) { __typename } }",
        "variables": { "trackUrn": format!("soundcloud:tracks:{id}"), "like": like },
    })
}

/// GraphQL answers 200 to refusals too: only a `Like` means it was done.
fn liked_answer(answer: &Value, like: bool) -> anyhow::Result<()> {
    let done = &answer["data"][if like { "likeTrack" } else { "unlikeTrack" }]["__typename"];
    let why = done.as_str().or_else(|| answer["errors"][0]["message"].as_str()).unwrap_or("no answer");
    anyhow::ensure!(done == "Like", "SoundCloud refused the like change: {why}");
    Ok(())
}

/// The id of the server action `name`: `createServerReference)("<42 hex>",…,"<name>")`.
fn find_action(script: &str, name: &str) -> Option<String> {
    let end = script.find(&format!("\"{name}\")"))?;
    let before = &script[..end];
    let at = before.rfind("createServerReference")?;
    let id: String = before[at..].split('"').nth(1)?.chars().take_while(char::is_ascii_hexdigit).collect();
    (id.len() == 42).then_some(id)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_refresh_keeps_the_new_refresh_token_too() {
        let sent = ["oauth_token=b; Path=/", "oauth_refresh_token=r2; HttpOnly"];
        let got = renewed("oauth_token=a; oauth_refresh_token=r1; datadome=d", sent.into_iter());
        assert_eq!(got.as_deref(), Some("datadome=d; oauth_token=b; oauth_refresh_token=r2"));
        assert_eq!(renewed("oauth_token=a", ["oauth_token=; Max-Age=0"].into_iter()), None);
    }

    #[test]
    fn a_play_is_told_as_the_site_tells_it() {
        assert_eq!(iso_time(0), "1970-01-01T00:00:00.000Z");
        assert_eq!(iso_time(951_868_799_005), "2000-02-29T23:59:59.005Z");
        let data = json!({ "id": 7, "user": { "id": 9 }, "full_duration": 5000, "policy": "ALLOW", "track_authorization": "a" });
        let sent = play_event(&data, 3, "anon", "tok", 1000);
        let payload = &sent["events"][0]["payload"];
        assert_eq!((&payload["track"], &payload["track_owner"], &payload["user"]), (&json!("soundcloud:tracks:7"), &json!("soundcloud:users:9"), &json!("soundcloud:users:3")));
        assert_eq!((&payload["policy"], &payload["monetization_model"], &sent["auth_token"]), (&json!("ALLOW"), &Value::Null, &json!("tok")));
    }

    #[test]
    fn a_long_track_comes_in_pieces() {
        let t = |protocol: &str| json!({ "url": "u", "format": { "protocol": protocol, "mime_type": "audio/mpeg" } });
        let data = json!({ "media": { "transcodings": [t("progressive"), t("hls")] } });
        let first = |ms| best_for(&data, ms)[0]["format"]["protocol"].clone();
        assert_eq!((first(3 * 60 * 1000), first(60 * 60 * 1000)), (json!("progressive"), json!("hls")));
    }

    #[test]
    fn only_a_like_answer_counts_as_done() {
        let body = like_query("7", false);
        assert_eq!(body["variables"], json!({ "trackUrn": "soundcloud:tracks:7", "like": false }));
        assert!(liked_answer(&json!({ "data": { "unlikeTrack": { "__typename": "Like" } } }), false).is_ok());
        assert!(liked_answer(&json!({ "data": { "likeTrack": { "__typename": "LikeSpamWarning" } } }), true).is_err());
        assert!(liked_answer(&json!({ "errors": [{ "message": "no" }] }), true).is_err());
    }

    fn a_track(id: u64) -> Value {
        json!({ "id": id, "kind": "track", "title": "Song", "full_duration": 61_600, "playback_count": 1500,
                "artwork_url": "https://i1.sndcdn.com/artworks-x-large.jpg", "user": { "id": 7, "username": "Ana" } })
    }

    #[test]
    fn a_track_becomes_a_song_with_namespaced_ids() {
        let t = track(&a_track(5)).unwrap();
        assert_eq!((t.id.as_str(), t.duration, t.first_artist_id()), ("sc:5", Some(62), Some("sc:user:7")));
        assert_eq!(t.thumbs[0].url, "https://i1.sndcdn.com/artworks-x-t500x500.jpg");
        // A stub (only an id) isn't a song.
        assert!(track(&json!({ "id": 9 })).is_none());
    }

    #[test]
    fn system_playlists_go_by_their_urn() {
        let id = |v: Value| match playlist_card(&v).unwrap().target {
            Target::Playlist(id) => id,
            _ => panic!("not a playlist"),
        };
        assert_eq!(id(json!({ "id": 3 })), "sc:playlist:3");
        assert_eq!(id(json!({ "id": "soundcloud:system-playlists:x", "urn": "soundcloud:system-playlists:x" })), "sc:system:soundcloud:system-playlists:x");
    }

    #[test]
    fn the_feed_is_newest_first_without_repeats() {
        let entry = |when: &str, id: u64, kind: &str| json!({ "created_at": when, "type": kind, "user": { "username": "Bo" }, "track": a_track(id) });
        let cards = feed_cards(vec![entry("2026-01-01T10:00:00Z", 1, "track"), entry("2026-02-01T10:00:00Z", 2, "track-repost"), entry("2025-12-01T00:00:00Z", 2, "track")]);
        assert_eq!(cards.iter().map(card_key).collect::<Vec<_>>(), ["sc:2", "sc:1"]);
        assert!(cards[0].subtitle.starts_with("Bo reposted • "));
        assert_eq!(epoch("1970-01-02T00:00:01Z"), 86_401);
        assert_eq!(epoch("2000-03-01T00:00:00Z"), 951_868_800);
    }

    #[test]
    fn plain_files_come_before_hls_and_protected_ones_are_left_out() {
        let t = |protocol: &str, mime: &str| json!({ "format": { "protocol": protocol, "mime_type": mime } });
        let data = json!({ "media": { "transcodings": [
            t("ctr-encrypted-hls", "audio/mp4"), t("hls", "audio/ogg; codecs=\"opus\""), t("hls", "audio/mpeg"),
            t("hls", "audio/mp4; codecs=\"mp4a.40.2\""), t("progressive", "audio/mpeg"),
        ] } });
        let order: Vec<_> = ranked(&data).iter().map(|t| format!("{} {}", text(&t["format"]["protocol"]), text(&t["format"]["mime_type"]))).collect();
        assert_eq!(order, ["progressive audio/mpeg", "hls audio/mp4; codecs=\"mp4a.40.2\"", "hls audio/mpeg"]);
        assert_eq!(encrypted(&data).unwrap()["format"]["mime_type"], "audio/mp4");
    }

    #[test]
    fn hls_lists_the_init_segment_first_and_refuses_encryption() {
        let list = "#EXTM3U\n#EXT-X-MAP:URI=\"init.mp4?s=1\"\n#EXTINF:10,\nseg0.m4s\n#EXTINF:4,\nhttps://other/seg1.m4s\n";
        let files = [(0.0, "https://cdn/a/init.mp4?s=1"), (0.0, "https://cdn/a/seg0.m4s"), (10.0, "https://other/seg1.m4s")].map(|(at, url)| (at, url.to_owned()));
        assert_eq!(hls_files(list, "https://cdn/a/list.m3u8").unwrap(), files);
        assert!(hls_files("#EXTM3U\n#EXT-X-KEY:METHOD=SAMPLE-AES,URI=\"skd://x\"\ns.m4s\n", "https://cdn/l").is_err());
    }

    #[test]
    fn web_ids_are_read_from_the_scripts() {
        let id = "a".repeat(32);
        assert_eq!(find_client_id(&format!("x.client_id=void 0;q={{client_id:\"{id}\"}}")), Some(id));
        let action = "0f".repeat(21);
        let script = format!("(0,a.createServerReference)(\"{action}\",b,c,d,\"likeTrackAction\")");
        assert_eq!(find_action(&script, "likeTrackAction"), Some(action));
        assert_eq!(find_action(&script, "createPlaylist"), None);
        assert_eq!(cookie_value("a=1; oauth_token=2-x", "oauth_token"), Some("2-x"));
    }

    #[test]
    fn comments_are_laid_out_as_youtubes() {
        let page = comments_page(&json!({ "collection": [{ "id": 1, "body": "hi", "timestamp": 65_000, "user": { "username": "Ana" } }], "next_href": "https://api-v2.soundcloud.com/n" }), true);
        let list = &page["onResponseReceivedEndpoints"][0]["reloadContinuationItemsCommand"]["continuationItems"];
        assert_eq!(list[0]["commentViewModel"]["commentKey"], "1");
        assert_eq!(list[1]["continuationItemRenderer"]["continuationEndpoint"]["continuationCommand"]["token"], "sc:https://api-v2.soundcloud.com/n");
        assert_eq!(page["frameworkUpdates"]["entityBatchUpdate"]["mutations"][0]["payload"]["commentEntityPayload"]["at"], 65.0);
        assert!(comments_token("sc:42", true).starts_with("sc:/tracks/42/comments?") && comments_token("sc:42", true).ends_with("&sort=track-timestamp"));
    }
}
