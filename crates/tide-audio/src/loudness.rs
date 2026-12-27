//! How loud a song is, and the gain that brings every song to the same level.
//!
//! The gain is one fixed number per song, so the dynamics inside a song stay as they were mixed.

use crate::StreamDecoder;

/// What a song counts as while nothing is known about it: the usual level of a modern master.
const UNKNOWN: Loudness = Loudness { lufs: -9., peak: 1. };
/// Peak ceiling (~-0.3 dBFS) kept by normalization to prevent bass clipping and inter-sample peaks.
const CEILING: f32 = 0.966;
/// ReplayGain reference loudness (89 dB SPL ≈ -18 LUFS) used by Spotify's Ogg header gain field.
const HEADER_REF_LUFS: f32 = -18.;
/// Length and number of the pieces a whole file is judged by.
const PIECE_SECS: f32 = 2.4;
const PIECES: u64 = 12;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Loudness {
    /// Integrated loudness.
    pub lufs: f32,
    /// Highest sample, 1 being full scale.
    pub peak: f32,
}

impl Loudness {
    /// `None` for values no real recording has.
    pub fn new(lufs: f32, peak: f32) -> Option<Self> {
        ((-60. ..=3.).contains(&lufs) && (0.0001..=8.).contains(&peak)).then_some(Self { lufs, peak })
    }

    /// From the page Spotify puts in front of its Ogg files: ReplayGain offset in dB (ref -18 LUFS), then the peak.
    pub(crate) fn from_header(bytes: &[u8; 8]) -> Option<Self> {
        let [gain, peak] = [0, 4].map(|n| f32::from_le_bytes([bytes[n], bytes[n + 1], bytes[n + 2], bytes[n + 3]]));
        if gain == 0. && (peak == 0. || peak == 1.) {
            return None;
        }
        Self::new(HEADER_REF_LUFS - gain, peak)
    }

    /// Measures a few pieces spread over the file, which takes a moment instead of seconds.
    pub fn measure(mut reader: StreamDecoder) -> Option<Self> {
        let (rate, channels) = (reader.rate as u64, reader.channels);
        let frames = reader.duration_ms * rate / 1000;
        let piece = (rate as f32 * PIECE_SECS) as usize;
        let mut meter = Meter::new(rate as f32, channels);
        if frames <= piece as u64 * PIECES {
            loop {
                meter.push(reader.samples());
                if !reader.advance().ok()? {
                    break;
                }
            }
            return meter.finish();
        }
        for n in 0..PIECES {
            // Not the silence before and after the song.
            let at = frames * (n * 2 + 1) / (PIECES * 2) - piece as u64 / 2;
            if !reader.seek(at).ok()? {
                break;
            }
            meter.cut();
            let mut left = piece * channels;
            while left > 0 {
                let got = reader.samples().len().min(left);
                meter.push(&reader.samples()[..got]);
                left -= got;
                if left > 0 && !reader.advance().ok()? {
                    break;
                }
            }
        }
        meter.finish()
    }
}

/// The gain for a song at a target in LUFS. `None` plays everything as it is.
pub(crate) fn gain(song: Option<Loudness>, target: Option<f32>) -> f32 {
    let Some(target) = target else { return 1. };
    let song = song.unwrap_or(UNKNOWN);
    let gain = 10f32.powf((target - song.lufs).clamp(-24., 12.) / 20.);
    // Keep peaks below the ceiling across all targets (including Loud) so dynamic or older masters
    // never clip or pump continuously against the output limiter at 100% volume.
    gain.min(CEILING / song.peak)
}

/// Loudness after ITU-R BS.1770.
struct Meter {
    channels: usize,
    filters: [[f64; 5]; 2],
    states: Vec<[[f64; 2]; 2]>,
    /// Samples per tenth of a second, and what the running one holds so far.
    step: usize,
    seen: usize,
    energy: f64,
    tenths: Vec<f64>,
    blocks: Vec<f64>,
    peak: f32,
}

impl Meter {
    fn new(rate: f32, channels: usize) -> Self {
        Self {
            channels,
            filters: k_weighting(rate as f64),
            states: vec![[[0.; 2]; 2]; channels],
            step: (rate as usize / 10).max(1),
            seen: 0,
            energy: 0.,
            tenths: Vec::new(),
            blocks: Vec::new(),
            peak: 0.,
        }
    }

    fn push(&mut self, samples: &[f32]) {
        for frame in samples.chunks_exact(self.channels) {
            for (x, state) in frame.iter().zip(&mut self.states) {
                self.peak = self.peak.max(x.abs());
                let mut y = *x as f64;
                for ([b0, b1, b2, a1, a2], s) in self.filters.iter().zip(state) {
                    let out = b0 * y + s[0];
                    s[0] = b1 * y - a1 * out + s[1];
                    s[1] = b2 * y - a2 * out;
                    y = out;
                }
                self.energy += y * y;
            }
            self.seen += 1;
            if self.seen == self.step {
                self.tenths.push(self.energy / self.step as f64);
                (self.seen, self.energy) = (0, 0.);
            }
        }
    }

