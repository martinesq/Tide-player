//! Spotify's sound without a webview (`tide-rust --spotify-native <data folder>`): Tide's
//! engine (`crates/tide-player`) in a child process of its own. The rest of Tide talks to it
//! as it always did: commands on its stdin, and what it's doing on its stdout, a JSON object per
//! line. The sign-in is Spotify's device page, opened in the listener's browser: no webview.

use std::io::BufRead;
use std::path::PathBuf;
use std::time::Duration;

use anyhow::Context;
use tide_core::catalog::{self, Track};
use tide_core::{ApiClient, AuthSession, Pathfinder, SpClient, login};
use tide_player::{Player, PlayerState};
use serde_json::{Value, json};

pub const FLAG: &str = "--spotify-native";

/// The cover the player sends: 640 px, the size Spotify lists in its responses. The largest it
/// has (2000 px, `best_url`) costs memory and GPU for a cover shown at a few hundred.
const COVER: u32 = 640;

fn say(v: &Value) {
    println!("{v}");
}

/// `https://open.spotify.com/{track,album,playlist,artist}/<id>` (or a `spotify:` URI) as the
/// app's own path for it: `/track/<id>`.
pub fn path(link: &str) -> Option<String> {
    let link = link.trim();
    let (kind, id) = match link.strip_prefix("spotify:") {
        Some(uri) => uri.split_once(':')?,
        None => {
            let rest = link.strip_prefix("https://open.spotify.com/")?;
            let rest = rest.split(['?', '#']).next()?;
            let mut parts = rest.split('/').filter(|p| !p.is_empty() && !p.starts_with("intl-"));
            (parts.next()?, parts.next()?)
        }
    };
    let id_ok = id.len() == 22 && id.bytes().all(|b| b.is_ascii_alphanumeric());
    (matches!(kind, "track" | "album" | "playlist" | "artist") && id_ok).then(|| format!("/{kind}/{id}"))
}

/// A queue's song that Spotify sounds: `sp:<track id>`.
pub fn is_id(id: &str) -> bool {
    id.starts_with("sp:")
}

pub fn child_main(data_dir: PathBuf) {
    // The sign-in and the caches of the engine go in Tide's data folder.
    tide_core::user_data::set_data_dir(data_dir.clone());
    // Spotify's license limit: no track is loaded before it starts (see `tide_player::set_prefetch`).
    tide_player::set_prefetch(false);
    let run = tokio::runtime::Runtime::new().map_err(anyhow::Error::from).and_then(|rt| rt.block_on(run()));
    if let Err(e) = run {
        let why = format!("{e:#}");
        say(&json!({ "error": why }));
    }
}

/// The saved sign-in; without one, Spotify's device page with the code filled in, for Tide to open.
async fn sign_in() -> anyhow::Result<AuthSession> {
    if let Ok(session) = AuthSession::from_default().await {
        return Ok(session);
    }
    login::await_device_login(login::DEFAULT_SCOPES, |code, _| {
        say(&json!({ "login": { "url": code.verification_uri_complete, "code": code.user_code } }));
    })
    .await
    .context("couldn't sign in to Spotify")?;
    AuthSession::from_default().await.context("couldn't sign in to Spotify")
}

async fn run() -> anyhow::Result<()> {
    let (tell, mut told) = tokio::sync::mpsc::unbounded_channel::<Value>();
    std::thread::spawn(move || {
        for line in std::io::stdin().lock().lines().map_while(Result::ok) {
            if let Ok(command) = serde_json::from_str(&line) {
                let _ = tell.send(command);
            }
        }
        // Tide closed, even with the sign-in still waiting in the browser.
        std::process::exit(0);
    });
    let session = sign_in().await?;
    let api = ApiClient::from_session(&session);
    let (pf, sp) = (Pathfinder::new(api.clone()), SpClient::new(api.clone()));
    let player = Player::spawn(session);
    let mut tick = tokio::time::interval(Duration::from_millis(100));
    // The app's path for what was asked last: a song asked again while it plays is not restarted.
    let mut asked = String::new();
    // The song asked for, until the player has it loaded; a play meanwhile waits for it.
    // Toggling the pause on a song still loading left it paused, so Tide waited for ever.
    let mut awaiting: Option<String> = None;
    let mut want_play = false;
    loop {
        tokio::select! {
            _ = tick.tick() => {}
            Some(c) = told.recv() => {
                if let Some(v) = c["volume"].as_f64() {
                    player.set_volume(v as f32);
                }
                if let Some(path) = c["open"].as_str() {
                    // Asked again because nothing sounded: not if it does by now.
                    let state = player.snapshot();
                    if !(c["retry"] == true && asked == path && state.playing && !state.paused) {
                        asked = path.to_owned();
                        match songs(&pf, &sp, &api, path).await {
                            Ok((_, _, tracks)) if path.starts_with("/track/") => match tracks.into_iter().next() {
                                Some(track) => {
                                    (awaiting, want_play) = (Some(track.uri.clone()), false);
                                    player.play_track(track);
                                }
                                None => say(&json!({ "error": "no such song" })),
                            },
                            Ok((label, uri, tracks)) => {
                                (awaiting, want_play) = (tracks.first().map(|t| t.uri.clone()), false);
                                player.play_context(label, uri, tracks, 0);
                            }
                            Err(e) => say(&json!({ "error": format!("{e:#}") })),
                        }
                    }
                }
                let state = player.snapshot();
                if c["pause"] == true {
                    if awaiting.is_some() {
                        want_play = false;
                    } else if state.playing && !state.paused {
                        player.toggle_pause();
                    }
                }
                if c["play"] == true {
                    if awaiting.is_some() {
                        want_play = true;
                    } else if !state.playing || state.paused {
                        player.toggle_pause();
                    }
                }
                if let Some(at) = c["seek"].as_f64() {
                    player.seek_ms((at.max(0.0) * 1000.0) as u64);
                }
            }
        }
        let state = player.snapshot();
        if let Some(uri) = awaiting.clone() {
            if !state.audio_loading && state.now_playing.as_ref().is_some_and(|t| t.uri == uri) {
                awaiting = None;
                if std::mem::take(&mut want_play) && (!state.playing || state.paused) {
                    player.toggle_pause();
                }
            }
        }
        let ms = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64);
        say(&page(&player.snapshot(), &asked, ms));
    }
}

