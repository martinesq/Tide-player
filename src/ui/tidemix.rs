//! Tide Mix, the three clients together: their feeds, likes and search in one place, and
//! playlists of its own, kept on this computer, with songs from any of them.

use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, Mutex};

use egui::{Rect, Sense, Ui, Vec2, vec2};

use super::spotify::{self, CARD};
use super::widgets::pill;
use super::*;
use crate::model::{Card, ShelfKind, Target, Track};
use crate::soundcloud::Mode;
use crate::theme::{self, icon};

/// Back and forward among the screens a page of its own shows.
#[derive(Default)]
pub struct History<V> {
    now: V,
    back: Vec<V>,
    ahead: Vec<V>,
}

impl<V: Clone + PartialEq> History<V> {
    /// The screen on show: a new one is a step.
    pub fn seen(&mut self, view: &V) {
        if *view != self.now {
            self.back.push(std::mem::replace(&mut self.now, view.clone()));
            self.ahead.clear();
        }
    }

    pub fn back(&mut self, view: &mut V) -> bool {
        self.seen(view);
        let Some(to) = self.back.pop() else { return false };
        self.ahead.push(std::mem::replace(&mut self.now, to.clone()));
        *view = to;
        true
    }

    pub fn forward(&mut self, view: &mut V) -> bool {
        self.seen(view);
        let Some(to) = self.ahead.pop() else { return false };
        self.back.push(std::mem::replace(&mut self.now, to.clone()));
        *view = to;
        true
    }
}

#[derive(Default, Clone, PartialEq)]
pub enum View {
    #[default]
    Feed,
    Likes,
    Playlists,
    Playlist(usize),
    /// A Spotify list opened from the feed.
    Spotify,
}

#[derive(Clone)]
enum Load {
    Busy,
    Songs(Arc<Vec<Track>>),
    Shelves(Arc<Vec<(String, Vec<Card>)>>),
    Failed(String),
}

#[derive(Default)]
pub struct Mix {
    pub view: View,
    pub history: History<View>,
    loads: Arc<Mutex<HashMap<String, Load>>>,
    /// Which client's songs show: 0 all, then as `Mode::ALL`.
    client: usize,
    /// 0 as they came, 1 by title, 2 by artist.
    order: usize,
    filter: String,
    name: String,
    /// The delete button was pressed once.
    sure: Option<usize>,
    /// The last merged list, so thousands of songs aren't sorted every frame.
    merged: (String, Arc<Vec<Track>>),
}

impl Mix {
    pub fn go_home(&mut self) {
        self.view = View::Feed;
    }
}

/// A playlist waiting for its name.
pub enum Naming {
    NewMix(Vec<Track>),
    RenameMix(usize),
    NewSpotify(Vec<Track>),
    RenameSpotify(String),
}

/// The box that asks for it.
pub fn naming(app: &mut App, ctx: &egui::Context) {
    let Some((what, mut name)) = app.naming.take() else { return };
    let title = match what {
        Naming::RenameMix(_) | Naming::RenameSpotify(_) => crate::tr!("clients-rename"),
        _ => crate::tr!("clients-new-playlist"),
    };
    let (mut ok, mut cancel) = (false, false);
    let modal = egui::Modal::new(egui::Id::unique("name-playlist")).frame(super::notes::surface().inner_margin(22.0)).backdrop_color(theme::shade(0.55)).show(ctx, |ui| {
        ui.set_width(320.0);
        ui.label(egui::RichText::new(title).font(theme::bold(20.0)).color(theme::text()));
        ui.add_space(10.0);
        let typed = ui.add(egui::TextEdit::singleline(&mut name).hint_text(crate::tr!("clients-new-name")).desired_width(f32::INFINITY));
        ok = typed.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
        if !ok {
            typed.request_focus();
        }
        ui.add_space(12.0);
        ui.horizontal(|ui| {
            ok |= pill(ui, crate::tr!("clients-save"), None, true).clicked();
            cancel = pill(ui, crate::tr!("clients-cancel"), None, false).clicked();
        });
    });
    if cancel || (!ok && modal.should_close()) {
        return;
    }
    let typed = name.trim().to_owned();
    if !ok || typed.is_empty() {
        app.naming = Some((what, name));
        return;
    }
    match what {
        Naming::NewMix(tracks) => {
            let at = crate::tidelib::new_mix(&typed);
            crate::tidelib::add_to_mix(at, &tracks);
        }
        Naming::RenameMix(at) => crate::tidelib::rename_mix(at, &typed),
        Naming::NewSpotify(tracks) => {
            let ids = tracks.iter().filter_map(|t| spotify::bare_id(&t.id)).map(str::to_owned).collect();
            app.spotify.ask_change(spotify::Edit::Create(typed, ids));
        }
        Naming::RenameSpotify(id) => app.spotify.ask_change(spotify::Edit::Rename(id, typed)),
    }
}

