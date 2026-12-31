//! What a song sounds like, for "Best mix" and smart crossfade: tempo, beat grid, key,
//! loudness, energy and where its intro and outro are. Results are kept on disk, a file
//! per song; nothing stays in memory between uses.
//!
//! Ported from Orchard's analyzer (`native/analyzer/audio_analysis.cpp`), Copyright (C)
//! 2026 SFG545, AGPL-3.0-or-later, which Tide ships.

use std::path::{Path, PathBuf};

use realfft::RealFftPlanner;
use serde::{Deserialize, Serialize};

pub mod job;
pub mod models;
mod tempo;

/// Bumped whenever what's measured changes: older files are measured again.
const VERSION: u32 = 1;
/// The most songs kept on disk, as Tide keeps.
const KEPT: usize = 600;
/// The rate the song is analysed at.
pub const RATE: u32 = 11_025;

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct Cue {
    pub time: f64,
    pub score: f64,
    pub kind: CueKind,
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq)]
pub enum CueKind {
    #[default]
    ContentEnd,
    OutroStart,
    EnergyCliff,
    Pickup,
    IntroDrop,
    MainDrop,
}

/// Times are seconds; confidences and probabilities 0..1.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Analysis {
    pub duration: f64,
    /// 0 when no tempo could be found.
    pub bpm: f64,
    pub beat_interval: f64,
    pub first_beat: f64,
    pub beat_confidence: f64,
    pub beats: Vec<f64>,
    pub downbeats: Vec<f64>,
    pub phrase_boundaries: Vec<f64>,
    /// "C major", "F♯ minor"; empty when unknown.
    pub key: String,
    pub key_confidence: f64,
    pub audible_start: f64,
    pub intro_end: f64,
    pub outro_start: f64,
    pub content_end: f64,
    pub mix_in_time: f64,
    pub mix_out_time: f64,
    /// RMS dBFS less 0.691, not gated or K-weighted.
    pub loudness: f64,
    /// (time, energy against the song's own loud end, up to 1.5).
    pub energy: Vec<(f64, f64)>,
    /// How likely a voice is heard, at each `energy` point.
    pub vocal: Vec<f64>,
    pub vocal_probability: f64,
    pub mix_in: Vec<Cue>,
    pub mix_out: Vec<Cue>,
    /// The beat model has had its say (or declined).
    pub model_checked: bool,
}

#[derive(Serialize, Deserialize)]
struct Saved {
    version: u32,
    analysis: Analysis,
}

fn file(dir: &Path, id: &str) -> PathBuf {
    use sha1::{Digest, Sha1};
    let hash: String = Sha1::digest(id.as_bytes()).iter().map(|b| format!("{b:02x}")).collect();
    dir.join("analysis").join(format!("{hash}.json"))
}

/// What was measured of song `id` before, if anything (and by this version).
pub fn load(dir: &Path, id: &str) -> Option<Analysis> {
    let saved: Saved = serde_json::from_slice(&std::fs::read(file(dir, id)).ok()?).ok()?;
    (saved.version == VERSION).then_some(saved.analysis)
}

pub fn save(dir: &Path, id: &str, analysis: &Analysis) {
    let path = file(dir, id);
    let Some(folder) = path.parent() else { return };
    let saved = Saved { version: VERSION, analysis: analysis.clone() };
    let tmp = path.with_extension("tmp");
    let written = std::fs::create_dir_all(folder)
        .and_then(|()| std::fs::write(&tmp, serde_json::to_vec(&saved).unwrap_or_default()))
        .and_then(|()| std::fs::rename(&tmp, &path));
    if let Err(e) = written {
        log::warn!("keeping a song's analysis: {e}");
        return;
    }
    prune(folder, KEPT);
}

/// The oldest files beyond `keep` go.
fn prune(folder: &Path, keep: usize) {
    let Ok(entries) = std::fs::read_dir(folder) else { return };
    let mut files: Vec<_> = entries.filter_map(|e| e.ok()).filter_map(|e| Some((e.metadata().ok()?.modified().ok()?, e.path()))).collect();
    if files.len() <= keep {
        return;
    }
    files.sort();
    for (_, path) in &files[..files.len() - keep] {
        let _ = std::fs::remove_file(path);
    }
}

fn percentile(values: &[f64], ratio: f64) -> f64 {
    if values.is_empty() {
        return 0.0;
    }
    let mut sorted = values.to_vec();
    sorted.sort_by(f64::total_cmp);
    sorted[(ratio.clamp(0.0, 1.0) * (sorted.len() - 1) as f64) as usize]
}

