//! "Best mix" for the queue, and asking for the transition into whatever's next when
//! smart crossfade is on.

use std::collections::HashMap;

use super::App;
use crate::analysis::Analysis;
use crate::audio::AudioCmd;
use crate::backend::{Mixing, Req};
use crate::bestmix::{self, MOST};
use crate::model::Track;

#[derive(Default)]
pub struct BestMix {
    ticket: u64,
    asked: Option<Asked>,
    on: Option<Sorted>,
    /// The play and next song a transition was last asked for.
    planned: Option<(u64, String)>,
}

struct Asked {
    /// Songs asked about, the one playing first.
    ids: Vec<String>,
    got: HashMap<String, Option<Box<Analysis>>>,
}

struct Sorted {
    /// The songs to come as they stand sorted, and as they were before.
    now: Vec<String>,
    before: Vec<String>,
}

/// How `ids` differ from `sorted`, a list they started as.
#[derive(Debug, PartialEq)]
enum Change {
    /// Songs played or removed: still sorted.
    Same,
    /// And new ones at the end: to be sorted too.
    Grown,
    /// Moved about, or another queue.
    Other,
}

fn change(sorted: &[String], ids: &[&str]) -> Change {
    let mut rest = sorted.iter();
    let kept = ids.iter().take_while(|id| rest.any(|s| s == *id)).count();
    if kept == ids.len() {
        Change::Same
    } else if kept > 0 && ids[kept..].iter().all(|id| !sorted.iter().any(|s| s == id)) {
        Change::Grown
    } else {
        Change::Other
    }
}

/// The places of `now` in the order `before` had them; any it hadn't, after, as they are.
fn restored(before: &[String], now: &[&str]) -> Vec<usize> {
    let mut places: Vec<usize> = (0..now.len()).collect();
    places.sort_by_key(|&i| before.iter().position(|b| b == now[i]).unwrap_or(usize::MAX));
    places
}

impl App {
    /// The songs after the one playing.
    fn to_come(&self) -> impl Iterator<Item = &Track> {
        let from = self.queue.index.map_or(self.queue.entries.len(), |i| i + 1);
        self.queue.entries.iter().skip(from).map(|e| &e.track)
    }

    /// Whether there's an order to choose: two songs or more to come, and a queue that's ours.
    pub(super) fn offers_best_mix(&self) -> bool {
        !self.jam.active() && self.to_come().nth(1).is_some()
    }

    /// Songs measured and asked for, while measuring.
    pub(super) fn best_mix_progress(&self) -> Option<(usize, usize)> {
        self.mix.asked.as_ref().map(|a| (a.got.len(), a.ids.len()))
    }

    pub(super) fn best_mix_on(&self) -> bool {
        self.mix.on.is_some()
    }

    pub(super) fn toggle_best_mix(&mut self) {
        if self.mix.asked.take().is_some() {
            self.ask_measure(Vec::new());
        } else if let Some(sorted) = self.mix.on.take() {
            let now: Vec<&str> = self.to_come().map(|t| t.id.as_str()).collect();
            let places = restored(&sorted.before, &now);
            self.queue_reordered(&places);
            self.toast(crate::tr!("mix-restored"));
        } else if self.offers_best_mix() {
            let songs: Vec<_> = self.current().into_iter().chain(self.to_come().take(MOST)).map(|t| (t.id.clone(), self.song_of(t))).collect();
            // The one playing isn't one of the queued.
            self.toast(crate::tr!("mix-preparing", count = songs.len() - 1));
            self.ask_measure(songs);
        }
    }

    fn ask_measure(&mut self, songs: Vec<(String, Option<Track>)>) {
        self.mix.ticket += 1;
        if !songs.is_empty() {
            self.mix.asked = Some(Asked { ids: songs.iter().map(|s| s.0.clone()).collect(), got: HashMap::new() });
        }
        self.backend.request(Req::Measure { ticket: self.mix.ticket, songs });
    }

    fn queue_reordered(&mut self, places: &[usize]) {
        self.queue.reorder_upcoming(places);
        self.clear_staged();
        self.prefetch_next();
    }