fn mode_of(t: &Track) -> Mode {
    if crate::spotify_native::is_id(&t.id) {
        Mode::Spotify
    } else if crate::soundcloud::is_id(&t.id) {
        Mode::Sc
    } else {
        Mode::Ytm
    }
}

/// One list from each client's: as they came they take turns, newest first in each.
fn merge(lists: &[Arc<Vec<Track>>], client: usize, order: usize, filter: &str) -> Vec<Track> {
    let filter = filter.trim().to_lowercase();
    let longest = lists.iter().map(|l| l.len()).max().unwrap_or(0);
    let mut out: Vec<Track> = (0..longest)
        .flat_map(|i| lists.iter().filter_map(move |l| l.get(i)))
        .filter(|t| client == 0 || mode_of(t) == Mode::ALL[client - 1])
        .filter(|t| filter.is_empty() || t.title.to_lowercase().contains(&filter) || t.artist_line().to_lowercase().contains(&filter))
        .cloned()
        .collect();
    match order {
        1 => out.sort_by_cached_key(|t| t.title.to_lowercase()),
        2 => out.sort_by_cached_key(|t| (t.artist_line().to_lowercase(), t.title.to_lowercase())),
        _ => {}
    }
    out
}

/// What's kept under `key`, running `job` for it if nobody has.
fn fetch(app: &App, ctx: &egui::Context, key: &str, job: impl Future<Output = anyhow::Result<Load>> + Send + 'static) -> Load {
    let mut loads = app.tidemix.loads.lock().unwrap();
    if let Some(found) = loads.get(key) {
        return found.clone();
    }
    loads.insert(key.to_owned(), Load::Busy);
    let (out, ctx, key) = (app.tidemix.loads.clone(), ctx.clone(), key.to_owned());
    app.backend.spawn(async move {
        let done = job.await.unwrap_or_else(|e| {
            log::warn!("mix: {e:#}");
            Load::Failed(format!("{e:#}"))
        });
        out.lock().unwrap().insert(key, done);
        ctx.request_repaint();
    });
    Load::Busy
}

/// A row of songs or of cards, as cards.
fn shelves_of(shelves: Vec<crate::model::Shelf>) -> Vec<(String, Vec<Card>)> {
    shelves
        .into_iter()
        .map(|s| {
            let cards = match s.kind {
                ShelfKind::Cards(cards) => cards,
                ShelfKind::Songs { tracks, .. } => tracks.into_iter().map(card_of_song).collect(),
            };
            (s.title, cards)
        })
        .filter(|(_, cards)| !cards.is_empty())
        .collect()
}

fn card_of_song(t: Track) -> Card {
    Card { title: t.title.clone(), subtitle: t.artist_line(), thumbs: t.thumbs.clone(), round: false, links: t.artists.clone(), album: None, target: Target::Song(t) }
}

/// Spotify's songs for `key`, as Tide's.
fn spotify_songs(app: &mut App, ctx: &egui::Context, key: &str, what: spotify::What) -> Option<Load> {
    if !spotify::signed_in(app) {
        return None;
    }
    let songs = |tracks: &[crate::transfer::spotify::Track]| Load::Songs(Arc::new(tracks.iter().enumerate().map(|(i, t)| spotify::song(t, i)).collect()));
    Some(match spotify::load(app, ctx, key, what) {
        spotify::Load::Tracks(tracks) => {
            // Turned into Tide's once, not every frame.
            let mine = format!("sp:{key}:{}", tracks.len());
            let mut loads = app.tidemix.loads.lock().unwrap();
            loads.entry(mine).or_insert_with(|| songs(&tracks)).clone()
        }
        spotify::Load::Found(found) => {
            let mine = format!("sp:{key}");
            let mut loads = app.tidemix.loads.lock().unwrap();
            loads.entry(mine).or_insert_with(|| songs(&found.tracks)).clone()
        }
        spotify::Load::Failed(e) => Load::Failed(e),
        _ => Load::Busy,
    })
}

