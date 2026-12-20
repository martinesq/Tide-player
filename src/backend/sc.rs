//! SoundCloud's side of the requests: anything about an `sc:` id, and the pages that
//! follow the source selector. See `crate::soundcloud`.

use super::*;
use crate::soundcloud::{self, Mode, is_id};

/// How long a hidden player is waited for, and how long a preloaded one is kept.
const PLAYER_LIMIT: std::time::Duration = std::time::Duration::from_secs(20);
const WARM_FOR: std::time::Duration = std::time::Duration::from_secs(10 * 60);
/// The next protected track, loaded ahead: its id, player and when.
static WARM: tokio::sync::Mutex<Option<(String, crate::drm::Player, std::time::Instant)>> = tokio::sync::Mutex::const_new(None);

/// SoundCloud's HLS segments as the stream to buffer.
pub(super) fn segments(list: Vec<(f64, String)>, duration_ms: u64) -> ResolvedStream {
    let (starts, urls) = list.into_iter().unzip();
    ResolvedStream { media: stream::Media::Segments(urls), starts: Some(starts), size: 0, duration_ms, user_agent: soundcloud::UA.to_owned(), loudness_db: None, opus: false }
}

fn collection(id: &str, list: soundcloud::List) -> Collection {
    Collection {
        id: id.to_owned(),
        is_album: list.is_album,
        save_id: None,
        mix: None,
        title: list.title,
        subtitle: list.subtitle,
        artists: list.owner.into_iter().collect(),
        description: list.description,
        thumbs: list.thumbs,
        count: Some(list.tracks.len() as u64),
        // Your own playlist's entries are named by their song: that's what removing takes.
        set_ids: list.tracks.iter().map(|t| (list.owned && !list.is_album).then(|| t.id.clone())).collect(),
        tracks: list.tracks,
        owned: false,
        sorts: Vec::new(),
    }
}

fn results(query: &str, found: soundcloud::Found) -> SearchResults {
    SearchResults {
        query: query.to_owned(),
        scope: ytm::Scope::Everywhere,
        tracks: found.tracks,
        tracks_more: None,
        tracks_more_loading: false,
        videos: Vec::new(),
        videos_more: None,
        videos_more_loading: false,
        albums: Vec::new(),
        artists: found.artists,
        playlists: found.playlists,
        community: Vec::new(),
        podcasts: Vec::new(),
        episodes: Vec::new(),
    }
}

impl Backend {
    /// Up to `max` results of one kind, from the sources showing.
    async fn search_all(&self, query: &str, kind: u8, max: usize, me: bool) -> anyhow::Result<(Vec<Track>, Vec<Card>)> {
        let mode = soundcloud::mode();
        if mode == Mode::Sc {
            return self.sc.search_kind(query, kind, max).await;
        }
        if mode == Mode::Ytm {
            return ytm::search_kind(&self.api, query, kind, max, me).await;
        }
        let (yt, theirs) = tokio::join!(ytm::search_kind(&self.api, query, kind, max, me), self.sc.search_kind(query, kind, max));
        let theirs = theirs.unwrap_or_else(|e| {
            log::warn!("SoundCloud search: {e:#}");
            Default::default()
        });
        let (mut tracks, mut cards) = yt?;
        tracks.extend(theirs.0);
        cards.extend(theirs.1);
        Ok((tracks, cards))
    }

    /// The first page at once: all of them take many requests, one after another.
    pub(super) async fn search_filtered(&self, query: String, kind: u8, me: bool) -> anyhow::Result<Resp> {
        const FIRST: usize = 20;
        if let Ok((tracks, cards)) = self.search_all(&query, kind, FIRST, me).await {
            let _ = self.tx.send(Resp::SearchAll { query: query.clone(), kind, tracks, cards });
            (self.wake)();
        }
        let (tracks, cards) = self.search_all(&query, kind, soundcloud::MOST_RESULTS, me).await?;
        Ok(Resp::SearchAll { query, kind, tracks, cards })
    }

