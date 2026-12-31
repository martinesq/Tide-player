//! Spotify's screen: the library and search, read with the sign-in, and playback through
//! Tide's engine (see `crate::spotify_native`), so what's heard and liked is in the
//! account like anywhere else. A Spotify song goes in Tide's queue like any other, so the
//! bar, Up next, the background and the media keys are Tide's; the player only sounds it.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use egui::{Align, Color32, Layout, Rect, Sense, Ui, Vec2, pos2, vec2};
use serde_json::{Value, json};

use super::tidemix::Naming;
use super::widgets::pill;
use super::*;
use crate::model::{Target, Thumb};
use crate::soundcloud::Mode;
use crate::theme::{self, icon};
use crate::transfer::Account;
use crate::transfer::spotify::{Card, Client, Found, Shelf, Source, Track};

/// The answers Spotify has given to the account changes sent, each with why it refused.
type Answers = Arc<Mutex<Vec<(Edit, Option<String>)>>>;

#[derive(Default)]
pub struct Spotify {
    /// The account generation the loads above were asked under (see `Transfer::account_generation`).
    account_gen: u64,
    player: Option<crate::drm::Player>,
    /// What to play once the player's page is up, and since when it's been waiting.
    waiting: Option<(Value, Instant)>,
    /// Skipping through songs: nothing is asked until the presses stop.
    not_before: Option<Instant>,
    asked_at: Option<Instant>,
    shown: bool,
    /// The last state written to the log, position left out.
    logged: String,
    /// The song the player is on, while Tide's queue is on it.
    sound: Option<Sound>,
    /// What was asked of Spotify, by key, and what came back.
    loads: Arc<Mutex<HashMap<String, Load>>>,
    pub(super) client: Arc<tokio::sync::Mutex<Option<Arc<Client>>>>,
    search: String,
    /// The sign-in page already opened in the browser.
    login_url: Option<String>,
    /// Which kind of search result shows: all, songs, artists, albums, playlists.
    filter: usize,
    /// The saved sign-in, read now and then: asking Windows every frame is slow.
    pub(super) history: super::tidemix::History<View>,
    /// The player couldn't be started ahead of a Play: don't keep trying.
    cold: bool,
    /// The search box is to take the keyboard.
    focus_search: bool,
    pub(super) view: View,
    /// Changes to the account asked for, not yet sent.
    asked: Vec<Edit>,
    /// Those Spotify has answered, with why it refused.
    done: Answers,
    /// Songs liked or unliked here: the player's page may not know yet.
    told: HashSet<String>,
    /// The song before faded out, so this one fades in.
    faded: bool,
    /// A playlist its menu asked to play, and whether shuffled.
    to_play: Option<(Source, bool)>,
    /// The playlist Delete was pressed once on.
    sure: Option<String>,
}

/// What a playlist card's id starts with.
pub const OWN_CARD: &str = "sp:spotify:playlist:";

/// A change to the account. Playlists and songs by their bare ids.
#[derive(Clone)]
pub enum Edit {
    Like(String, bool),
    Add(String, Vec<String>),
    Remove(String, String),
    Move(String, String, Option<String>),
    Create(String, Vec<String>),
    Rename(String, String),
    Delete(String),
}

struct Sound {
    /// The page asked for, to ask again after an ad or a miss.
    open: String,
    /// An ad is in the way.
    ad: bool,
    retried: bool,
    /// The player was stuck and got replaced.
    restarted: bool,
    /// Tide's play this belongs to: another one since, and Spotify hushes.
    generation: u64,
    title: String,
    /// What the player had when asked, to tell the new song from the old.
    before: String,
    since: Instant,
    /// The player is on the song asked for.
    on: bool,
    /// An album or a link: Spotify picks the songs and Tide shows them.
    follow: bool,
    /// Where to start from.
    at: Duration,
    /// A button was pressed: what the player says is old news for a moment.
    hold: Option<Instant>,
    volume: f32,
    /// What was left of the song when last seen, in ms.
    left: u64,
    /// Where it was, to tell when it goes back.
    seen: u64,
    /// When the ad now playing came in.
    ad_since: Option<Instant>,
}

#[derive(Default, Clone, PartialEq)]
pub(super) enum View {
    #[default]
    Home,
    Library,
    /// The artists the user follows, as cards.
    Artists,
    List(Source, String, Option<String>),
    Search(String),
}

#[derive(Clone)]
pub(super) enum Load {
    Busy,
    Library(Arc<crate::transfer::spotify::Account>),
    Home(Arc<Vec<Shelf>>),
    Tracks(Arc<Vec<Track>>),
    Found(Arc<Found>),
    Failed(String),
}

#[derive(Clone)]
pub(super) enum What {
    Home,
    Library,
    List(Source),
    Search(String),
}

async fn ask(client: &Client, what: &What) -> anyhow::Result<Load> {
    Ok(match what {
        What::Home => Load::Home(Arc::new(client.home().await?)),
        What::Library => Load::Library(Arc::new(client.account().await?)),
        What::List(Source::Liked) => Load::Tracks(Arc::new(client.liked(|_, _| {}).await?.tracks)),
        What::List(Source::Playlist(id)) => Load::Tracks(Arc::new(client.playlist(id, |_, _| {}).await?.tracks)),
        What::List(source @ Source::Artist(_)) => Load::Tracks(Arc::new(client.artist(source).await?)),
        What::Search(term) => Load::Found(Arc::new(client.search(term).await?)),
    })
}

/// The web player's page for a list.
fn page_of(source: &Source) -> String {
    match source {
        Source::Liked => "/collection/tracks".to_owned(),
        Source::Playlist(id) => format!("/playlist/{id}"),
        Source::Artist(id) => format!("/artist/{id}"),
    }
}

impl Spotify {
    pub fn go_home(&mut self) {
        self.view = View::Home;
        self.search.clear();
    }

    /// Your own playlists as cards: Spotify lets nobody add to another's.
    pub(super) fn own(&self) -> Vec<crate::model::Card> {
        let Some(Load::Library(account)) = self.loads.lock().unwrap().get("library").cloned() else { return Vec::new() };
        account
            .library
            .iter()
            .filter(|e| !account.name.is_empty() && e.owner == account.name)
            .filter_map(|e| match &e.source {
                Source::Playlist(id) => Some(card_of(&format!("spotify:playlist:{id}"), &e.name, "", e.art.as_deref())),
                Source::Liked | Source::Artist(_) => None,
            })
            .collect()
    }

    fn in_library(&self, uri: &str) -> bool {
        let Some(Load::Library(account)) = self.loads.lock().unwrap().get("library").cloned() else { return false };
        account.library.iter().any(|e| matches!(&e.source, Source::Playlist(id) if uri.strip_prefix("spotify:playlist:") == Some(id)))
    }

    fn owns(&self, id: &str) -> bool {
        self.own().iter().any(|c| matches!(&c.target, Target::Playlist(t) if t.strip_prefix(OWN_CARD) == Some(id)))
    }

    pub fn ask_change(&mut self, edit: Edit) {
        self.asked.push(edit);
    }

    /// Lets the player go (and its memory). The library and searches stay.
    pub fn stop(&mut self) {
        self.player = None;
        self.waiting = None;
        self.sound = None;
        self.shown = false;
    }

    fn start(&mut self, data_dir: &std::path::Path) -> anyhow::Result<()> {
        self.player = Some(crate::drm::Player::spawn_as(crate::spotify_native::FLAG, data_dir)?);
        Ok(())
    }

    fn send(&mut self, command: Value) {
        // What it was told, in the log: a song going back to the start has a cause.
        if let Some(key) = command.as_object().and_then(|o| o.keys().next()).filter(|k| *k != "volume") {
            log::info!("spotify told: {key}");
        }
        if let Some(player) = &mut self.player {
            player.send(command);
        }
    }
}