/// The three clients' likes, or what each found for `term`.
fn sources(app: &mut App, ctx: &egui::Context, term: Option<&str>) -> Vec<(Mode, Load)> {
    let mut out = Vec::new();
    let (api, sc, auth) = (app.backend.api(), app.backend.sc(), app.logged_in);
    match term {
        None => {
            if auth {
                out.push((Mode::Ytm, fetch(app, ctx, "yt:likes", async move { Ok(Load::Songs(Arc::new(crate::ytm::playlist(&api, super::lists::LIKED_MUSIC, true, None).await?.tracks))) })));
            }
            if sc.signed_in() {
                out.push((Mode::Sc, fetch(app, ctx, "sc:likes", async move { Ok(Load::Songs(Arc::new(sc.list(crate::soundcloud::LIKES).await?.tracks))) })));
            }
            if let Some(load) = spotify_songs(app, ctx, "list:liked", spotify::What::List(crate::transfer::spotify::Source::Liked)) {
                out.push((Mode::Spotify, load));
            }
        }
        Some(term) => {
            let q = term.to_owned();
            out.push((Mode::Ytm, fetch(app, ctx, &format!("yt:q:{term}"), async move { Ok(Load::Songs(Arc::new(crate::ytm::search_songs(&api, &q, auth).await?))) })));
            let q = term.to_owned();
            out.push((Mode::Sc, fetch(app, ctx, &format!("sc:q:{term}"), async move { Ok(Load::Songs(Arc::new(sc.search(&q).await?.tracks))) })));
            if let Some(load) = spotify_songs(app, ctx, &format!("q:{term}"), spotify::What::Search(term.to_owned())) {
                out.push((Mode::Spotify, load));
            }
        }
    }
    out
}