    /// The answer to `req` when it's SoundCloud's, `None` when it's YouTube Music's.
    pub(super) async fn soundcloud(&self, req: &Req, me: bool) -> Option<anyhow::Result<Option<Resp>>> {
        let sc = &self.sc;
        let mode = soundcloud::mode();
        let answer: anyhow::Result<Option<Resp>> = match req {
            Req::ScSignIn(cookie) => match sc.set_cookie(cookie) {
                Ok(()) => sc.me().await.map(|a| Some(Resp::ScAccount(Some(a)))),
                Err(e) => Err(e),
            },
            Req::ScSignOut => {
                sc.sign_out();
                Ok(Some(Resp::ScAccount(None)))
            }
            Req::ScAccount => Ok(Some(Resp::ScAccount(sc.me().await.map_err(|e| log::info!("SoundCloud: {e:#}")).ok()))),
            Req::ScTab(tab) => {
                let cards = sc.tab(*tab).await;
                if let Err(e) = &cards {
                    log::warn!("SoundCloud {tab:?}: {e:#}");
                }
                Ok(Some(Resp::ScTab { tab: *tab, cards: cards.ok() }))
            }
            Req::Home(params) if mode == Mode::Sc => {
                let _ = params;
                sc.home().await.map(|shelves| Some(Resp::Home(ytm::HomePage { chips: Vec::new(), shelves, continuation: None })))
            }
            Req::Suggest { query, round } if mode == Mode::Sc => sc.suggestions(query).await.map(|terms| {
                let terms = terms.into_iter().map(|text| ytm::Suggestion { text, forget: None }).collect();
                Some(Resp::Suggest { query: query.clone(), round: *round, terms, hits: Vec::new() })
            }),
            // Both: YouTube Music's Home with SoundCloud's rows after it.
            Req::Home(None) if mode == Mode::Both => {
                let (yt, theirs) = tokio::join!(ytm::home(&self.api, None, me), sc.home());
                let theirs = theirs.unwrap_or_else(|e| {
                    log::warn!("SoundCloud home: {e:#}");
                    Vec::new()
                });
                yt.map(|mut page| {
                    page.shelves.extend(theirs);
                    Some(Resp::Home(page))
                })
            }
            Req::Search(query) if mode == Mode::Sc => sc.search(query).await.map(|f| Some(Resp::Search(results(query, f)))),
            Req::Search(query) if mode == Mode::Both => {
                let (yt, theirs) = tokio::join!(self.search(query.clone(), me), sc.search(query));
                let theirs = theirs.unwrap_or_else(|e| {
                    log::warn!("SoundCloud search: {e:#}");
                    Default::default()
                });
                yt.map(|mut resp| {
                    if let Resp::Search(found) = &mut resp {
                        found.tracks.extend(theirs.tracks);
                        found.artists.extend(theirs.artists);
                        found.playlists.extend(theirs.playlists);
                    }
                    Some(resp)
                })
            }
            Req::Album { id, load } | Req::Playlist { id, load, .. } if is_id(id) => {
                sc.list(id).await.map(|list| Some(Resp::Collection { load: *load, c: collection(id, list), more: false }))
            }
            Req::Artist(id) if is_id(id) => sc.artist(id).await.map(|a| {
                Some(Resp::Artist(ArtistPage {
                    id: id.clone(),
                    name: a.name,
                    banner: a.thumbs,
                    subscribers: a.followers,
                    subscribed: false,
                    channel_id: None,
                    mix: None,
                    asked: std::time::Instant::now(),
                    description: a.description,
                    top: a.top,
                    top_playlist: Some(id.replace("sc:user:", "sc:user-tracks:")),
                    releases: [("Playlists", a.lists), ("Likes", a.likes), ("Liked playlists", a.liked_lists)]
                        .into_iter()
                        .filter(|(_, cards)| !cards.is_empty())
                        .map(|(title, cards)| ArtistReleaseShelf { title: title.to_owned(), cards, load: ArtistReleaseLoad::Exhausted })
                        .collect(),
                    videos: Vec::new(),
                    library: Vec::new(),
                    playlists: Vec::new(),
                    similar: Vec::new(),
                }))
            }),
            Req::PlayCollection { target } => {
                let found = match target {
                    Target::Album(id) | Target::Playlist(id) if is_id(id) => sc.list(id).await.map(|l| (l.title, l.tracks)),
                    Target::Artist(id) if is_id(id) => sc.artist(id).await.map(|a| (a.name, a.top)),
                    Target::Song(t) if is_id(&t.id) => Ok((t.title.clone(), vec![t.clone()])),
                    _ => return None,
                };
                found.map(|(title, tracks)| Some(Resp::PlayQueue { target: target.clone(), title, tracks }))
            }
            Req::Radio { seed, smart, ask, .. } if is_id(seed) => {
                sc.related(seed).await.map(|tracks| Some(Resp::Radio { seed: seed.clone(), tracks, smart: *smart, ask: *ask }))
            }
            Req::Related { video_id, generation, epoch } if is_id(video_id) => {
                let shelves = sc.related(video_id).await.map(|tracks| {
                    let kind = model::ShelfKind::Songs { tracks, rows: 4 };
                    vec![model::Shelf { title: "Related tracks".into(), strapline: None, strap_thumb: None, own: false, kind }]
                });
                Ok(Some(Resp::Related { generation: *generation, epoch: *epoch, shelves: shelves.ok() }))
            }
            Req::Comments { video_id } if is_id(video_id) => {
                let page = sc.comments(video_id, None).await;
                Ok(Some(Resp::CommentsPage { token: format!("video:{video_id}"), page: page.ok() }))
            }
            Req::CommentsPage { token } if is_id(token) => {
                let page = sc.comments("", Some(token)).await;
                Ok(Some(Resp::CommentsPage { token: token.clone(), page: page.ok() }))
            }
            Req::Like { video_id, like } if is_id(video_id) => Ok(Some(match sc.set_like(video_id, *like).await {
                Ok(()) => Resp::Liked { video_id: video_id.clone(), like: *like, other: None },
                Err(e) => {
                    log::warn!("like={like} of {video_id}: {e:#}");
                    Resp::LikedMany { video_ids: Vec::new(), failed: vec![video_id.clone()], like: *like, others: Vec::new() }
                }
            })),
            Req::LikeMany { video_ids, like, .. } if video_ids.iter().any(|id| is_id(id)) => {
                let (mut done, mut failed) = (Vec::new(), Vec::new());
                for id in video_ids {
                    match is_id(id) && sc.set_like(id, *like).await.is_ok() {
                        true => done.push(id.clone()),
                        false => failed.push(id.clone()),
                    }
                }
                Ok(Some(Resp::LikedMany { video_ids: done, failed, like: *like, others: Vec::new() }))
            }
            Req::SongRating { video_id, round } if is_id(video_id) => {
                let rating = sc.liked(video_id).await.ok().map(|liked| if liked { ytm::SongRating::Like } else { ytm::SongRating::Indifferent });
                Ok(Some(Resp::SongRating { video_id: video_id.clone(), round: *round, rating }))
            }
            Req::Dislike { video_id, skip_generation } if is_id(video_id) => {
                Ok(Some(Resp::Disliked { video_id: video_id.clone(), skip_generation: *skip_generation, ok: false }))
            }
            Req::RemoveRating { video_id, was_disliked } if is_id(video_id) => {
                let ok = sc.set_like(video_id, false).await.is_ok();
                Ok(Some(Resp::RatingRemoved { video_id: video_id.clone(), was_disliked: *was_disliked, ok }))
            }
            Req::AddToPlaylist { playlist_id, tracks, .. } if is_id(playlist_id) || tracks.iter().any(|t| is_id(&t.id)) => {
                let video_ids: Vec<String> = tracks.iter().map(|t| t.id.clone()).collect();
                let added = match is_id(playlist_id) && video_ids.iter().all(|id| is_id(id)) {
                    true => sc.add_to_playlist(playlist_id, &video_ids).await,
                    false => Err(anyhow::anyhow!("SoundCloud and YouTube Music playlists only take their own songs")),
                };
                Ok(Some(Resp::AddedToPlaylist { id: playlist_id.clone(), video_ids, error: added.err().map(|e| format!("{e:#}")) }))
            }
            Req::RemoveFromPlaylist { playlist_id, items } if is_id(playlist_id) => {
                let ids: Vec<&str> = items.iter().map(|(id, _)| id.as_str()).collect();
                Ok(Some(match sc.remove_from_playlist(playlist_id, &ids).await {
                    Ok(()) => Resp::PlaylistChanged { id: playlist_id.clone(), change: PlaylistChange::Removed },
                    Err(e) => {
                        log::warn!("removing from playlist {playlist_id}: {e:#}");
                        Resp::RemoveFailed { id: playlist_id.clone(), error: crate::tr!("backend-remove-failed", error = e.to_string()) }
                    }
                }))
            }
            Req::CreatePlaylist { title, video_ids } if video_ids.iter().any(|id| is_id(id)) => match video_ids.iter().all(|id| is_id(id)) {
                true => sc.create_playlist(title, video_ids).await.map(|id| Some(Resp::PlaylistCreated { id, songs: video_ids.len() })),
                false => Err(anyhow::anyhow!("SoundCloud playlists only take SoundCloud songs")),
            },
            Req::Segments { video_id } if is_id(video_id) => Ok(Some(Resp::Segments { video_id: video_id.clone(), segments: Vec::new() })),
            Req::ArtistPicture { id, .. } if is_id(id) => Ok(None),
            _ => return None,
        };
        Some(answer)
    }