/// What's asked under `key`, asking for it if nobody has.
pub(super) fn load(app: &App, ctx: &egui::Context, key: &str, what: What) -> Load {
    let mut loads = app.spotify.loads.lock().unwrap();
    if let Some(found) = loads.get(key) {
        return found.clone();
    }
    loads.insert(key.to_owned(), Load::Busy);
    let (loads_out, client, ctx, key) = (app.spotify.loads.clone(), app.spotify.client.clone(), ctx.clone(), key.to_owned());
    let data_dir = app.backend.data_dir().to_path_buf();
    app.backend.spawn(async move {
        let started = Instant::now();
        let run = async {
            // A second try with a new sign-in: the token runs out after an hour.
            let mut tries = 0;
            loop {
                let connected = {
                    let mut slot = client.lock().await;
                    if slot.is_none() {
                        *slot = Some(Arc::new(Client::connect(&data_dir).await?));
                    }
                    slot.clone().expect("just connected")
                };
                // A long list shows its first songs while the rest is on its way.
                if let What::List(source) = &what
                    && !key.starts_with(WHOLE)
                    && let Ok((first, total)) = connected.head(source).await
                    && !first.is_empty()
                {
                    let all = total <= first.len();
                    let first = Load::Tracks(Arc::new(first));
                    if all {
                        return Ok(first);
                    }
                    loads_out.lock().unwrap().insert(key.clone(), first);
                    ctx.request_repaint();
                }
                match ask(&connected, &what).await {
                    Err(_) if tries == 0 => {
                        tries += 1;
                        *client.lock().await = None;
                    }
                    other => return other,
                }
            }
        };
        let done = run.await.unwrap_or_else(|e: anyhow::Error| {
            log::warn!("spotify: {e:#}");
            Load::Failed(format!("{e:#}"))
        });
        // Which kind, not what was searched.
        log::info!("spotify load {}: {} ms", key.split([':', '/']).find(|p| !p.is_empty()).unwrap_or("?"), started.elapsed().as_millis());
        loads_out.lock().unwrap().insert(key, done);
        ctx.request_repaint();
    });
    Load::Busy
}

/// Signed in to Spotify: the account is read, and not signed out.
/// The signed-in Spotify account's name and picture, once its library has loaded.
pub(super) fn account(app: &App, ctx: &egui::Context) -> Option<(String, Option<String>)> {
    if !signed_in(app) {
        return None;
    }
    match load(app, ctx, "library", What::Library) {
        Load::Library(account) => Some((account.name.clone(), account.avatar.clone())),
        _ => None,
    }
}

pub(super) fn signed_in(app: &App) -> bool {
    !matches!(*app.transfer.account.lock().unwrap(), Account::SignedOut)
}

/// Start the player if it isn't, ask it for the sound's page, and remember what's expected.
fn ask_player(app: &mut App, sound: Sound) -> bool {
    if !signed_in(app) {
        app.toast(crate::tr!("clients-sign-in-to-play"));
        return false;
    }
    if app.spotify.player.is_none() {
        let data_dir = app.backend.data_dir().to_path_buf();
        if let Err(e) = app.spotify.start(&data_dir) {
            app.toast(format!("Spotify: {e:#}"));
            return false;
        }
    }
    let now = Instant::now();
    app.spotify.not_before = app.spotify.asked_at.filter(|at| at.elapsed().as_millis() < 1200).map(|_| now + Duration::from_millis(500));
    app.spotify.asked_at = Some(now);
    if app.spotify.not_before.is_some() {
        app.spotify.send(json!({ "pause": true }));
    }
    app.spotify.waiting = Some((json!({ "open": sound.open }), now));
    app.spotify.sound = Some(sound);
    true
}

fn fresh(app: &App, open: String, title: &str, at: Duration, follow: bool) -> Sound {
    let before = app.spotify.player.as_ref().map(|p| p.state().page["title"].as_str().unwrap_or_default().to_owned());
    Sound { open, ad: false, retried: false, restarted: false, generation: app.generation, title: title.to_owned(), before: before.unwrap_or_default(), since: Instant::now(), on: false, follow, at, hold: None, volume: -1.0, left: u64::MAX, seen: 0, ad_since: None }
}

/// Spotify's ads run 30 s at most: one still going after that is stuck (its audio is blocked).
fn ad_stuck(sound: &mut Sound) -> bool {
    sound.ad_since.get_or_insert_with(Instant::now).elapsed().as_secs() > 32
}

/// A stuck ad leaves the page on it for good, so a new player is the only way out: it plays the song.
fn restart_for_ad(app: &mut App, mut sound: Sound) {
    log::warn!("spotify: an ad got stuck; starting a new player");
    app.spotify.player = None;
    (sound.ad, sound.ad_since, sound.on) = (false, None, false);
    (sound.restarted, sound.retried, sound.since) = (true, false, Instant::now());
    sound.before.clear();
    app.buffering = true;
    if !ask_player(app, sound) {
        app.buffering = false;
    }
}

/// Tide's queue came to a Spotify song.
pub fn begin(app: &mut App, track: &crate::model::Track, at: Duration) {
    app.audio.status.mirror(false, at.as_millis() as u64, track.duration.map_or(0, |d| d as u64 * 1000));
    let Some(path) = crate::spotify_native::path(&format!("spotify:track:{}", track.id.trim_start_matches("sp:"))) else {
        app.buffering = false;
        app.toast(crate::tr!("clients-cant-ask-again"));
        return;
    };
    let sound = fresh(app, path, &track.title, at, false);
    if !ask_player(app, sound) {
        app.buffering = false;
    }
}

/// Play what Spotify has no song list for here (an album, an artist, a link).
fn follow(app: &mut App, open: String) {
    app.audio.send(crate::audio::AudioCmd::Stop);
    app.buffering = false;
    let sound = fresh(app, open, "", Duration::ZERO, true);
    if ask_player(app, sound) {
        app.toast(crate::tr!("clients-opening"));
    }
}

pub fn set_playing(app: &mut App, on: bool) {
    let status = &app.audio.status;
    status.mirror(on, status.position().as_millis() as u64, status.duration().map_or(0, |d| d.as_millis() as u64));
    if let Some(sound) = &mut app.spotify.sound {
        sound.hold = Some(Instant::now());
        app.spotify.send(if on { json!({ "play": true }) } else { json!({ "pause": true }) });
    } else if on {
        // The player was let go: ask for the song again.
        app.play_current_at(app.audio.status.position(), false);
    }
}

pub fn seek(app: &mut App, at: Duration) {
    let status = &app.audio.status;
    status.mirror(app.playing(), at.as_millis() as u64, status.duration().map_or(0, |d| d.as_millis() as u64));
    if let Some(sound) = &mut app.spotify.sound {
        sound.hold = Some(Instant::now());
        app.spotify.send(json!({ "seek": at.as_secs() }));
    }
}

/// A song's bare Spotify id, when it has one: not a local file, nor what's only followed.
pub fn bare_id(id: &str) -> Option<&str> {
    id.strip_prefix("sp:").filter(|id| id.len() == 22 && id.bytes().all(|b| b.is_ascii_alphanumeric()))
}

