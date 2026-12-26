//! Spotify Canvas: the short looping video a song has in Spotify's own player, for the
//! songs Apple Music has no animated cover for. A port of Tide's
//! `electron/integrations/spotify.js`; the sign-in is the transfer's (the same `sp_dc`).

use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Result, bail};
use serde_json::{Value, json};

use super::Client;
use crate::canvas::{same_artists, same_title, split_artists};
use crate::model::Track;

/// The web player's `searchTracks` persisted query.
const SEARCH_HASH: &str = "bc1ca2fcd0ba1013a0fc88e6cc4f190af501851e3dafd3e1ef85840297694428";
/// The canvas service answers Spotify's own apps.
const APP_UA: &str = "Spotify/9.0.34.593 iOS/18.4 (iPhone15,3)";
/// Access tokens last an hour.
const CLIENT_FOR: Duration = Duration::from_secs(50 * 60);
const RETRY_AFTER: Duration = Duration::from_secs(10 * 60);

/// The connection of the sign-in last used; `client` is `None` when connecting failed.
struct Session {
    sp_dc: String,
    at: Instant,
    client: Option<Arc<Client>>,
}

static SESSION: tokio::sync::Mutex<Option<Session>> = tokio::sync::Mutex::const_new(None);

fn cookie(data_dir: &Path) -> Option<String> {
    String::from_utf8(crate::vault::get(crate::transfer::VAULT, data_dir)?).ok()
}

pub fn signed_in(data_dir: &Path) -> bool {
    cookie(data_dir).is_some()
}

/// The `sp_dc` value in what was pasted: the value itself, or a whole `Cookie` header.
pub fn extract_sp_dc(input: &str) -> Option<String> {
    let input = input.trim();
    let value = if input.contains('=') { input.split(';').find_map(|p| p.trim().strip_prefix("sp_dc="))?.trim() } else { input };
    // It goes into a header: one printable token, nothing that would start another cookie.
    (!value.is_empty() && value.bytes().all(|b| b.is_ascii_graphic() && b != b';' && b != b',')).then(|| value.to_owned())
}

// shortcut: `Client::connect` also reads the transfer's query hashes (the web-player bundle,
// once per release); split it if that shows up as slow on the first canvas.
async fn client(sp_dc: &str, data_dir: &Path) -> Result<Arc<Client>> {
    let mut slot = SESSION.lock().await;
    if let Some(s) = slot.as_ref().filter(|s| s.sp_dc == sp_dc) {
        match &s.client {
            Some(c) if s.at.elapsed() < CLIENT_FOR => return Ok(c.clone()),
            None if s.at.elapsed() < RETRY_AFTER => bail!("Spotify didn't connect a moment ago"),
            _ => {}
        }
    }
    let client = Client::connect(Some(sp_dc), data_dir).await.map(Arc::new);
    *slot = Some(Session { sp_dc: sp_dc.to_owned(), at: Instant::now(), client: client.as_ref().ok().cloned() });
    client
}

/// The canvas of `track`. `Ok(None)`: signed out, or Spotify has no such song or no
/// canvas for it. `Err`: couldn't ask.
pub async fn find(data_dir: &Path, track: &Track) -> Result<Option<String>> {
    let Some(sp_dc) = cookie(data_dir) else { return Ok(None) };
    renewing(client(&sp_dc, data_dir).await?.canvas(track).await).await
}

/// Spotify's lyrics for the song with this id, as its web player gets them. `Ok(None)`:
/// signed out, or it has none. `Err`: couldn't ask, or refused (a free account's limit).
pub async fn lyrics(data_dir: &Path, id: &str) -> Result<Option<Value>> {
    let Some(sp_dc) = cookie(data_dir) else { return Ok(None) };
    let once = || async { renewing(client(&sp_dc, data_dir).await?.lyrics(id).await).await };
    let ask = async {
        match once().await {
            Err(e) if passing(&e) => once().await,
            res => res,
        }
    };
    // The other sources' lyrics wait for this.
    tokio::time::timeout(Duration::from_secs(10), ask).await?
}