    /// A SoundCloud track's audio: its file, or the whole of its HLS stream.
    pub(super) async fn sc_stream(&self, track_id: &str) -> anyhow::Result<Found> {
        Ok(match self.sc.audio(track_id).await? {
            soundcloud::Audio::File { url, duration_ms } => Found::Url(Source::SoundCloud, self.sc_file(&url, duration_ms).await?),
            soundcloud::Audio::Hls { segments: list, duration_ms } => Found::Url(Source::SoundCloud, segments(list, duration_ms)),
            soundcloud::Audio::Protected { duration_ms } => Found::Saved(Shared::protected(track_id.to_owned(), duration_ms)),
        })
    }

    /// A hidden player with `track_id` loaded and paused at `at`. The process and the license
    /// are got at the same time.
    async fn sc_load(&self, track_id: &str, at: f64) -> anyhow::Result<crate::drm::Player> {
        let license = self.sc.license(track_id);
        let player = async {
            let player = crate::drm::Player::spawn(&self.data_dir.join("drm-player"))?;
            player.wait(PLAYER_LIMIT, |s| s.boot.is_some()).await?;
            anyhow::ensure!(player.state().boot == Some(true), "this computer's WebView2 can't play protected tracks (no Widevine)");
            Ok(player)
        };
        let ((url, token), mut player) = tokio::try_join!(license, player)?;
        player.send(serde_json::json!({ "load": { "url": url, "license": soundcloud::LICENSE, "token": token, "at": at } }));
        player.wait(PLAYER_LIMIT, |s| s.ready).await?;
        Ok(player)
    }