fn average(values: &[f64], start: usize, end: usize) -> f64 {
    let start = start.min(values.len());
    let end = end.max(start).min(values.len());
    if start == end { 0.0 } else { values[start..end].iter().sum::<f64>() / (end - start) as f64 }
}

fn to_db(value: f64) -> f64 {
    if value > 1e-9 { 20.0 * value.log10() } else { -70.0 }
}

/// RMS of each `window` samples.
fn rms_windows(samples: &[f32], window: usize) -> Vec<f64> {
    samples.chunks(window.max(1)).map(|c| (c.iter().map(|&s| (s as f64) * s as f64).sum::<f64>() / c.len() as f64).sqrt()).collect()
}

const WINDOW: f64 = 0.25;

#[derive(Default)]
struct Envelope {
    reference: f64,
    threshold: f64,
    audible_start: f64,
    content_end: f64,
    levels: Vec<f64>,
}

impl Envelope {
    fn silence(&self) -> f64 {
        (self.threshold * 0.25).min(self.reference * 0.04).max(0.0015)
    }

    fn measure(samples: &[f32], rate: f64, duration: f64) -> Self {
        let mut e = Self { levels: rms_windows(samples, (rate * WINDOW) as usize), ..Default::default() };
        if e.levels.is_empty() {
            return e;
        }
        let noise = percentile(&e.levels, 0.05);
        e.reference = percentile(&e.levels, 0.85);
        e.threshold = (noise * 2.6).min(e.reference * 0.28).max(e.reference * 0.1).max(0.0025);
        let sustain = (1.5 / WINDOW).round().max(4.0) as usize;
        for (index, window) in e.levels.windows(sustain).enumerate() {
            let active = window.iter().filter(|&&l| l >= e.threshold).count();
            let peak = window.iter().fold(0.0f64, |m, &l| m.max(l));
            if active < sustain * 2 / 3 || peak < e.threshold * 1.45 {
                continue;
            }
            e.audible_start = (index as f64 * WINDOW - 0.1).max(0.0);
            break;
        }
        e.content_end = duration;
        let silence = e.silence();
        let mut quiet = e.levels.len();
        while quiet > 0 && e.levels[quiet - 1] < silence {
            quiet -= 1;
        }
        if duration - quiet as f64 * WINDOW >= 0.35 {
            e.content_end = (quiet as f64 * WINDOW).max(0.0);
        } else {
            for end in (sustain + 1..=e.levels.len()).rev() {
                let window = &e.levels[end - sustain..end];
                let active = window.iter().filter(|&&l| l >= e.threshold).count();
                if active >= sustain / 2 && average(&e.levels, end - sustain, end) >= e.threshold * 0.85 {
                    e.content_end = duration.min(end as f64 * WINDOW);
                    break;
                }
            }
        }
        e
    }
}

/// A sustained return after a deep quiet passage.
fn material_recovery(levels: &[f64], start: usize, sustain: usize, reference: f64, quiet: f64) -> bool {
    if reference <= 0.0 || quiet >= reference * 0.38 {
        return false;
    }
    let threshold = (reference * 0.72).max(quiet * 1.8);
    (start..=levels.len().saturating_sub(sustain)).filter(|i| i + sustain <= levels.len()).any(|i| average(levels, i, i + sustain) >= threshold)
}

fn quiet_then_recovery(levels: &[f64], start: usize, sustain: usize, reference: f64) -> bool {
    let mut quiet = false;
    let mut index = start;
    while reference > 0.0 && index + sustain <= levels.len() {
        let level = average(levels, index, index + sustain);
        if level < reference * 0.38 {
            quiet = true;
        } else if quiet && level >= reference * 0.72 {
            return true;
        }
        index += 1;
    }
    false
}