    /// A song measured (None: it couldn't be).
    pub(super) fn measured(&mut self, ticket: u64, id: String, analysis: Option<Box<Analysis>>) {
        if ticket != self.mix.ticket {
            return;
        }
        let Some(asked) = &mut self.mix.asked else { return };
        asked.got.insert(id, analysis);
        // A song queued twice was asked twice and is kept once.
        if !asked.ids.iter().all(|id| asked.got.contains_key(id)) {
            return;
        }
        let asked = self.mix.asked.take().unwrap();
        let known = |id: &str| asked.got.get(id).and_then(|a| a.as_deref());
        let playing = self.current_id().and_then(known).cloned();
        let songs: Vec<Option<Analysis>> = self.to_come().take(MOST).map(|t| known(&t.id).cloned()).collect();
        let (places, compared) = bestmix::order(playing.as_ref(), &songs);
        if compared == 0 {
            self.mix.on = None;
            return self.toast(crate::tr!("mix-no-data"));
        }
        let ids = |app: &App| app.to_come().map(|t| t.id.clone()).collect::<Vec<_>>();
        // Sorted again (songs joined), what it was before still stands.
        let mut before = self.mix.on.take().map_or_else(Vec::new, |s| s.before);
        let was = ids(self);
        before.extend(was.iter().filter(|id| !before.contains(id)).cloned().collect::<Vec<_>>());
        if places.iter().enumerate().all(|(i, &p)| i == p) {
            self.toast(crate::tr!("mix-already"));
        } else {
            self.queue_reordered(&places);
            self.toast(crate::tr!("mix-sorted", count = places.len()));
        }
        self.mix.on = Some(Sorted { now: ids(self), before });
    }

    /// Called each frame: follows the queue while it's sorted, and keeps the transition
    /// planned for what's actually next.
    pub(super) fn sync_mix(&mut self) {
        if self.mix.asked.is_none()
            && let Some(sorted) = &self.mix.on
            && !self.to_come().map(|t| t.id.as_str()).eq(sorted.now.iter().map(String::as_str))
        {
            let now: Vec<&str> = self.to_come().map(|t| t.id.as_str()).collect();
            let changed = change(&sorted.now, &now);
            let now: Vec<String> = now.into_iter().map(str::to_owned).collect();
            match changed {
                Change::Other => self.mix.on = None,
                Change::Same | Change::Grown => {
                    if let Some(sorted) = &mut self.mix.on {
                        sorted.now = now;
                    }
                    if changed == Change::Grown && !self.jam.active() {
                        let songs = self.current().into_iter().chain(self.to_come().take(MOST)).map(|t| (t.id.clone(), self.song_of(t))).collect();
                        self.ask_measure(songs);
                    }
                }
            }
        }
        self.sync_transition();
    }

    fn sync_transition(&mut self) {
        let generation = self.generation;
        let smart = self.crossfade && self.smart_crossfade && !self.jam.guest() && !self.repeats_one() && self.ab_stretch().is_none();
        if !smart {
            if self.mix.planned.take().is_some() {
                self.audio.send(AudioCmd::Plan { generation, plan: None });
                self.backend.request(Req::Transition { generation, next: String::new(), song_of: None, mixing: Mixing { whole: false, album: false, seconds: 0.0 } });
            }
            return;
        }
        // Once it plays: until then what's in memory is the song before's.
        if !self.audio.status.started(generation) {
            return;
        }
        let next = self.queue.upcoming().filter(|t| !(self.hide_explicit && t.explicit));
        let id = next.map_or("", |t| t.id.as_str());
        if self.mix.planned.as_ref().is_some_and(|(g, n)| *g == generation && n == id) {
            return;
        }
        let (id, song_of) = (id.to_owned(), next.and_then(|t| self.song_of(t)));
        let mixing = match (self.current(), next) {
            (Some(a), Some(b)) => Mixing {
                whole: crate::transition::left_whole(a) || crate::transition::left_whole(b),
                // Shuffled or sorted, two of an album that meet don't run into each other.
                album: !self.queue.shuffled() && !self.best_mix_on() && crate::transition::album_run(a, b),
                seconds: self.crossfade_secs as f64,
            },
            _ => Mixing { whole: false, album: false, seconds: self.crossfade_secs as f64 },
        };
        self.mix.planned = Some((generation, id.clone()));
        self.backend.request(Req::Transition { generation, next: id, song_of, mixing });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ids(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn playing_on_keeps_it_sorted_and_moving_songs_doesnt() {
        let sorted = ids(&["a", "b", "c"]);
        assert_eq!(change(&sorted, &["b", "c"]), Change::Same);
        assert_eq!(change(&sorted, &["a", "c"]), Change::Same);
        assert_eq!(change(&sorted, &["b", "c", "d"]), Change::Grown);
        assert_eq!(change(&sorted, &["c", "b"]), Change::Other);
        assert_eq!(change(&sorted, &["x", "y"]), Change::Other);
    }

    #[test]
    fn restoring_puts_new_songs_after() {
        assert_eq!(restored(&ids(&["a", "b", "c"]), &["c", "new", "a"]), [2, 0, 1]);
    }
}