    /// Gets the next song's player ready ahead of time; dropped unused after a while.
    pub(super) fn sc_warm(&self, track_id: String) {
        let this = self.clone();
        tokio::spawn(async move {
            let made = {
                // Held while loading: a play of this track waits for it rather than make another.
                let mut warm = WARM.lock().await;
                if warm.as_ref().is_some_and(|(id, _, _)| *id == track_id) {
                    return;
                }
                *warm = None;
                match this.sc_load(&track_id, 0.0).await {
                    Ok(player) => {
                        let made = std::time::Instant::now();
                        *warm = Some((track_id, player, made));
                        made
                    }
                    Err(e) => return log::info!("protected track not preloaded: {e:#}"),
                }
            };
            tokio::time::sleep(WARM_FOR).await;
            WARM.lock().await.take_if(|(_, _, at)| *at == made);
        });
    }

    /// Starts the hidden player on a protected track, and keeps it in step with the engine
    /// until another song takes over.
    pub(super) async fn sc_protected(&self, shared: &Arc<Shared>, track_id: &str, generation: u64, at: std::time::Duration) -> anyhow::Result<()> {
        use std::sync::atomic::{AtomicU64, Ordering};
        use std::time::{Duration, Instant};
        // A newer start (the same song again, say) retires the player before it.
        static TURN: AtomicU64 = AtomicU64::new(0);
        let turn = TURN.fetch_add(1, Ordering::Relaxed) + 1;
        let warm = WARM.lock().await.take_if(|(id, player, made)| {
            let state = player.state();
            id == track_id && made.elapsed() < WARM_FOR && state.error.is_none() && !state.gone
        });
        let mut player = match warm {
            Some((_, mut player, _)) => {
                if !at.is_zero() {
                    player.send(serde_json::json!({ "seek": at.as_secs_f64() }));
                }
                player
            }
            None => self.sc_load(track_id, at.as_secs_f64()).await?,
        };
        player.engage();
        let mut volume = self.audio.gain();
        player.send(serde_json::json!({ "volume": volume }));

        let (this, mine) = (self.clone(), Arc::downgrade(shared));
        tokio::spawn(async move {
            let (mut playing, mut started, mut sought) = (false, false, Instant::now());
            loop {
                tokio::time::sleep(Duration::from_millis(50)).await;
                let current = this.current.lock().unwrap().as_ref().is_some_and(|(_, s)| std::ptr::eq(Arc::as_ptr(s), mine.as_ptr()));
                if !current || TURN.load(Ordering::Relaxed) != turn {
                    return;
                }
                let status = &this.audio.status;
                let wanted = status.wanted_gen.load(Ordering::Relaxed) == generation;
                let play = wanted && status.started(generation);
                started |= play;
                if play != playing {
                    playing = play;
                    player.send(serde_json::json!({ "playing": play }));
                }
                if this.audio.gain() != volume {
                    volume = this.audio.gain();
                    player.send(serde_json::json!({ "volume": volume }));
                }
                let state = player.state();
                // The engine's position is this song's once it has started it. A seek is
                // given time to land before the next.
                if started && wanted && sought.elapsed() > Duration::from_secs(2) {
                    let at = status.position_smooth().as_secs_f64();
                    if (at - state.time).abs() > 1.5 {
                        sought = Instant::now();
                        player.send(serde_json::json!({ "seek": at }));
                    }
                }
                if let Some(msg) = state.error.or_else(|| state.gone.then(|| "the protected-track player closed".to_owned())) {
                    log::warn!("protected track: {msg}");
                    let _ = this.tx.send(Resp::PlayError { generation, msg, offer_backup_at: None });
                    (this.wake)();
                    return;
                }
            }
        });
        Ok(())
    }

    pub(super) async fn sc_file(&self, url: &str, duration_ms: u64) -> anyhow::Result<ResolvedStream> {
        let (url, size) = stream::probe_feed(&self.http(), url, soundcloud::UA).await?;
        Ok(ResolvedStream { media: stream::Media::Feed(url), starts: None, size, duration_ms, user_agent: soundcloud::UA.to_owned(), loudness_db: None, opus: false })
    }
}
