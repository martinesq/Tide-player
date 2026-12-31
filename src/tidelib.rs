//! What Tide keeps on this computer: pinned songs, and the plays Replay counts.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use crate::model::Track;

/// Replay keeps this many plays, newest first.
const MAX_PLAYS: usize = 5000;

#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub struct Play {
    /// Unix seconds.
    pub at: u64,
    pub secs: u32,
    /// `secs` is the time heard. Plays kept before it was measured have where the song was
    /// when it counted instead: about 30 s, or hours into a mix that was resumed.
    #[serde(default)]
    pub measured: bool,
    pub track: Track,
}

#[derive(Default)]
struct Store {
    dir: PathBuf,
    pins: Vec<Track>,
    plays: Vec<Play>,
    mixes: Vec<Mixed>,
}

static STORE: Mutex<Store> = Mutex::new(Store { dir: PathBuf::new(), pins: Vec::new(), plays: Vec::new(), mixes: Vec::new() });

fn read<T: serde::de::DeserializeOwned + Default>(path: &Path) -> T {
    let Ok(text) = std::fs::read_to_string(path) else { return T::default() };
    serde_json::from_str(&text).unwrap_or_else(|e| {
        // Set aside, so the next save doesn't write over what couldn't be read.
        log::warn!("{}: {e}", path.display());
        let _ = std::fs::rename(path, path.with_extension("bad"));
        T::default()
    })
}

fn write<T: serde::Serialize>(path: &Path, value: &T) -> bool {
    let tmp = path.with_extension("tmp");
    let done = serde_json::to_vec(value).map_err(std::io::Error::from).and_then(|bytes| std::fs::write(&tmp, bytes)).and_then(|()| std::fs::rename(&tmp, path));
    if let Err(e) = &done {
        log::warn!("{}: {e}", path.display());
    }
    done.is_ok()
}

pub fn init(dir: &Path) {
    *STORE.lock().unwrap() = Store { dir: dir.to_owned(), pins: read(&dir.join("pins.json")), plays: read(&dir.join("replay.json")), mixes: read(&dir.join("mixes.json")) };
}

/// A playlist of Tide's own: songs from any client, kept on this computer.
#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub struct Mixed {
    pub name: String,
    pub tracks: Vec<Track>,
    /// Shown first.
    #[serde(default)]
    pub pinned: bool,
}

pub fn mixes() -> Vec<Mixed> {
    STORE.lock().unwrap().mixes.clone()
}

fn change_mixes<R>(f: impl FnOnce(&mut Vec<Mixed>) -> R) -> R {
    let mut s = STORE.lock().unwrap();
    let out = f(&mut s.mixes);
    if !s.dir.as_os_str().is_empty() {
        write(&s.dir.join("mixes.json"), &s.mixes);
    }
    out
}

/// A new empty one; its place in the list.
pub fn new_mix(name: &str) -> usize {
    change_mixes(|m| {
        m.push(Mixed { name: name.to_owned(), tracks: Vec::new(), pinned: false });
        m.len() - 1
    })
}

pub fn pin_mix(at: usize, on: bool) {
    change_mixes(|m| {
        if let Some(list) = m.get_mut(at) {
            list.pinned = on;
        }
    });
}

/// Songs already in it aren't added twice.
pub fn add_to_mix(at: usize, tracks: &[Track]) {
    change_mixes(|m| {
        if let Some(list) = m.get_mut(at) {
            for t in tracks {
                if !list.tracks.iter().any(|have| have.id == t.id) {
                    list.tracks.push(t.clone());
                }
            }
        }
    });
}

pub fn remove_from_mix(at: usize, song: usize) {
    change_mixes(|m| {
        if let Some(list) = m.get_mut(at)
            && song < list.tracks.len()
        {
            list.tracks.remove(song);
        }
    });
}

pub fn rename_mix(at: usize, name: &str) {
    if mixes().get(at).is_some_and(|m| m.name != name) {
        change_mixes(|m| m[at].name = name.to_owned());
    }
}

pub fn delete_mix(at: usize) {
    change_mixes(|m| {
        if at < m.len() {
            m.remove(at);
        }
    });
}

pub fn pins() -> Vec<Track> {
    STORE.lock().unwrap().pins.clone()
}

pub fn is_pinned(id: &str) -> bool {
    STORE.lock().unwrap().pins.iter().any(|t| t.id == id)
}

