//! SoundCloud's part of the app's state, and changing client (see `super::selector`).
//! SoundCloud's state. The music itself comes through `crate::soundcloud`.

use egui::{Rect, Ui};

use super::widgets;
use super::*;
use crate::theme::{self, icon};
use crate::soundcloud::{self, Mode, Tab};

pub fn label(tab: Tab) -> &'static str {
    match tab {
        Tab::Feed => crate::tr!("tide-sc-feed"),
        Tab::Playlists => crate::tr!("nav-playlists"),
        Tab::Albums => LibTab::Albums.label(),
        Tab::Stations => crate::tr!("tide-sc-stations"),
        Tab::Following => crate::tr!("tide-sc-following"),
    }
}

/// SoundCloud's entries in the sidebar.
pub fn nav_items(mode: Mode) -> Vec<(char, &'static str, Page)> {
    let likes = (icon::HEART, crate::tr!("nav-liked-songs"), Page::Playlist(soundcloud::LIKES.into()));
    let feed = (icon::USERS, label(Tab::Feed), Page::Sc(Tab::Feed));
    match mode {
        Mode::Ytm | Mode::Spotify | Mode::All => Vec::new(),
        // Albums, stations and following are chips on these pages: the list of playlists
        // below needs the room.
        Mode::Sc => vec![
            feed,
            likes,
            (icon::LIBRARY, label(Tab::Playlists), Page::Sc(Tab::Playlists)),
            (icon::HISTORY, LibTab::History.label(), Page::Playlist(soundcloud::HISTORY.into())),
        ],
    }
}

impl App {
    pub(super) fn set_source(&mut self, mode: Mode) {
        let from = soundcloud::mode();
        soundcloud::set_mode(mode);
        self.swap_queue(from, mode);
        // Spotify's player stays while its song is on (what was loaded always does). Asked after
        // the swap, which a paused song doesn't come through.
        if matches!(mode, Mode::Ytm | Mode::Sc) && !self.current().is_some_and(|t| crate::spotify_player::is_id(&t.id)) {
            self.spotify.stop();
        }
        self.home = None;
        // The other source's Home, if still on its way, is dropped: ask again.
        self.home_loading = false;
        self.search = None;
        self.search_full = None;
        self.search_full_asked = None;
        self.sc_pages.clear();
        self.ask_soundcloud();
        if self.page == Page::Home {
            self.refresh();
        } else {
            self.go(Page::Home);
        }
    }

    /// Who's signed in, when SoundCloud is showing.
    /// The sidebar's account row when only SoundCloud shows: who, or the way in.
    pub(super) fn sc_account_row(&mut self, ui: &mut Ui, face: Rect, resp: egui::Response, name_at: egui::Pos2, width: f32, a: f32) {
        let account = self.sc_account.as_ref();
        let name = account.map_or(crate::tr!("tide-sc-sign-in"), |a| a.name.as_str());
        if a > 0.0 {
            widgets::text_at(ui, name_at, name, theme::semibold(13.0), theme::with_alpha(theme::text(), a), width);
        }
        match account.and_then(|a| a.avatar.clone()) {
            Some(url) => widgets::paint_cover(ui, face, &[crate::model::Thumb { url, width: 500, height: 500 }], face.width() / 2.0, 1.0),
            None => widgets::icon_at(ui, face.center(), icon::CIRCLE_USER, 22.0, theme::text_dim()),
        }
        let signed_in = account.is_some();
        if widgets::named(resp, name).on_hover_cursor(egui::CursorIcon::PointingHand).clicked() {
            if signed_in {
                self.settings_tab = pages::SettingsTab::Account;
                self.settings_page = true;
                self.go(Page::Settings);
            } else {
                self.sc_sign_in();
            }
        }
    }

    pub(super) fn ask_soundcloud(&self) {
        // Whatever the source: Settings › Account shows it. No request leaves without a sign-in.
        self.backend.request(Req::ScAccount);
    }

    pub(super) fn sc_sign_in(&self) {
        let signing = self.sc_signing.clone();
        if signing.swap(true, std::sync::atomic::Ordering::Relaxed) {
            return;
        }
        let backend = self.backend.clone();
        let profile = self.backend.data_dir().join("soundcloud-login");
        crate::login::spawn(crate::login::Site::SoundCloud, profile.clone(), move |outcome| {
            match outcome {
                crate::login::Outcome::Cookie(c) => backend.request(Req::ScSignIn(c)),
                crate::login::Outcome::Cancelled => {}
                crate::login::Outcome::Failed(e) => backend.report_error(crate::tr!("login-failed", error = e.as_str())),
            }
            // The cookies are in the vault by now: the window's own copy goes.
            crate::login::forget(&profile);
            signing.store(false, std::sync::atomic::Ordering::Relaxed);
        });
    }

    pub(super) fn sc_sign_out(&mut self) {
        self.backend.request(Req::ScSignOut);
        self.sc_pages.clear();
    }

    pub(super) fn on_sc_account(&mut self, account: Option<soundcloud::Account>) {
        let changed = self.sc_account.as_ref().map(|a| a.id) != account.as_ref().map(|a| a.id);
        self.sc_account = account;
        if self.sc_account.is_some() {
            self.backend.request(Req::ScTab(Tab::Playlists));
        }
        // Signed in or out since Home or this page loaded.
        if changed && soundcloud::mode() == Mode::Sc {
            self.home = None;
            self.home_loading = false;
            self.refresh();
        }
    }

    pub(super) fn on_sc_tab(&mut self, tab: Tab, cards: Option<Vec<Card>>) {
        if self.page == Page::Sc(tab) {
            self.loading = false;
        }
        self.sc_pages.insert(tab, cards);
    }

    /// The account's SoundCloud playlists, once they've arrived.
    pub(super) fn sc_playlists(&self) -> &[Card] {
        self.sc_pages.get(&Tab::Playlists).and_then(Option::as_deref).unwrap_or_default()
    }
}
