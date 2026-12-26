//! What Tide keeps on this computer: pinned songs, and the plays Replay counts.

use std::path::{Path, PathBuf};
use std::sync::Mutex;

use crate::model::Track;

/// Replay keeps this many plays, newest first.
const MAX_PLAYS: usize = 5000;

#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub struct Play {
    /// Unix seconds.
    pub at: u64,
    pub secs: u32,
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

pub fn record(track: Track, secs: u32) {
    let mut s = STORE.lock().unwrap();
    s.plays.insert(0, Play { at: crate::unix_secs(), secs, track });
    s.plays.truncate(MAX_PLAYS);
    write(&s.dir.join("replay.json"), &s.plays);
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
    }
}

/// The last `days` days of plays (`None`: all of them).
pub fn summary(days: Option<u64>) -> Summary {
    let since = days.map_or(0, |d| crate::unix_secs().saturating_sub(d * 86_400));
    summarize(&STORE.lock().unwrap().plays, since)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replay_counts_only_the_period_and_ranks_by_plays() {
        let play = |at: u64, id: &str| Play { at, secs: 100, track: Track { id: id.into(), ..Default::default() } };
        let s = summarize(&[play(200_000, "b"), play(200_001, "a"), play(200_002, "a"), play(5, "old")], 100);
        assert_eq!((s.plays, s.seconds, s.days), (3, 300, 1));
        assert_eq!(s.tracks.iter().map(|(t, n)| (t.id.as_str(), *n)).collect::<Vec<_>>(), [("a", 2), ("b", 1)]);
    }
}
