//! Podcast shows and episodes metadata (web-player GraphQL).
//!
//! Audio episodes are playable through the existing PlayPlay Ogg path
//! (`extended-metadata` exposes Ogg 96 kbps for episodes on free accounts).
//! Video-only episodes remain Widevine/MP4 territory.

use crate::catalog::{
    deep_color, image_set_from_sources, AlbumRef, ArtistRef, ImageSet, Track,
};
use crate::error::SpotifyError;
use crate::pathfinder::Pathfinder;
use serde_json::{json, Value};

#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
pub struct Show {
    pub uri: String,
    pub name: String,
    pub publisher: String,
    pub description: String,
    pub art: ImageSet,
    pub color: Option<u32>,
    pub media_type: String,
    pub playable: bool,
    pub is_audiobook: bool,
    pub is_podcast: bool,
}

#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
pub struct Episode {
    pub uri: String,
    pub name: String,
    pub show_uri: String,
    pub show_name: String,
    pub publisher: String,
    pub description: String,
    pub duration_ms: u64,
    pub release_date: String,
    pub art: ImageSet,
    pub color: Option<u32>,
    pub explicit: bool,
    pub playable: bool,
    pub media_types: Vec<String>,
    pub is_video: bool,
}

impl Episode {
    /// Converts the episode into a playable track (the player pipeline keys
    /// audio by URI and supports `spotify:episode:` Ogg downloads).
    pub fn as_track(&self) -> Track {
        let artist = ArtistRef {
            uri: self.show_uri.clone(),
            name: self.show_name.clone(),
        };
        Track {
            uri: self.uri.clone(),
            title: self.name.clone(),
            artists: if self.show_name.is_empty() {
                Vec::new()
            } else {
                vec![artist]
            },
            artist_names: if self.show_name.is_empty() {
                self.publisher.clone()
            } else {
                self.show_name.clone()
            },
            album: if self.show_uri.is_empty() {
                None
            } else {
                Some(AlbumRef {
                    uri: self.show_uri.clone(),
                    name: self.show_name.clone(),
                })
            },
            duration_ms: self.duration_ms,
            art: self.art.clone(),
            color: self.color,
            playable: self.playable,
            explicit: self.explicit,
            track_number: 0,
            disc_number: 0,
            playcount: None,
            added_at: String::new(),
            narration: None,
        }
    }
}

#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
pub struct ShowPage {
    pub show: Show,
    pub episodes: Vec<Episode>,
    pub total_episodes: u64,
    pub next_offset: Option<u64>,
}

struct EpisodeChunk {
    episodes: Vec<Episode>,
    total_episodes: u64,
    next_offset: Option<u64>,
}

/// `(offset, take)` to request from the newest-first episode listing so its
/// reversed slice is the oldest-first page starting at `offset`.
fn oldest_page(total: u64, offset: u64, limit: u64) -> Option<(u64, u64)> {
    if limit == 0 || offset >= total {
        return None;
    }
    Some((total.saturating_sub(offset.saturating_add(limit)), limit.min(total - offset)))
}

fn oldest_first(mut episodes: Vec<Episode>) -> Vec<Episode> {
    episodes.sort_by(|a, b| match (a.release_date.is_empty(), b.release_date.is_empty()) {
        (true, true) => std::cmp::Ordering::Equal,
        (true, false) => std::cmp::Ordering::Greater,
        (false, true) => std::cmp::Ordering::Less,
        (false, false) => a.release_date.cmp(&b.release_date),
    });
    episodes
}

fn parse_show(v: &Value) -> Option<Show> {
    let obj = v.get("podcastUnionV2")?;
    let typename = obj.get("__typename").and_then(|x| x.as_str()).unwrap_or("");
    if typename != "Podcast" && typename != "Audiobook" {
        return None;
    }
    let cover = obj.get("coverArt").unwrap_or(&Value::Null);
    Some(Show {
        uri: obj.get("uri").and_then(|x| x.as_str()).unwrap_or("").to_string(),
        name: obj.get("name").and_then(|x| x.as_str()).unwrap_or("").to_string(),
        publisher: obj
            .pointer("/publisher/name")
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .to_string(),
        description: obj
            .get("description")
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .to_string(),
        art: image_set_from_sources(cover),
        color: deep_color(cover),
        media_type: obj
            .get("mediaType")
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .to_string(),
        playable: obj
            .pointer("/playability/playable")
            .and_then(|x| x.as_bool())
            .unwrap_or(true),
        is_audiobook: typename == "Audiobook",
        is_podcast: typename == "Podcast",
    })
}