/// Songs to follow `seed`: in the Mix from all three clients, otherwise from Spotify alone.
/// YouTube Music's radio of it says what goes with it; the others are looked up from that.
pub fn radio(app: &mut App, seed: Track, ask: u64) {
    let signed = spotify::signed_in(app);
    let (backend, slot, auth) = (app.backend.clone(), app.spotify.client.clone(), app.logged_in);
    let (api, sc) = (backend.api(), backend.sc());
    let all = crate::soundcloud::mode() == Mode::All;
    let data_dir = backend.data_dir().to_path_buf();
    app.backend.spawn(async move {
        let query = format!("{} {}", seed.artist_line(), seed.title);
        let yt = async {
            let id = match mode_of(&seed) {
                Mode::Ytm => seed.id.clone(),
                _ => crate::ytm::search_songs(&api, &query, auth).await?.first().map(|t| t.id.clone()).unwrap_or_default(),
            };
            anyhow::ensure!(!id.is_empty(), "nothing like it on YouTube Music");
            crate::ytm::radio(&api, &id, None, auth, 25).await
        };
        let yt = yt.await.unwrap_or_else(|e| {
            log::warn!("radio: {e:#}");
            Vec::new()
        });
        let yt: Vec<Track> = yt.into_iter().filter(|t| !t.title.eq_ignore_ascii_case(&seed.title)).collect();
        let sp = async {
            if !signed {
                return None;
            }
            let client = {
                let mut slot = slot.lock().await;
                if slot.is_none() {
                    *slot = crate::transfer::spotify::Client::connect(&data_dir).await.ok().map(Arc::new);
                }
                slot.clone()?
            };
            // Alone, Spotify follows the radio from the top; in the Mix, further down it.
            let picks = yt.iter().skip(if all { 8 } else { 0 }).take(if all { 8 } else { 14 });
            let found = futures_util::future::join_all(picks.map(|t| {
                let (client, term) = (client.clone(), format!("{} {}", t.artist_line(), t.title));
                async move { client.search(&term).await }
            }))
            .await;
            let mut songs: Vec<_> = found.iter().filter_map(|f| f.as_ref().ok().and_then(|f| f.tracks.first().cloned())).collect();
            if songs.is_empty() {
                // Nothing to go by: more of the same artist.
                songs = client.search(&seed.artist_line()).await.ok().map(|f| f.tracks.to_vec()).unwrap_or_default();
            }
            Some(songs.iter().enumerate().map(|(i, t)| spotify::song(t, i)).collect::<Vec<_>>())
        }
        .await
        .unwrap_or_default();
        let tracks = if all {
            let sc_songs = async {
                let id = match mode_of(&seed) {
                    Mode::Sc => seed.id.clone(),
                    _ => sc.search(&query).await?.tracks.first().map(|t| t.id.clone()).unwrap_or_default(),
                };
                anyhow::ensure!(!id.is_empty(), "nothing like it on SoundCloud");
                sc.related(&id).await
            };
            let sc_songs = sc_songs.await.unwrap_or_else(|e| {
                log::warn!("radio: {e:#}");
                Vec::new()
            });
            log::info!("radio: {} yt, {} sc, {} spotify", yt.len(), sc_songs.len(), sp.len());
            let mut seen = std::collections::HashSet::from([seed.title.to_lowercase()]);
            let lists = [Arc::new(yt.into_iter().take(8).collect::<Vec<_>>()), Arc::new(sc_songs.into_iter().take(8).collect()), Arc::new(sp)];
            merge(&lists, 0, 0, "").into_iter().filter(|t| seen.insert(t.title.to_lowercase())).collect()
        } else {
            log::info!("radio: {} spotify", sp.len());
            sp
        };
        backend.answer(match tracks.is_empty() {
            true => crate::backend::Resp::RadioFailed { ask },
            false => crate::backend::Resp::Radio { seed: seed.id, tracks, smart: false, ask },
        });
    });
}

/// Tide's rows. The one clicked; `remove` offers taking a song out of the list shown.
fn rows(app: &mut App, ui: &mut Ui, tracks: &[Track], remove: bool) -> (Option<usize>, Option<usize>) {
    let accent = app.accent_color();
    let on = app.current().map(|t| t.id.clone());
    let playing = app.playing();
    let time = ui.input(|i| i.time);
    let (mut clicked, mut out) = (None, None);
    let mut acts = Vec::new();
    super::widgets::visible_rows(ui, tracks.len(), |ui, i| {
        let t = &tracks[i];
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
            remove: remove.then_some(i),
            queue_remove: None,
        };
        let row = super::widgets::track_row(ui, t, &opts, &mut acts);
        // Whose it is, on the corner of its cover.
        super::selector::badge(ui.painter(), row.rect.left_bottom() + vec2(52.0, -12.0), 7.0, mode_of(t));
        if row.clicked() {
            clicked = Some(i);
        }
    });
    for act in acts {
        match act {
            Action::RemoveFromPlaylist(at) if remove => out = at.first().copied(),
            act => app.actions.push(act),
        }
    }
    (clicked, out)
}

fn chips(ui: &mut Ui, names: &[&str], picked: &mut usize) {
    for (i, name) in names.iter().enumerate() {
        if pill(ui, name, None, *picked == i).clicked() {
            *picked = i;
        }
    }
}

