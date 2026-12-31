//! What a smart transition does to the two songs besides their fades: the bass changes
//! hands, and the one going out is ducked in the middle (more while it sings) and closed
//! down. The figures are Tide's (its interface's audio graph, Orchard's, AGPL-3.0-or-later).

use std::f32::consts::{FRAC_PI_2, TAU};

use crate::analysis::models::VOCAL_FPS;
use crate::transition::Style;

const SPLIT_HZ: f32 = 200.0;
const MID_HZ: f32 = 1200.0;
const MID_Q: f32 = 0.9;
const MID_DB: f32 = -6.0;
/// Where the bass changes hands, of the overlap (at most 6 s in), and over how long.
const SWAP_AT: f32 = 0.7;
const SWAP_SECONDS: f32 = 0.75;
/// Frames between changes of the filters.
const STEP: u32 = 64;
/// How long the filtered sound takes to come in or go, so it never steps.
const SETTLE: f32 = 0.05;

#[derive(Clone, Copy, Default)]
struct Biquad {
    b: [f32; 3],
    a: [f32; 2],
}

impl Biquad {
    /// RBJ's cookbook: `b` and `a` for a0 = `a0`.
    fn new(b: [f32; 3], a0: f32, a1: f32, a2: f32) -> Self {
        Self { b: b.map(|v| v / a0), a: [a1 / a0, a2 / a0] }
    }

    fn low_pass(hz: f32, rate: f32) -> Self {
        let (sin, cos) = (TAU * hz / rate).sin_cos();
        let alpha = sin / std::f32::consts::SQRT_2;
        Self::new([(1.0 - cos) / 2.0, 1.0 - cos, (1.0 - cos) / 2.0], 1.0 + alpha, -2.0 * cos, 1.0 - alpha)
    }

    fn high_pass(hz: f32, rate: f32) -> Self {
        let (sin, cos) = (TAU * hz / rate).sin_cos();
        let alpha = sin / std::f32::consts::SQRT_2;
        Self::new([(1.0 + cos) / 2.0, -1.0 - cos, (1.0 + cos) / 2.0], 1.0 + alpha, -2.0 * cos, 1.0 - alpha)
    }

    fn peaking(hz: f32, q: f32, db: f32, rate: f32) -> Self {
        let a = 10f32.powf(db / 40.0);
        let (sin, cos) = (TAU * hz / rate).sin_cos();
        let alpha = sin / (2.0 * q);
        Self::new([1.0 + alpha * a, -2.0 * cos, 1.0 - alpha * a], 1.0 + alpha / a, -2.0 * cos, 1.0 - alpha / a)
    }

    fn run(&self, state: &mut [f32; 2], x: f32) -> f32 {
        let y = self.b[0] * x + state[0];
        state[0] = self.b[1] * x - self.a[0] * y + state[1];
        state[1] = self.b[2] * x - self.a[1] * y;
        y
    }
}

pub struct Mix {
    incoming: bool,
    /// Where the outgoing song's low-pass ends up.
    floor: f32,
    rate: f32,
    /// The overlap, and how far into it this is, in frames.
    length: u32,
    at: u32,
    channel: usize,
    /// Each channel's six filter states.
    state: Vec<[[f32; 2]; 6]>,
    low: Biquad,
    high: Biquad,
    mid: Biquad,
    sweep: Biquad,
    bass: f32,
    /// When the outgoing song sings, from the overlap's start.
    voice: Vec<f32>,
}

fn smoothstep(x: f32) -> f32 {
    let x = x.clamp(0.0, 1.0);
    x * x * (3.0 - 2.0 * x)
}

impl Mix {
    /// For a `Blend` or `Filter` transition `seconds` long; None for the others, which are
    /// fades alone. `channel`: the one of its frame the next sample is.
    pub fn new(style: Style, incoming: bool, seconds: f32, rate: u32, channels: usize, channel: usize, voice: Vec<f32>) -> Option<Box<Self>> {
        let floor = match style {
            Style::Blend => 2200.0,
            Style::Filter => 700.0,
            Style::Gapless | Style::Plain => return None,
        };
        let rate = rate as f32;
        let channels = channels.max(1);
        let mut mix = Self {
            incoming, floor, rate, length: (seconds * rate).max(1.0) as u32, at: 0, channel: channel % channels,
            state: vec![Default::default(); channels],
            low: Biquad::low_pass(SPLIT_HZ, rate),
            high: Biquad::high_pass(SPLIT_HZ, rate),
            mid: Biquad::default(),
            sweep: Biquad::default(),
            bass: 0.0,
            voice,
        };
        mix.update();
        Some(Box::new(mix))
    }