    /// The next samples come from elsewhere in the song.
    fn cut(&mut self) {
        self.blocks.extend(self.tenths.windows(4).map(|w| w.iter().sum::<f64>() / 4.));
        self.tenths.clear();
        (self.seen, self.energy) = (0, 0.);
    }

    fn finish(mut self) -> Option<Loudness> {
        self.cut();
        let lufs = |energy: f64| -0.691 + 10. * energy.max(1e-12).log10();
        let mean = |blocks: &[f64]| (!blocks.is_empty()).then(|| blocks.iter().sum::<f64>() / blocks.len() as f64);
        self.blocks.retain(|e| lufs(*e) > -70.);
        let gate = lufs(mean(&self.blocks)?) - 10.;
        self.blocks.retain(|e| lufs(*e) > gate);
        Loudness::new(lufs(mean(&self.blocks)?) as f32, self.peak)
    }
}

/// A shelf for the head and a high-pass, as `b0 b1 b2 a1 a2`.
fn k_weighting(rate: f64) -> [[f64; 5]; 2] {
    use std::f64::consts::PI;
    let (gain, q) = (3.999843853973347f64, 0.7071752369554196);
    let k = (PI * 1681.974450955533 / rate).tan();
    let vh = 10f64.powf(gain / 20.);
    let vb = vh.powf(0.4996667741545416);
    let a0 = 1. + k / q + k * k;
    let shelf = [
        (vh + vb * k / q + k * k) / a0,
        2. * (k * k - vh) / a0,
        (vh - vb * k / q + k * k) / a0,
        2. * (k * k - 1.) / a0,
        (1. - k / q + k * k) / a0,
    ];
    let q = 0.5003270373238773;
    let k = (PI * 38.13547087602444 / rate).tan();
    let a0 = 1. + k / q + k * k;
    [shelf, [1., -2., 1., 2. * (k * k - 1.) / a0, (1. - k / q + k * k) / a0]]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::playback::clicks::wav;

    fn tone(amp: f32, secs: u32) -> impl Iterator<Item = f32> {
        (0..48_000 * secs).flat_map(move |n| [(n as f32 * std::f32::consts::TAU * 997. / 48_000.).sin() * amp; 2])
    }

    #[test]
    fn measures_the_reference_tone_and_pieces_of_a_long_file() {
        // A stereo sine at -20 dBFS has -20 LUFS (per channel -23.01, two channels).
        for secs in [4, 60] {
            let l = Loudness::measure(wav(48_000, 2, tone(0.1, secs))).unwrap();
            assert!((l.lufs + 20.).abs() < 0.2, "{l:?}");
            assert!((l.peak - 0.1).abs() < 0.001);
        }
        assert_eq!(Loudness::measure(wav(48_000, 2, tone(0., 2))), None, "silence has no loudness");
    }

    #[test]
    fn songs_meet_at_the_target_without_clipping() {
        let db = |l: Option<Loudness>, t| 20. * gain(l, t).log10();
        let loud = Loudness::new(-6., 1.);
        let soft = Loudness::new(-20., 0.25);
        assert!((db(loud, Some(-14.)) + 8.).abs() < 0.01);
        assert!((db(soft, Some(-14.)) - 6.).abs() < 0.01);
        assert!((db(soft, Some(-11.)) - 9.).abs() < 0.01, "dynamic tracks still get full Loud boost");
        assert!(gain(Loudness::new(-20., 1.), Some(-14.)) <= CEILING + 1e-5, "no room to raise it");
        assert!(gain(Loudness::new(-20., 1.), Some(-11.)) <= CEILING + 1e-5, "Loud respects peak ceiling");
        let hot = Loudness::new(-12.27, 1.056);
        assert!(gain(hot, Some(-11.)) * 1.056 <= CEILING + 1e-4, "Loud prevents clipping on peaks > 1.0");
        assert_eq!(gain(loud, None), 1.);
        assert!(gain(None, Some(-14.)) < 1.);
    }

    #[test]
    fn reads_the_header_of_spotify_files() {
        let header = |gain: f32, peak: f32| {
            let mut b = [0; 8];
            b[..4].copy_from_slice(&gain.to_le_bytes());
            b[4..].copy_from_slice(&peak.to_le_bytes());
            Loudness::from_header(&b)
        };
        assert_eq!(header(-8.95, 1.069), Loudness::new(-9.05, 1.069));
        assert_eq!(header(0., 0.), None);
        assert_eq!(header(f32::NAN, 1.), None);
        assert_eq!(header(4e9, 1.), None);
    }
}