/// Likes and search results: merged, filtered and ordered.
fn songs_page(app: &mut App, ui: &mut Ui, term: Option<String>) {
    ui.horizontal_wrapped(|ui| {
        chips(ui, &[crate::tr!("clients-all"), "YT Music", "SoundCloud", "Spotify"], &mut app.tidemix.client);
        ui.add_space(14.0);
        chips(ui, &[if term.is_some() { crate::tr!("clients-relevance") } else { crate::tr!("clients-recent") }, crate::tr!("clients-by-title"), crate::tr!("clients-by-artist")], &mut app.tidemix.order);
        ui.add_space(14.0);
        ui.add(egui::TextEdit::singleline(&mut app.tidemix.filter).hint_text(crate::tr!("clients-filter")).desired_width(180.0));
    });
    ui.add_space(12.0);
    let found = sources(app, ui.ctx(), term.as_deref());
    let mut lists = Vec::new();
    for (mode, load) in &found {
        match load {
            Load::Songs(songs) => lists.push(songs.clone()),
            Load::Failed(e) => spotify::failed(ui, &format!("{}: {e}", mode.label())),
            _ => {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label(egui::RichText::new(crate::tr!("clients-loading", client = mode.label())).color(theme::text_dim()));
                });
            }
        }
    }
    let key = format!("{term:?} {} {} {} {:?}", app.tidemix.client, app.tidemix.order, app.tidemix.filter, lists.iter().map(|l| (Arc::as_ptr(l) as usize, l.len())).collect::<Vec<_>>());
    if app.tidemix.merged.0 != key {
        if term.is_none() {
            // Likes, so their hearts show filled.
            app.liked.extend(lists.iter().flat_map(|l| l.iter().map(|t| t.id.clone())));
        }
        app.tidemix.merged = (key, Arc::new(merge(&lists, app.tidemix.client, app.tidemix.order, &app.tidemix.filter)));
    }
    let songs = app.tidemix.merged.1.clone();
    if songs.is_empty() {
        if found.iter().all(|(_, l)| !matches!(l, Load::Busy)) {
            spotify::failed(ui, if found.is_empty() { crate::tr!("clients-sign-in-any") } else { crate::tr!("clients-nothing") });
        }
        return;
    }
    if let (Some(i), _) = rows(app, ui, &songs, false) {
        app.play_list(songs.to_vec(), i);
    }
}

/// The feeds of the three, a row from each in turn.
fn feed(app: &mut App, ui: &mut Ui) {
    let (api, sc, auth) = (app.backend.api(), app.backend.sc(), app.logged_in);
    let ctx = ui.ctx().clone();
    let yt = fetch(app, &ctx, "yt:home", async move { Ok(Load::Shelves(Arc::new(shelves_of(crate::ytm::home(&api, None, auth).await?.shelves)))) });
    let sc = fetch(app, &ctx, "sc:home", async move {
        let mut shelves = shelves_of(sc.home().await?);
        if sc.signed_in()
            && let Ok(cards) = sc.tab(crate::soundcloud::Tab::Feed).await
            && !cards.is_empty()
        {
            shelves.insert(0, (crate::tr!("tide-sc-feed").to_owned(), cards));
        }
        Ok(Load::Shelves(Arc::new(shelves)))
    });
    let sp = spotify::signed_in(app).then(|| spotify::load(app, &ctx, "home", spotify::What::Home));

    let empty = Arc::new(Vec::new());
    let shelves = |load: &Load| if let Load::Shelves(s) = load { s.clone() } else { empty.clone() };
    let (yt_rows, sc_rows) = (shelves(&yt), shelves(&sc));
    let sp_rows = match &sp {
        Some(spotify::Load::Home(s)) => s.clone(),
        _ => Arc::new(Vec::new()),
    };
    let waiting = matches!(yt, Load::Busy) || matches!(sc, Load::Busy) || matches!(sp, Some(spotify::Load::Busy));
    for (mode, load) in [(Mode::Ytm, &yt), (Mode::Sc, &sc)] {
        if let Load::Failed(e) = load {
            spotify::failed(ui, &format!("{}: {e}", mode.label()));
        }
    }
    let longest = yt_rows.len().max(sc_rows.len()).max(sp_rows.len());
    for i in 0..longest {
        for (mode, row) in [(Mode::Sc, sc_rows.get(i)), (Mode::Ytm, yt_rows.get(i))] {
            if let Some((title, cards)) = row {
                shelf(app, ui, mode, i, title, cards);
            }
        }
        if let Some(row) = sp_rows.get(i) {
            let cards: Vec<Card> = row.cards.iter().map(|c| spotify::card_of(&c.uri, &c.name, &c.by, c.art.as_deref())).collect();
            shelf(app, ui, Mode::Spotify, i, &row.title, &cards);
        }
    }
    if waiting {
        spotify::waiting(ui);
    }
}