    /// The bass level and, going out, the mid and sweep filters for where it's got to.
    fn update(&mut self) {
        let (t, length) = (self.at as f32 / self.rate, self.length as f32 / self.rate);
        let p = (t / length).min(1.0);
        let centre = (length * SWAP_AT).min(6.0);
        let width = (length / 2.0).clamp(0.05, SWAP_SECONDS);
        let swapped = smoothstep((t - centre + width / 2.0) / width) * FRAC_PI_2;
        self.bass = if self.incoming { swapped.sin() } else { swapped.cos() };
        if self.incoming {
            return;
        }
        let faded = (p * FRAC_PI_2).sin();
        let voice = self.voice.get((t as f64 * VOCAL_FPS) as usize).copied().unwrap_or(0.0);
        self.mid = Biquad::peaking(MID_HZ, MID_Q, MID_DB * faded * (faded + voice), self.rate);
        let from = 20_000f32.min(self.rate * 0.45);
        self.sweep = Biquad::low_pass(from * (self.floor.min(from) / from).powf(smoothstep(p)), self.rate);
    }

    /// Nothing left to do: the incoming song is as it is again.
    pub fn done(&self) -> bool {
        self.incoming && self.at >= self.length + (SETTLE * self.rate) as u32
    }

    /// The next sample, processed.
    pub fn process(&mut self, x: f32) -> f32 {
        let s = &mut self.state[self.channel];
        // Two of each in a row: Linkwitz-Riley, whose halves add back up to the whole.
        let (first, second) = (self.low.run(&mut s[0], x), self.high.run(&mut s[2], x));
        let (low, high) = (self.low.run(&mut s[1], first), self.high.run(&mut s[3], second));
        let mut y = low * self.bass + high;
        if !self.incoming {
            let ducked = self.mid.run(&mut s[4], y);
            y = self.sweep.run(&mut s[5], ducked);
        }
        let settle = SETTLE * self.rate;
        // The outgoing song goes over to the filtered sound; the incoming comes back from it.
        let wet = if self.incoming { 1.0 - ((self.at as f32 - self.length as f32) / settle).clamp(0.0, 1.0) } else { (self.at as f32 / settle).min(1.0) };
        self.channel += 1;
        if self.channel == self.state.len() {
            self.channel = 0;
            self.at += 1;
            if self.at.is_multiple_of(STEP) {
                self.update();
            }
        }
        x + (y - x) * wet
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The level of a `hz` tone through `mix` around `at` seconds in.
    fn level(style: Style, incoming: bool, hz: f32, at: f32) -> f32 {
        const RATE: u32 = 48_000;
        let mut mix = Mix::new(style, incoming, 8.0, RATE, 1, 0, Vec::new()).unwrap();
        let (mut sum, mut n) = (0.0, 0);
        for i in 0..((at + 0.1) * RATE as f32) as u32 {
            let y = mix.process((TAU * hz * i as f32 / RATE as f32).sin());
            if i as f32 >= at * RATE as f32 {
                sum += y * y;
                n += 1;
            }
        }
        (2.0 * sum / n as f32).sqrt()
    }

    #[test]
    fn the_bass_changes_hands_and_the_top_closes() {
        // Early on: the outgoing bass is whole, the incoming one isn't there yet.
        assert!(level(Style::Blend, false, 60.0, 1.0) > 0.9 && level(Style::Blend, true, 60.0, 1.0) < 0.05);
        // After the swap, the other way round.
        assert!(level(Style::Blend, false, 60.0, 7.0) < 0.05 && level(Style::Blend, true, 60.0, 7.0) > 0.9);
        // The incoming song's top is never touched; the outgoing one's goes.
        assert!(level(Style::Filter, true, 8000.0, 1.0) > 0.9 && level(Style::Filter, false, 8000.0, 7.5) < 0.05);
        assert!(Mix::new(Style::Plain, false, 8.0, 48_000, 2, 0, Vec::new()).is_none());
    }
}
