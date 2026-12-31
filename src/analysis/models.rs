//! The two neural models of Tide's analysis, run with `rten`: Beat This! (CPJKU, MIT), for
//! where beat one of each bar is, and open-unmix's "vocals" (umxhq, MIT), for when the
//! song going out is singing. A model is loaded for one job and dropped with it.
//!
//! The front ends and the reading of their output are ported from Orchard
//! (`native/analyzer/*_spectrogram.cpp`, `electron/audio/*Tracker.js`), Copyright (C)
//! 2026 SFG545, AGPL-3.0-or-later.

use std::path::PathBuf;
use std::sync::Arc;

use anyhow::Context;
use realfft::RealFftPlanner;
use rten::{Model, RunOptions, ThreadPool};
use rten_tensor::prelude::*;
use rten_tensor::Tensor;

use super::Analysis;

pub const BEAT_RATE: u32 = 22_050;
pub const VOCAL_RATE: u32 = 44_100;
const BEAT_FILE: &str = "beat_this_int8.onnx";
const VOCAL_FILE: &str = "vocals_umxhq_int8.onnx";

/// Where the models are: `models` beside the program (the installer's), else the
/// source tree's in a debug build.
fn file(name: &str) -> Option<PathBuf> {
    let beside = std::env::current_exe().ok()?.parent()?.join("models").join(name);
    if beside.is_file() {
        return Some(beside);
    }
    // Compiled out of releases, so no path of the machine that built it goes along.
    #[cfg(any(debug_assertions, test))]
    {
        let dev = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("assets/models").join(name);
        if dev.is_file() {
            return Some(dev);
        }
    }
    None
}

struct Net {
    model: Model,
    pool: Arc<ThreadPool>,
}

impl Net {
    fn load(name: &str) -> anyhow::Result<Self> {
        let path = file(name).with_context(|| format!("the model {name} isn't installed"))?;
        // Two threads, as Tide runs them: this happens while music plays.
        Ok(Self { model: Model::load_file(path)?, pool: Arc::new(ThreadPool::with_num_threads(2)) })
    }

    fn run(&self, input: &str, shape: &[usize], data: Vec<f32>, outputs: &[&str]) -> anyhow::Result<Vec<Vec<f32>>> {
        let tensor = Tensor::from_data(shape, data);
        let ids = outputs.iter().map(|n| self.model.node_id(n)).collect::<Result<Vec<_>, _>>()?;
        let mut options = RunOptions::default();
        options.thread_pool = Some(self.pool.clone());
        let out = self.model.run(vec![(self.model.node_id(input)?, tensor.view().into())], &ids, Some(options))?;
        out.into_iter().map(|v| Ok(Tensor::<f32>::try_from(v)?.to_vec())).collect()
    }
}

/// Magnitudes of each `n`-sample periodic-Hann frame, `hop` apart, centred on its sample
/// (the ends reflected), as `torch.stft` does.
fn stft(samples: &[f32], n: usize, hop: usize, mut frame: impl FnMut(usize, &[f32])) -> usize {
    let pad = n / 2;
    if samples.len() <= pad + 1 {
        return 0;
    }
    let padded: Vec<f32> = samples[1..=pad].iter().rev().chain(samples).chain(samples[samples.len() - 1 - pad..samples.len() - 1].iter().rev()).copied().collect();
    let frames = (padded.len() - n) / hop + 1;
    let fft = RealFftPlanner::<f32>::new().plan_fft_forward(n);
    let (mut input, mut spectrum, mut magnitude) = (fft.make_input_vec(), fft.make_output_vec(), vec![0.0; n / 2 + 1]);
    let window: Vec<f32> = (0..n).map(|i| (0.5 - 0.5 * (std::f64::consts::TAU * i as f64 / n as f64).cos()) as f32).collect();
    for f in 0..frames {
        for (i, x) in input.iter_mut().enumerate() {
            *x = padded[f * hop + i] * window[i];
        }
        if fft.process(&mut input, &mut spectrum).is_ok() {
            magnitude.iter_mut().zip(&spectrum).for_each(|(m, c)| *m = c.norm());
            frame(f, &magnitude);
        }
    }
    frames
}

const MEL_FFT: usize = 1024;
const MELS: usize = 128;