fn shelf(app: &mut App, ui: &mut Ui, mode: Mode, i: usize, title: &str, cards: &[Card]) {
    let id = format!("mix-{}-{i}", mode.key());
    let arrows = super::widgets::shelf_arrows(ui, &id, false);
    let (left, right) = super::widgets::shelf_header(ui, title, Some(mode.label()), None, Some(arrows));
    let before = app.spotify.view.clone();
    let mut acts = Vec::new();
    super::widgets::h_scroll(ui, &id, right as i32 - left as i32, cards.len(), CARD, 18.0, |ui| {
        ui.spacing_mut().item_spacing.x = 18.0;
        for card in cards {
            if mode == Mode::Spotify {
                spotify::show_card(app, ui, card);
            } else {
                super::widgets::card(ui, card, CARD, false, None, &mut acts);
            }
        }
    });
    app.actions.append(&mut acts);
    if app.spotify.view != before {
        app.tidemix.view = View::Spotify;
    }
}

impl Mix {
    /// Its Spotify screen is up, which gets the player ready.
    pub(super) fn shows_spotify(&self) -> bool {
        self.view == View::Spotify
    }
}

/// The sidebar's places: icon, name, and whether it's the one on show.
pub fn places(app: &App) -> [(char, &'static str, bool); 4] {
    let v = &app.tidemix.view;
    let home = app.page == Page::Home;
    [
        (icon::HOUSE, crate::tr!("settings-home"), home && matches!(v, View::Feed | View::Spotify)),
        (icon::SEARCH, crate::tr!("clients-search"), matches!(app.page, Page::Search(_))),
        (icon::HEART, crate::tr!("nav-liked-songs"), home && *v == View::Likes),
        (icon::LIBRARY, crate::tr!("clients-playlists"), home && matches!(v, View::Playlists | View::Playlist(_))),
    ]
}

/// `false`: nothing to go to, the search box takes the keyboard instead.
pub fn open_place(app: &mut App, i: usize) -> bool {
    if i < 2 {
        app.search_text.clear();
    }
    app.tidemix.view = match i {
        0 => View::Feed,
        1 => {
            app.search_refocus = true;
            return false;
        }
        2 => View::Likes,
        _ => View::Playlists,
    };
    true
}

/// What the top bar calls the screen on show.
pub fn title(app: &App) -> Option<&'static str> {
    match app.tidemix.view {
        View::Feed => Some(crate::tr!("settings-home")),
        View::Likes => Some(crate::tr!("nav-liked-songs")),
        View::Playlists => Some(crate::tr!("clients-playlists")),
        View::Playlist(_) | View::Spotify => None,
    }
}

/// One of Tide's own playlists as a card, for the menu and dialog every playlist gets.
pub(super) fn card(at: usize, list: &crate::tidelib::Mixed) -> Card {
    Card {
        title: list.name.clone(),
        subtitle: String::new(),
        thumbs: list.tracks.first().map(|t| t.thumbs.clone()).unwrap_or_default(),
        target: Target::Playlist(format!("mix:{at}")),
        round: false,
        links: Vec::new(),
        album: None,
    }
}

/// Right-click: the menu a YouTube Music or SoundCloud playlist has.
fn list_menu(app: &mut App, resp: &egui::Response, at: usize, list: &crate::tidelib::Mixed) {
    let mut acts = Vec::new();
    resp.context_menu(|ui| super::widgets::card_menu_contents(ui, &card(at, list), false, Some(list.pinned), &mut acts));
    for act in acts {
        match act {
            Action::PlayCollection(_, shuffle) if !list.tracks.is_empty() => {
                if shuffle {
                    app.play_shuffled(list.tracks.clone(), None);
                } else {
                    app.play_list(list.tracks.clone(), 0);
                }
            }
            Action::Open(_) => {
                app.tidemix.view = View::Playlist(at);
                app.actions.push(Action::Go(Page::Home));
            }
            Action::Pin(_, on) => crate::tidelib::pin_mix(at, on),
            _ => {}
        }
    }
}

/// Tide's playlists in the order shown: the pinned ones first.
fn shown(lists: &[crate::tidelib::Mixed]) -> Vec<usize> {
    let mut order: Vec<usize> = (0..lists.len()).collect();
    order.sort_by_key(|&i| !lists[i].pinned);
    order
}

