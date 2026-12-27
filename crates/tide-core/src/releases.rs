//! New albums and singles of the artists the listener follows.
use crate::catalog::{load_library_v3, parse_album_release_card, parse_card, ArtistRef, Card, EntityKind, LibraryKind};
use crate::error::SpotifyError;
use crate::pathfinder::Pathfinder;
use serde_json::Value;
use std::collections::HashSet;
use std::sync::Arc;

/// Most artists asked one by one when Spotify's own feed is not to be had.
const MOST_ARTISTS: usize = 50;
const MOST_RELEASES: usize = 50;

/// The newest first. `since` is an ISO 8601 time, and only artists asked one by one need it: the
/// feed of Spotify has nothing old in it.
pub async fn load_new_releases(pf: &Pathfinder, user: Option<&str>, since: &str) -> Result<Vec<Card>, SpotifyError> {
    let feed = pf.whats_new(MOST_RELEASES as u64).await.map(|v| parse_feed(&v)).unwrap_or_default();
    if !feed.is_empty() {
        return Ok(feed);
    }
    let followed: Vec<ArtistRef> = load_library_v3(pf, user)
        .await?
        .items
        .into_iter()
        .filter(|i| i.kind == LibraryKind::Artist)
        .take(MOST_ARTISTS)
        .map(|i| ArtistRef { uri: i.uri, name: i.name })
        .collect();
    from_artists(pf, followed, since).await
}

fn unique(cards: impl Iterator<Item = Card>) -> Vec<Card> {
    let mut seen = HashSet::new();
    cards.filter(|c| seen.insert(c.uri.clone())).take(MOST_RELEASES).collect()
}

fn parse_feed(v: &Value) -> Vec<Card> {
    let items = v
        .get("data")
        .and_then(Value::as_object)
        .and_then(|data| data.values().find_map(|feed| feed.get("items")?.as_array()));
    let cards = items.into_iter().flatten().filter_map(|i| parse_card(i.get("content").unwrap_or(i)));
    unique(cards.filter(|c| c.kind == EntityKind::Album))
}

async fn from_artists(pf: &Pathfinder, artists: Vec<ArtistRef>, since: &str) -> Result<Vec<Card>, SpotifyError> {
    let permits = Arc::new(tokio::sync::Semaphore::new(6));
    let mut set = tokio::task::JoinSet::new();
    for artist in artists {
        let (pf, permits, since) = (pf.clone(), permits.clone(), since.to_owned());
        set.spawn(async move {
            let _permit = permits.acquire_owned().await;
            let v = pf.artist_discography_all(&artist.uri, 0, 5).await?;
            Ok::<_, SpotifyError>(recent_releases(&v, &artist, &since))
        });
    }
    let (mut found, mut answered, mut error) = (Vec::new(), false, None);
    while let Some(result) = set.join_next().await {
        match result {
            Ok(Ok(releases)) => {
                answered = true;
                found.extend(releases)
            }
            Ok(Err(e)) => error = Some(e),
            Err(_) => (),
        }
    }
    if let Some(e) = error.filter(|_| !answered) {
        return Err(e);
    }
    found.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.title.cmp(&b.1.title)));
    Ok(unique(found.into_iter().map(|(_, card)| card)))
}

fn recent_releases(v: &Value, artist: &ArtistRef, since: &str) -> Vec<(String, Card)> {
    let items = v.pointer("/data/artistUnion/discography/all/items").and_then(Value::as_array);
    items
        .into_iter()
        .flatten()
        .filter_map(|i| {
            let release = i.pointer("/releases/items/0")?;
            let date = release.pointer("/date/isoString")?.as_str().filter(|date| *date >= since)?;
            let card = parse_album_release_card(release, None)?;
            Some((date.to_owned(), Card { subtitle: artist.name.clone(), ..card }))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn the_feed_keeps_albums_once_and_in_order() {
        let album = |id: &str| json!({ "content": { "__typename": "AlbumResponseWrapper", "data": {
            "__typename": "Album", "uri": format!("spotify:album:{id}"), "name": id,
            "artists": { "items": [{ "uri": "spotify:artist:a", "profile": { "name": "Ada" } }] }
        } } });
        let episode = json!({ "content": { "data": { "__typename": "Episode", "uri": "spotify:episode:e", "name": "Talk" } } });
        let feed = json!({ "data": { "whatsNewFeedItems": { "items": [album("two"), episode, album("one"), album("two")] } } });
        let cards = parse_feed(&feed);
        assert_eq!(cards.iter().map(|c| c.title.as_str()).collect::<Vec<_>>(), ["two", "one"]);
        assert_eq!(cards[0].subtitle, "Ada");
        for other in [json!({}), json!({ "data": null }), json!({ "data": { "feed": { "items": null } } })] {
            assert!(parse_feed(&other).is_empty());
        }
    }

    #[test]
    fn an_artist_adds_only_what_came_out_lately() {
        let release = |id: &str, date: &str| json!({ "releases": { "items": [{
            "uri": format!("spotify:album:{id}"), "name": id, "type": "SINGLE", "date": { "isoString": date, "year": 2026 }
        }] } });
        let v = json!({ "data": { "artistUnion": { "discography": { "all": { "items": [
            release("new", "2026-12-20T00:00:00Z"), release("old", "2024-01-01T00:00:00Z"), json!({ "releases": { "items": [] } })
        ] } } } } });
        let artist = ArtistRef { uri: "spotify:artist:a".into(), name: "Ada".into() };
        let found = recent_releases(&v, &artist, "2026-10-01T00:00:00Z");
        assert_eq!(found.len(), 1);
        assert_eq!((found[0].1.title.as_str(), found[0].1.subtitle.as_str()), ("new", "Ada"));
    }
}
