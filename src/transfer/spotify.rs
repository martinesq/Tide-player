//! Spotify's library, search, Home and playlists, read by the engine in `tide-core` (the one
//! Mystify uses) with the account Tide signed in to (`tide_core::AuthSession`). Songs are
//! played by `crate::spotify_native`, which uses the same engine.

use std::path::Path;
use std::sync::Arc;

use anyhow::{Context, Result, bail};
use tide_core::catalog::{self, ImageSet, LibraryKind, PlaylistPage};
use tide_core::{ApiClient, AuthSession, Pathfinder, SpClient, actions};

pub mod canvas;
mod edit;

/// Album art, 300 px: the sharpest size the rows and cards ask for; 640 px costs the GPU for nothing.
const ART: u32 = 300;
/// How many songs of a list `head` shows first.
const HEAD: usize = 50;

/// Whether Spotify is signed in: its session is saved.
pub fn signed_in() -> bool {
    AuthSession::saved().is_some()
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub struct Track {
    pub name: String,
    pub artists: Vec<String>,
    /// A file from someone's computer, not a Spotify song: just a title and an artist.
    #[serde(default)]
    pub local: bool,
    /// Album art, about 64 px.
    #[serde(default)]
    pub art: Option<String>,
    /// Length in seconds, when Spotify gives one.
    #[serde(default)]
    pub duration: Option<u32>,
    /// `spotify:track:<id>`, to play that very song.
    #[serde(default)]
    pub uri: Option<String>,
    /// Its place in the playlist it came from, to take it out or move it.
    #[serde(default)]
    pub uid: Option<String>,
}

impl Track {
    pub fn artist_line(&self) -> String {
        self.artists.join(", ")
    }
}

pub struct Found {
    pub tracks: Arc<Vec<Track>>,
    pub artists: Vec<Card>,
    pub albums: Vec<Card>,
    pub playlists: Vec<Card>,
}

pub struct Playlist {
    pub name: String,
    pub tracks: Vec<Track>,
    /// Removed songs, podcast episodes and other items with no title or artist.
    pub skipped: usize,
}

/// What to transfer.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum Source {
    Playlist(String),
    /// An artist the user follows: their top songs.
    Artist(String),
    /// The signed-in user's Liked Songs.
    Liked,
}

impl Source {
    /// An open.spotify.com playlist link, a `spotify:playlist:` URI, or a bare id.
    pub fn parse(link: &str) -> Result<Self> {
        let link = link.trim();
        if link.ends_with("/collection/tracks") {
            return Ok(Self::Liked);
        }
        let id = if let Some(rest) = link.strip_prefix("spotify:playlist:") {
            rest
        } else if let Some((_, rest)) = link.split_once("://") {
            let (host, path) = rest.split_once('/').unwrap_or((rest, ""));
            anyhow::ensure!(matches!(host, "open.spotify.com" | "www.open.spotify.com"), crate::tr!("transfer-error-not-spotify-link"));
            let path = path.split(['?', '#']).next().unwrap_or("");
            let parts: Vec<&str> = path.split('/').filter(|p| !p.is_empty() && !p.starts_with("intl-")).collect();
            match parts[..] {
                ["playlist", id] => id,
                _ => bail!(crate::tr!("transfer-error-not-playlist-link")),
            }
        } else {
            link
        };
        anyhow::ensure!(id.len() == 22 && id.bytes().all(|b| b.is_ascii_alphanumeric()), crate::tr!("transfer-error-not-spotify-playlist"));
        Ok(Self::Playlist(id.to_owned()))
    }

    /// The key saved progress is filed under.
    pub fn key(&self) -> &str {
        match self {
            Self::Playlist(id) | Self::Artist(id) => id,
            Self::Liked => "liked",
        }
    }
}

/// A playlist in the user's library, as the source list shows it.
#[derive(Clone, Debug)]
pub struct Entry {
    pub source: Source,
    pub name: String,
    pub owner: String,
    pub count: Option<usize>,
    pub art: Option<String>,
}

/// The signed-in user: their name and library.
pub struct Account {
    pub name: String,
    /// The profile picture, about 300 px.
    pub avatar: Option<String>,
    pub library: Vec<Entry>,
}

/// One of Home's rows.
pub struct Shelf {
    pub title: String,
    pub cards: Vec<Card>,
}

pub struct Card {
    /// `spotify:{playlist,album,artist,track}:<id>`, or the liked songs' own.
    pub uri: String,
    pub name: String,
    pub by: String,
    pub art: Option<String>,
}

/// The engine for the signed-in account: its API, page loaders and the user's name.
pub struct Client {
    api: ApiClient,
    pf: Pathfinder,
    sp: SpClient,
    /// The user's Spotify name (`spotify:user:…` is the viewer's own).
    viewer: Option<String>,
}