/// The heart, on any song. What Spotify only shows on its player is liked there.
pub fn like(app: &mut App, track: &crate::model::Track, like: bool) {
    let on = app.spotify.sound.as_ref().is_some_and(|s| s.on) && app.current().is_some_and(|t| t.id == track.id);
    let id = bare_id(&track.id);
    if id.is_none() && !on {
        app.toast(crate::tr!("clients-like-only-current"));
        return;
    }
    if like {
        app.liked.insert(track.id.clone());
    } else {
        app.liked.remove(&track.id);
    }
    match id {
        Some(id) => {
            app.spotify.told.insert(track.id.clone());
            if !like {
                for key in LIKED_KEYS {
                    prune(app, key, |t| t.uri.as_deref().is_some_and(|u| u.ends_with(id)));
                }
            }
            app.spotify.ask_change(Edit::Like(id.to_owned(), like));
        }
        None => app.spotify.send(json!({ "like": like })),
    }
}

/// The liked songs are kept for Spotify's screen and for the mix's.
const LIKED_KEYS: [&str; 2] = ["/collection/tracks", "list:liked"];

fn prune(app: &App, key: &str, gone: impl Fn(&Track) -> bool) {
    if let Some(Load::Tracks(tracks)) = app.spotify.loads.lock().unwrap().get_mut(key) {
        Arc::make_mut(tracks).retain(|t| !gone(t));
    }
}

/// Which songs have their heart filled, from the liked list kept under `key`.
fn hearts(app: &mut App, ctx: &egui::Context, key: &str) {
    if let Load::Tracks(liked) = load(app, ctx, key, What::List(Source::Liked))
        && liked.first().is_some_and(|t| !app.liked.contains(&song(t, 0).id))
    {
        app.liked.extend(liked.iter().enumerate().map(|(i, t)| song(t, i).id));
    }
}

/// What the mix's screens need of the account: its playlists for the menus, and the hearts.
pub(super) fn account_for_mix(app: &mut App, ctx: &egui::Context) {
    if !signed_in(app) { return };
    load(app, ctx, "library", What::Library);
    hearts(app, ctx, LIKED_KEYS[1]);
}

/// Send what's waiting, and take in what Spotify answered.
fn changes(app: &mut App, ctx: &egui::Context) {
    let answered: Vec<_> = std::mem::take(&mut *app.spotify.done.lock().unwrap());
    for (edit, refused) in answered {
        let ok = refused.is_none();
        if let Some(why) = refused {
            app.toast(crate::tr!("clients-refused", error = why.as_str()));
        }
        let mut drop: Vec<String> = Vec::new();
        match edit {
            Edit::Like(id, like) => {
                if !ok {
                    let id = format!("sp:{id}");
                    if like {
                        app.liked.remove(&id);
                    } else {
                        app.liked.insert(id);
                    }
                }
                if !ok || like {
                    drop.extend(LIKED_KEYS.map(str::to_owned));
                }
            }
            Edit::Add(list, _) => {
                if ok {
                    app.toast(crate::tr!("clients-added"));
                }
                drop.extend([format!("/playlist/{list}"), "library".to_owned()]);
            }
            Edit::Remove(list, _) | Edit::Move(list, ..) => {
                if !ok {
                    drop.push(format!("/playlist/{list}"));
                }
                drop.push("library".to_owned());
            }
            Edit::Create(..) => drop.push("library".to_owned()),
            Edit::Rename(list, name) => {
                if ok && let View::List(Source::Playlist(id), shown, _) = &mut app.spotify.view && *id == list {
                    *shown = name;
                }
                drop.push("library".to_owned());
            }
            Edit::Delete(list) => {
                if ok && matches!(&app.spotify.view, View::List(Source::Playlist(id), ..) if *id == list) {
                    app.spotify.view = View::Library;
                }
                drop.push("library".to_owned());
            }
        }
        app.spotify.loads.lock().unwrap().retain(|k, _| !drop.contains(k));
        if drop.iter().any(|k| k == "library") && signed_in(app) {
            load(app, ctx, "library", What::Library);
        }
    }
    for edit in std::mem::take(&mut app.spotify.asked) {
        if !signed_in(app) {
            app.toast(crate::tr!("clients-sign-in-to-play"));
            return;
        }
        let (done, client, ctx, data_dir) = (app.spotify.done.clone(), app.spotify.client.clone(), ctx.clone(), app.backend.data_dir().to_path_buf());
        app.backend.spawn(async move {
            let run = async {
                let mut tries = 0;
                loop {
                    let connected = {
                        let mut slot = client.lock().await;
                        if slot.is_none() {
                            *slot = Some(Arc::new(Client::connect(&data_dir).await?));
                        }
                        slot.clone().expect("just connected")
                    };
                    let sent = match &edit {
                        Edit::Like(id, like) => connected.like(id, *like).await,
                        Edit::Add(list, ids) => connected.add_to_playlist(list, ids).await,
                        Edit::Remove(list, uid) => connected.remove_from_playlist(list, uid).await,
                        Edit::Move(list, uid, before) => connected.move_in_playlist(list, uid, before.as_deref()).await,
                        Edit::Create(name, ids) => connected.create_playlist(name, ids).await,
                        Edit::Rename(list, name) => connected.rename_playlist(list, name).await,
                        Edit::Delete(list) => connected.delete_playlist(list).await,
                    };
                    match sent {
                        // The token runs out after an hour; nothing was changed then.
                        Err(e) if tries == 0 && format!("{e:#}").contains("401") => {
                            tries += 1;
                            *client.lock().await = None;
                        }
                        other => return other,
                    }
                }
            };
            let refused = run.await.err().map(|e: anyhow::Error| {
                log::warn!("spotify change: {e:#}");
                format!("{e:#}")
            });
            done.lock().unwrap().push((edit, refused));
            ctx.request_repaint();
        });
    }
}

/// Put what Spotify picked in Tide's queue, as the song on.
fn adopt(app: &mut App, title: &str, artist: &str, art: &str, duration_ms: u64) {
    let track = Track { name: title.to_owned(), artists: vec![artist.to_owned()], local: false, art: Some(art.to_owned()).filter(|a| !a.is_empty()), duration: Some((duration_ms / 1000) as u32).filter(|d| *d > 0), uri: None, uid: None };
    let mut track = song(&track, 0);
    track.id = format!("sp:now:{title}");
    app.queue.replace(vec![track.clone()], 0, None);
    app.generation = app.alloc_generation();
    app.audio.status.wanted_gen.store(app.generation, std::sync::atomic::Ordering::Relaxed);
    app.show_in_media(&track);
    app.request_art();
    app.refresh_lyrics(track);
}

/// Whether what the player says it has is what was asked. Its name can differ a little from
/// the list's, so after a moment any new song counts.
fn is_the_song(title: &str, sound: &Sound, waited: u64) -> bool {
    let same = title.trim().eq_ignore_ascii_case(sound.title.trim());
    same || (!title.is_empty() && title != sound.before && (sound.follow || waited >= 2))
}

/// Repeating one, it starts over before the end: at the end Spotify's page goes on to a song
/// of its own. Not in its first seconds, when the position may still be the last time's.
fn repeat_due(since: u64, position: u64, duration: u64) -> bool {
    since >= 3 && duration > 0 && position + 1000 >= duration
}

/// Where the song is, in ms: the second on show, plus the time since it changed.
fn between(seconds: u64, stamp: u64, now: u64, playing: bool) -> u64 {
    seconds * 1000 + if playing && stamp > 0 { now.saturating_sub(stamp).min(999) } else { 0 }
}

/// Where the song is, by the sounding element's clock (read at `seen`), for the lyrics to
/// land. One far from what the page shows is some other sound's: the page's then.
fn exact(element: Option<u64>, seen: u64, now: u64, playing: bool, shown: u64) -> u64 {
    element
        .map(|ms| ms + if playing { now.saturating_sub(seen).min(999) } else { 0 })
        .filter(|at| at.abs_diff(shown) < 3000)
        .unwrap_or(shown)
}