/// A late silence with music again after it, backed up to where its energy fell away.
fn mix_out_time(samples: &[f32], rate: f64, duration: f64, envelope: &Envelope) -> f64 {
    const STEP: f64 = 0.05;
    let levels = rms_windows(samples, (rate * STEP) as usize);
    if levels.is_empty() {
        return envelope.content_end;
    }
    let silence = envelope.silence();
    let search = levels.len().min((duration * 0.55 / STEP) as usize);
    let context = (2.0 / STEP) as usize;
    let recovery = (3.0 / STEP).round() as usize;
    let (mut best, mut best_len) = (0, 0.0);
    let mut index = search;
    while index < levels.len() {
        if levels[index] >= silence {
            index += 1;
            continue;
        }
        let mut end = index + 1;
        while end < levels.len() && levels[end] < silence {
            end += 1;
        }
        let length = (end - index) as f64 * STEP;
        if length >= 0.3 && end as f64 * STEP <= duration - 4.0 {
            let peak = |r: &[f64]| r.iter().fold(0.0f64, |m, &l| m.max(l));
            let before = peak(&levels[index.saturating_sub(context)..index]);
            let after = peak(&levels[end..levels.len().min(end + context)]);
            // Earlier gaps are protected when the main arrangement comes back.
            let early = index as f64 * STEP < envelope.content_end * 0.8;
            if before >= silence * 2.0
                && after >= silence * 2.0
                && (!early || !material_recovery(&levels, end, recovery, envelope.reference, average(&levels, index, end)))
                && length > best_len
            {
                (best, best_len) = (index, length);
            }
        }
        index = end;
    }
    if best == 0 {
        return envelope.content_end;
    }
    let cliff = (silence * 2.0).max(envelope.reference * 0.65);
    let back = (4.0 / STEP) as usize;
    let mut start = best;
    while start > search && best - start < back && levels[start - 1] < cliff {
        start -= 1;
    }
    start as f64 * STEP
}

fn nearest(values: &[f64], target: f64) -> f64 {
    values.iter().copied().min_by(|a, b| (a - target).abs().total_cmp(&(b - target).abs())).unwrap_or(target)
}

fn at_or_before(values: &[f64], target: f64) -> f64 {
    values.iter().rev().copied().find(|&v| v <= target).or_else(|| values.first().copied()).unwrap_or(target)
}

/// Krumhansl key profiles over the song's pitch classes, and how voice-like each frame's
/// spectrum is.
fn key_and_voice(samples: &[f32], rate: f64, start: f64, end: f64, out: &mut Analysis) -> Vec<(f64, f64)> {
    const N: usize = 4096;
    let hop = N.max((rate * 0.65) as usize);
    let first = samples.len().min((start * rate) as usize);
    let last = samples.len().min((end * rate) as usize);
    let fft = RealFftPlanner::<f64>::new().plan_fft_forward(N);
    let (mut input, mut spectrum) = (fft.make_input_vec(), fft.make_output_vec());
    let mut chroma = [0.0f64; 12];
    let (mut weight, mut low_total, mut voice_total, mut high_total, mut flatness_total, mut frames) = (0.0, 0.0, 0.0, 0.0, 0.0, 0usize);
    let mut voice = Vec::new();
    let probability = |low: f64, vocal: f64, high: f64, flatness: f64| {
        let total = (low + vocal + high).max(1e-12);
        let score = -2.4 + 5.2 * vocal / total - 0.8 * low / total + 0.6 * flatness;
        (1.0 / (1.0 + (-score).exp())).clamp(0.0, 1.0)
    };
    let mut at = first;
    while at + N <= last {
        let mut square = 0.0;
        for (i, x) in input.iter_mut().enumerate() {
            let v = samples[at + i] as f64;
            square += v * v;
            *x = v * (0.5 - 0.5 * (std::f64::consts::TAU * i as f64 / (N - 1) as f64).cos());
        }
        let here = at;
        at += hop;
        let rms = (square / N as f64).sqrt();
        if rms < 0.0025 || fft.process(&mut input, &mut spectrum).is_err() {
            continue;
        }
        let (mut frame_chroma, mut log_sum, mut sum, mut bins) = (0.0, 0.0, 0.0, 0usize);
        let (mut low, mut vocal, mut high) = (0.0, 0.0, 0.0);
        for (bin, c) in spectrum.iter().enumerate().take(N / 2).skip(1) {
            let hz = bin as f64 * rate / N as f64;
            if hz < 45.0 || hz > 5000f64.min(rate * 0.48) {
                continue;
            }
            let power = c.norm_sqr();
            let loud = power.ln_1p();
            if hz < 250.0 {
                low += loud;
            } else if hz <= 4000.0 {
                vocal += loud;
                log_sum += power.max(1e-12).ln();
                sum += power;
                bins += 1;
            } else {
                high += loud;
            }
            let midi = (69.0 + 12.0 * (hz / 440.0).log2()).round() as i64;
            chroma[midi.rem_euclid(12) as usize] += loud * rms;
            frame_chroma += loud;
        }
        let flatness = if bins > 0 && sum > 0.0 { (log_sum / bins as f64).exp() / (sum / bins as f64) } else { 0.0 };
        (low_total, voice_total, high_total, flatness_total) = (low_total + low, voice_total + vocal, high_total + high, flatness_total + flatness);
        voice.push(((here + N / 2) as f64 / rate, probability(low, vocal, high, flatness)));
        weight += (frame_chroma * rms).max(1e-9);
        frames += 1;
    }
    let total: f64 = chroma.iter().sum();
    if total > 0.0 {
        chroma.iter_mut().for_each(|c| *c /= total);
    }
    const MAJOR: [f64; 12] = [6.35, 2.23, 3.48, 2.33, 4.38, 4.09, 2.52, 5.19, 2.39, 3.66, 2.29, 2.88];
    const MINOR: [f64; 12] = [6.33, 2.68, 3.52, 5.38, 2.60, 3.53, 2.54, 4.75, 3.98, 2.69, 3.34, 3.17];
    let mut keys: Vec<(f64, String)> = Vec::with_capacity(24);
    for (root, name) in NOTES.iter().enumerate() {
        for (profile, mode) in [(MAJOR, "major"), (MINOR, "minor")] {
            let score = (0..12).map(|p| chroma[p] * profile[(p + 12 - root) % 12]).sum();
            keys.push((score, format!("{name} {mode}")));
        }
    }
    keys.sort_by(|a, b| b.0.total_cmp(&a.0));
    if weight > 0.0 {
        out.key = keys[0].1.clone();
        out.key_confidence = ((keys[0].0 - keys[1].0) / keys[0].0.max(0.01) * 4.0).clamp(0.0, 1.0);
    }
    out.vocal_probability = probability(low_total, voice_total, high_total, flatness_total / frames.max(1) as f64);
    voice
}

