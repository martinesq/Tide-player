//! Smart crossfade: from what two songs sound like, where the one playing should start to
//! give way, for how long, where the next should come in and how they're mixed. Tide's
//! own planner (its interface's smart crossfade, Orchard's, AGPL-3.0-or-later).

use crate::analysis::{Analysis, Cue, CueKind};
use crate::bestmix::{key, tempo_ratio};
use crate::model::Track;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Style {
    /// Barely a fade: the same album in order, or speech and concerts, left whole.
    #[default]
    Gapless,
    /// Equal-power, with no processing.
    Plain,
    /// Beat-matched: the bass changes hands, the outgoing song closing down a little.
    Blend,
    /// The same with the outgoing song swept right down.
    Filter,
}

/// Times are seconds: `start` of the song playing, `cue` of the next.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Plan {
    pub style: Style,
    pub start: f64,
    pub fade: f64,
    pub cue: f64,
    /// The next song's tempo while they overlap, to match the beats.
    pub rate: f64,
    /// When the song going out sings, from `start` (`analysis::models::VOCAL_FPS` a
    /// second, 0..1): its middle is ducked further there. Empty: not known.
    pub vocals: Vec<f32>,
}

impl Plan {
    fn new(style: Style, start: f64, fade: f64, cue: f64, rate: f64) -> Self {
        Self { style, start, fade, cue, rate, vocals: Vec::new() }
    }

    /// Barely a fade at the very end of a song `duration` long, into the next's start.
    pub fn gapless(duration: f64) -> Self {
        Self::new(Style::Gapless, (duration - 0.45).max(0.0), 0.12, 0.0, 1.0)
    }
}

/// Speech or a concert, which a mix would cut into.
pub fn left_whole(track: &Track) -> bool {
    let text = format!("{} {}", track.title, track.artist_line()).to_lowercase();
    text.split(|c: char| !c.is_alphanumeric()).any(|w| matches!(w, "podcast" | "episode" | "audiobook" | "live" | "concert" | "performance"))
}

/// The next track of the same album: they're meant to run into each other.
pub fn album_run(current: &Track, next: &Track) -> bool {
    let id = |t: &Track| t.album.as_ref().map(|a| a.id.clone().unwrap_or_else(|| a.name.clone()));
    id(current).is_some() && id(current) == id(next) && current.track_nr.zip(next.track_nr).is_none_or(|(a, b)| b == a + 1)
}

fn beat_seconds(a: &Analysis) -> f64 {
    if a.beat_interval > 0.0 { a.beat_interval } else if a.bpm > 0.0 { 60.0 / a.bpm } else { 0.0 }
}

/// Seconds of music (not near-silence) between two points.
fn music_between(a: &Analysis, from: f64, to: f64) -> Option<f64> {
    if a.energy.len() < 2 || to <= from {
        return None;
    }
    let mut levels: Vec<f64> = a.energy.iter().map(|p| p.1).collect();
    levels.sort_by(f64::total_cmp);
    let loud = levels[((levels.len() - 1) as f64 * 0.85) as usize];
    if loud <= 0.0 {
        return Some(0.0);
    }
    let spacing = (a.energy[a.energy.len() - 1].0 - a.energy[0].0) / (a.energy.len() - 1) as f64;
    Some(a.energy.iter().filter(|p| p.0 >= from && p.0 <= to && p.1 >= loud * 0.1).count() as f64 * spacing)
}

/// Where the song can be left: the best spot that doesn't throw away more than 12 s of
/// music, else its end.
fn mix_out(a: &Analysis, end: f64) -> f64 {
    let rank = |c: &Cue| {
        c.score
            + match c.kind {
                CueKind::EnergyCliff => 0.95,
                CueKind::OutroStart => 0.9,
                _ => 0.75,
            }
    };
    let last = Cue { time: end, score: 0.75, kind: CueKind::ContentEnd };
    a.mix_out
        .iter()
        .filter(|c| c.time > 0.0)
        .chain((!a.mix_out.iter().any(|c| (c.time - end).abs() < 0.05)).then_some(&last))
        .filter(|c| music_between(a, c.time, end).unwrap_or((end - c.time).max(0.0)) <= 12.0)
        .max_by(|x, y| rank(x).total_cmp(&rank(y)).then(x.time.total_cmp(&y.time)))
        .map_or(end, |c| c.time)
}