/// How loud a fading song is: up over its first `fade` ms (when `coming_in`), down over its last.
fn ramp(position: u64, duration: u64, fade: u64, coming_in: bool) -> f32 {
    if fade == 0 {
        return 1.0;
    }
    let out = duration.saturating_sub(position) as f32 / fade as f32;
    let into = if coming_in { position as f32 / fade as f32 } else { 1.0 };
    out.min(into).clamp(0.0, 1.0)
}

/// Every frame: hand over what's waiting to play, and show what the player does as Tide's.
pub fn outside(app: &mut App, ctx: &egui::Context) {
    changes(app, ctx);
    play_asked(app, ctx);
    if app.spotify.player.is_some() && !in_use(app) {
        app.spotify.stop();
    }
    let Some(player) = &app.spotify.player else { return };
    let state = player.state();
    let now = &state.page;
    // The sign-in page opens once, with its code told in a toast.
    if let Some((url, code)) = &state.login
        && app.spotify.login_url.as_ref() != Some(url)
    {
        app.spotify.login_url = Some(url.clone());
        ctx.open_url(egui::OpenUrl::new_tab(url));
        app.toast(crate::tr!("clients-spotify-code", code = code.as_str()));
    }
    if let Some((_, since)) = &app.spotify.waiting
        && !now.is_null()
        && now["signedIn"] == true
        && (now["ready"] == true || since.elapsed().as_secs() > 8)
        && app.spotify.not_before.is_none_or(|at| Instant::now() >= at)
        && let Some((command, _)) = app.spotify.waiting.take()
    {
        // The wait for its sound starts now.
        if let Some(sound) = &mut app.spotify.sound {
            sound.since = Instant::now();
        }
        app.spotify.send(command);
    }
    // The log tells what happened, without the position ticking.
    let mut brief = now.clone();
    if let Some(o) = brief.as_object_mut() {
        for key in ["position", "stamp", "ms", "now", "title", "artist", "art"] {
            o.remove(key);
        }
    }
    let brief = format!("{brief} {:?} gone={}", state.error, state.gone);
    if brief != app.spotify.logged {
        log::info!("spotify player: {brief}");
        app.spotify.logged = brief;
    }
    let text = |key: &str| now[key].as_str().unwrap_or_default().to_owned();
    let (playing, ad, title) = (now["playing"] == true, now["ad"] == true, text("title"));
    let now_ms = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64);
    let shown = between(now["position"].as_u64().unwrap_or_default(), now["stamp"].as_u64().unwrap_or_default(), now_ms, playing);
    let position = exact(now["ms"].as_u64(), now["now"].as_u64().unwrap_or(now_ms), now_ms, playing, shown);
    let duration = now["duration"].as_u64().unwrap_or_default() * 1000;
    let ours = app.current().filter(|t| crate::spotify_native::is_id(&t.id)).map(|t| t.id.clone());
    let Some(mut sound) = app.spotify.sound.take() else {
        ctx.request_repaint_after(Duration::from_secs(1));
        // With its window on show, what's pressed there is left alone.
        if playing && !ad && !app.spotify.shown {
            app.spotify.send(json!({ "pause": true }));
        }
        return;
    };
    // Tide went on to something else: not two things at once.
    if sound.generation != app.generation || (!sound.follow && ours.is_none()) {
        app.spotify.waiting = None;
        if matches!(crate::soundcloud::mode(), Mode::Ytm | Mode::Sc) {
            app.spotify.stop();
        } else {
            app.spotify.send(json!({ "pause": true }));
        }
        return;
    }
    ctx.request_repaint_after(Duration::from_millis(if sound.on { 150 } else { 60 }));
    // Spotify's license limit: asking again only extends it, so Tide stops instead of reloading.
    let trouble = now["trouble"].as_str().unwrap_or_default();
    let limited = trouble.contains("rate-limited") || trouble.contains("429");
    if state.gone || state.error.is_some() || now["signedIn"] == false || limited {
        let why = if limited {
            crate::tr!("clients-spotify-limited").to_owned()
        } else {
            state.error.clone().unwrap_or_else(|| if state.gone { crate::tr!("clients-player-closed").to_owned() } else { crate::tr!("clients-player-signed-out").to_owned() })
        };
        app.toast(format!("Spotify: {why}"));
        app.buffering = false;
        app.audio.status.mirror(false, 0, 0);
        app.spotify.stop();
        return;
    }
    // The slider's curve, as Tide's own songs have; with crossfade, in and out at the ends.
    // An ad is always left at the slider's level.
    let fade = if app.crossfade { (u64::from(app.crossfade_secs) * 1000).min(duration / 3) } else { 0 };
    let level = if ad || !app.crossfade {
        1.0
    } else if !sound.on {
        if app.spotify.faded { 0.0 } else { 1.0 }
    } else {
        ramp(position, duration, fade, app.spotify.faded)
    };
    let volume = app.audio.gain() * level;
    if app.spotify.waiting.is_none() && (volume - sound.volume).abs() > 0.001 {
        sound.volume = volume;
        app.spotify.send(json!({ "volume": volume }));
    }
    let new_song = playing && !title.is_empty() && title != sound.before;
    if !sound.on {
        if app.spotify.waiting.is_some() {
        } else if ad && ad_stuck(&mut sound) {
            restart_for_ad(app, sound);
            return;
        } else if ad {
            if !sound.ad {
                sound.ad = true;
                app.toast(crate::tr!("clients-ad"));
            }
            // A paused ad never ends.
            if !playing {
                app.spotify.send(json!({ "play": true }));
            }
            app.buffering = false;
            app.audio.status.mirror(playing, position, duration);
        } else if sound.ad && !(new_song || (playing && title.trim().eq_ignore_ascii_case(sound.title.trim()))) {
            (sound.ad, sound.ad_since, sound.since) = (false, None, Instant::now());
            app.buffering = true;
            app.spotify.send(json!({ "open": sound.open, "retry": true }));
        } else if playing && is_the_song(&title, &sound, sound.since.elapsed().as_secs()) {
            log::info!("spotify play: sounding after {} ms", sound.since.elapsed().as_millis());
            app.buffering = false;
            sound.on = true;
            sound.title = title.clone();
            if sound.follow {
                adopt(app, &title, &text("artist"), &text("art"), duration);
                sound.generation = app.generation;
            }
            if !sound.at.is_zero() {
                app.spotify.send(json!({ "seek": sound.at.as_secs() }));
            }
        } else if !sound.retried && !new_song && sound.since.elapsed().as_secs() >= 9 {
            // The page missed it: once more. Not sooner, a cold player takes its time.
            sound.retried = true;
            app.spotify.send(json!({ "open": sound.open, "retry": true }));
        } else if !sound.restarted && !new_song && sound.since.elapsed().as_secs() >= 18 {
            log::warn!("spotify: the player is stuck; starting a new one");
            app.spotify.player = None;
            (sound.restarted, sound.retried, sound.since) = (true, false, Instant::now());
            sound.before.clear();
            if !ask_player(app, sound) {
                app.buffering = false;
            }
            return;
        } else if sound.since.elapsed().as_secs() > 32 {
            app.toast(crate::tr!("clients-couldnt-play"));
            app.buffering = false;
            // The next Play starts from a new page.
            app.spotify.player = None;
            return;
        }
        app.spotify.sound = Some(sound);
        return;
    }
    let held = sound.hold.is_some_and(|at| at.elapsed().as_millis() < 2000);
    if ad && ad_stuck(&mut sound) {
        restart_for_ad(app, sound);
        return;
    }
    if ad {
        if !sound.ad {
            sound.ad = true;
            log::info!("spotify: an ad cut in at {} s", sound.seen / 1000);
            app.toast(crate::tr!("clients-ad"));
        }
        // Paused by the player itself, not by the listener.
        if !playing && !held && app.playing() {
            app.spotify.send(json!({ "play": true }));
        }
        app.audio.status.mirror(playing, position, duration);
        app.spotify.sound = Some(sound);
        return;
    }
    sound.ad = false;
    sound.ad_since = None;
    let changed = !title.is_empty() && title != sound.title;
    if !changed && !held {
        if position + 1500 < sound.seen {
            log::info!("spotify: went back from {} to {} s, media {}", sound.seen / 1000, position / 1000, now["media"]);
        }
        sound.seen = position;
    }
    if position >= fade && duration.saturating_sub(position) > fade {
        app.spotify.faded = false;
    }
    let again = playing && sound.on && app.repeats_one() && repeat_due(sound.since.elapsed().as_secs(), position, duration);
    if sound.follow && changed {
        adopt(app, &title, &text("artist"), &text("art"), duration);
        sound.generation = app.generation;
        sound.title = title.clone();
    } else if !sound.follow && (again || (!held && ((changed && sound.left < 8000) || (!playing && duration > 0 && position + 2000 >= duration)))) {
        // It ran out: Tide's queue says what follows, not Spotify's.
        app.spotify.faded = app.crossfade;
        if app.repeats_one() {
            app.play_current();
            // Still sounding: the player is told so, as a song's two titles don't always match.
            if again && let Some((command, _)) = &mut app.spotify.waiting {
                command["same"] = json!(true);
            }
        } else {
            app.next();
        }
        if app.generation == sound.generation {
            app.spotify.send(json!({ "pause": true }));
            // Faded to nothing: whatever the player does next is heard.
            app.spotify.send(json!({ "volume": app.audio.gain() }));
            app.audio.status.mirror(false, 0, duration);
            (app.resume_at, app.resume_counts) = (Some(Duration::ZERO), true);
            // The radio's songs carry on when they come.
            app.ended = true;
            app.top_up();
        }
        return;
    }
    if changed {
        sound.title = title.clone();
    }
    sound.left = if duration > 0 { duration.saturating_sub(position) } else { u64::MAX };
    if !held {
        app.audio.status.mirror(playing, position, duration);
        if let (Some(liked), Some(id)) = (now["liked"].as_bool(), app.current().map(|t| t.id.clone()).filter(|id| !app.spotify.told.contains(id))) {
            if liked {
                app.liked.insert(id);
            } else {
                app.liked.remove(&id);
            }
        }
    }
    app.spotify.sound = Some(sound);
}

