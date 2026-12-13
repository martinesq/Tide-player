//! "Best mix": the order of the songs to come in which each follows the one before most
//! smoothly, by tempo, key, loudness, energy and voice. Tide's own (its interface's
//! queue sort, Orchard's, AGPL-3.0-or-later).

use crate::analysis::{Analysis, NOTES};

/// How many songs to come are sorted; any after keep their places.
pub const MOST: usize = 50;

/// A key's pitch class and whether it's major.
pub fn key(name: &str) -> Option<(i32, bool)> {
    let (note, mode) = name.split_once(' ')?;
    Some((NOTES.iter().position(|n| *n == note)? as i32, mode == "major"))
}

/// `to`'s tempo over `from`'s, brought by octaves near 1.
pub fn tempo_ratio(from: f64, to: f64) -> Option<f64> {
    if !(from > 0.0 && to > 0.0) {
        return None;
    }
    let mut ratio = to / from;
    while ratio > 1.5 {
        ratio /= 2.0;
    }
    while ratio < 0.67 {
        ratio *= 2.0;
    }
    Some(ratio)
}

/// How badly two keys clash: 0 the same, 0.05 a relative pair, up to 1.
fn key_distance(a: &str, b: &str) -> Option<f64> {
    let ((a, a_major), (b, b_major)) = (key(a)?, key(b)?);
    let apart = |x: i32, y: i32| (x - y).rem_euclid(12).min((y - x).rem_euclid(12));
    if a_major != b_major {
        if (a_major && b == (a + 9) % 12) || (b_major && a == (b + 9) % 12) {
            return Some(0.05);
        }
        return Some(if a == b { 0.22 } else { (0.35 + apart(a, b) as f64 / 10.0).min(1.0) });
    }
    // Round the circle of fifths.
    Some(match apart(a * 7 % 12, b * 7 % 12) {
        0 => 0.0,
        1 => 0.12,
        2 => 0.38,
        steps => (0.55 + steps as f64 * 0.09).min(1.0),
    })
}

fn known(a: &Analysis) -> bool {
    a.bpm > 0.0 || key(&a.key).is_some()
}

/// The mean energy of a song's first points, or (with `end`) its last.
fn edge_energy(a: &Analysis, end: bool) -> Option<f64> {
    let count = ((a.energy.len() as f64 * 0.08).ceil() as usize).clamp(2, 6).min(a.energy.len());
    if count == 0 {
        return None;
    }
    let points = if end { &a.energy[a.energy.len() - count..] } else { &a.energy[..count] };
    Some(points.iter().map(|p| p.1).sum::<f64>() / count as f64)
}

/// How rough going from `a` into `b` would be; None with nothing to compare.
fn cost(a: &Analysis, b: &Analysis) -> Option<f64> {
    let trust = |c: f64| if c > 0.0 { c.clamp(0.15, 1.0) } else { 0.35 };
    let (mut total, mut weight) = (0.0, 0.0);
    let mut add = |cost: f64, w: f64| {
        total += cost * w;
        weight += w;
    };
    if let Some(ratio) = tempo_ratio(a.bpm, b.bpm) {
        add((ratio.log2().abs() / 1.2f64.log2()).min(1.5), 4.0 * (trust(a.beat_confidence) * trust(b.beat_confidence)).sqrt());
    }
    if let Some(d) = key_distance(&a.key, &b.key) {
        add(d, 2.4 * (trust(a.key_confidence) * trust(b.key_confidence)).sqrt());
    }
    // A song never measured is all zeroes: nothing to compare its level or voice with.
    let measured = |x: &Analysis| !x.energy.is_empty();
    if measured(a) && measured(b) {
        if a.loudness > -69.0 && b.loudness > -69.0 {
            add(((a.loudness - b.loudness).abs() / 12.0).min(1.0), 0.55);
        }
        if let (Some(x), Some(y)) = (edge_energy(a, true), edge_energy(b, false)) {
            add(((x - y).abs() / 1.5).min(1.0), 0.45);
        }
        let voice = |p: f64| ((p - 0.5) * 2.0).clamp(0.0, 1.0);
        add(voice(a.vocal_probability) * voice(b.vocal_probability), 0.35);
    }
    (weight > 0.0).then(|| total / weight)
}

/// The order to play `songs` in after `playing`, as their places now, and how many were
/// chosen by comparing. Songs nothing is known of stay where they are, and the sort
/// starts afresh after each.
pub fn order(playing: Option<&Analysis>, songs: &[Option<Analysis>]) -> (Vec<usize>, usize) {
    let unknown = Analysis::default();
    let mut last = playing.unwrap_or(&unknown);
    let mut out = Vec::with_capacity(songs.len());
    let mut compared = 0;
    let mut run: Vec<(usize, &Analysis)> = Vec::new();
    // Each run of known songs, greedily: the best follower of the one before.
    for i in 0..=songs.len() {
        match songs.get(i).and_then(|s| s.as_ref()).filter(|a| known(a)) {
            Some(a) => run.push((i, a)),
            None => {
                if !run.is_empty() && !known(last) {
                    let (first, a) = run.remove(0);
                    out.push(first);
                    last = a;
                }
                while !run.is_empty() {
                    let best = run.iter().enumerate().filter_map(|(at, (_, a))| Some((at, cost(last, a)?))).min_by(|a, b| a.1.total_cmp(&b.1));
                    compared += usize::from(best.is_some());
                    let (place, a) = run.remove(best.map_or(0, |b| b.0));
                    out.push(place);
                    last = a;
                }
                if i < songs.len() {
                    out.push(i);
                    last = &unknown;
                }
            }
        }
    }
    (out, compared)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn song(bpm: f64, key: &str) -> Option<Analysis> {
        Some(Analysis { bpm, beat_confidence: 0.8, key: key.into(), key_confidence: 0.8, ..Default::default() })
    }

    #[test]
    fn nearest_tempo_and_key_come_first() {
        let playing = song(120.0, "C major").unwrap();
        let songs = [song(150.0, "F♯ major"), song(121.0, "A minor"), song(128.0, "G major")];
        assert_eq!(order(Some(&playing), &songs), (vec![1, 2, 0], 3));
        // Half time is the same tempo.
        assert_eq!(order(Some(&playing), &[song(140.0, "C major"), song(60.0, "C major")]).0, [1, 0]);
    }

    #[test]
    fn songs_nothing_is_known_of_keep_their_places() {
        let playing = song(120.0, "C major").unwrap();
        let songs = [song(150.0, "C major"), song(120.0, "C major"), None, song(90.0, "C major"), song(91.0, "C major")];
        let (order, compared) = order(Some(&playing), &songs);
        // The first run sorts from the song playing; after the unknown one there's
        // nothing to compare with, so its run starts with the song it has first.
        assert_eq!(order, [1, 0, 2, 3, 4]);
        assert_eq!(compared, 3);
        assert_eq!(super::order(None, &[None, None]), (vec![0, 1], 0));
    }

    #[test]
    fn keys() {
        assert_eq!(key_distance("C major", "A minor"), Some(0.05));
        assert_eq!(key_distance("C major", "G major"), Some(0.12));
        assert_eq!(key_distance("C major", "C major"), Some(0.0));
        assert_eq!(key_distance("C major", ""), None);
    }
}