fn voice_between(a: &Analysis, from: f64, to: f64) -> Option<f64> {
    let heard: Vec<f64> = a.energy.iter().zip(&a.vocal).filter(|(p, _)| p.0 >= from && p.0 <= to).map(|(_, &v)| v).collect();
    (to > from && !heard.is_empty()).then(|| heard.iter().sum::<f64>() / heard.len() as f64)
}

/// The best spot for the next song to be heard from.
fn mix_in(a: &Analysis) -> f64 {
    let beat = if beat_seconds(a) > 0.0 { beat_seconds(a) } else { 0.5 };
    let start = a.audible_start.min(a.first_beat);
    a.mix_in
        .iter()
        .filter(|c| c.time >= 0.0)
        .map(|c| {
            let mut rank = c.score
                + match c.kind {
                    CueKind::MainDrop => 0.5,
                    CueKind::IntroDrop => 0.4,
                    CueKind::Pickup => 0.15,
                    _ => 0.0,
                };
            if a.downbeats.iter().any(|d| (d - c.time).abs() <= beat / 2.0) {
                rank += 0.1;
            }
            if c.time - start < beat * 4.0 {
                rank -= 0.2;
            }
            if let Some(voice) = voice_between(a, start.max(c.time - beat * 16.0), c.time) {
                rank += (0.5 - voice) * 0.4;
            }
            (rank, c.time)
        })
        // The first of equals.
        .reduce(|best, c| if c.0 > best.0 { c } else { best })
        .map_or(a.mix_in_time, |c| c.1)
}

/// The one of `values` nearest `target`, within `reach` of it and from `floor` on.
fn near(values: &[f64], target: f64, reach: f64, floor: f64) -> Option<f64> {
    values.iter().copied().filter(|&v| v >= floor && (v - target).abs() <= reach).min_by(|a, b| (a - target).abs().total_cmp(&(b - target).abs()))
}

/// The same, not after `target`.
fn before(values: &[f64], target: f64, reach: f64, floor: f64) -> Option<f64> {
    values.iter().copied().filter(|&v| v >= floor && v <= target && target - v <= reach).max_by(f64::total_cmp)
}

/// `target` moved onto a phrase or a bar.
fn snap(a: &Analysis, target: f64, latest: f64, earlier_only: bool, floor: f64) -> f64 {
    let beat = beat_seconds(a);
    let find = if earlier_only { before } else { near };
    find(&a.phrase_boundaries, target, (beat * 4.0).max(1.0), floor)
        .or_else(|| find(&a.downbeats, target, (beat * 2.0).max(0.75), floor))
        .unwrap_or(target)
        .max(floor)
        .min(latest.max(floor))
}

fn trusted_key(a: &Analysis) -> Option<(i32, bool)> {
    (a.key_confidence >= 0.25).then(|| key(&a.key)).flatten()
}

fn rounded_rate(ratio: f64) -> f64 {
    ((1.0 / ratio).clamp(0.9, 1.1) * 1e4).round() / 1e4
}

/// Two confident grids in compatible keys and near tempos: switch on the phrase.
fn phrase_switch(a: &Analysis, b: &Analysis, out: f64) -> Option<Plan> {
    let ratio = tempo_ratio(a.bpm, b.bpm)?;
    let compatible = match (trusted_key(a), trusted_key(b)) {
        (Some((x, xm)), Some((y, ym))) => {
            let apart = (x - y).rem_euclid(12).min((y - x).rem_euclid(12));
            if xm != ym { apart <= 1 } else { apart <= 2 || apart == 5 }
        }
        _ => false,
    };
    if a.beat_confidence < 0.55 || b.beat_confidence < 0.55 || !compatible || !(0.9..=1.1).contains(&ratio) {
        return None;
    }
    let beat = 60.0 / a.bpm;
    let rate = rounded_rate(ratio);
    let cue = mix_in(b);
    let available = cue / rate.max(0.8);
    if out <= available * 0.5 {
        return None;
    }
    let longest = (16.0 * beat).min(12.0).min(out * 0.4);
    let bar = a.downbeats.iter().copied().filter(|&d| d >= 0.0 && d <= out).fold(None, |m: Option<f64>, d| Some(m.map_or(d, |m| m.max(d))));
    let end = bar.filter(|b| out - b <= beat * 4.5).unwrap_or(out);
    let wanted = end - available.min(longest);
    let earliest = end - longest;
    let start = near(&a.downbeats, wanted, beat * 0.75, earliest).unwrap_or(wanted).max(earliest).min(end - beat * 4.0);
    let fade = end - start;
    Some(Plan::new(Style::Blend, start, fade, (cue - fade * rate).max(0.0), rate))
}