/// Worth asking again, as librelyrics-spotify does: the connection dropped, a server error,
/// or a stale token (a new one is asked for).
fn passing(e: &anyhow::Error) -> bool {
    e.downcast_ref::<reqwest::Error>().is_some_and(|e| e.status().is_none_or(|s| s.is_server_error() || s == reqwest::StatusCode::UNAUTHORIZED))
}

/// A refused sign-in connects again for the next song.
async fn renewing<T>(res: Result<T>) -> Result<T> {
    let refused = res.as_ref().err().and_then(|e| e.downcast_ref::<reqwest::Error>()).and_then(reqwest::Error::status);
    if refused == Some(reqwest::StatusCode::UNAUTHORIZED) {
        *SESSION.lock().await = None;
    }
    res
}

/// The id of a search result, in either API's shape.
fn result_id(item: &Value) -> Option<String> {
    let v = if item["item"]["data"].is_object() { &item["item"]["data"] } else { item };
    let id = v["id"].as_str().or_else(|| v["uri"].as_str()?.rsplit(':').next())?;
    (id.len() == 22 && id.bytes().all(|b| b.is_ascii_alphanumeric())).then(|| id.to_owned())
}

/// The first search result that is this song: the same title, its first artist credited.
/// A wrong clip is worse than none.
fn matching(items: &Value, track: &Track) -> Option<String> {
    let wanted = split_artists(&track.artists.first()?.name);
    items.as_array()?.iter().find_map(|item| {
        let found = super::parse_track(item)?;
        (same_title(&found.name, &track.title) && same_artists(&wanted, &found.artist_line())).then(|| result_id(item))?
    })
}

/// `EntityCanvazRequest { entities: [{ entity_uri }] }`; an id from [`result_id`] keeps
/// both lengths in one byte.
fn request_body(id: &str) -> Vec<u8> {
    let uri = format!("spotify:track:{id}");
    let mut body = vec![0x0a, uri.len() as u8 + 2, 0x0a, uri.len() as u8];
    body.extend_from_slice(uri.as_bytes());
    body
}

/// The clip's address in the protobuf answer: the first `https://….cnvs.mp4` in it.
fn canvas_url(answer: &[u8]) -> Option<String> {
    answer.split(|&b| b <= b' ' || b >= 0x7f || b == b'"' || b == b'\'').find_map(|run| {
        let run = std::str::from_utf8(run).ok()?;
        let url = &run[run.find("https://")?..];
        Some(url[..url.rfind(".cnvs.mp4")? + ".cnvs.mp4".len()].to_owned())
    })
}

impl Client {
    async fn search_web_player(&self, term: &str) -> reqwest::Result<Value> {
        let variables = json!({"searchTerm": term, "offset": 0, "limit": 10, "numberOfTopResults": 5, "includeAudiobooks": false, "includePreReleases": false}).to_string();
        let extensions = json!({"persistedQuery": {"version": 1, "sha256Hash": SEARCH_HASH}}).to_string();
        self.http
            .get("https://api-partner.spotify.com/pathfinder/v1/query")
            .query(&[("operationName", "searchTracks"), ("variables", &variables), ("extensions", &extensions)])
            .bearer_auth(&self.access_token)
            .header("Client-Token", &self.client_token)
            .header("App-platform", "WebPlayer")
            .send()
            .await?
            .error_for_status()?
            .json()
            .await
    }

    async fn search_web_api(&self, term: &str) -> reqwest::Result<Value> {
        self.http
            .get("https://api.spotify.com/v1/search")
            .query(&[("q", term), ("type", "track"), ("limit", "5")])
            .bearer_auth(&self.access_token)
            .send()
            .await?
            .error_for_status()?
            .json()
            .await
    }

