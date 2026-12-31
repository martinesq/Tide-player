//! Tempo and a beat grid tracked through the song.
//!
//! Ported from Orchard's analyzer (`native/analyzer/tempo_analysis.cpp`), Copyright (C)
//! 2026 SFG545, AGPL-3.0-or-later.

use realfft::RealFftPlanner;

use super::Analysis;

const FRAME: usize = 512;
const HOP: usize = 128;
/// The most envelope kept (a memory guard), and the most the tempo search reads.
const MAX_ENVELOPE_SECONDS: f64 = 1200.0;
const MAX_SEARCH_SECONDS: f64 = 180.0;
/// Below this are kick drums and hardly any snare: what tells the first beat of a bar.
const LOW_BAND_HZ: f64 = 150.0;

/// Less the local mean, then to the peak and square-rooted so quieter onsets count.
fn normalize(envelope: &mut [f64], fps: f64) {
    let radius = ((fps * 0.35) as usize).max(2);
    let mut prefix = vec![0.0; envelope.len() + 1];
    for (i, v) in envelope.iter().enumerate() {
        prefix[i + 1] = prefix[i] + v;
    }
    for (i, v) in envelope.iter_mut().enumerate() {
        let (left, right) = (i.saturating_sub(radius), (i + radius + 1).min(prefix.len() - 1));
        *v = (*v - (prefix[right] - prefix[left]) / (right - left).max(1) as f64 * 1.08).max(0.0);
    }
    let peak = envelope.iter().fold(0.0f64, |m, &v| m.max(v));
    if peak > 0.0 {
        envelope.iter_mut().for_each(|v| *v = (*v / peak).sqrt());
    }
}

/// Spectral-flux onsets: over the whole spectrum, and over the bass alone.
fn onsets(samples: &[f32], rate: f64) -> (Vec<f64>, Vec<f64>) {
    let usable = samples.len().min((rate * MAX_ENVELOPE_SECONDS) as usize);
    if usable < FRAME {
        return Default::default();
    }
    let frames = 1 + (usable - FRAME) / HOP;
    let low_bins = ((LOW_BAND_HZ * FRAME as f64 / rate) as usize).clamp(2, FRAME / 2);
    let fft = RealFftPlanner::<f64>::new().plan_fft_forward(FRAME);
    let (mut input, mut spectrum) = (fft.make_input_vec(), fft.make_output_vec());
    let window: Vec<f64> = (0..FRAME).map(|i| 0.5 - 0.5 * (std::f64::consts::TAU * i as f64 / (FRAME - 1) as f64).cos()).collect();
    let mut previous = [0.0f64; FRAME / 2];
    let (mut full, mut low) = (vec![0.0; frames], vec![0.0; frames]);
    for frame in 0..frames {
        for (i, x) in input.iter_mut().enumerate() {
            *x = samples[frame * HOP + i] as f64 * window[i];
        }
        if fft.process(&mut input, &mut spectrum).is_err() {
            continue;
        }
        for bin in 1..FRAME / 2 {
            let magnitude = spectrum[bin].norm().ln_1p();
            let rise = (magnitude - previous[bin]).max(0.0);
            full[frame] += rise;
            if bin < low_bins {
                low[frame] += rise;
            }
            previous[bin] = magnitude;
        }
    }
    normalize(&mut full, rate / HOP as f64);
    normalize(&mut low, rate / HOP as f64);
    (full, low)
}

fn correlation(values: &[f64], lag: usize, limit: usize) -> f64 {
    let length = limit.min(values.len());
    if lag == 0 || lag >= length {
        return 0.0;
    }
    let (mut cross, mut left, mut right) = (0.0, 0.0, 0.0);
    for i in lag..length {
        let (a, b) = (values[i], values[i - lag]);
        cross += a * b;
        left += a * a;
        right += b * b;
    }
    cross / (left * right).max(1e-12).sqrt()
}

fn sample(values: &[f64], position: f64) -> f64 {
    if position < 0.0 || position >= values.len() as f64 - 1.0 {
        return 0.0;
    }
    let left = position as usize;
    let f = position - left as f64;
    values[left] * (1.0 - f) + values[left + 1] * f
}

/// How far off a peak at `centre` really is, fitting a parabola through its neighbours.
fn refine(left: f64, centre: f64, right: f64) -> f64 {
    let d = left - 2.0 * centre + right;
    if d.abs() > 1e-9 { (0.5 * (left - right) / d).clamp(-0.5, 0.5) } else { 0.0 }
}

/// The offset within a beat that the onsets fall on: a comb of period `lag` over the
/// envelope up to `limit`, and its score.
fn phase(envelope: &[f64], lag: f64, limit: usize) -> (f64, f64) {
    let end = limit.min(envelope.len()) as f64;
    let (mut best, mut best_score) = (0, -1.0);
    for offset in 0..(lag.round() as usize).max(1) {
        let (mut score, mut count, mut at) = (0.0, 0, offset as f64);
        while at < end {
            score += sample(envelope, at);
            count += 1;
            at += lag;
        }
        score /= count.max(1) as f64;
        if score > best_score {
            (best, best_score) = (offset, score);
        }
    }
    (best as f64, best_score)
}