/// The log-mel spectrogram Beat This! was trained on: frames of 128 bands, 50 a second.
fn mel_spectrogram(samples: &[f32]) -> (Vec<f32>, usize) {
    const F_SP: f64 = 200.0 / 3.0;
    let log_step = 6.4f64.ln() / 27.0;
    // Slaney's mel scale, torchaudio's: linear below 1 kHz.
    let to_mel = |hz: f64| if hz >= 1000.0 { 1000.0 / F_SP + (hz / 1000.0).ln() / log_step } else { hz / F_SP };
    let to_hz = |mel: f64| if mel >= 1000.0 / F_SP { 1000.0 * (log_step * (mel - 1000.0 / F_SP)).exp() } else { F_SP * mel };
    let (low, high) = (to_mel(30.0), to_mel(11_000.0));
    let edges: Vec<f64> = (0..MELS + 2).map(|i| to_hz(low + (high - low) * i as f64 / (MELS + 1) as f64)).collect();
    let bin_hz = BEAT_RATE as f64 / MEL_FFT as f64;
    // Triangles of unit height, each as the run of bins it covers.
    let filters: Vec<(usize, Vec<f32>)> = edges
        .windows(3)
        .map(|e| {
            let first = (e[0] / bin_hz).floor() as usize;
            let last = ((e[2] / bin_hz).ceil() as usize).min(MEL_FFT / 2);
            let weights = (first..=last).map(|b| (((b as f64 * bin_hz - e[0]) / (e[1] - e[0])).min((e[2] - b as f64 * bin_hz) / (e[2] - e[1])).max(0.0)) as f32);
            (first, weights.collect())
        })
        .collect();
    let norm = (MEL_FFT as f32).sqrt();
    let mut values = Vec::new();
    let frames = stft(samples, MEL_FFT, 441, |_, magnitude| {
        values.extend(filters.iter().map(|(first, weights)| {
            let energy: f32 = weights.iter().zip(&magnitude[*first..]).map(|(w, m)| w * m / norm).sum();
            (1000.0 * energy.max(1e-10)).ln_1p()
        }));
    });
    (values, frames)
}

const CHUNK: usize = 1500;
const BORDER: usize = 6;
/// A window that takes exactly one run of the model.
pub const BEAT_WINDOW_SECONDS: f64 = (CHUNK - 2 * BORDER) as f64 / 50.0;

/// Where the model's chunks start over `frames` (negative: padded before the song).
fn chunk_starts(frames: usize) -> Vec<isize> {
    let (frames, step) = (frames as isize, (CHUNK - 2 * BORDER) as isize);
    let border = BORDER as isize;
    let mut starts: Vec<isize> = (-border..frames - border).step_by(step as usize).collect();
    if starts.is_empty() {
        starts.push(-border);
    }
    if frames > step {
        *starts.last_mut().unwrap() = frames - (CHUNK as isize - border);
    }
    // A tail that would add almost nothing doesn't earn a run of its own.
    while starts.len() > 1 && starts[starts.len() - 1] - starts[starts.len() - 2] < 2 * border {
        starts.pop();
    }
    starts
}

/// Peaks over seven frames with a positive logit, adjacent ones merged, then placed
/// between frames by a parabola.
fn peaks(logits: &[f32]) -> Vec<f64> {
    let found: Vec<usize> = (0..logits.len())
        .filter(|&i| logits[i] > 0.0 && logits[i.saturating_sub(3)..(i + 4).min(logits.len())].iter().all(|&v| v <= logits[i]))
        .collect();
    let mut merged = Vec::new();
    let mut i = 0;
    while i < found.len() {
        let (mut mean, mut count) = (found[i] as f64, 1.0);
        while i + 1 < found.len() && found[i + 1] as f64 - mean <= 1.0 {
            i += 1;
            count += 1.0;
            mean += (found[i] as f64 - mean) / count;
        }
        merged.push(mean.round() as usize);
        i += 1;
    }
    merged
        .into_iter()
        .map(|f| {
            if f == 0 || f + 1 >= logits.len() {
                return f as f64;
            }
            let (l, c, r) = (logits[f - 1] as f64, logits[f] as f64, logits[f + 1] as f64);
            let d = l - 2.0 * c + r;
            f as f64 + if d.abs() > 1e-9 { (0.5 * (l - r) / d).clamp(-0.5, 0.5) } else { 0.0 }
        })
        .collect()
}

fn median(mut values: Vec<f64>) -> f64 {
    values.sort_by(f64::total_cmp);
    values.get(values.len() / 2).copied().unwrap_or(0.0)
}