/// The transition from `a` (playing, `duration` long) into `b`. `album`: they're an album
/// in order. `seconds`: the crossfade length set, for when there's no beat to go by.
/// None: too short to mix; the crossfade set applies.
pub fn plan(a: &Analysis, b: &Analysis, duration: f64, next_duration: f64, album: bool, seconds: f64) -> Option<Plan> {
    if duration < 45.0 {
        return None;
    }
    let end = if a.content_end > 0.0 && a.content_end <= duration { a.content_end } else { duration };
    let out = mix_out(a, end);
    if album && out >= end - 1.0 {
        return Some(Plan::gapless(duration));
    }
    let out = out.min(duration);
    let tempos = (40.0..=220.0).contains(&a.bpm) && (40.0..=220.0).contains(&b.bpm);
    if !tempos || (a.beat_confidence < 0.2 && b.beat_confidence < 0.2) {
        let start = (out - seconds.clamp(1.0, 12.0)).max(0.0);
        return Some(Plan::new(Style::Plain, start, out - start, b.audible_start, 1.0));
    }
    if let Some(p) = phrase_switch(a, b, out) {
        return Some(p);
    }

    let ratio = tempo_ratio(a.bpm, b.bpm)?;
    let rate = if (0.9..=1.1).contains(&ratio) { rounded_rate(ratio) } else { 1.0 };
    let beat = 60.0 / a.bpm;
    let clash = trusted_key(a).zip(trusted_key(b)).is_some_and(|((x, xm), (y, ym))| (x - y).rem_euclid(12).min((y - x).rem_euclid(12)) + i32::from(xm != ym) > 4);
    let both_sing = a.vocal_probability >= 0.62 && b.vocal_probability >= 0.62;
    let beats = if !both_sing && ((1.0 - ratio).abs() > 0.07 || clash) { 16.0 } else { 8.0 };
    let overlap = (beats * beat).max(if a.bpm >= 140.0 { 6.0 } else { 4.0 }).min(12.0);

    let mut longest = (960.0 / a.bpm).min(12.0).min(out * 0.4);
    if next_duration > 0.0 {
        longest = longest.min(next_duration * 0.4);
    }
    let matched = (1.0 - ratio).abs() <= 0.05 && (a.beat_confidence >= 0.2 || b.beat_confidence >= 0.2);
    let intro = (if matched { 8.0 } else { 4.0 } * beat).clamp(2.0, if matched { 6.0 } else { 5.0 });
    let drop = mix_in(b);
    let audible = b.audible_start;
    let has_cue = b.mix_in_time > audible + 0.5;
    let mut cue = if has_cue { audible } else { drop };
    let run_up = if has_cue { ((drop - audible) / rate.max(0.8)).max(0.0) } else { 0.0 };
    let start = if matched {
        let wanted = (drop / rate.max(0.8)).max(longest.min(12.0)).min(longest);
        let start = snap(a, (out - wanted).max(0.0), out - 0.05, true, (out - longest).max(0.0));
        cue = (drop - (out - start) * rate).max(0.0);
        start
    } else {
        let wanted = overlap.max(run_up + intro * 0.42);
        let length = wanted.max(intro.min(longest)).min(longest);
        let start = snap(a, (out - length).max(0.0), out - 0.05, wanted > overlap + 0.5, (out - longest).max(0.0));
        if has_cue {
            cue = (drop - (out - start) * rate).max(0.0);
        }
        start
    };
    Some(Plan::new(if matched { Style::Blend } else { Style::Filter }, start, out - start, cue, rate))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A 4-minute song at `bpm` whose outro starts 8 s before its end.
    fn song(bpm: f64, confidence: f64) -> Analysis {
        let beat = 60.0 / bpm;
        let beats: Vec<f64> = (0..(240.0 / beat) as usize).map(|i| i as f64 * beat).collect();
        Analysis {
            duration: 240.0,
            bpm,
            beat_interval: beat,
            beat_confidence: confidence,
            downbeats: beats.iter().copied().step_by(4).collect(),
            phrase_boundaries: beats.iter().copied().step_by(32).collect(),
            beats,
            key: "C major".into(),
            key_confidence: 0.8,
            content_end: 240.0,
            outro_start: 232.0,
            mix_in_time: 32.0 * beat,
            energy: (0..240).map(|i| (i as f64, 1.0)).collect(),
            vocal: vec![0.2; 240],
            mix_in: vec![Cue { time: 0.0, score: 0.8, kind: CueKind::Pickup }, Cue { time: 32.0 * beat, score: 0.9, kind: CueKind::IntroDrop }],
            mix_out: vec![Cue { time: 232.0, score: 0.9, kind: CueKind::OutroStart }, Cue { time: 240.0, score: 0.75, kind: CueKind::ContentEnd }],
            ..Default::default()
        }
    }

    /// The whole way from audio to a plan.
    #[test]
    fn two_generated_songs_get_a_beat_matched_plan() {
        use crate::analysis::{RATE, analyze, tests::song as audio};
        let (a, b) = (analyze(&audio(124.0, 90.0, RATE), RATE), analyze(&audio(126.0, 90.0, RATE), RATE));
        let p = plan(&a, &b, a.duration, b.duration, false, 5.0).unwrap();
        assert_eq!(p.style, Style::Blend, "{p:?}");
        assert!(p.start > 45.0 && p.start + p.fade <= 90.1 && (p.rate - 124.0 / 126.0).abs() < 0.01, "{p:?}");
    }

    #[test]
    fn matched_songs_switch_on_the_phrase() {
        let p = plan(&song(128.0, 0.8), &song(130.0, 0.8), 240.0, 240.0, false, 5.0).unwrap();
        assert_eq!(p.style, Style::Blend, "{p:?}");
        // It leaves at the outro, on a bar, and brings the next one in slowed to match.
        assert!(p.start < 232.0 && p.start > 220.0 && (p.rate - 128.0 / 130.0).abs() < 0.001, "{p:?}");
        assert!((p.start / (60.0 / 128.0 * 4.0)).fract() < 0.001 && p.fade > 4.0 && p.cue > 0.0, "{p:?}");
    }

    #[test]
    fn far_tempos_are_filtered_and_no_beat_is_a_plain_fade() {
        let p = plan(&song(128.0, 0.8), &song(100.0, 0.8), 240.0, 240.0, false, 5.0).unwrap();
        assert_eq!((p.style, p.rate), (Style::Filter, 1.0), "{p:?}");
        let p = plan(&song(128.0, 0.1), &song(128.0, 0.1), 240.0, 240.0, false, 5.0).unwrap();
        assert_eq!((p.style, p.start, p.fade), (Style::Plain, 227.0, 5.0));
    }

    #[test]
    fn an_album_runs_on_and_a_short_song_is_left_to_the_crossfade() {
        let mut quiet_end = song(128.0, 0.8);
        quiet_end.mix_out.remove(0);
        let p = plan(&quiet_end, &song(128.0, 0.8), 240.0, 240.0, true, 5.0).unwrap();
        assert_eq!((p.style, p.fade), (Style::Gapless, 0.12));
        assert_eq!(plan(&quiet_end, &quiet_end, 30.0, 240.0, false, 5.0), None);
        let track = |title: &str| Track { title: title.into(), ..Default::default() };
        assert!(left_whole(&track("Song (Live at Wembley)")) && !left_whole(&track("Alive")));
    }
}