fn cover(ui: &Ui, rect: Rect, url: Option<&str>, radius: f32) {
    let thumbs: Vec<Thumb> = url.into_iter().map(|url| Thumb { url: url.to_owned(), width: 300, height: 300 }).collect();
    super::widgets::paint_cover(ui, rect, &thumbs, radius, 1.0);
}

/// One line of text cut to `width`.
fn line(ui: &Ui, at: egui::Pos2, text: &str, font: egui::FontId, color: Color32, width: f32) {
    let mut job = egui::text::LayoutJob::simple_singleline(text.to_owned(), font, color);
    job.wrap = egui::text::TextWrapping::truncate_at_width(width.max(0.0));
    let galley = ui.painter().layout_job(job);
    ui.painter().galley(at, galley, color);
}

/// Spotify's own places, for the sidebar: icon, name, and whether it's the one on show.
pub fn places(app: &App) -> [(char, &'static str, bool); 5] {
    let view = &app.spotify.view;
    [
        (icon::HOUSE, crate::tr!("settings-home"), matches!(view, View::Home)),
        (icon::SEARCH, crate::tr!("clients-search"), matches!(view, View::Search(_))),
        (icon::LIBRARY, crate::tr!("clients-library"), matches!(view, View::Library)),
        (icon::HEART, crate::tr!("nav-liked-songs"), matches!(view, View::List(Source::Liked, ..))),
        (icon::MIC_VOCAL, crate::tr!("clients-artists"), matches!(view, View::Artists)),
    ]
}

/// Show the `i`th of [`places`].
pub fn open_place(app: &mut App, i: usize) {
    if i < 2 {
        app.spotify.go_home();
    }
    app.spotify.view = match i {
        0 => View::Home,
        1 => {
            app.spotify.focus_search = true;
            View::Search(String::new())
        }
        2 => View::Library,
        3 => View::List(Source::Liked, crate::tr!("nav-liked-songs").to_owned(), None),
        _ => View::Artists,
    };
}

/// Whether the player (some 800 MB of WebView2) is still of use.
fn in_use(app: &App) -> bool {
    let theirs = |t: &crate::model::Track| t.id.starts_with("sp:");
    let s = &app.spotify;
    needed(
        s.sound.is_some() || s.waiting.is_some() || s.shown || app.current().is_some_and(theirs),
        crate::soundcloud::mode(),
        app.queue.entries.iter().any(|e| theirs(&e.track)),
        app.tidemix.shows_spotify(),
    )
}

/// `busy`: its song is the one Tide is on, or its window is up. The mix also keeps it while
/// its queue holds one of Spotify's songs, or shows Spotify's screen.
fn needed(busy: bool, mode: crate::soundcloud::Mode, queued: bool, on_screen: bool) -> bool {
    use crate::soundcloud::Mode;
    busy || mode == Mode::Spotify || mode == Mode::All && (queued || on_screen)
}

/// Under which a list is asked for whole, to be played: never only its first songs.
const WHOLE: &str = "whole:";

/// Play what a playlist's menu asked for, once all its songs are here.
fn play_asked(app: &mut App, ctx: &egui::Context) {
    let Some((source, shuffle)) = app.spotify.to_play.clone() else { return };
    if !signed_in(app) {
        app.spotify.to_play = None;
        return;
    }
    let key = match &source {
        Source::Playlist(id) => format!("{WHOLE}{id}"),
        Source::Liked => format!("{WHOLE}liked"),
        Source::Artist(id) => format!("{WHOLE}artist:{id}"),
    };
    let found = load(app, ctx, &key, What::List(source));
    if matches!(found, Load::Busy) {
        return;
    }
    app.spotify.to_play = None;
    // Asked afresh next time.
    app.spotify.loads.lock().unwrap().remove(&key);
    match found {
        Load::Tracks(tracks) if !tracks.is_empty() => {
            let songs: Vec<_> = tracks.iter().enumerate().map(|(i, t)| song(t, i)).collect();
            if shuffle {
                app.play_shuffled(songs, None);
            } else {
                app.play_list(songs, 0);
            }
        }
        Load::Failed(e) => app.toast(e),
        _ => {}
    }
}

/// Whether a card of Spotify's has the menu a playlist has.
pub(super) fn has_menu(id: &str) -> bool {
    id.starts_with("sp:spotify:playlist:") || id == "sp:spotify:collection"
}

/// What a playlist's menu (or its card) asked for.
fn list_act(app: &mut App, source: Source, name: &str, art: Option<String>, act: Action) {
    match act {
        Action::Open(_) => {
            app.spotify.view = View::List(source, name.to_owned(), art);
            app.actions.push(Action::Go(Page::Home));
        }
        Action::PlayCollection(_, shuffle) => {
            app.toast(crate::tr!("status-starting-playback"));
            app.spotify.to_play = Some((source, shuffle));
        }
        act => app.actions.push(act),
    }
}

/// The sidebar's list of your playlists.
pub fn playlists(app: &mut App, ui: &mut Ui) {
    let found = app.spotify.loads.lock().unwrap().get("library").cloned();
    let Some(Load::Library(account)) = found else { return };
    egui::ScrollArea::vertical().id_salt("spotify-sidebar").auto_shrink(false).min_scrolled_height(0.0).show(ui, |ui| {
        let mut entries: Vec<_> = account.library.iter().filter(|e| matches!(e.source, Source::Playlist(_))).collect();
        entries.sort_by_key(|e| match &e.source {
            Source::Playlist(id) => app.pinned.iter().position(|p| p.strip_prefix(OWN_CARD) == Some(id)).unwrap_or(usize::MAX),
            _ => usize::MAX,
        });
        ui.label(egui::RichText::new("PLAYLISTS").font(theme::semibold(11.5)).color(theme::text_faint()));
        for entry in entries {
            let (r, resp) = ui.allocate_exact_size(vec2(ui.available_width(), 40.0), Sense::click());
            let resp = super::widgets::named(resp, &entry.name).on_hover_cursor(egui::CursorIcon::PointingHand);
            if !ui.is_rect_visible(r) {
                continue;
            }
            if resp.hovered() || resp.has_focus() {
                ui.painter().rect_filled(r, 8.0, theme::glass(0.08));
            }
            let art = Rect::from_min_size(pos2(r.left() + 6.0, r.center().y - 15.0), Vec2::splat(30.0));
            cover(ui, art, entry.art.as_deref(), 5.0);
            if let Source::Playlist(id) = &entry.source {
                let card = card_of(&format!("spotify:playlist:{id}"), &entry.name, "", entry.art.as_deref());
                let pinned = app.pinned.iter().any(|p| p.strip_prefix(OWN_CARD) == Some(id));
                let mut acts = Vec::new();
                resp.context_menu(|ui| super::widgets::card_menu_contents(ui, &card, false, Some(pinned), &mut acts));
                for act in acts {
                    list_act(app, entry.source.clone(), &entry.name, entry.art.clone(), act);
                }
            }
            line(ui, pos2(art.right() + 10.0, r.center().y - 8.0), &entry.name, theme::regular(13.5), theme::text_dim(), r.right() - art.right() - 16.0);
            if resp.clicked() {
                app.spotify.view = View::List(entry.source.clone(), entry.name.clone(), entry.art.clone());
                app.actions.push(Action::Go(Page::Home));
            }
        }
    });
}

/// A Spotify song as one of Tide's, to draw it with Tide's row.
pub(super) fn song(t: &Track, i: usize) -> crate::model::Track {
    let id = t.uri.as_deref().and_then(|u| u.rsplit(':').next()).map_or_else(|| format!("sp:local{i}"), |id| format!("sp:{id}"));
    crate::model::Track {
        id,
        title: t.name.clone(),
        artists: t.artists.iter().map(|name| crate::model::Link { name: name.clone(), id: None }).collect(),
        album: None,
        duration: t.duration,
        thumbs: t.art.iter().map(|url| Thumb { url: url.clone(), width: 300, height: 300 }).collect(),
        track_nr: None,
        plays: None,
        music_video: false,
        video: false,
        explicit: false,
        stands_for: None,
    }
}

/// Tide's rows for `tracks`. The one clicked, by its place in the list.
fn song_rows(app: &mut App, ui: &mut Ui, tracks: &[Track], own: Option<&str>) -> Option<usize> {
    let accent = app.accent_color();
    let on = app.current().map(|t| t.id.clone());
    let playing = app.playing();
    let time = ui.input(|i| i.time);
    let mut clicked = None;
    let mut acts = Vec::new();
    ui.data_mut(|d| d.insert_temp(movable_id(), own.is_some()));
    super::widgets::visible_rows(ui, tracks.len(), |ui, i| {
        let t = song(&tracks[i], i);
        let current = on.as_deref() == Some(t.id.as_str());
        let opts = super::widgets::RowOpts {
            number: None,
            show_album: false,
            plays_col: false,
            current,
            playing: current && playing,
            accent,
            time,
            liked: app.liked.contains(&t.id),
            added: None,
            pick: false,
            selected: None,
            remove: (own.is_some() && tracks[i].uid.is_some()).then_some(i),
            queue_remove: None,
        };
        if super::widgets::track_row(ui, &t, &opts, &mut acts).clicked() {
            clicked = Some(i);
        }
    });
    ui.data_mut(|d| d.insert_temp(movable_id(), false));
    for act in acts {
        match (act, own) {
            (Action::RemoveFromPlaylist(at), Some(list)) => {
                if let Some(uid) = at.first().and_then(|&i| tracks[i].uid.clone()) {
                    prune(app, &format!("/playlist/{list}"), |t| t.uid.as_deref() == Some(&uid));
                    app.spotify.ask_change(Edit::Remove(list.to_owned(), uid));
                }
            }
            (Action::MoveInList(i, up), Some(list)) => reorder(app, list, i, up),
            (act, _) => app.actions.push(act),
        }
    }
    clicked
}

/// Set while the rows drawn can be moved up and down.
pub fn movable_id() -> egui::Id {
    egui::Id::unique("spotify-movable")
}

/// The `i`th of a playlist one place up or down.
fn reorder(app: &mut App, list: &str, i: usize, up: bool) {
    let key = format!("/playlist/{list}");
    let change = {
        let mut loads = app.spotify.loads.lock().unwrap();
        let Some(Load::Tracks(tracks)) = loads.get_mut(&key) else { return };
        let to = if up { i.checked_sub(1) } else { Some(i + 1).filter(|&to| to < tracks.len()) };
        let Some(to) = to else { return };
        // Spotify says where by the song it goes before.
        let before = tracks.get(if up { to } else { i + 2 }).and_then(|t| t.uid.clone());
        let Some(uid) = tracks[i].uid.clone() else { return };
        Arc::make_mut(tracks).swap(i, to);
        Edit::Move(list.to_owned(), uid, before)
    };
    app.spotify.ask_change(change);
}

/// The `i`th of a list was clicked: the list becomes Tide's queue.
fn pick(app: &mut App, tracks: &[Track], i: usize) {
    let songs: Vec<_> = tracks.iter().enumerate().map(|(i, t)| song(t, i)).collect();
    app.play_list(songs, i);
}

/// Tide's card for something of Spotify's.
pub(super) fn card_of(uri: &str, name: &str, by: &str, art: Option<&str>) -> crate::model::Card {
    crate::model::Card {
        title: name.to_owned(),
        subtitle: by.to_owned(),
        thumbs: art.into_iter().map(|url| Thumb { url: url.to_owned(), width: 300, height: 300 }).collect(),
        target: Target::Playlist(format!("sp:{uri}")),
        round: uri.starts_with("spotify:artist:"),
        links: Vec::new(),
        album: None,
    }
}

/// Draw one and act on it: a click opens a list (or plays what has none), its button plays.
pub(super) fn show_card(app: &mut App, ui: &mut Ui, card: &crate::model::Card) {
    let mut acts = Vec::new();
    let Target::Playlist(id) = &card.target else { return };
    let uri = id.trim_start_matches("sp:").to_owned();
    // Pinning shows in the sidebar, which lists your library.
    let pin = (has_menu(id) && app.spotify.in_library(&uri)).then(|| app.pinned.contains(id));
    super::widgets::card(ui, card, CARD, false, pin, &mut acts);
    let art = card.thumbs.first().map(|t| t.url.clone());
    let source = match uri.strip_prefix("spotify:playlist:") {
        Some(list) => Some(Source::Playlist(list.to_owned())),
        None => uri.contains(":collection").then_some(Source::Liked),
    };
    for act in acts {
        match (&source, act) {
            (Some(source), act) => list_act(app, source.clone(), &card.title, art.clone(), act),
            // An album or an artist: the web player plays it.
            (None, Action::Open(_) | Action::PlayCollection(..)) => {
                if let Some(open) = crate::spotify_native::path(&uri) {
                    follow(app, open);
                }
            }
            (None, act) => app.actions.push(act),
        }
    }
}

pub(super) const CARD: f32 = 180.0;

/// The page's name and the search box, sized as Tide's own.
fn header(app: &mut App, ui: &mut Ui) {
    let title = match &app.spotify.view {
        View::Home => crate::tr!("settings-home"),
        View::Library => crate::tr!("clients-library"),
        View::Artists => crate::tr!("clients-artists"),
        View::Search(_) => crate::tr!("clients-search"),
        View::List(..) => crate::tr!("clients-playlist"),
    };
    let (height, radius, alpha) = {
        let look = &app.look().app;
        (look.search_look.height.max(30.0), look.search_radius, look.search_alpha)
    };
    ui.horizontal(|ui| {
        ui.label(egui::RichText::new(title).font(theme::bold(28.0)).color(theme::text()));
        ui.add_space(16.0);
        let width = (ui.available_width() - 60.0).clamp(160.0, 560.0);
        let (rect, field) = ui.allocate_exact_size(vec2(width, height), Sense::click());
        ui.painter().rect_filled(rect, radius.min(height / 2.0), theme::glass(alpha));
        super::widgets::icon_at(ui, pos2(rect.left() + 22.0, rect.center().y), icon::SEARCH, 17.0, theme::text_dim());
        let inner = Rect::from_min_max(pos2(rect.left() + 42.0, rect.top() + 4.0), pos2(rect.right() - 16.0, rect.bottom() - 4.0));
        let mut child = ui.new_child(egui::UiBuilder::new().max_rect(inner).layout(Layout::left_to_right(Align::Center)));
        let typed = child.add(egui::TextEdit::singleline(&mut app.spotify.search).hint_text(crate::tr!("clients-search-spotify")).frame(egui::Frame::NONE).desired_width(inner.width()));
        if field.clicked() || std::mem::take(&mut app.spotify.focus_search) {
            typed.request_focus();
        }
        if typed.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
            let term = app.spotify.search.trim().to_owned();
            match crate::spotify_native::path(&term) {
                Some(open) => follow(app, open),
                None if term.is_empty() => app.spotify.view = View::Home,
                None => app.spotify.view = View::Search(term),
            }
        }
        if pill(ui, crate::tr!("clients-refresh"), None, false).clicked() {
            app.spotify.loads.lock().unwrap().clear();
        }
    });
    ui.add_space(14.0);
}