pub const NOTES: [&str; 12] = ["C", "C♯", "D", "E♭", "E", "F", "F♯", "G", "A♭", "A", "B♭", "B"];

/// 4/4 music in eight-bar phrases: where the intro ends and the outro starts, and the
/// spots a transition could use.
fn structure(envelope: &Envelope, out: &mut Analysis) {
    let phrase = if out.beat_interval > 0.0 { out.beat_interval * 32.0 } else { 16.0 };
    let start = out.downbeats.first().copied().unwrap_or(envelope.audible_start);
    let four = (4.0 / WINDOW) as usize;
    let three = (3.0 / WINDOW).round() as usize;
    let levels = &envelope.levels;
    let first = (envelope.audible_start / WINDOW) as usize;
    let strong = (first..)
        .take_while(|i| i + four <= levels.len())
        .find(|&i| average(levels, i, i + four) >= envelope.reference * 0.62)
        .unwrap_or(first);
    let raw_intro = (start + phrase).max(strong as f64 * WINDOW);
    let intro_max = envelope.content_end.min(48.0);
    out.intro_end = nearest(&out.downbeats, raw_intro).max(envelope.audible_start).min(intro_max);
    let mut raw_outro = out.intro_end.max(envelope.content_end - phrase);
    let mut index = (out.intro_end.max(envelope.content_end * 0.6) / WINDOW) as usize;
    while index + four < levels.len() {
        if average(levels, index, index + four) < envelope.reference * 0.68
            && average(levels, index, levels.len()) < envelope.reference * 0.72
            && !quiet_then_recovery(levels, index, three, envelope.reference)
        {
            raw_outro = index as f64 * WINDOW;
            break;
        }
        index += 1;
    }
    out.outro_start = nearest(&out.downbeats, raw_outro).max(out.intro_end).min(envelope.content_end);

    let mut bounds = vec![start];
    let mut time = start + phrase;
    while time < envelope.content_end {
        bounds.push(time);
        time += phrase;
    }
    bounds.extend([out.intro_end, out.outro_start]);
    bounds.sort_by(f64::total_cmp);
    if bounds.last().is_none_or(|&b| b < envelope.content_end - 0.05) {
        bounds.push(envelope.content_end);
    }
    bounds.dedup_by(|a, b| (*a - *b).abs() < 0.05);
    out.phrase_boundaries = bounds;

    let eight_bars = if out.beat_interval > 0.0 { start + out.beat_interval * 32.0 } else { out.intro_end };
    let latest = envelope.audible_start.max(36f64.min(envelope.content_end * 0.28));
    let target = latest.min(eight_bars);
    out.mix_in_time = at_or_before(&out.downbeats, target).max(envelope.audible_start).min(latest);

    let cue = |time, score, kind| Cue { time, score, kind };
    out.mix_in = vec![cue(out.audible_start, 0.8, CueKind::Pickup)];
    if out.mix_in_time > out.audible_start + 0.1 {
        out.mix_in.push(cue(out.mix_in_time, 0.9, CueKind::IntroDrop));
    }
    let drop = if out.beat_interval > 0.0 { start + out.beat_interval * 32.0 } else { out.intro_end };
    if drop > out.mix_in_time + 0.5 && drop < envelope.content_end * 0.4 {
        out.mix_in.push(cue(at_or_before(&out.downbeats, drop), 0.95, CueKind::MainDrop));
    }
    out.mix_out = Vec::new();
    if out.mix_out_time > 0.0 && out.mix_out_time < envelope.content_end - 1.0 {
        out.mix_out.push(cue(out.mix_out_time, 0.95, CueKind::EnergyCliff));
    }
    out.mix_out.push(cue(out.outro_start, 0.9, CueKind::OutroStart));
    out.mix_out.push(cue(envelope.content_end, 0.75, CueKind::ContentEnd));
}