/// What the beat model found in one window.
#[derive(Debug, Default)]
pub struct Grid {
    pub beats: Vec<f64>,
    pub downbeats: Vec<f64>,
    pub bpm: f64,
    pub confidence: f64,
}

/// A grid from the model's beat and downbeat logits, 50 a second.
fn grid(beat: &[f32], downbeat: &[f32]) -> Option<Grid> {
    let frames = peaks(beat);
    if frames.len() < 8 {
        return None;
    }
    let beats: Vec<f64> = frames.iter().map(|f| f / 50.0).collect();
    let gaps: Vec<f64> = beats.windows(2).map(|w| w[1] - w[0]).collect();
    let rough = median(gaps.clone());
    let kept: Vec<f64> = gaps.iter().copied().filter(|g| (g - rough).abs() <= rough * 0.2).collect();
    let interval = median(if kept.len() >= 4 { kept } else { gaps.clone() });
    let bpm = 60.0 / interval;
    if !(rough > 0.0 && (40.0..=220.0).contains(&bpm)) {
        return None;
    }
    // Each downbeat is one of the beats.
    let mut downbeats: Vec<f64> = peaks(downbeat).iter().map(|f| super::nearest(&beats, f / 50.0)).collect();
    downbeats.dedup();
    // The model gives no confidence: how regular the grid is and how clear its peaks.
    let regular = gaps.iter().filter(|g| (*g - rough).abs() <= rough * 0.1).count() as f64 / gaps.len() as f64;
    let strength = 1.0 / (1.0 + (-(median(frames.iter().map(|f| beat[f.round() as usize] as f64).collect()) - 0.5)).exp());
    Some(Grid { beats, downbeats, bpm, confidence: (0.35 + 0.4 * regular + 0.25 * strength).clamp(0.0, 0.95) })
}

fn track(net: &Net, samples: &[f32]) -> anyhow::Result<Option<Grid>> {
    let (values, frames) = mel_spectrogram(samples);
    if frames == 0 {
        return Ok(None);
    }
    let (mut beat, mut downbeat) = (vec![-1000.0f32; frames], vec![-1000.0f32; frames]);
    // Last to first, so the earliest chunk's say on a frame wins.
    for &start in chunk_starts(frames).iter().rev() {
        let from = start.max(0) as usize;
        let to = ((start + CHUNK as isize).max(0) as usize).min(frames);
        let left = (-start).max(0) as usize;
        let right = ((start + CHUNK as isize - frames as isize).max(0) as usize).min(BORDER);
        let length = to.saturating_sub(from) + left + right;
        let mut chunk = vec![0.0; length * MELS];
        chunk[left * MELS..][..(to - from) * MELS].copy_from_slice(&values[from * MELS..to * MELS]);
        let out = net.run("input_spectrogram", &[1, length, MELS], chunk, &["beat", "downbeat"])?;
        let edge = if length < 2 * BORDER { 0 } else { BORDER };
        for (offset, (&b, &d)) in out[0].iter().zip(out[1].iter()).enumerate().take(length - edge).skip(edge) {
            let at = start + offset as isize;
            if at >= 0 && (at as usize) < frames {
                beat[at as usize] = b;
                downbeat[at as usize] = d;
            }
        }
    }
    Ok(grid(&beat, &downbeat))
}

/// The model's say on a song's measured grid, from windows of it at `BEAT_RATE`: each
/// (samples, where it starts in seconds). The measured beats stay; the model picks which
/// is beat one, and lowers the confidence when its own beats fall elsewhere.
fn apply(analysis: &mut Analysis, found: &[(f64, Grid)]) {
    let beats = &analysis.beats;
    if beats.len() < 8 || analysis.bpm <= 0.0 {
        return;
    }
    let interval = 60.0 / analysis.bpm;
    let index_of = |time: f64| {
        let after = beats.partition_point(|&b| b < time).clamp(1, beats.len() - 1);
        if (beats[after - 1] - time).abs() <= (beats[after] - time).abs() { after - 1 } else { after }
    };
    let mut votes = [0usize; 4];
    let (mut agreement, mut confidence) = (f64::MAX, 0.0f64);
    for (offset, grid) in found {
        let ratio = grid.bpm / analysis.bpm;
        // An octave apart is one rhythm read at two levels; 3:2 and the like, no opinion.
        if (ratio / 2f64.powf(ratio.log2().round()) - 1.0).abs() > 0.06 {
            continue;
        }
        let distance = median(grid.beats.iter().map(|t| (beats[index_of(t + offset)] - (t + offset)).abs()).collect()) / interval;
        agreement = agreement.min(distance);
        confidence = confidence.max(grid.confidence);
        if distance <= 0.3 {
            grid.downbeats.iter().for_each(|d| votes[index_of(d + offset) % 4] += 1);
        }
    }
    if agreement == f64::MAX {
        return;
    }
    if agreement > 0.3 {
        // One of the two is on the offbeat: don't beat-match on it.
        analysis.beat_confidence = analysis.beat_confidence.min(0.45);
        return;
    }
    analysis.beat_confidence = analysis.beat_confidence.max(confidence);
    let total: usize = votes.iter().sum();
    let winner = (0..4).max_by_key(|&i| (votes[i], std::cmp::Reverse(i))).unwrap_or(0);
    if total >= 4 && votes[winner] * 2 > total {
        analysis.downbeats = analysis.beats.iter().copied().skip(winner).step_by(4).collect();
    }
}