pub fn page(app: &mut App, ui: &mut Ui) {
    let started = Instant::now();
    draw(app, ui);
    // What makes the screen feel slow shows in the log.
    if started.elapsed().as_millis() > 40 {
        log::info!("spotify page took {} ms to draw", started.elapsed().as_millis());
    }
}

fn draw(app: &mut App, ui: &mut Ui) {
    // A load that failed before the sign-in (or for the last account) is asked again.
    let generation = app.transfer.account_generation();
    if app.spotify.account_gen != generation {
        app.spotify.account_gen = generation;
        app.spotify.loads.lock().unwrap().clear();
    }
    if !signed_in(app) {
        // Signed out: nothing of the last account stays, its player included.
        if app.spotify.player.is_some() || !app.spotify.loads.lock().unwrap().is_empty() {
            app.spotify = Default::default();
        }
        ui.add_space(60.0);
        ui.vertical_centered(|ui| {
            let (r, _) = ui.allocate_exact_size(Vec2::splat(72.0), Sense::hover());
            super::selector::badge(ui.painter(), r.center(), 34.0, Mode::Spotify);
            ui.add_space(14.0);
            ui.label(egui::RichText::new(crate::tr!("clients-yours")).font(theme::bold(26.0)).color(theme::text()));
            ui.label(egui::RichText::new(crate::tr!("clients-sign-in-pitch")).color(theme::text_dim()));
            ui.add_space(16.0);
            if pill(ui, crate::tr!("transfer-sign-in-spotify"), None, true).clicked() {
                app.start_spotify_sign_in(ui.ctx());
            }
        });
        return;
    }
    let library = load(app, ui.ctx(), "library", What::Library);
    // Started on arriving, so the first Play doesn't wait for it.
    if app.spotify.player.is_none() && !app.spotify.cold {
        let data_dir = app.backend.data_dir().to_path_buf();
        if let Err(e) = app.spotify.start(&data_dir) {
            log::warn!("spotify player: {e:#}");
            app.spotify.cold = true;
        }
    }
    hearts(app, ui.ctx(), LIKED_KEYS[0]);
    header(app, ui);
    app.spotify.history.seen(&app.spotify.view);
    match app.spotify.view.clone() {
        View::Home => match load(app, ui.ctx(), "home", What::Home) {
            Load::Home(shelves) => home(app, ui, &shelves),
            Load::Failed(e) => {
                failed(ui, &crate::tr!("clients-home-failed", error = e.as_str()));
                ui.add_space(14.0);
                library_grid(app, ui, library, false);
            }
            _ => waiting(ui),
        },
        View::Library => library_grid(app, ui, library, false),
        View::Artists => library_grid(app, ui, library, true),
        View::List(source, name, art) => {
            let key = page_of(&source);
            ui.horizontal(|ui| {
                let (r, _) = ui.allocate_exact_size(Vec2::splat(CARD), Sense::hover());
                cover(ui, r, art.as_deref(), theme::card_radius());
                ui.add_space(18.0);
                ui.vertical(|ui| {
                    ui.add_space(40.0);
                    super::pages::page_title(ui, &name);
                    ui.add_space(12.0);
                    if pill(ui, crate::tr!("ui-play"), Some(icon::PLAY), true).clicked() {
                        let songs = match app.spotify.loads.lock().unwrap().get(&key) {
                            Some(Load::Tracks(tracks)) => Some(tracks.clone()),
                            _ => None,
                        };
                        match songs {
                            Some(tracks) if !tracks.is_empty() => pick(app, &tracks, 0),
                            _ => follow(app, key.clone()),
                        }
                    }
                    if let Source::Playlist(id) = &source
                        && app.spotify.owns(id)
                    {
                        ui.add_space(8.0);
                        ui.horizontal(|ui| {
                            if pill(ui, crate::tr!("clients-rename"), None, false).clicked() {
                                app.actions.push(Action::NamePlaylist(Naming::RenameSpotify(id.clone()), name.clone()));
                            }
                            let sure = app.spotify.sure.as_ref() == Some(id);
                            let label = if sure { crate::tr!("clients-delete-sure") } else { crate::tr!("clients-delete") };
                            if pill(ui, label, Some(icon::TRASH_2), false).clicked() {
                                if sure {
                                    app.spotify.ask_change(Edit::Delete(id.clone()));
                                }
                                app.spotify.sure = (!sure).then(|| id.clone());
                            }
                        });
                    }
                });
            });
            ui.add_space(14.0);
            let own = match &source {
                Source::Playlist(id) if app.spotify.owns(id) => Some(id.clone()),
                _ => None,
            };
            match load(app, ui.ctx(), &key, What::List(source)) {
                Load::Tracks(tracks) => {
                    if let Some(i) = song_rows(app, ui, &tracks, own.as_deref()) {
                        pick(app, &tracks, i);
                    }
                }
                Load::Failed(e) => failed(ui, &e),
                _ => waiting(ui),
            }
        }
        View::Search(term) if term.is_empty() => failed(ui, crate::tr!("clients-type-to-search")),
        View::Search(term) => match load(app, ui.ctx(), &format!("q:{term}"), What::Search(term.clone())) {
            Load::Found(found) => results(app, ui, &found),
            Load::Failed(e) => failed(ui, &e),
            _ => waiting(ui),
        },
    }
}

