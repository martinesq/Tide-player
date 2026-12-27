//! Friend Activity feed client using Spotify's live `/listening-activity/v1/feed`
//! endpoint with fallback to the legacy `/presence-view/v1/buddylist` endpoint.

use crate::catalog::{load_tracks, parse_profile_view};
use crate::client::ApiClient;
use crate::error::SpotifyError;
use crate::spclient::SpClient;
use serde_json::{json, Value};
use std::collections::{BTreeSet, HashMap};
use std::sync::{Mutex, OnceLock};

pub const LISTENING_ACTIVITY_URL: &str =
    "https://spclient.wg.spotify.com/listening-activity/v1/feed";
pub const BUDDYLIST_URL: &str = "https://spclient.wg.spotify.com/presence-view/v1/buddylist";
const LISTENING_ACTIVITY_LIMIT: u32 = 50;
const LISTENING_NOW_MS: u64 = 5 * 60 * 1000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FriendContextKind {
    Playlist,
    Album,
    Artist,
    Other,
}

impl FriendContextKind {
    pub fn from_uri(uri: &str) -> Self {
        if uri.starts_with("spotify:playlist:") || uri.starts_with("spotify:collection:") {
            Self::Playlist
        } else if uri.starts_with("spotify:album:") {
            Self::Album
        } else if uri.starts_with("spotify:artist:") {
            Self::Artist
        } else {
            Self::Other
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FriendUser {
    pub uri: String,
    pub name: String,
    pub image_url: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FriendTrack {
    pub uri: String,
    pub name: String,
    pub artist_name: String,
    pub artist_uri: String,
    pub album_name: String,
    pub album_uri: String,
    pub image_url: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FriendContext {
    pub uri: String,
    pub name: String,
    pub kind: FriendContextKind,
}

impl Default for FriendContext {
    fn default() -> Self {
        Self {
            uri: String::new(),
            name: String::new(),
            kind: FriendContextKind::Other,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FriendActivity {
    pub timestamp: u64,
    pub playing: bool,
    pub user: FriendUser,
    pub track: FriendTrack,
    pub context: FriendContext,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LiveActivity {
    pub user_uri: String,
    pub track_uri: String,
    pub context_uri: String,
    pub playing: bool,
    pub timestamp_ms: u64,
}

fn profile_cache() -> &'static Mutex<HashMap<String, (String, String)>> {
    static CACHE: OnceLock<Mutex<HashMap<String, (String, String)>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn playlist_name_cache() -> &'static Mutex<HashMap<String, String>> {
    static CACHE: OnceLock<Mutex<HashMap<String, String>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn normalize_image_url(raw: &str) -> String {
    let trimmed = raw.trim();
    if let Some(id) = trimmed.strip_prefix("spotify:image:") {
        format!("https://i.scdn.co/image/{id}")
    } else if trimmed.starts_with("https://") {
        trimmed.to_owned()
    } else {
        String::new()
    }
}

fn normalize_live_context(uri: &str) -> String {
    let trimmed = uri.trim();
    if let Some(artist_id) =
        trimmed.strip_prefix("spotify:list:popular-release-segments-main-roles:artist_")
    {
        format!("spotify:artist:{artist_id}")
    } else {
        trimmed.to_owned()
    }
}

fn str_field(obj: &Value, key: &str) -> String {
    obj.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
        .to_owned()
}

fn user_id_from_uri(uri: &str) -> &str {
    uri.rsplit(':').next().unwrap_or(uri)
}

fn playlist_id_from_uri(uri: &str) -> Option<&str> {
    let rest = uri.strip_prefix("spotify:playlist:")?;
    let id = rest.split(':').next()?;
    (!id.is_empty()).then_some(id)
}

fn is_leap_year(year: i64) -> bool {
    (year % 4 == 0 && year % 100 != 0) || (year % 400 == 0)
}

fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let y = year - i64::from(month <= 2);
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let m = i64::from(month);
    let d = i64::from(day);
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// Parses an ISO-8601 UTC timestamp (e.g. `2026-12-26T15:50:12.345Z`) into Unix milliseconds.
pub fn parse_iso8601_ms(raw: &str) -> Option<u64> {
    let s = raw.trim();
    let (date, rest) = s.split_once('T')?;
    let mut dp = date.split('-');
    let year: i64 = dp.next()?.parse().ok()?;
    let month: u32 = dp.next()?.parse().ok()?;
    let day: u32 = dp.next()?.parse().ok()?;
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    if month == 2 && day > if is_leap_year(year) { 29 } else { 28 } {
        return None;
    }

    let time_part = rest.strip_suffix('Z').or_else(|| rest.strip_suffix('z'))?;
    let (hms, frac_opt) = match time_part.split_once('.') {
        Some((t, f)) => (t, Some(f)),
        None => (time_part, None),
    };
    let mut tp = hms.split(':');
    let hour: u64 = tp.next()?.parse().ok()?;
    let min: u64 = tp.next()?.parse().ok()?;
    let sec: u64 = tp.next()?.parse().ok()?;
    if hour > 23 || min > 59 || sec > 59 {
        return None;
    }

    let millis: u64 = match frac_opt {
        Some(f) => {
            let digits: String = f.chars().take_while(|c| c.is_ascii_digit()).take(3).collect();
            if digits.is_empty() {
                0
            } else {
                let padded = format!("{digits:0<3}");
                padded.parse().ok()?
            }
        }
        None => 0,
    };

    let days = days_from_civil(year, month, day);
    if days < 0 {
        return None;
    }
    let total_sec = (days as u64)
        .checked_mul(86_400)?
        .checked_add(hour * 3_600 + min * 60 + sec)?;
    total_sec.checked_mul(1_000)?.checked_add(millis)
}

/// Parses Spotify's `/listening-activity/v1/feed` JSON payload into deduplicated live entries.
pub fn parse_listening_activity_json(value: &Value) -> Result<Vec<LiveActivity>, SpotifyError> {
    let entities = value
        .get("entities")
        .and_then(Value::as_array)
        .ok_or_else(|| SpotifyError::Status {
            status: 200,
            body: "listening activity answered without entities".to_owned(),
        })?;

    let mut latest: HashMap<String, LiveActivity> = HashMap::new();
    for item in entities {
        let Some(entity) = item.get("userEntity").or_else(|| item.get("followEntity")) else {
            continue;
        };
        let Some(user_uri) = entity
            .get("uri")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|uri| uri.starts_with("spotify:user:"))
        else {
            continue;
        };
        let Some(activity) = entity.get("activity") else {
            continue;
        };
        let Some(track_uri) = activity
            .get("entityUri")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|uri| uri.starts_with("spotify:track:"))
        else {
            continue;
        };
        let timestamp_ms = match activity.get("timestamp") {
            Some(Value::String(s)) => parse_iso8601_ms(s),
            Some(Value::Number(n)) => n.as_u64(),
            _ => None,
        };
        let Some(timestamp_ms) = timestamp_ms else {
            continue;
        };
        let context_uri = activity
            .get("contextUri")
            .and_then(Value::as_str)
            .map(normalize_live_context)
            .unwrap_or_default();
        let playing = activity
            .get("isPlaying")
            .and_then(Value::as_bool)
            .unwrap_or(false);

        let entry = LiveActivity {
            user_uri: user_uri.to_owned(),
            track_uri: track_uri.to_owned(),
            context_uri,
            playing,
            timestamp_ms,
        };
        if latest
            .get(user_uri)
            .is_none_or(|known| known.timestamp_ms < timestamp_ms)
        {
            latest.insert(user_uri.to_owned(), entry);
        }
    }

    let mut list: Vec<LiveActivity> = latest.into_values().collect();
    list.sort_by(|a, b| b.timestamp_ms.cmp(&a.timestamp_ms));
    Ok(list)
}

/// Parses Spotify's legacy `presence-view/v1/buddylist` JSON payload into sorted entries.
pub fn parse_buddylist_json(value: &Value) -> Vec<FriendActivity> {
    let Some(items) = value.get("friends").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut friends: Vec<FriendActivity> = items
        .iter()
        .filter_map(|item| {
            if !item.is_object() {
                return None;
            }
            let timestamp = item.get("timestamp").and_then(Value::as_u64).unwrap_or(0);
            let user_val = item.get("user").unwrap_or(&Value::Null);
            let track_val = item.get("track").unwrap_or(&Value::Null);
            let artist_val = track_val.get("artist").unwrap_or(&Value::Null);
            let album_val = track_val.get("album").unwrap_or(&Value::Null);
            let context_val = item
                .get("context")
                .or_else(|| track_val.get("context"))
                .unwrap_or(&Value::Null);

            let user_name = {
                let name = str_field(user_val, "name");
                if name.is_empty() {
                    "Unknown".to_owned()
                } else {
                    name
                }
            };
            let track_name = str_field(track_val, "name");
            let context_uri = str_field(context_val, "uri");
            let context_name = str_field(context_val, "name");

            Some(FriendActivity {
                timestamp,
                playing: false,
                user: FriendUser {
                    uri: str_field(user_val, "uri"),
                    name: user_name,
                    image_url: normalize_image_url(&str_field(user_val, "imageUrl")),
                },
                track: FriendTrack {
                    uri: str_field(track_val, "uri"),
                    name: track_name,
                    artist_name: str_field(artist_val, "name"),
                    artist_uri: str_field(artist_val, "uri"),
                    album_name: str_field(album_val, "name"),
                    album_uri: str_field(album_val, "uri"),
                    image_url: normalize_image_url(&str_field(track_val, "imageUrl")),
                },
                context: FriendContext {
                    kind: FriendContextKind::from_uri(&context_uri),
                    uri: context_uri,
                    name: context_name,
                },
            })
        })
        .collect();
    friends.sort_by(|a, b| b.timestamp.cmp(&a.timestamp));
    friends
}

async fn post_listening_activity(api: &ApiClient, sp: &SpClient) -> Result<Vec<u8>, SpotifyError> {
    let body = json!({ "unused": true, "resultLimit": LISTENING_ACTIVITY_LIMIT })
        .to_string()
        .into_bytes();
    let token = sp.client_token_cached().await?;
    let headers = [
        ("Accept", "application/json"),
        ("Content-Type", "application/json"),
        ("client-token", token.as_str()),
    ];
    match api
        .post_bytes_with_headers(LISTENING_ACTIVITY_URL, body.clone(), &headers)
        .await
    {
        Ok(bytes) => Ok(bytes),
        Err(SpotifyError::Status { status: 401 | 403, .. }) => {
            let fresh = sp.fetch_client_token().await?;
            let retry_headers = [
                ("Accept", "application/json"),
                ("Content-Type", "application/json"),
                ("client-token", fresh.as_str()),
            ];
            api.post_bytes_with_headers(LISTENING_ACTIVITY_URL, body, &retry_headers)
                .await
        }
        Err(err) => Err(err),
    }
}

async fn fetch_playlist_name(api: &ApiClient, sp: &SpClient, playlist_id: &str) -> Option<String> {
    let url = format!(
        "https://spclient.wg.spotify.com/playlist/v2/playlist/{playlist_id}/metadata?format=json"
    );
    let token = sp.client_token_cached().await.ok()?;
    let bytes = api
        .get_with_headers(
            &url,
            &[
                ("Accept", "application/json"),
                ("client-token", token.as_str()),
            ],
        )
        .await
        .ok()?;
    let json: Value = serde_json::from_slice(&bytes).ok()?;
    let name = json
        .get("attributes")
        .and_then(|a| a.get("name"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())?;
    Some(name.to_owned())
}

async fn load_live_friends(api: &ApiClient, sp: &SpClient) -> Result<Vec<FriendActivity>, SpotifyError> {
    let bytes = post_listening_activity(api, sp).await?;
    let json: Value = serde_json::from_slice(&bytes)?;
    let live = parse_listening_activity_json(&json)?;
    if live.is_empty() {
        return Ok(Vec::new());
    }

    let track_uris: Vec<String> = live
        .iter()
        .map(|entry| entry.track_uri.clone())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let missing_users: Vec<String> = {
        let guard = profile_cache().lock().ok();
        live.iter()
            .map(|e| e.user_uri.clone())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .filter(|uri| {
                guard
                    .as_ref()
                    .is_none_or(|cache| !cache.contains_key(uri))
            })
            .collect()
    };
    let missing_playlists: Vec<String> = {
        let guard = playlist_name_cache().lock().ok();
        live.iter()
            .filter_map(|e| playlist_id_from_uri(&e.context_uri).map(str::to_owned))
            .collect::<BTreeSet<_>>()
            .into_iter()
            .filter(|id| {
                guard
                    .as_ref()
                    .is_none_or(|cache| !cache.contains_key(id))
            })
            .collect()
    };

    let tracks_fut = load_tracks(api, &track_uris);

    let profiles_fut = async {
        let mut results: Vec<(String, String, String)> = Vec::new();
        for chunk in missing_users.chunks(12) {
            let mut set = tokio::task::JoinSet::new();
            for user_uri in chunk {
                let uri = user_uri.clone();
                let sp_c = sp.clone();
                set.spawn(async move {
                    let username = user_id_from_uri(&uri).to_owned();
                    let bytes = sp_c.profile_view_proto(&username, 0, 0, 0).await.ok()?;
                    let profile = parse_profile_view(&bytes).ok()?;
                    let name = if profile.display_name.trim().is_empty() {
                        username
                    } else {
                        profile.display_name.trim().to_owned()
                    };
                    let image_url = profile
                        .image
                        .sources
                        .first()
                        .map(|s| normalize_image_url(&s.url))
                        .unwrap_or_default();
                    Some((uri, name, image_url))
                });
            }
            while let Some(res) = set.join_next().await {
                if let Ok(Some(item)) = res {
                    results.push(item);
                }
            }
        }
        results
    };

    let playlists_fut = async {
        let mut results: Vec<(String, String)> = Vec::new();
        for chunk in missing_playlists.chunks(12) {
            let mut set = tokio::task::JoinSet::new();
            for pid in chunk {
                let pid_c = pid.clone();
                let api_c = api.clone();
                let sp_c = sp.clone();
                set.spawn(async move {
                    let name = fetch_playlist_name(&api_c, &sp_c, &pid_c).await?;
                    Some((pid_c, name))
                });
            }
            while let Some(res) = set.join_next().await {
                if let Ok(Some(item)) = res {
                    results.push(item);
                }
            }
        }
        results
    };

    let (tracks_vec, fetched_profiles, fetched_playlists) =
        tokio::join!(tracks_fut, profiles_fut, playlists_fut);
    let tracks: HashMap<String, crate::catalog::Track> = tracks_vec
        .into_iter()
        .map(|t| (t.uri.clone(), t))
        .collect();

    if !fetched_profiles.is_empty() {
        if let Ok(mut guard) = profile_cache().lock() {
            if guard.len() + fetched_profiles.len() > 256 {
                guard.clear();
            }
            for (uri, name, image_url) in fetched_profiles {
                guard.insert(uri, (name, image_url));
            }
        }
    }
    if !fetched_playlists.is_empty() {
        if let Ok(mut guard) = playlist_name_cache().lock() {
            if guard.len() + fetched_playlists.len() > 256 {
                guard.clear();
            }
            for (pid, name) in fetched_playlists {
                guard.insert(pid, name);
            }
        }
    }

    let profiles_snapshot = profile_cache()
        .lock()
        .map(|g| g.clone())
        .unwrap_or_default();
    let playlists_snapshot = playlist_name_cache()
        .lock()
        .map(|g| g.clone())
        .unwrap_or_default();

    let mut out = Vec::with_capacity(live.len());
    for entry in live {
        let Some(track) = tracks.get(&entry.track_uri) else {
            continue;
        };
        let (user_name, image_url) = profiles_snapshot
            .get(&entry.user_uri)
            .cloned()
            .unwrap_or_else(|| (user_id_from_uri(&entry.user_uri).to_owned(), String::new()));

        let artist_name = track
            .artists
            .first()
            .map(|a| a.name.clone())
            .unwrap_or_else(|| track.artist_names.clone());
        let artist_uri = track
            .artists
            .first()
            .map(|a| a.uri.clone())
            .unwrap_or_default();
        let album_name = track
            .album
            .as_ref()
            .map(|a| a.name.clone())
            .unwrap_or_default();
        let album_uri = track
            .album
            .as_ref()
            .map(|a| a.uri.clone())
            .unwrap_or_default();
        let track_image = track
            .art
            .sources
            .first()
            .map(|s| normalize_image_url(&s.url))
            .unwrap_or_default();

        let context_uri = if entry.context_uri.is_empty() {
            album_uri.clone()
        } else {
            entry.context_uri.clone()
        };
        let context_name = if context_uri == "spotify:collection:tracks" {
            "Liked Songs".to_owned()
        } else if let Some(pid) = playlist_id_from_uri(&context_uri) {
            playlists_snapshot.get(pid).cloned().unwrap_or_default()
        } else if context_uri == entry.track_uri {
            track.title.clone()
        } else if !album_uri.is_empty() && context_uri == album_uri {
            album_name.clone()
        } else if let Some(artist) = track.artists.iter().find(|a| a.uri == context_uri) {
            artist.name.clone()
        } else {
            String::new()
        };

        out.push(FriendActivity {
            timestamp: entry.timestamp_ms,
            playing: entry.playing,
            user: FriendUser {
                uri: entry.user_uri,
                name: user_name,
                image_url,
            },
            track: FriendTrack {
                uri: track.uri.clone(),
                name: track.title.clone(),
                artist_name,
                artist_uri,
                album_name,
                album_uri,
                image_url: track_image,
            },
            context: FriendContext {
                kind: FriendContextKind::from_uri(&context_uri),
                uri: context_uri,
                name: context_name,
            },
        });
    }
    Ok(out)
}

async fn load_buddylist_fallback(
    api: &ApiClient,
    sp: &SpClient,
) -> Result<Vec<FriendActivity>, SpotifyError> {
    let client_token = sp.client_token_cached().await?;
    let bytes = match api
        .get_with_headers(
            BUDDYLIST_URL,
            &[
                ("Accept", "application/json"),
                ("client-token", client_token.as_str()),
            ],
        )
        .await
    {
        Ok(b) => b,
        Err(SpotifyError::Status { status: 401 | 403, .. }) => {
            let fresh_token = sp.fetch_client_token().await?;
            api.get_with_headers(
                BUDDYLIST_URL,
                &[
                    ("Accept", "application/json"),
                    ("client-token", fresh_token.as_str()),
                ],
            )
            .await?
        }
        Err(err) => return Err(err),
    };
    if bytes.is_empty() {
        return Ok(Vec::new());
    }
    let json: Value = serde_json::from_slice(&bytes)?;
    Ok(parse_buddylist_json(&json))
}

/// Loads the authenticated listener's Friend Activity feed, preferring the live
/// `/listening-activity/v1/feed` endpoint and falling back to `/presence-view/v1/buddylist`.
pub async fn load_friend_activity(api: &ApiClient) -> Result<Vec<FriendActivity>, SpotifyError> {
    let sp = SpClient::new(api.clone());
    match load_live_friends(api, &sp).await {
        Ok(list) => Ok(list),
        Err(_) => load_buddylist_fallback(api, &sp).await,
    }
}

/// Returns true when the friend's last play timestamp is within the last 5 minutes.
pub fn is_listening_now(timestamp_ms: u64, now_ms: u64) -> bool {
    timestamp_ms > 0 && now_ms.saturating_sub(timestamp_ms) <= LISTENING_NOW_MS
}

/// Formats a compact relative age label matching Spotify's Friend Activity sidebar.
pub fn format_activity_age(timestamp_ms: u64, now_ms: u64) -> String {
    if timestamp_ms == 0 {
        return String::new();
    }
    let elapsed_min = now_ms.saturating_sub(timestamp_ms) / 60_000;
    if elapsed_min < 1 {
        "now".to_owned()
    } else if elapsed_min < 60 {
        format!("{elapsed_min} min")
    } else {
        let elapsed_hr = elapsed_min / 60;
        if elapsed_hr < 24 {
            format!("{elapsed_hr} hr")
        } else {
            format!("{} d", elapsed_hr / 24)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parses_iso8601_utc_timestamps() {
        assert_eq!(parse_iso8601_ms("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(parse_iso8601_ms("1970-01-01T00:00:01.250Z"), Some(1250));
        assert!(parse_iso8601_ms("2026-12-26T15:50:12.345Z").unwrap() > 1_700_000_000_000);
        assert_eq!(parse_iso8601_ms("invalid"), None);
    }

    #[test]
    fn parses_listening_activity_feed_and_deduplicates() {
        let payload = json!({
            "entities": [
                {
                    "userEntity": {
                        "uri": "spotify:user:ramet",
                        "activity": {
                            "entityUri": "spotify:track:old",
                            "contextUri": "spotify:album:a1",
                            "isPlaying": false,
                            "timestamp": "2026-12-26T15:00:00Z"
                        }
                    }
                },
                {
                    "userEntity": {
                        "uri": "spotify:user:ramet",
                        "activity": {
                            "entityUri": "spotify:track:new",
                            "contextUri": "spotify:list:popular-release-segments-main-roles:artist_123",
                            "isPlaying": true,
                            "timestamp": "2026-12-26T15:10:00Z"
                        }
                    }
                },
                {
                    "followEntity": {
                        "uri": "spotify:user:patri",
                        "activity": {
                            "entityUri": "spotify:track:t2",
                            "contextUri": "spotify:playlist:p2",
                            "isPlaying": false,
                            "timestamp": "2026-12-26T15:05:00Z"
                        }
                    }
                }
            ]
        });
        let parsed = parse_listening_activity_json(&payload).expect("valid payload");
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].user_uri, "spotify:user:ramet");
        assert_eq!(parsed[0].track_uri, "spotify:track:new");
        assert_eq!(parsed[0].context_uri, "spotify:artist:123");
        assert!(parsed[0].playing);
        assert_eq!(parsed[1].user_uri, "spotify:user:patri");
    }

    #[test]
    fn parses_and_sorts_buddylist_entries() {
        let payload = json!({
            "friends": [
                {
                    "timestamp": 1000,
                    "user": {
                        "uri": "spotify:user:alice",
                        "name": "Alice",
                        "imageUrl": "spotify:image:abc123"
                    },
                    "track": {
                        "uri": "spotify:track:t1",
                        "name": "Song One",
                        "artist": { "uri": "spotify:artist:a1", "name": "Artist One" },
                        "album": { "uri": "spotify:album:al1", "name": "Album One" }
                    },
                    "context": {
                        "uri": "spotify:playlist:p1",
                        "name": "My Playlist"
                    }
                },
                {
                    "timestamp": 2000,
                    "user": {
                        "uri": "spotify:user:bob",
                        "name": "Bob",
                        "imageUrl": "https://i.scdn.co/image/def456"
                    },
                    "track": {
                        "uri": "spotify:track:t2",
                        "name": "Song Two",
                        "artist": { "uri": "spotify:artist:a2", "name": "Artist Two" }
                    },
                    "context": {
                        "uri": "spotify:album:al2",
                        "name": "Album Two"
                    }
                }
            ]
        });
        let parsed = parse_buddylist_json(&payload);
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].user.name, "Bob");
        assert_eq!(parsed[0].user.image_url, "https://i.scdn.co/image/def456");
        assert_eq!(parsed[0].context.kind, FriendContextKind::Album);
        assert_eq!(parsed[1].user.name, "Alice");
        assert_eq!(parsed[1].user.image_url, "https://i.scdn.co/image/abc123");
        assert_eq!(parsed[1].context.kind, FriendContextKind::Playlist);
    }

    #[test]
    fn parses_nested_track_context() {
        let payload = json!({
            "friends": [
                {
                    "timestamp": 3000,
                    "user": { "uri": "spotify:user:carla", "name": "Carla" },
                    "track": {
                        "uri": "spotify:track:t3",
                        "name": "Late Nights",
                        "artist": { "uri": "spotify:artist:a3", "name": "Hannah Williams" },
                        "context": {
                            "uri": "spotify:collection:tracks",
                            "name": "Liked Songs"
                        }
                    }
                }
            ]
        });
        let parsed = parse_buddylist_json(&payload);
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].context.name, "Liked Songs");
        assert_eq!(parsed[0].context.kind, FriendContextKind::Playlist);
    }

    #[test]
    fn formats_listening_now_and_age() {
        let now = 10 * 86_400_000;
        assert!(is_listening_now(now - 2 * 60_000, now));
        assert!(!is_listening_now(now - 10 * 60_000, now));
        assert_eq!(format_activity_age(now - 20_000, now), "now");
        assert_eq!(format_activity_age(now - 45 * 60_000, now), "45 min");
        assert_eq!(format_activity_age(now - 3 * 3_600_000, now), "3 hr");
        assert_eq!(format_activity_age(now - 2 * 86_400_000, now), "2 d");
    }
}