/// Runs Beat This! over the windows and folds what it found into `analysis`.
pub fn refine_beats(analysis: &mut Analysis, windows: &[(f64, &[f32])]) -> anyhow::Result<()> {
    let net = Net::load(BEAT_FILE)?;
    let mut found = Vec::new();
    for &(offset, samples) in windows {
        if let Some(grid) = track(&net, samples)? {
            found.push((offset, grid));
        }
    }
    apply(analysis, &found);
    Ok(())
}

const VOCAL_FFT: usize = 4096;
const VOCAL_HOP: usize = 1024;
const BINS: usize = VOCAL_FFT / 2 + 1;
/// The model's fixed width.
const VOCAL_FRAMES: usize = 960;

/// The longest stretch the vocal model takes in one go.
pub const VOCAL_SECONDS: f64 = ((VOCAL_FRAMES - 1) * VOCAL_HOP) as f64 / VOCAL_RATE as f64;
/// Points a second in the vocal curve.
pub const VOCAL_FPS: f64 = VOCAL_RATE as f64 / VOCAL_HOP as f64;

/// How much of the voice band (200-4000 Hz) is voice, `VOCAL_FPS` points a second, for a
/// stereo slice at `VOCAL_RATE` (at most `VOCAL_SECONDS` of it is read).
pub fn vocal_curve(left: &[f32], right: &[f32]) -> anyhow::Result<Vec<f32>> {
    let mut mix = vec![0.0f32; 2 * BINS * VOCAL_FRAMES];
    let mut used = 0;
    for (channel, samples) in [left, right].into_iter().enumerate() {
        let frames = stft(samples, VOCAL_FFT, VOCAL_HOP, |f, magnitude| {
            if f < VOCAL_FRAMES {
                magnitude.iter().enumerate().for_each(|(bin, &m)| mix[(channel * BINS + bin) * VOCAL_FRAMES + f] = m);
            }
        });
        used = frames.min(VOCAL_FRAMES);
    }
    if used == 0 {
        return Ok(Vec::new());
    }
    let net = Net::load(VOCAL_FILE)?;
    let out = net.run("mix_magnitude", &[1, 2, BINS, VOCAL_FRAMES], mix.clone(), &["target_magnitude"])?;
    let target = &out[0];
    anyhow::ensure!(target.len() == mix.len(), "the vocal model's output is the wrong size");
    let low = 200 * VOCAL_FFT / VOCAL_RATE as usize;
    let high = (4000 * VOCAL_FFT).div_ceil(VOCAL_RATE as usize).min(BINS - 1);
    Ok((0..used)
        .map(|f| {
            let (mut sum, mut count) = (0.0, 0);
            for channel in 0..2 {
                for bin in low..=high {
                    let i = (channel * BINS + bin) * VOCAL_FRAMES + f;
                    if mix[i] > 1e-6 {
                        sum += (target[i] / mix[i]).clamp(0.0, 1.0);
                        count += 1;
                    }
                }
            }
            if count > 0 { sum / count as f32 } else { 0.0 }
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::analysis::tests::song;

    #[test]
    fn chunks_cover_the_song_and_a_window_takes_one() {
        assert_eq!(chunk_starts(1489), [-6]);
        assert_eq!(chunk_starts(3000), [-6, 1482, 1506]);
    }

    #[test]
    fn a_grid_from_logits() {
        // A beat every 25 frames (120 BPM), every fourth a downbeat.
        let mut beat = vec![-5.0f32; 500];
        let mut down = beat.clone();
        (10..500).step_by(25).for_each(|i| beat[i] = 3.0);
        (10..500).step_by(100).for_each(|i| down[i] = 3.0);
        let g = grid(&beat, &down).unwrap();
        assert!((g.bpm - 120.0).abs() < 0.1 && g.beats.len() == 20 && g.downbeats == [0.2, 2.2, 4.2, 6.2, 8.2], "{g:?}");
    }

    #[test]
    fn the_models_bar_wins_and_an_offbeat_grid_loses_trust() {
        let mut a = Analysis { bpm: 120.0, beat_confidence: 0.3, beats: (0..40).map(|i| i as f64 * 0.5).collect(), ..Default::default() };
        let grid = |shift: f64| Grid { beats: (0..16).map(|i| i as f64 * 0.5 + shift).collect(), downbeats: (0..4).map(|i| 1.0 + i as f64 * 2.0 + shift).collect(), bpm: 120.0, confidence: 0.9 };
        apply(&mut a, &[(0.0, grid(0.0))]);
        assert_eq!((a.downbeats[0], a.beat_confidence), (1.0, 0.9));
        apply(&mut a, &[(0.0, grid(0.25))]);
        assert_eq!(a.beat_confidence, 0.45);
    }

    /// The real models over generated audio, loaded and run by `rten`.
    #[test]
    fn beat_this_finds_the_beat_of_a_generated_song() {
        let audio = song(120.0, BEAT_WINDOW_SECONDS, BEAT_RATE);
        let started = std::time::Instant::now();
        let net = Net::load(BEAT_FILE).unwrap();
        let g = track(&net, &audio).unwrap().expect("a grid");
        println!("beat model: {:?}, {} beats, {} downbeats, {} BPM, confidence {}", started.elapsed(), g.beats.len(), g.downbeats.len(), g.bpm, g.confidence);
        assert!((g.bpm - 120.0).abs() < 2.0, "{}", g.bpm);
        assert!(!g.downbeats.is_empty());
    }

    /// A sung "ah": harmonics of a wavering note, shaped by a mouth's resonances, in
    /// syllables.
    fn voice(seconds: f64) -> Vec<f32> {
        let mut phase = 0.0f64;
        (0..(seconds * VOCAL_RATE as f64) as usize)
            .map(|i| {
                let t = i as f64 / VOCAL_RATE as f64;
                let pitch = 220.0 * (1.0 + 0.03 * (std::f64::consts::TAU * 5.5 * t).sin());
                phase += std::f64::consts::TAU * pitch / VOCAL_RATE as f64;
                let formant = |hz: f64| [(700.0, 1.0), (1220.0, 0.6), (2600.0, 0.35)].iter().map(|(f, a)| a / (1.0 + ((hz - f) / 120.0f64).powi(2))).sum::<f64>();
                let sum: f64 = (1..=18).map(|h| (phase * h as f64).sin() * (formant(pitch * h as f64) + 0.03)).sum();
                (sum * (0.6 + 0.4 * (std::f64::consts::TAU * 2.5 * t).sin()) * 0.25) as f32
            })
            .collect()
    }

    /// Hiss bursts, like a snare's, twice a second.
    fn hiss(seconds: f64) -> Vec<f32> {
        let mut seed = 1u32;
        (0..(seconds * VOCAL_RATE as f64) as usize)
            .map(|i| {
                seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                let since = (i as f64 / VOCAL_RATE as f64) % 0.5;
                ((seed as f64 / u32::MAX as f64 - 0.5) * (-since * 20.0).exp() * 0.6) as f32
            })
            .collect()
    }

    #[test]
    fn the_vocal_model_tells_a_voice_from_drums() {
        let mean = |audio: Vec<f32>| {
            let started = std::time::Instant::now();
            let curve = vocal_curve(&audio, &audio).unwrap();
            assert!((curve.len() as f64 / VOCAL_FPS - 8.0).abs() < 0.1, "{}", curve.len());
            assert!(curve.iter().all(|v| (0.0..=1.0).contains(v)));
            let mean = curve.iter().sum::<f32>() / curve.len() as f32;
            println!("vocal model: {:?}, {} points, mean {mean}", started.elapsed(), curve.len());
            mean
        };
        let (sung, drums) = (mean(voice(8.0)), mean(hiss(8.0)));
        assert!(sung > drums + 0.2, "voice {sung}, drums {drums}");
    }
}
