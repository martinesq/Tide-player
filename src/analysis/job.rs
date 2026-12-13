//! Measuring a song from its stream's buffer: blocking and allocating, so for a thread
//! that's neither the interface's nor the audio's.

use std::sync::Arc;
use std::time::Duration;

use rodio::Source;

use super::{Analysis, RATE, models, resample};
use crate::stream::{self, Shared, TrackDecoder};

/// Longer than this (an hour-long mix) isn't measured: it would take too much memory.
pub const LONGEST: Duration = Duration::from_secs(20 * 60);

fn open(shared: &Arc<Shared>, seekable: bool) -> anyhow::Result<(TrackDecoder, usize, u32)> {
    // A protected song's samples are never seen.
    anyhow::ensure!(shared.drm.is_none(), "a protected song can't be analysed");
    anyhow::ensure!(Duration::from_millis(shared.duration_ms) <= LONGEST, "too long to analyse");
    let decoder = stream::decoder(shared.clone(), seekable)?;
    let (channels, rate) = (decoder.channels().get() as usize, decoder.sample_rate().get());
    Ok((decoder, channels, rate))
}

/// The song in `shared` (all of it downloaded), with the beat model's say if `deep`.
pub fn measure(shared: &Arc<Shared>, deep: bool) -> anyhow::Result<Analysis> {
    let (mut decoder, channels, rate) = open(shared, false)?;
    let longest = LONGEST.as_secs() as usize * rate as usize;
    let mono = std::iter::from_fn(move || {
        let first = decoder.next()?;
        Some((first + (1..channels).filter_map(|_| decoder.next()).sum::<f32>()) / channels as f32)
    });
    let full = resample(mono.take(longest), rate, models::BEAT_RATE);
    anyhow::ensure!(!full.is_empty(), "nothing to decode");
    let mut analysis = super::analyze(&resample(full.iter().copied(), models::BEAT_RATE, RATE), RATE);
    if deep {
        // The head and the tail, where the transitions happen.
        let window = (models::BEAT_WINDOW_SECONDS * models::BEAT_RATE as f64) as usize;
        let tail = full.len().saturating_sub(window);
        let windows: Vec<(f64, &[f32])> = if full.len() <= 2 * window {
            vec![(0.0, &full[..])]
        } else {
            vec![(0.0, &full[..window]), (tail as f64 / models::BEAT_RATE as f64, &full[tail..])]
        };
        match models::refine_beats(&mut analysis, &windows) {
            Ok(()) => analysis.model_checked = true,
            // Asked again next time: the model may be there by then.
            Err(e) => log::warn!("beat model: {e:#}"),
        }
    }
    Ok(analysis)
}

/// When the song in `shared` sings between `from` and `from + length` (see
/// `models::vocal_curve`).
pub fn vocals(shared: &Arc<Shared>, from: f64, length: f64) -> anyhow::Result<Vec<f32>> {
    let (mut decoder, channels, rate) = open(shared, true)?;
    decoder.try_seek(Duration::from_secs_f64(from.max(0.0))).map_err(|e| anyhow::anyhow!("{e}"))?;
    let frames = (length.min(models::VOCAL_SECONDS) * rate as f64) as usize;
    let (mut left, mut right) = (Vec::with_capacity(frames), Vec::with_capacity(frames));
    while left.len() < frames {
        let Some(first) = decoder.next() else { break };
        let mut second = first;
        for channel in 1..channels {
            let s = decoder.next().unwrap_or(0.0);
            if channel == 1 {
                second = s;
            }
        }
        left.push(first);
        right.push(second);
    }
    let at_model_rate = |v: Vec<f32>| resample(v.into_iter(), rate, models::VOCAL_RATE);
    models::vocal_curve(&at_model_rate(left), &at_model_rate(right))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// From a stream's bytes, as a download gives them: decoded, measured, and (sought
    /// into) heard by the vocal model.
    #[test]
    fn a_stream_is_decoded_and_measured() {
        let shared = Shared::from_bytes(include_bytes!("../testdata/opus.webm").to_vec(), 1_010, None);
        let a = measure(&shared, true).unwrap();
        assert!((a.duration - 1.01).abs() < 0.02 && a.loudness > -40.0 && a.model_checked, "{a:?}");
        let curve = vocals(&shared, 0.5, 0.5).unwrap();
        assert!((curve.len() as f64 / models::VOCAL_FPS - 0.5).abs() < 0.1, "{}", curve.len());
    }
}