pub fn toggle_pin(t: &Track) {
    let mut s = STORE.lock().unwrap();
    match s.pins.iter().position(|p| p.id == t.id) {
        Some(i) => {
            s.pins.remove(i);
        }
        None => s.pins.insert(0, t.clone()),
    }
    write(&s.dir.join("pins.json"), &s.pins);
}

/// Keeps a play that has just counted, and says when: [`heard`] adds to it by that.
pub fn record(track: Track, secs: u32) -> u64 {
    let mut s = STORE.lock().unwrap();
    let at = crate::unix_secs();
    s.plays.insert(0, Play { at, secs, measured: true, track });
    s.plays.truncate(MAX_PLAYS);
    write(&s.dir.join("replay.json"), &s.plays);
    at
}

/// The play kept at `at` has now been heard for `secs`.
pub fn heard(at: u64, secs: u32) {
    let mut s = STORE.lock().unwrap();
    // Not there once the plays were cleared.
    let Some(play) = s.plays.iter_mut().find(|p| p.at == at && p.measured) else { return };
    play.secs = secs;
    write(&s.dir.join("replay.json"), &s.plays);
}

/// `plays` (newest first) with a time for those kept before it was measured: the song's
/// length, or less if another play counted sooner. Anything longer than a song keeps only
/// what made it count, as nothing says how much of it was heard.
fn timed(plays: &[Play], now: u64) -> Vec<Play> {
    const COUNTED: u64 = 30;
    const SONG: u32 = 15 * 60;
    let mut next = now;
    plays
        .iter()
        .map(|p| {
            let gap = next.saturating_sub(p.at) + COUNTED;
            next = p.at;
            let secs = match p.track.duration {
                _ if p.measured => p.secs,
                Some(d) if d <= SONG => u64::from(d).min(gap) as u32,
                _ => p.secs.min(COUNTED as u32),
            };
            Play { secs, ..p.clone() }
        })
        .collect()
}

/// Pins and plays brought over from the Electron app, added to what's here; the same pin
/// or play twice is kept once. `false`: they couldn't be saved.
pub fn import(pins: Vec<Track>, plays: Vec<Play>) -> bool {
    let mut s = STORE.lock().unwrap();
    for t in pins {
        if !s.pins.iter().any(|p| p.id == t.id) {
            s.pins.push(t);
        }
    }
    let mut seen: std::collections::HashSet<(u64, String)> = s.plays.iter().map(|p| (p.at, p.track.id.clone())).collect();
    s.plays.extend(plays.into_iter().filter(|p| seen.insert((p.at, p.track.id.clone()))));
    s.plays.sort_by_key(|p| std::cmp::Reverse(p.at));
    s.plays.truncate(MAX_PLAYS);
    let pinned = write(&s.dir.join("pins.json"), &s.pins);
    write(&s.dir.join("replay.json"), &s.plays) && pinned
}

pub fn clear_plays() {
    let mut s = STORE.lock().unwrap();
    s.plays.clear();
    write(&s.dir.join("replay.json"), &s.plays);
}

#[derive(Default)]
pub struct Summary {
    pub plays: usize,
    pub seconds: u64,
    pub days: usize,
    /// Most played first, with how many times.
    pub tracks: Vec<(Track, usize)>,
    pub artists: Vec<(String, usize)>,
    pub albums: Vec<(String, usize)>,
    /// Seconds heard, a day at a time (all time: in 30 equal stretches), oldest first.
    pub tide: Vec<u64>,
    /// The same for as many days before those; empty for all time.
    pub before: Vec<u64>,
}

/// Counts of `items`, most first; ties keep the order they came in (the latest heard).
fn ranked<T>(items: impl Iterator<Item = (String, T)>) -> Vec<(T, usize)> {
    let mut at = std::collections::HashMap::new();
    let mut out: Vec<(T, usize)> = Vec::new();
    for (key, item) in items {
        let i = *at.entry(key).or_insert_with(|| {
            out.push((item, 0));
            out.len() - 1
        });
        out[i].1 += 1;
    }
    out.sort_by_key(|(_, n)| std::cmp::Reverse(*n));
    out
}