/// The song at `path`, or the ones of the album, playlist or artist there: (label, URI, songs).
async fn songs(pf: &Pathfinder, sp: &SpClient, api: &ApiClient, path: &str) -> anyhow::Result<(String, String, Vec<Track>)> {
    let uri = uri_of(path).context("not a Spotify address")?;
    Ok(match uri.split(':').nth(1) {
        Some("track") => {
            let track = catalog::load_track(pf, &uri).await?;
            (track.title.clone(), uri, vec![track])
        }
        Some("album") => {
            let album = catalog::load_album(pf, &uri).await?;
            (album.title, uri, album.tracks)
        }
        Some("playlist") => {
            let list = catalog::load_playlist(sp, api, &uri).await?;
            (list.title, uri, list.tracks)
        }
        Some("artist") => {
            let artist = catalog::load_artist(pf, &uri).await?;
            (artist.name, uri, artist.top_tracks)
        }
        _ => anyhow::bail!("not a Spotify address"),
    })
}

/// `/track/<id>`, as [`path`] gives it, to Spotify's own name for it.
fn uri_of(path: &str) -> Option<String> {
    let (kind, id) = path.strip_prefix('/')?.split_once('/')?;
    Some(format!("spotify:{kind}:{id}"))
}

/// What the Spotify screen reads: the song, its position and whether it plays.
fn page(state: &PlayerState, path: &str, now: u64) -> Value {
    let track = state.now_playing.as_ref();
    let ms = state.position_ms;
    json!({ "boot": true, "page": {
        "signedIn": true, "ready": true, "ad": false, "liked": null, "note": "", "media": 1,
        "at": path, "title": track.map_or("", |t| t.title.as_str()), "artist": track.map_or("", |t| t.artist_names.as_str()),
        "art": track.and_then(|t| t.art.pick(COVER)).unwrap_or_default(),
        "position": ms / 1000, "stamp": now.saturating_sub(ms % 1000), "ms": ms, "now": now,
        "duration": state.duration_ms / 1000, "playing": state.playing && !state.paused, "trouble": state.error.clone().unwrap_or_default(),
    } })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_address_is_named_as_spotify_does() {
        assert_eq!(uri_of("/track/6UwmwaI4r2vydvOxzqTJc3").as_deref(), Some("spotify:track:6UwmwaI4r2vydvOxzqTJc3"));
        assert_eq!(uri_of("track"), None);
    }

    #[test]
    fn only_spotify_links_are_opened() {
        let id = "37i9dQZF1DXcBWIGoYBM5M";
        assert_eq!(path(&format!("https://open.spotify.com/intl-es/playlist/{id}?si=x")), Some(format!("/playlist/{id}")));
        assert_eq!(path(&format!("spotify:track:{id}")), Some(format!("/track/{id}")));
        for bad in ["https://evil.com/track/37i9dQZF1DXcBWIGoYBM5M", "https://open.spotify.com/track/../x", "https://open.spotify.com/user/abc", ""] {
            assert_eq!(path(bad), None, "{bad}");
        }
    }

    #[test]
    fn the_page_tells_the_song_and_its_position() {
        let state = PlayerState { position_ms: 61_500, duration_ms: 192_238, playing: true, ..Default::default() };
        let shown = page(&state, "/track/x", 1_000_000)["page"].clone();
        assert_eq!((shown["ms"].as_u64(), shown["position"].as_u64(), shown["stamp"].as_u64()), (Some(61_500), Some(61), Some(999_500)));
        assert_eq!((shown["duration"].as_u64(), shown["playing"].as_bool()), (Some(192), Some(true)));
        let paused = PlayerState { playing: true, paused: true, ..Default::default() };
        assert_eq!(page(&paused, "", 0)["page"]["playing"], json!(false));
    }
}
