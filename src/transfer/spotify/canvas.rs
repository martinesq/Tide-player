//! Spotify Canvas and Spotify's lyrics, read by the engine in `tide-core` for the signed-in
//! account. Without a sign-in there is nothing to ask, so both come back empty.

use std::path::Path;
use std::time::Duration;

use anyhow::Result;
use serde_json::{Value, json};
use tide_core::catalog;
use tide_core::{ApiClient, AuthSession, Pathfinder};

use crate::canvas::{same_artists, same_title, split_artists};
use crate::model::Track;

/// Whether the saved sign-in is there to ask with.
pub fn signed_in(_data_dir: &Path) -> bool {
    AuthSession::saved().is_some()
}

/// The canvas of `track`: its own, for a Spotify song, else the one of the Spotify song that
/// matches its title and artists. `Ok(None)`: signed out, or Spotify has no such song or no
/// canvas for it. `Err`: couldn't ask.
pub async fn find(_data_dir: &Path, track: &Track) -> Result<Option<String>> {
    let Some(session) = AuthSession::saved() else { return Ok(None) };
    let pf = Pathfinder::new(ApiClient::from_session(&session));
    let uri = match track.id.strip_prefix("sp:") {
        Some(id) => format!("spotify:track:{id}"),
        None => {
            let artist = track.artists.iter().map(|a| a.name.as_str()).collect::<Vec<_>>().join(", ");
            let wanted = split_artists(&artist);
            let found = catalog::load_search(&pf, &format!("{artist} {}", track.title)).await?;
            match found.tracks.iter().find(|t| same_title(&t.title, &track.title) && same_artists(&wanted, &t.artist_names)) {
                Some(t) => t.uri.clone(),
                None => return Ok(None),
            }
        }
    };
    let info = tide_core::canvas::load_canvas(&pf, &uri).await?;
    Ok(info.and_then(|i| i.url))
}

/// Spotify's lyrics for the song with this id, in the shape the lyrics parser reads.
/// `Ok(None)`: signed out, or it has none.
pub async fn lyrics(_data_dir: &Path, id: &str) -> Result<Option<Value>> {
    let Some(session) = AuthSession::saved() else { return Ok(None) };
    let api = ApiClient::from_session(&session);
    let lyrics = tokio::time::timeout(Duration::from_secs(10), tide_core::lyrics::load_lyrics(&api, &format!("spotify:track:{id}"))).await??;
    if lyrics.lines.is_empty() {
        return Ok(None);
    }
    let lines: Vec<Value> = lyrics.lines.iter().map(|l| json!({ "startTimeMs": l.start_ms.to_string(), "words": l.words })).collect();
    Ok(Some(json!({ "lyrics": { "syncType": lyrics.sync_type, "language": lyrics.language.unwrap_or_default(), "lines": lines } })))
}