/// The sidebar's list of Tide's own playlists, each with its first song's cover.
pub fn playlists(app: &mut App, ui: &mut Ui) {
    egui::ScrollArea::vertical().id_salt("mix-side").show(ui, |ui| {
        let lists = crate::tidelib::mixes();
        for i in shown(&lists) {
            let list = &lists[i];
            let (r, resp) = ui.allocate_exact_size(vec2(ui.available_width(), 46.0), Sense::click());
            let resp = super::widgets::named(resp, &list.name).on_hover_cursor(egui::CursorIcon::PointingHand);
            if app.tidemix.view == View::Playlist(i) || resp.hovered() {
                ui.painter().rect_filled(r, 8.0, theme::glass(0.08));
            }
            let art = Rect::from_min_size(r.min + vec2(5.0, 5.0), Vec2::splat(36.0));
            match list.tracks.iter().find(|t| !t.thumbs.is_empty()) {
                Some(t) => super::widgets::paint_cover(ui, art, &t.thumbs, 5.0, 1.0),
                None => {
                    ui.painter().rect_filled(art, 5.0, theme::glass(0.08));
                    super::widgets::icon_at(ui, art.center(), icon::MUSIC, 17.0, theme::text_dim());
                }
            }
            super::widgets::text_at(ui, egui::pos2(art.right() + 10.0, art.top() + 9.0), &list.name, theme::regular(13.5), theme::text(), r.right() - art.right() - 16.0);
            list_menu(app, &resp, i, list);
            if resp.clicked() {
                app.tidemix.view = View::Playlist(i);
                app.actions.push(Action::Go(Page::Home));
            }
        }
    });
}

fn playlists_page(app: &mut App, ui: &mut Ui) {
    ui.horizontal(|ui| {
        let typed = ui.add(egui::TextEdit::singleline(&mut app.tidemix.name).hint_text(crate::tr!("clients-new-name")).desired_width(300.0));
        let enter = typed.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
        if (pill(ui, crate::tr!("clients-create"), Some(icon::LIST_PLUS), true).clicked() || enter) && !app.tidemix.name.trim().is_empty() {
            let at = crate::tidelib::new_mix(app.tidemix.name.trim());
            app.tidemix.name.clear();
            app.tidemix.view = View::Playlist(at);
        }
    });
    ui.add_space(14.0);
    let lists = crate::tidelib::mixes();
    if lists.is_empty() {
        spotify::failed(ui, crate::tr!("clients-no-playlists"));
    }
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = vec2(18.0, 18.0);
        for i in shown(&lists) {
            let list = &lists[i];
            ui.vertical(|ui| {
                ui.set_width(CARD);
                let (r, resp) = ui.allocate_exact_size(Vec2::splat(CARD), Sense::click());
                let thumbs = list.tracks.first().map(|t| t.thumbs.clone()).unwrap_or_default();
                super::widgets::paint_cover(ui, r, &thumbs, theme::card_radius(), 1.0);
                let name = ui.add(egui::Label::new(egui::RichText::new(&list.name).font(theme::semibold(14.0)).color(theme::text())).truncate().sense(Sense::click()));
                ui.label(egui::RichText::new(crate::tr!("clients-song-count", count = list.tracks.len()).to_string()).font(theme::regular(12.5)).color(theme::text_dim()));
                let resp = resp.on_hover_cursor(egui::CursorIcon::PointingHand).union(name);
                list_menu(app, &resp, i, list);
                if resp.clicked() {
                    app.tidemix.view = View::Playlist(i);
                }
            });
        }
    });
}