fn summarize(plays: &[Play], since: u64) -> Summary {
    let plays: Vec<&Play> = plays.iter().filter(|p| p.at >= since).collect();
    Summary {
        plays: plays.len(),
        seconds: plays.iter().map(|p| u64::from(p.secs)).sum(),
        days: plays.iter().map(|p| p.at / 86_400).collect::<std::collections::HashSet<_>>().len(),
        tracks: ranked(plays.iter().map(|p| (p.track.id.clone(), p.track.clone()))),
        artists: ranked(plays.iter().flat_map(|p| p.track.artists.iter().map(|a| (a.name.clone(), a.name.clone())))),
        albums: ranked(plays.iter().filter_map(|p| p.track.album.as_ref().map(|a| (a.name.clone(), a.name.clone())))),
        tide: Vec::new(),
        before: Vec::new(),
    }
}

/// Seconds heard from `from` until `to`, in `n` equal stretches of it, oldest first.
fn stretches(plays: &[Play], from: u64, to: u64, n: usize) -> Vec<u64> {
    let mut out = vec![0; n];
    let each = (to.saturating_sub(from) / n as u64).max(1);
    for p in plays.iter().filter(|p| p.at >= from && p.at < to) {
        out[(((p.at - from) / each) as usize).min(n - 1)] += u64::from(p.secs);
    }
    out
}

/// The last `days` days of plays (`None`: all of them). Worked out again only when a play
/// was added or a minute has passed: the page asks every frame.
pub fn summary(days: Option<u64>) -> Arc<Summary> {
    type Key = (Option<u64>, usize, Option<u64>, u64);
    static LAST: Mutex<Option<(Key, Arc<Summary>)>> = Mutex::new(None);
    let now = crate::unix_secs();
    let store = STORE.lock().unwrap();
    let plays = &store.plays;
    let key = (days, plays.len(), plays.first().map(|p| p.at), now / 60);
    let mut last = LAST.lock().unwrap();
    if let Some((_, s)) = last.as_ref().filter(|(k, _)| *k == key) {
        return s.clone();
    }
    let since = days.map_or(0, |d| now.saturating_sub(d * 86_400));
    let plays = &timed(plays, now);
    let mut s = summarize(plays, since);
    match days {
        Some(d) => {
            s.tide = stretches(plays, since, now + 1, d as usize);
            s.before = stretches(plays, since.saturating_sub(d * 86_400), since, d as usize);
        }
        None => s.tide = stretches(plays, plays.iter().map(|p| p.at).min().unwrap_or(now), now + 1, 30),
    }
    let s = Arc::new(s);
    *last = Some((key, s.clone()));
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replay_counts_only_the_period_and_ranks_by_plays() {
        let play = |at: u64, id: &str| Play { at, secs: 100, measured: true, track: Track { id: id.into(), ..Default::default() } };
        let s = summarize(&[play(200_000, "b"), play(200_001, "a"), play(200_002, "a"), play(5, "old")], 100);
        assert_eq!((s.plays, s.seconds, s.days), (3, 300, 1));
        assert_eq!(s.tracks.iter().map(|(t, n)| (t.id.as_str(), *n)).collect::<Vec<_>>(), [("a", 2), ("b", 1)]);
    }

    #[test]
    fn plays_from_before_time_was_measured_get_a_likely_one() {
        let play = |at: u64, secs: u32, measured: bool, duration: Option<u32>| Play { at, secs, measured, track: Track { duration, ..Default::default() } };
        let plays = [
            play(9000, 412, true, Some(200)),
            play(8000, 30, false, Some(200)),
            // Skipped: the next one counted 50 s later.
            play(7950, 30, false, Some(200)),
            // Resumed hours into a day-long stream.
            play(1000, 44_874, false, Some(86_400)),
            play(900, 12, false, None),
        ];
        assert_eq!(timed(&plays, 10_000).iter().map(|p| p.secs).collect::<Vec<_>>(), [412, 200, 80, 30, 12]);
    }

    #[test]
    fn stretches_split_the_period_and_leave_out_what_is_outside() {
        let play = |at: u64| Play { at, secs: 50, measured: true, track: Track::default() };
        assert_eq!(stretches(&[play(9), play(10), play(14), play(19), play(20)], 10, 20, 2), [100, 50]);
        // Shorter than its stretches, and what doesn't divide evenly.
        assert_eq!(stretches(&[play(10)], 10, 11, 3), [50, 0, 0]);
        assert_eq!(stretches(&[play(20)], 10, 21, 3), [0, 0, 50]);
    }
}