/// The grid tracked beat by beat from `first` (frames), each pulled to the onset near
/// where it was due: the beats, and the interval learnt at each pull.
fn track(envelope: &[f64], first: f64, start: f64, last: f64) -> (Vec<f64>, Vec<f64>) {
    let (mut beats, mut intervals) = (Vec::new(), Vec::new());
    let radius = start * 0.25;
    let drift = start * 0.03;
    let (mut position, mut interval) = (first, start);
    let end = envelope.len() as f64 - 1.0;
    while position <= last + 1e-6 && interval > 1.0 {
        beats.push(position.max(0.0));
        let due = position + interval;
        if due > last + 1e-6 {
            break;
        }
        if due + radius < end {
            let (low, high) = ((due - radius).floor().max(0.0) as usize, ((due + radius).ceil() as usize).min(envelope.len() - 1));
            let (mut value, mut at) = (-1.0, 0usize);
            for (frame, &level) in envelope.iter().enumerate().take(high + 1).skip(low) {
                if level > value {
                    (value, at) = (level, frame);
                }
            }
            // Only a real onset steers: a passage with no drums is coasted through.
            if value > 0.15 {
                let mut found = at as f64;
                if at > 0 && at + 1 < envelope.len() {
                    found += refine(envelope[at - 1], envelope[at], envelope[at + 1]);
                }
                let error = found - due;
                position = due + 0.20 * error;
                interval = (interval + 0.01 * error).clamp(start - drift, start + drift);
                intervals.push(interval);
                continue;
            }
        }
        position = due;
    }
    (beats, intervals)
}

/// Fills `out`'s tempo, beats and downbeats, leaving them empty without a tempo to defend.
pub fn analyze(samples: &[f32], rate: f64, audible_start: f64, out: &mut Analysis) {
    let (envelope, low) = onsets(samples, rate);
    // Nothing ever rises (silence, a held tone): there is no beat to find.
    if envelope.len() < 64 || envelope.iter().all(|&v| v == 0.0) {
        return;
    }
    let fps = rate / HOP as f64;
    let limit = envelope.len().min((fps * MAX_SEARCH_SECONDS) as usize);
    let shortest = ((fps * 60.0 / 200.0).floor() as usize).max(2);
    let longest = (fps * 60.0 / 70.0).ceil() as usize;
    let mut scores = vec![0.0; longest + 1];
    let mut best = shortest;
    for lag in shortest..=longest {
        let bpm = fps * 60.0 / lag as f64;
        scores[lag] = correlation(&envelope, lag, limit) + 0.42 * correlation(&envelope, lag * 2, limit) + 0.08 * (-((bpm - 118.0) / 75.0f64).powi(2)).exp();
        if scores[lag] > scores[best] {
            best = lag;
        }
    }
    // Which metrical level: the winner against its half and double.
    let prior = |bpm: f64| (-0.5 * ((bpm / 120.0).log2() / 0.7).powi(2)).exp();
    let found = best;
    let mut top = -1.0;
    for ratio in [0.5, 1.0, 2.0] {
        let lag = (found as f64 * ratio).round() as usize;
        if lag < shortest || lag > longest {
            continue;
        }
        let score = correlation(&envelope, lag, limit) * prior(fps * 60.0 / lag as f64);
        if score > top {
            (top, best) = (score, lag);
        }
    }
    let mut lag = best as f64;
    if best > shortest && best < longest {
        lag += refine(correlation(&envelope, best - 1, limit), correlation(&envelope, best, limit), correlation(&envelope, best + 1, limit));
    }
    let (mut offset, mut strength) = phase(&envelope, lag, (fps * 30.0) as usize);
    let anchor = |offset: f64, lag: f64| {
        let interval = lag / fps;
        let mut first = offset / fps;
        while first + interval < audible_start - 0.15 {
            first += interval;
        }
        while first > audible_start + interval {
            first -= interval;
        }
        first.max(0.0)
    };
    let mut first = anchor(offset, lag);
    let last = samples.len() as f64 / rate * fps;
    let (mut beats, intervals) = track(&envelope, first * fps, lag, last);
    // Once to learn the interval, then again locked to it from the first beat.
    if intervals.len() >= 8 {
        let mut sorted = intervals;
        sorted.sort_by(f64::total_cmp);
        let locked = sorted[sorted.len() / 2];
        if locked > 0.0 {
            lag = locked;
        }
        (offset, strength) = phase(&envelope, lag, envelope.len());
        first = anchor(offset, lag);
        beats = track(&envelope, first * fps, lag, last).0;
    }
    let bpm = fps * 60.0 / lag;
    if !bpm.is_finite() || !(60.0..=220.0).contains(&bpm) {
        return;
    }
    beats.iter_mut().for_each(|b| *b /= fps);

    // Beat one: the offset where the bass (kicks, not snares) hits hardest.
    let (mut downbeat, mut top) = (0, -1.0);
    for start in 0..4 {
        let (mut score, mut count) = (0.0, 0);
        for &beat in beats.iter().take(256).skip(start).step_by(4) {
            score += sample(&low, beat * fps) + 0.4 * sample(&envelope, beat * fps);
            count += 1;
        }
        score /= count.max(1) as f64;
        if score > top {
            (downbeat, top) = (start, score);
        }
    }
    // An onset seen in a frame happened around its window's middle.
    let centre = FRAME as f64 / (2.0 * rate);
    beats.iter_mut().for_each(|b| *b += centre);
    let runner_up = (shortest..=longest).filter(|l| l.abs_diff(best) > 2).map(|l| scores[l]).fold(0.0f64, f64::max);
    let separation = (scores[best] - runner_up) / scores[best].max(0.05);

    out.bpm = bpm;
    out.beat_interval = 60.0 / bpm;
    out.first_beat = first + centre;
    out.beat_confidence = (0.35 * scores[best] + 0.35 * strength + 0.3 * separation.max(0.0)).clamp(0.0, 1.0);
    out.downbeats = beats.iter().copied().skip(downbeat).step_by(4).collect();
    out.beats = beats;
}