fn playlist_page(app: &mut App, ui: &mut Ui, at: usize) {
    let Some(list) = crate::tidelib::mixes().into_iter().nth(at) else {
        app.tidemix.view = View::Playlists;
        return;
    };
    super::pages::page_title(ui, &list.name);
    let count = |mode: Mode| list.tracks.iter().filter(|t| mode_of(t) == mode).count();
    ui.label(egui::RichText::new(crate::tr!("clients-breakdown", count = list.tracks.len(), ytm = count(Mode::Ytm), sc = count(Mode::Sc), spotify = count(Mode::Spotify)).to_string()).color(theme::text_dim()));
    ui.add_space(10.0);
    ui.horizontal(|ui| {
        if pill(ui, crate::tr!("ui-play"), Some(icon::PLAY), true).clicked() && !list.tracks.is_empty() {
            app.play_list(list.tracks.clone(), 0);
        }
        if pill(ui, crate::tr!("clients-rename"), None, false).clicked() {
            app.actions.push(Action::NamePlaylist(Naming::RenameMix(at), list.name.clone()));
        }
        if pill(ui, if app.tidemix.sure == Some(at) { crate::tr!("clients-delete-sure") } else { crate::tr!("clients-delete") }, Some(icon::TRASH_2), false).clicked() {
            let sure = app.tidemix.sure == Some(at);
            if sure {
                crate::tidelib::delete_mix(at);
                app.tidemix.view = View::Playlists;
            }
            app.tidemix.sure = (!sure).then_some(at);
        }
    });
    ui.add_space(12.0);
    if list.tracks.is_empty() {
        spotify::failed(ui, crate::tr!("clients-empty-playlist"));
        return;
    }
    let (clicked, remove) = rows(app, ui, &list.tracks, true);
    if let Some(i) = remove {
        crate::tidelib::remove_from_mix(at, i);
    } else if let Some(i) = clicked {
        app.play_list(list.tracks.clone(), i);
    }
}

pub fn page(app: &mut App, ui: &mut Ui) {
    // Typed in the box at the top.
    if let Page::Search(term) = app.page.clone() {
        return songs_page(app, ui, Some(term));
    }
    let view = app.tidemix.view.clone();
    if view != View::Spotify {
        spotify::account_for_mix(app, ui.ctx());
    }
    if matches!(view, View::Feed | View::Likes) && pill(ui, crate::tr!("clients-refresh"), None, false).clicked() {
        app.tidemix.loads.lock().unwrap().clear();
    }
    app.tidemix.history.seen(&app.tidemix.view);
    match view {
        View::Feed => feed(app, ui),
        View::Likes => songs_page(app, ui, None),
        View::Playlists => playlists_page(app, ui),
        View::Playlist(at) => playlist_page(app, ui, at),
        View::Spotify => spotify::page(app, ui),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pinned_playlists_come_first_and_keep_their_order() {
        let list = |pinned| crate::tidelib::Mixed { name: String::new(), tracks: Vec::new(), pinned };
        assert_eq!(shown(&[list(false), list(true), list(false), list(true)]), [1, 3, 0, 2]);
    }

    fn t(id: &str, title: &str) -> Track {
        serde_json::from_value(serde_json::json!({ "id": id, "title": title, "artists": [], "album": null, "duration": null, "thumbs": [], "track_nr": null, "plays": null, "music_video": false, "video": false, "explicit": false })).unwrap()
    }

    #[test]
    fn the_clients_lists_take_turns_and_filter() {
        let lists = [Arc::new(vec![t("a", "Zeta"), t("b", "Alfa")]), Arc::new(vec![t("sp:c", "Mora")])];
        let ids = |l: Vec<Track>| l.into_iter().map(|t| t.id).collect::<Vec<_>>();
        assert_eq!(ids(merge(&lists, 0, 0, "")), ["a", "sp:c", "b"]);
        assert_eq!(ids(merge(&lists, 0, 1, "")), ["b", "sp:c", "a"]);
        assert_eq!(ids(merge(&lists, 3, 0, "")), ["sp:c"]);
        assert_eq!(ids(merge(&lists, 0, 0, " al")), ["b"]);
    }

    #[test]
    fn back_and_forward_walk_the_screens() {
        let (mut h, mut view) = (History::<u8>::default(), 0);
        for next in [1, 2] {
            view = next;
            h.seen(&view);
        }
        assert!(h.back(&mut view) && view == 1);
        assert!(h.back(&mut view) && view == 0);
        assert!(!h.back(&mut view));
        assert!(h.forward(&mut view) && view == 1);
        view = 5;
        assert!(!h.forward(&mut view) && view == 5);
    }
}