/// Search's answer, by kind as Tide's own search.
fn results(app: &mut App, ui: &mut Ui, found: &Found) {
    let kinds = [crate::tr!("clients-all"), crate::tr!("clients-songs"), crate::tr!("clients-artists"), crate::tr!("clients-albums"), crate::tr!("clients-playlist")];
    ui.horizontal(|ui| {
        for (i, kind) in kinds.into_iter().enumerate() {
            if pill(ui, kind, None, app.spotify.filter == i).clicked() {
                app.spotify.filter = i;
            }
        }
    });
    ui.add_space(14.0);
    let all = app.spotify.filter == 0;
    let heading = |ui: &mut Ui, text: &str| {
        ui.add_space(10.0);
        ui.label(egui::RichText::new(text).font(theme::bold(20.0)).color(theme::text()));
        ui.add_space(8.0);
    };
    let mut shown = false;
    if all || app.spotify.filter == 1 {
        let songs = if all { &found.tracks[..found.tracks.len().min(5)] } else { &found.tracks[..] };
        if !songs.is_empty() {
            shown = true;
            if all {
                heading(ui, kinds[1]);
            }
            if let Some(i) = song_rows(app, ui, songs, None) {
                pick(app, &found.tracks, i);
            }
        }
    }
    for (kind, cards) in [(2, &found.artists), (3, &found.albums), (4, &found.playlists)] {
        if (!all && app.spotify.filter != kind) || cards.is_empty() {
            continue;
        }
        shown = true;
        if all {
            heading(ui, kinds[kind]);
        }
        // Everything shows one row of each.
        let fits = ((ui.available_width() + 18.0) / (CARD + 18.0)).floor().max(1.0) as usize;
        card_grid(app, ui, &cards[..if all { cards.len().min(fits) } else { cards.len() }]);
    }
    if !shown {
        failed(ui, crate::tr!("clients-no-results"));
    }
}