impl Client {
    /// The engine for the Spotify account Tide is signed in to. Errors when nobody is.
    pub async fn connect(_data_dir: &Path) -> Result<Self> {
        let session = AuthSession::from_default().await.context(crate::tr!("transfer-error-library-sign-in"))?;
        let api = ApiClient::from_session(&session);
        let viewer = actions::load_profile(&api).await.ok().map(|p| p.username).filter(|u| !u.is_empty());
        Ok(Self { pf: Pathfinder::new(api.clone()), sp: SpClient::new(api.clone()), api, viewer })
    }

    /// The signed-in user's name and their playlists, Liked Songs first.
    pub async fn account(&self) -> Result<Account> {
        let profile = actions::load_profile(&self.api).await.ok();
        let avatar = profile.as_ref().and_then(|p| p.avatar.pick(ART));
        let name = profile.map(|p| if p.display_name.is_empty() { p.username } else { p.display_name }).unwrap_or_default();
        let library = catalog::load_library_v3(&self.pf, self.viewer.as_deref()).await.context(crate::tr!("transfer-error-library-sign-in"))?;
        let mut entries: Vec<Entry> = library
            .items
            .iter()
            .filter_map(|item| {
                let count = item.count.map(|c| c as usize);
                match item.kind {
                    LibraryKind::LikedSongs => Some(Entry { source: Source::Liked, name: crate::tr!("transfer-liked-songs").to_owned(), owner: String::new(), count, art: None }),
                    LibraryKind::Artist => Some(Entry { source: Source::Artist(id_of(&item.uri)?), name: item.name.clone(), owner: String::new(), count: None, art: item.art.pick(ART) }),
                    LibraryKind::Playlist => Some(Entry {
                        source: Source::Playlist(id_of(&item.uri)?),
                        name: item.name.clone(),
                        owner: item.subtitle.clone(),
                        count,
                        art: item.art.pick(ART),
                    }),
                    _ => None,
                }
            })
            .collect();
        if !entries.iter().any(|e| e.source == Source::Liked) {
            entries.insert(0, Entry { source: Source::Liked, name: crate::tr!("transfer-liked-songs").to_owned(), owner: String::new(), count: None, art: None });
        }
        Ok(Account { name, avatar, library: entries })
    }

    /// The web player's Home: its rows of playlists, albums and artists.
    pub async fn home(&self) -> Result<Vec<Shelf>> {
        let home = catalog::load_home_tz(&self.pf, "", "UTC").await?;
        let shelves: Vec<Shelf> = home
            .sections
            .iter()
            .map(|s| Shelf { title: s.title.clone(), cards: s.cards.iter().map(card).collect() })
            .filter(|s| !s.cards.is_empty())
            .collect();
        anyhow::ensure!(!shelves.is_empty(), "Spotify's Home came back empty");
        Ok(shelves)
    }

    /// A list's first songs and how long it is, to show something while the rest comes.
    pub async fn head(&self, source: &Source) -> Result<(Vec<Track>, usize)> {
        if let Source::Artist(_) = source {
            let tracks = self.artist(source).await?;
            let total = tracks.len();
            return Ok((tracks.into_iter().take(HEAD).collect(), total));
        }
        let page = self.load(source).await?;
        let total = page.tracks.len();
        let tracks = songs(&page).into_iter().take(HEAD).collect();
        Ok((tracks, total))
    }

    /// What matches `term`, as the web player's own search lists it.
    pub async fn search(&self, term: &str) -> Result<Found> {
        let found = catalog::load_search(&self.pf, term).await?;
        let tracks = found.tracks.iter().map(|t| song(t, None)).collect();
        let cards = |list: &[catalog::Card]| list.iter().map(card).collect();
        Ok(Found { tracks: Arc::new(tracks), artists: cards(&found.artists), albums: cards(&found.albums), playlists: cards(&found.playlists) })
    }

    /// The signed-in user's Liked Songs.
    pub async fn liked(&self, on_progress: impl Fn(usize, usize)) -> Result<Playlist> {
        let page = self.load(&Source::Liked).await?;
        let tracks = songs(&page);
        on_progress(tracks.len(), tracks.len());
        Ok(Playlist { name: crate::tr!("transfer-liked-songs").to_owned(), tracks, skipped: 0 })
    }

    /// The whole playlist.
    pub async fn playlist(&self, id: &str, on_progress: impl Fn(usize, usize)) -> Result<Playlist> {
        let page = self.load(&Source::Playlist(id.to_owned())).await?;
        let tracks = songs(&page);
        on_progress(tracks.len(), tracks.len());
        let name = page.title.trim().to_owned();
        anyhow::ensure!(!name.is_empty(), "Spotify returned no playlist name");
        Ok(Playlist { name, tracks, skipped: 0 })
    }