/// Everything about a song but the models' say, from its mono samples at `rate` (`RATE`).
/// O(n) and allocating: for a worker thread.
pub fn analyze(samples: &[f32], rate: u32) -> Analysis {
    let rate = rate as f64;
    let mut out = Analysis { loudness: -70.0, ..Default::default() };
    if samples.is_empty() || rate < 1000.0 {
        return out;
    }
    out.duration = samples.len() as f64 / rate;
    let envelope = Envelope::measure(samples, rate, out.duration);
    out.audible_start = envelope.audible_start;
    out.content_end = envelope.content_end;
    out.mix_out_time = mix_out_time(samples, rate, out.duration, &envelope);
    tempo::analyze(samples, rate, envelope.audible_start, &mut out);

    let from = samples.len().min((envelope.audible_start * rate) as usize);
    let to = samples.len().min((envelope.content_end * rate) as usize).max(from);
    let square: f64 = samples[from..to].iter().map(|&s| (s as f64) * s as f64).sum();
    out.loudness = (to_db((square / (to - from).max(1) as f64).sqrt()) - 0.691).max(-70.0);

    let stride = envelope.levels.len().div_ceil(240).max(1);
    out.energy = envelope
        .levels
        .iter()
        .enumerate()
        .step_by(stride)
        .map(|(i, &l)| (i as f64 * WINDOW, (l / envelope.reference.max(1e-6)).clamp(0.0, 1.5)))
        .collect();
    let voice = key_and_voice(samples, rate, envelope.audible_start, envelope.content_end, &mut out);
    let mut cursor = 0;
    out.vocal = out
        .energy
        .iter()
        .map(|&(time, energy)| {
            while cursor + 1 < voice.len() && (voice[cursor + 1].0 - time).abs() < (voice[cursor].0 - time).abs() {
                cursor += 1;
            }
            // Silence mustn't read as singing on the shape of its spectrum.
            let p = voice.get(cursor).map_or(out.vocal_probability, |v| v.1);
            (p * if energy > 0.25 { 1.0 } else { 0.3 }).clamp(0.0, 1.0)
        })
        .collect();
    structure(&envelope, &mut out);
    out
}