fn card_grid(app: &mut App, ui: &mut Ui, cards: &[Card]) {
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = vec2(18.0, 18.0);
        for c in cards {
            show_card(app, ui, &card_of(&c.uri, &c.name, &c.by, c.art.as_deref()));
        }
    });
}

fn library_grid(app: &mut App, ui: &mut Ui, library: Load, artists: bool) {
    match library {
        Load::Library(account) => {
            if !artists && pill(ui, crate::tr!("clients-new-playlist"), Some(icon::LIST_PLUS), false).clicked() {
                app.actions.push(Action::NamePlaylist(Naming::NewSpotify(Vec::new()), String::new()));
            }
            ui.add_space(14.0);
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = vec2(18.0, 18.0);
                for entry in account.library.iter().filter(|e| matches!(e.source, Source::Artist(_)) == artists) {
                    let uri = match &entry.source {
                        Source::Liked => "spotify:collection".to_owned(),
                        Source::Playlist(id) => format!("spotify:playlist:{id}"),
                        Source::Artist(id) => format!("spotify:artist:{id}"),
                    };
                    let by = entry.count.map_or_else(|| entry.owner.clone(), |c| crate::tr!("clients-song-count", count = c).to_string());
                    show_card(app, ui, &card_of(&uri, &entry.name, &by, entry.art.as_deref()));
                }
            });
        }
        Load::Failed(e) => failed(ui, &e),
        _ => waiting(ui),
    }
}

/// Home's rows, as Tide's shelves.
fn home(app: &mut App, ui: &mut Ui, shelves: &[Shelf]) {
    for (i, shelf) in shelves.iter().enumerate() {
        let id = format!("spotify-{i}");
        let arrows = super::widgets::shelf_arrows(ui, &id, false);
        let (left, right) = super::widgets::shelf_header(ui, &shelf.title, None, None, Some(arrows));
        super::widgets::h_scroll(ui, &id, right as i32 - left as i32, shelf.cards.len(), CARD, 18.0, |ui| {
            ui.spacing_mut().item_spacing.x = 18.0;
            for card in &shelf.cards {
                show_card(app, ui, &card_of(&card.uri, &card.name, &card.by, card.art.as_deref()));
            }
        });
    }
}

pub(super) fn waiting(ui: &mut Ui) {
    ui.add_space(24.0);
    ui.horizontal(|ui| {
        ui.spinner();
        ui.label(egui::RichText::new(crate::tr!("clients-loading", client = "Spotify")).color(theme::text_dim()));
    });
}

pub(super) fn failed(ui: &mut Ui, why: &str) {
    ui.add_space(18.0);
    ui.label(egui::RichText::new(why).color(theme::text_dim()));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repeats_just_before_the_end() {
        assert!(super::repeat_due(200, 232_100, 233_000));
        assert!(!super::repeat_due(200, 230_000, 233_000));
        // Just asked again: the old position is still on show.
        assert!(!super::repeat_due(0, 232_100, 233_000));
        assert!(!super::repeat_due(200, 0, 0));
    }

    #[test]
    fn the_position_runs_between_the_seconds_on_show() {
        assert_eq!(between(10, 5000, 5400, true), 10_400);
        assert_eq!(between(10, 5000, 9000, true), 10_999);
        assert_eq!(between(10, 5000, 5400, false), 10_000);
        assert_eq!(between(10, 0, 5400, true), 10_000);
    }

    #[test]
    fn a_crossfade_fades_the_ends_only() {
        assert_eq!(ramp(0, 100_000, 5000, true), 0.0);
        assert_eq!(ramp(0, 100_000, 5000, false), 1.0);
        assert_eq!(ramp(50_000, 100_000, 5000, true), 1.0);
        assert_eq!(ramp(97_500, 100_000, 5000, false), 0.5);
        assert_eq!(ramp(0, 0, 0, true), 1.0);
    }

    #[test]
    fn the_elements_clock_wins_unless_its_another_sounds() {
        assert_eq!(exact(Some(10_750), 5000, 5100, true, 10_100), 10_850);
        assert_eq!(exact(Some(10_750), 5000, 9000, false, 10_100), 10_750);
        assert_eq!(exact(Some(200), 5000, 5000, true, 90_000), 90_000);
        assert_eq!(exact(None, 0, 0, true, 7000), 7000);
    }

    #[test]
    fn the_player_goes_once_spotify_is_out_of_use() {
        use crate::soundcloud::Mode;
        for mode in [Mode::Ytm, Mode::Sc] {
            assert!(!needed(false, mode, true, true), "left behind by the other client");
            assert!(needed(true, mode, false, false), "still playing under it");
        }
        assert!(needed(false, Mode::Spotify, false, false));
        assert!(!needed(false, Mode::All, false, false));
        assert!(needed(false, Mode::All, true, false) && needed(false, Mode::All, false, true));
    }

    #[test]
    fn the_song_before_is_not_taken_for_the_one_asked() {
        let mut sound = Sound { open: String::new(), ad: false, retried: false, restarted: false, generation: 1, title: "Nueva".to_owned(), before: "Vieja".to_owned(), since: Instant::now(), on: false, follow: false, at: Duration::ZERO, hold: None, volume: 0.0, left: u64::MAX, seen: 0, ad_since: None };
        assert!(!is_the_song("Vieja", &sound, 0) && !is_the_song("Vieja", &sound, 9) && !is_the_song("", &sound, 9));
        assert!(is_the_song("nueva ", &sound, 0));
        assert!(!is_the_song("Otra", &sound, 1) && is_the_song("Otra", &sound, 6));
        sound.follow = true;
        assert!(is_the_song("Otra", &sound, 1));
    }
}