    /// A playlist's name, owner, size and cover.
    pub async fn playlist_info(&self, id: &str) -> Result<Entry> {
        let page = self.load(&Source::Playlist(id.to_owned())).await?;
        Ok(Entry {
            source: Source::Playlist(id.to_owned()),
            name: page.title.trim().to_owned(),
            owner: page.owner.clone(),
            count: Some(page.tracks.len()),
            art: page.art.pick(ART),
        })
    }

    /// An artist's top songs, as the artist's page lists them.
    pub async fn artist(&self, source: &Source) -> Result<Vec<Track>> {
        let Source::Artist(id) = source else { bail!("not an artist") };
        let artist = catalog::load_artist(&self.pf, &format!("spotify:artist:{id}")).await?;
        Ok(artist.top_tracks.iter().map(|t| song(t, None)).collect())
    }

    async fn load(&self, source: &Source) -> Result<PlaylistPage> {
        match source {
            Source::Artist(_) => bail!("artists have no playlist page"),
            Source::Liked => catalog::load_liked_songs_for(&self.sp, &self.api, self.viewer.as_deref()).await,
            Source::Playlist(id) => catalog::load_playlist_for(&self.sp, &self.api, &format!("spotify:playlist:{id}"), self.viewer.as_deref()).await,
        }
        .map_err(Into::into)
    }
}

/// `spotify:playlist:<id>` → `<id>`.
fn id_of(uri: &str) -> Option<String> {
    uri.rsplit(':').next().filter(|id| !id.is_empty()).map(str::to_owned)
}

fn art(set: &ImageSet) -> Option<String> {
    set.pick(ART)
}

fn card(c: &catalog::Card) -> Card {
    Card { uri: c.uri.clone(), name: c.title.clone(), by: c.subtitle.clone(), art: art(&c.art) }
}

fn song(t: &catalog::Track, uid: Option<String>) -> Track {
    Track {
        name: t.title.clone(),
        artists: t.artists.iter().map(|a| a.name.clone()).collect(),
        local: false,
        art: art(&t.art),
        duration: Some((t.duration_ms / 1000) as u32),
        uri: Some(t.uri.clone()),
        uid,
    }
}

/// A page's songs, each with its place in the list.
fn songs(page: &PlaylistPage) -> Vec<Track> {
    page.tracks.iter().enumerate().map(|(i, t)| song(t, page.uids.get(i).cloned())).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sources() {
        let id = "37i9dQZF1DXcBWIGoYBM5M";
        assert_eq!(Source::parse(&format!("https://open.spotify.com/intl-es/playlist/{id}?si=x")).unwrap(), Source::Playlist(id.into()));
        assert_eq!(Source::parse(&format!("spotify:playlist:{id}")).unwrap(), Source::Playlist(id.into()));
        assert_eq!(Source::parse("https://open.spotify.com/collection/tracks").unwrap(), Source::Liked);
        assert!(Source::parse("https://example.com/playlist/37i9dQZF1DXcBWIGoYBM5M").is_err());
    }

    #[test]
    fn ids_come_from_uris() {
        assert_eq!(id_of("spotify:playlist:37i9dQZF1DXcBWIGoYBM5M").as_deref(), Some("37i9dQZF1DXcBWIGoYBM5M"));
        assert_eq!(id_of("spotify:playlist:"), None);
    }

    /// Against Spotify itself, with the account signed in on this computer: run with
    /// `cargo test live -- --ignored --nocapture`.
    #[tokio::test]
    #[ignore = "needs a Spotify account signed in on this computer"]
    async fn live_library_search_and_lists() {
        let dir = crate::data_dir();
        tide_core::user_data::set_data_dir(dir.clone());
        let client = Client::connect(&dir).await.expect("connect");
        let account = client.account().await.expect("account");
        println!("account {} with {} lists", account.name, account.library.len());
        let liked = client.liked(|_, _| {}).await.expect("liked");
        println!("liked songs: {}", liked.tracks.len());
        let found = client.search("Recuerdo Wisin").await.expect("search");
        println!("search tracks: {}, playlists: {}", found.tracks.len(), found.playlists.len());
        let home = client.home().await.expect("home");
        println!("home shelves: {}", home.len());
        if let Some(entry) = account.library.iter().find(|e| matches!(e.source, Source::Playlist(_))) {
            let Source::Playlist(id) = &entry.source else { unreachable!() };
            let list = client.playlist(id, |_, _| {}).await.expect("playlist");
            println!("playlist {:?}: {} songs", list.name, list.tracks.len());
        }
    }
}