    async fn track_id(&self, track: &Track) -> Result<Option<String>> {
        let term = format!("{} {}", track.title, track.artist_line());
        let web_player = self.search_web_player(&term).await;
        if let Some(id) = web_player.as_ref().ok().and_then(|b| matching(&b["data"]["searchV2"]["tracksV2"]["items"], track)) {
            return Ok(Some(id));
        }
        // Second: the public Web API rate limits web-player tokens hard.
        match (self.search_web_api(&term).await, web_player) {
            (Ok(body), _) => Ok(matching(&body["tracks"]["items"], track)),
            (Err(_), Ok(_)) => Ok(None),
            (Err(e), Err(_)) => Err(e.into()),
        }
    }

    async fn lyrics(&self, id: &str) -> Result<Option<Value>> {
        let answer = self
            .http
            .get(format!("https://spclient.wg.spotify.com/color-lyrics/v2/track/{id}"))
            .query(&[("format", "json"), ("market", "from_token")])
            .bearer_auth(&self.access_token)
            .header("Client-Token", &self.client_token)
            .header("App-platform", "WebPlayer")
            .send()
            .await?;
        if answer.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(None);
        }
        Ok(Some(answer.error_for_status()?.json().await?))
    }

    async fn canvas(&self, track: &Track) -> Result<Option<String>> {
        let Some(id) = self.track_id(track).await? else { return Ok(None) };
        let answer = self
            .http
            .post("https://spclient.wg.spotify.com/canvaz-cache/v0/canvases")
            .header("Accept", "application/protobuf")
            .header("Content-Type", "application/protobuf")
            .header("User-Agent", APP_UA)
            .bearer_auth(&self.access_token)
            .header("Client-Token", &self.client_token)
            .body(request_body(&id))
            .send()
            .await?
            .error_for_status()?
            .bytes()
            .await?;
        // An empty answer is a real one: most songs have no canvas.
        Ok(canvas_url(&answer))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Link;

    #[test]
    fn a_pasted_cookie_gives_its_sp_dc() {
        assert_eq!(extract_sp_dc("  AQB-made_up  ").as_deref(), Some("AQB-made_up"));
        assert_eq!(extract_sp_dc("sp_t=1; sp_dc=AQBfake; sp_key=2").as_deref(), Some("AQBfake"));
        assert_eq!(extract_sp_dc("sp_dc=AQBfake").as_deref(), Some("AQBfake"));
        for bad in ["", "sp_t=1", "xsp_dc=1", "sp_dc=", "two words", "a\r\nX: 1"] {
            assert_eq!(extract_sp_dc(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn only_the_same_song_is_taken() {
        let item = |id: &str, name: &str, artist: &str| json!({"item": {"data": {"uri": format!("spotify:track:{id}"), "name": name, "artists": {"items": [{"profile": {"name": artist}}]}}}});
        let (cover, right) = ("a".repeat(22), "b".repeat(22));
        let items = json!([item(&cover, "Song", "Cover Band"), item(&right, "Song - Remastered", "Someone")]);
        let track = Track { title: "Song".into(), artists: vec![Link { name: "Someone".into(), id: None }], ..Default::default() };
        assert_eq!(matching(&items, &track), Some(right.clone()));
        // The Web API's shape.
        let web = json!([{"id": right, "name": "Song", "artists": [{"name": "Someone"}]}]);
        assert_eq!(matching(&web, &track), Some(right));
        assert_eq!(matching(&json!([item("short", "Song", "Someone")]), &track), None);
    }

    #[test]
    fn the_request_and_the_answer() {
        let body = request_body(&"x".repeat(22));
        assert_eq!(&body[..4], &[0x0a, 38, 0x0a, 36]);
        assert_eq!(body.len(), 40);
        let url = "https://canvaz.scdn.co/upload/made/video/abc.cnvs.mp4";
        // Field tags and a printable length byte around the address.
        let answer = [&[0x0a, 0x60, 0x12, url.len() as u8][..], url.as_bytes(), &[0x1a, 3], b"abc"].concat();
        assert_eq!(canvas_url(&answer).as_deref(), Some(url));
        assert_eq!(canvas_url(b""), None);
        assert_eq!(canvas_url(b"https://canvaz.scdn.co/still.jpg"), None);
    }
}