fn parse_episode_data(data: &Value) -> Option<Episode> {
    let typename = data.get("__typename").and_then(|x| x.as_str()).unwrap_or("");
    if typename != "Episode" && typename != "Chapter" {
        return None;
    }
    let uri = data
        .get("uri")
        .and_then(|x| x.as_str())
        .or_else(|| data.get("_uri").and_then(|x| x.as_str()))
        .unwrap_or("")
        .to_string();
    if uri.is_empty() {
        return None;
    }
    let pod = data
        .pointer("/podcastV2/data")
        .filter(|p| !p.is_null())
        .or_else(|| data.pointer("/audiobookV2/data"))
        .unwrap_or(&Value::Null);
    let show_uri = pod
        .get("uri")
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .to_string();
    let show_name = pod
        .get("name")
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .to_string();
    let publisher = pod
        .pointer("/publisher/name")
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .to_string();
    let cover = data
        .get("coverArt")
        .filter(|c| !c.is_null())
        .unwrap_or(&Value::Null);
    let art = image_set_from_sources(cover);
    let color = deep_color(cover);
    let duration_ms = data
        .pointer("/duration/totalMilliseconds")
        .and_then(|x| x.as_u64())
        .unwrap_or(0);
    let release_date = data
        .pointer("/releaseDate/isoString")
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .to_string();
    let explicit = data
        .pointer("/contentRating/label")
        .and_then(|x| x.as_str())
        .map(|l| l.eq_ignore_ascii_case("EXPLICIT"))
        .unwrap_or(false);
    let playable = data
        .pointer("/playability/playable")
        .and_then(|x| x.as_bool())
        .unwrap_or(true);
    let media_types: Vec<String> = data
        .get("mediaTypes")
        .and_then(|x| x.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|m| m.as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default();
    let is_video = media_types.iter().any(|m| m == "VIDEO");
    Some(Episode {
        uri,
        name: data.get("name").and_then(|x| x.as_str()).unwrap_or("").to_string(),
        show_uri,
        show_name,
        publisher,
        description: data
            .get("description")
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .to_string(),
        duration_ms,
        release_date,
        art,
        color,
        explicit,
        playable,
        media_types,
        is_video,
    })
}

/// Loads one episode/chapter by URI (`spotify:episode:...`).
pub async fn load_episode(pf: &Pathfinder, uri: &str) -> Result<Episode, SpotifyError> {
    let v = pf
        .web(
            "getEpisodeOrChapter",
            json!({ "uri": uri, "includeEpisodeContentRatingsV2": false }),
        )
        .await?;
    let data = v
        .pointer("/data/episodeUnionV2")
        .ok_or_else(|| SpotifyError::Status {
            status: 200,
            body: "getEpisodeOrChapter returned no episode".into(),
        })?;
    parse_episode_data(data).ok_or_else(|| SpotifyError::Status {
        status: 200,
        body: "episode response has unexpected type".into(),
    })
}

async fn load_show_metadata(pf: &Pathfinder, uri: &str) -> Result<Show, SpotifyError> {
    let meta = pf
        .web(
            "queryShowMetadataV2",
            json!({
                "uri": uri,
                "includeContentCapabilityTrait": false,
                "includeEpisodeContentRatingsV2": false
            }),
        )
        .await?;
    parse_show(meta.get("data").unwrap_or(&Value::Null)).ok_or_else(|| {
        SpotifyError::Status {
            status: 200,
            body: "queryShowMetadataV2 returned no Podcast/Audiobook".into(),
        }
    })
}

fn parse_episode_page(page_val: &Value) -> EpisodeChunk {
    let total_episodes = page_val
        .get("totalCount")
        .and_then(|x| x.as_u64())
        .unwrap_or(0);
    let next_offset = page_val
        .pointer("/pagingInfo/nextOffset")
        .and_then(|x| x.as_u64());
    let mut episodes = Vec::new();
    if let Some(items) = page_val.get("items").and_then(|x| x.as_array()) {
        for it in items {
            if let Some(ep) = it.pointer("/entity/data").and_then(parse_episode_data) {
                episodes.push(ep);
            }
        }
    }
    EpisodeChunk {
        episodes,
        total_episodes,
        next_offset,
    }
}

async fn load_episode_chunk(
    pf: &Pathfinder,
    uri: &str,
    show: &Show,
    offset: u64,
    limit: u64,
) -> Result<EpisodeChunk, SpotifyError> {
    let (op, page_pointer) = if show.is_audiobook {
        ("queryBookChapters", "/data/podcastUnionV2/chaptersV2")
    } else if show.is_podcast {
        ("queryPodcastEpisodes", "/data/podcastUnionV2/episodesV2")
    } else {
        return Ok(EpisodeChunk {
            episodes: Vec::new(),
            total_episodes: 0,
            next_offset: None,
        });
    };
    let eps = pf
        .web(
            op,
            json!({
                "uri": uri,
                "offset": offset,
                "limit": limit,
                "includeEpisodeContentRatingsV2": false
            }),
        )
        .await?;
    let page_val = eps.pointer(page_pointer).unwrap_or(&Value::Null);
    Ok(parse_episode_page(page_val))
}

/// Loads a podcast/audiobook show metadata and a page of its episodes.
/// `limit == 0` loads only show metadata.
pub async fn load_show(
    pf: &Pathfinder,
    uri: &str,
    offset: u64,
    limit: u64,
) -> Result<ShowPage, SpotifyError> {
    let show = load_show_metadata(pf, uri).await?;
    catalog_page(pf, uri, show, offset, limit).await
}

/// A page of episodes in the order of the catalog.
async fn catalog_page(
    pf: &Pathfinder,
    uri: &str,
    show: Show,
    offset: u64,
    limit: u64,
) -> Result<ShowPage, SpotifyError> {
    let mut page = ShowPage {
        show,
        ..Default::default()
    };
    if limit == 0 || (!page.show.is_audiobook && !page.show.is_podcast) {
        return Ok(page);
    }
    let chunk = load_episode_chunk(pf, uri, &page.show, offset, limit).await?;
    page.total_episodes = chunk.total_episodes;
    page.next_offset = chunk.next_offset;
    page.episodes = chunk.episodes;
    Ok(page)
}

/// Loads a podcast's episodes oldest first. `offset` and `limit` page through
/// the ascending list, so `offset == 0` starts with the oldest episode.
/// Audiobooks keep the catalog chapter order.
pub async fn load_show_oldest(
    pf: &Pathfinder,
    uri: &str,
    offset: u64,
    limit: u64,
) -> Result<ShowPage, SpotifyError> {
    let show = load_show_metadata(pf, uri).await?;
    if limit == 0 || show.is_audiobook || !show.is_podcast {
        return catalog_page(pf, uri, show, offset, limit).await;
    }
    let mut page = ShowPage {
        show,
        ..Default::default()
    };
    let probe = load_episode_chunk(pf, uri, &page.show, 0, if offset == 0 { limit } else { 1 }).await?;
    page.total_episodes = probe.total_episodes;
    let Some((server_offset, take)) = oldest_page(page.total_episodes, offset, limit) else {
        return Ok(page);
    };
    page.episodes = if offset == 0 && take == page.total_episodes {
        oldest_first(probe.episodes)
    } else {
        let chunk = load_episode_chunk(pf, uri, &page.show, server_offset, take).await?;
        oldest_first(chunk.episodes)
    };
    page.next_offset = (offset.saturating_add(take) < page.total_episodes).then_some(offset.saturating_add(take));
    Ok(page)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ep(uri: &str, date: &str) -> Episode {
        Episode {
            uri: uri.into(),
            release_date: date.into(),
            ..Default::default()
        }
    }

    #[test]
    fn oldest_pages_map_to_the_tail_of_the_newest_first_listing() {
        assert_eq!(oldest_page(100, 0, 40), Some((60, 40)));
        assert_eq!(oldest_page(100, 40, 40), Some((20, 40)));
        assert_eq!(oldest_page(100, 80, 40), Some((0, 20)));
        assert_eq!(oldest_page(6, 0, 40), Some((0, 6)));
        assert_eq!(oldest_page(100, 100, 40), None);
        assert_eq!(oldest_page(0, 0, 40), None);
    }

    #[test]
    fn episodes_sort_oldest_first_with_undated_last() {
        let eps = vec![
            ep("c", "2026-12-03T00:00:00Z"),
            ep("none", ""),
            ep("a", "2026-10-01T00:00:00Z"),
            ep("b", "2026-11-02T00:00:00Z"),
        ];
        let order: Vec<_> = oldest_first(eps).into_iter().map(|e| e.uri).collect();
        assert_eq!(order, ["a", "b", "c", "none"]);
    }
}