/// Band-limited resampling of a mono stream, a few samples of it held at a time.
pub fn resample(mut src: impl Iterator<Item = f32>, from: u32, to: u32) -> Vec<f32> {
    if from == to {
        return src.collect();
    }
    let step = from as f64 / to as f64;
    let mut kernel = crate::audio::tempo::Kernel::new();
    kernel.set(step as f32);
    let half = kernel.half;
    // `buf[0]` is the source's sample `first`; before the song, silence.
    let mut buf = vec![0.0f32; half];
    let (mut first, mut t, mut read, mut out) = (-(half as i64), 0.0f64, 0i64, Vec::new());
    loop {
        let centre = t as i64;
        while first + (buf.len() as i64) <= centre + half as i64 {
            match src.next() {
                Some(s) => {
                    buf.push(s);
                    read += 1;
                }
                None if centre < read => buf.push(0.0),
                None => return out,
            }
        }
        let at = (centre - half as i64 + 1 - first) as usize;
        let v: f32 = buf[at..at + 2 * half].iter().enumerate().map(|(i, &s)| s * kernel.at((first + (at + i) as i64) as f64 - t)).sum();
        out.push(v);
        t += step;
        let done = (t as i64 - half as i64 - first) as usize;
        if done > 4096 && done < buf.len() {
            buf.drain(..done);
            first += done as i64;
        }
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;

    /// Kicks at `bpm` over a C major chord, `seconds` long at `rate`, the first beat of
    /// each bar with a lower, louder kick.
    pub fn song(bpm: f64, seconds: f64, rate: u32) -> Vec<f32> {
        let beat = 60.0 / bpm;
        (0..(seconds * rate as f64) as usize)
            .map(|i| {
                let t = i as f64 / rate as f64;
                let n = (t / beat) as usize;
                let since = t - n as f64 * beat;
                let accent = if n.is_multiple_of(4) { 0.8 } else { 0.45 };
                // Drum and click tuned to C, so they don't argue with the chord's key.
                let kick = (std::f64::consts::TAU * 65.41 * since).sin() * (-since * 30.0).exp() * accent;
                let click = (std::f64::consts::TAU * 2093.0 * since).sin() * (-since * 120.0).exp() * 0.25;
                let chord: f64 = [130.81, 261.63, 329.63, 392.0].iter().map(|f| (std::f64::consts::TAU * f * t).sin()).sum::<f64>() * 0.08;
                (kick + click + chord) as f32
            })
            .collect()
    }

    #[test]
    fn tempo_key_and_cues_of_a_generated_song() {
        for bpm in [96.0, 128.0, 140.0] {
            let a = analyze(&song(bpm, 60.0, RATE), RATE);
            assert!((a.bpm - bpm).abs() < 0.6, "{bpm}: {}", a.bpm);
            assert_eq!(a.key, "C major", "{bpm}");
            // Beats on the kicks, to within 40 ms.
            let off = a.beats.iter().filter(|&&b| b > 2.0 && b < 58.0).map(|b| (b - (b / (60.0 / bpm)).round() * (60.0 / bpm)).abs()).fold(0.0, f64::max);
            assert!(off < 0.04, "{bpm}: beats {off} s off");
            // The accented kick is beat one.
            assert!(a.downbeats.iter().skip(1).all(|d| ((d / (60.0 / bpm)).round() as i64) % 4 == 0), "{bpm}: {:?}", &a.downbeats[..4]);
            assert!(a.audible_start < 0.3 && a.content_end > 59.0 && a.outro_start > 30.0, "{a:?}");
            assert_eq!(a.energy.len(), a.vocal.len());
        }
    }

    #[test]
    fn silence_at_the_end_is_left_out_and_silence_has_no_tempo() {
        let mut s = song(120.0, 40.0, RATE);
        s.extend(vec![0.0; RATE as usize * 6]);
        let a = analyze(&s, RATE);
        assert!((a.content_end - 40.0).abs() < 0.5, "{}", a.content_end);
        let quiet = analyze(&vec![0.0; RATE as usize * 10], RATE);
        assert_eq!((quiet.bpm, quiet.key.as_str()), (0.0, ""));
    }

    #[test]
    fn resampling_keeps_a_tone_and_its_length() {
        let tone = |rate: u32, n: usize| (0..n).map(|i| (std::f64::consts::TAU * 440.0 * i as f64 / rate as f64).sin() as f32).collect::<Vec<_>>();
        for from in [44_100, 48_000] {
            let out = resample(tone(from, from as usize).into_iter(), from, RATE);
            assert!((out.len() as i64 - RATE as i64).abs() <= 1, "{}", out.len());
            let want = tone(RATE, out.len());
            let worst = out.iter().zip(&want).skip(100).take(RATE as usize - 200).map(|(a, b)| (a - b).abs()).fold(0.0, f32::max);
            assert!(worst < 0.02, "{from}: {worst}");
        }
    }

    #[test]
    fn kept_on_disk_and_the_oldest_go() {
        let dir = std::env::temp_dir().join(format!("tide-analysis-test-{}", std::process::id()));
        let a = Analysis { bpm: 120.0, key: "A minor".into(), ..Default::default() };
        save(&dir, "one", &a);
        assert_eq!(load(&dir, "one"), Some(a.clone()));
        assert_eq!(load(&dir, "two"), None);
        save(&dir, "two", &a);
        prune(&dir.join("analysis"), 1);
        assert_eq!(std::fs::read_dir(dir.join("analysis")).unwrap().count(), 1);
        let _ = std::fs::remove_dir_all(dir);
    }
}
