//! Tempo, in three steps:
//!
//! 1. Turn the audio into a series of onsets: how much louder did it get, per band?
//! 2. See after which delays that series repeats itself. This gives the tempo to within
//!    a fraction of a percent, and shows which of the possible beats people would count.
//! 3. Follow the beat from the first bar to the last. An error of a hundredth of a BPM
//!    adds up to a clear shift over a whole track, so that is where the precision is.

use std::sync::LazyLock;

use rayon::prelude::*;
use realfft::RealFftPlanner;
use realfft::num_complex::{Complex32, Complex64};

use super::{SAMPLE_RATE, hann};

const FRAME: usize = 1024;
const HOP: usize = 128;
/// Onset values per second.
const RATE: f64 = SAMPLE_RATE as f64 / HOP as f64;

/// Edges of the bands, in Hz: kick and bass, body of the snare, snare and claps, hi-hats.
const BANDS: [(f32, f32); 4] = [(30.0, 160.0), (160.0, 1200.0), (1200.0, 5000.0), (5000.0, 11_000.0)];
const LOW: usize = 0;
const SNARE: usize = 2;

const SLOWEST: f64 = 55.0;
const FASTEST: f64 = 215.0;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Tempo {
    pub bpm: f64,
    /// The same from beginning to end, as opposed to played by hand.
    pub steady: bool,
}

/// What others say about the track. Only used to choose between, say, 87 and 174.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Hints {
    pub bpm: Option<f64>,
    pub genre: Option<String>,
}

pub fn measure(audio: &[f32], hints: &Hints) -> Option<Tempo> {
    let onsets = Onsets::of(audio)?;
    let echo = Echo::of(&onsets);
    let rough = echo.best_tempo(hints)?;
    Some(follow(&onsets.all, rough))
}

// ---- Step 1: onsets ----------------------------------------------------------------

struct Onsets {
    bands: [Vec<f32>; BANDS.len()],
    all: Vec<f32>,
    /// By volume instead of by contrast, so only loud hits count: kicks without the bass
    /// line, snares without the hi-hats.
    kicks: Vec<f32>,
    snares: Vec<f32>,
}

/// Groups of neighbouring frequencies, narrower at the bottom, with the band they are in.
fn groups() -> Vec<(usize, std::ops::Range<usize>)> {
    let bin = |hz: f32| (hz * FRAME as f32 / SAMPLE_RATE as f32).round() as usize;
    let mut out = Vec::new();
    for (band, (from, to)) in BANDS.into_iter().enumerate() {
        let mut low = from;
        while low < to - 1.0 {
            // A third of an octave, but never less than one line of the spectrum.
            let high = (low * 1.26).max(low + 1.01 * SAMPLE_RATE as f32 / FRAME as f32).min(to);
            let range = bin(low).max(1)..bin(high).min(FRAME / 2);
            if !range.is_empty() {
                out.push((band, range));
            }
            low = high;
        }
    }
    out
}

impl Onsets {
    fn of(audio: &[f32]) -> Option<Self> {
        static WINDOW: LazyLock<Vec<f32>> = LazyLock::new(|| hann(FRAME));
        /// Compare with this many steps ago: the frames overlap a lot.
        const BACK: usize = 3;

        let groups = groups();
        let count = (audio.len().checked_sub(FRAME)?) / HOP + 1;
        let fft = RealFftPlanner::<f32>::new().plan_fft_forward(FRAME);
        let mut levels = vec![0f32; count * groups.len()];
        levels.par_chunks_mut(groups.len() * 256).enumerate().for_each(|(chunk, rows)| {
            let (mut input, mut lines) = (fft.make_input_vec(), fft.make_output_vec());
            let mut scratch = fft.make_scratch_vec();
            for (n, row) in rows.chunks_mut(groups.len()).enumerate() {
                let at = (chunk * 256 + n) * HOP;
                for ((slot, sample), w) in input.iter_mut().zip(&audio[at..at + FRAME]).zip(WINDOW.iter()) {
                    *slot = sample * w;
                }
                if fft.process_with_scratch(&mut input, &mut lines, &mut scratch).is_ok() {
                    for (level, (_, range)) in row.iter_mut().zip(&groups) {
                        *level = lines[range.clone()].iter().map(|c: &Complex32| c.norm_sqr()).sum();
                    }
                }
            }
        });
        let hits = |wanted: usize| {
            let mut hits = vec![0f32; count];
            for n in BACK..count {
                let (now, before) = (&levels[n * groups.len()..], &levels[(n - BACK) * groups.len()..]);
                for (g, _) in groups.iter().enumerate().filter(|(_, (band, _))| *band == wanted) {
                    hits[n] += (now[g].sqrt() - before[g].sqrt()).max(0.0);
                }
            }
            sharpen(&mut hits);
            hits
        };
        let (kicks, snares) = rayon::join(|| hits(LOW), || hits(SNARE));
        // Loudness as people hear it, down to 60 dB below the loudest moment.
        let mut loudest = vec![0f32; groups.len()];
        for row in levels.chunks(groups.len()) {
            loudest.iter_mut().zip(row).for_each(|(most, level)| *most = most.max(*level));
        }
        let top = loudest.iter().copied().fold(0f32, f32::max);
        if top < 1e-6 {
            return None;
        }
        for row in levels.chunks_mut(groups.len()) {
            for (level, most) in row.iter_mut().zip(&loudest) {
                // A group that hardly takes part must not count as much as the others.
                *level = (*level + most.max(top * 1e-4) * 1e-6).ln();
            }
        }
        let mut bands: [Vec<f32>; BANDS.len()] = std::array::from_fn(|_| vec![0f32; count]);
        for n in BACK..count {
            let (now, before) = (&levels[n * groups.len()..], &levels[(n - BACK) * groups.len()..]);
            for (g, (band, _)) in groups.iter().enumerate() {
                bands[*band][n] += (now[g] - before[g]).clamp(0.0, 5.0);
            }
        }
        bands.par_iter_mut().for_each(|band| sharpen(band));
        let all = (0..count).map(|n| bands.iter().map(|b| b[n]).sum()).collect();
        Some(Self { bands, all, kicks, snares })
    }
}

/// Keep what stands out from its surroundings, and make bands comparable.
fn sharpen(band: &mut [f32]) {
    const AROUND: usize = 30;
    let mut sums = Vec::with_capacity(band.len() + 1);
    sums.push(0f64);
    for value in band.iter() {
        sums.push(sums[sums.len() - 1] + f64::from(*value));
    }
    let len = band.len();
    for (n, value) in band.iter_mut().enumerate() {
        let (from, to) = (n.saturating_sub(AROUND), (n + AROUND + 1).min(len));
        *value = (*value - ((sums[to] - sums[from]) / (to - from) as f64) as f32).max(0.0);
    }
    let power = (band.iter().map(|v| f64::from(*v).powi(2)).sum::<f64>() / len.max(1) as f64).sqrt() as f32;
    if power > 1e-6 {
        band.iter_mut().for_each(|v| *v = (*v / power).min(8.0));
    }
}

// ---- Step 2: repetition ------------------------------------------------------------

/// How much the onsets look like themselves some time later, per band: 1 is exactly the
/// same, 0 is unrelated.
struct Echo {
    bands: [Vec<f32>; BANDS.len()],
    all: Vec<f32>,
    kicks: Vec<f32>,
    snares: Vec<f32>,
}

/// Pieces of about twelve seconds.
const PIECE: usize = 2048;

fn echo(onsets: &[f32]) -> Vec<f32> {
    let mut planner = RealFftPlanner::<f32>::new();
    let (forward, back) = (planner.plan_fft_forward(PIECE * 2), planner.plan_fft_inverse(PIECE * 2));
    let starts: Vec<usize> = (0..onsets.len().saturating_sub(PIECE / 2)).step_by(PIECE / 2).collect();
    let sums = starts
        .par_iter()
        .map(|start| {
            let piece = &onsets[*start..(*start + PIECE).min(onsets.len())];
            let mean = piece.iter().sum::<f32>() / piece.len() as f32;
            let mut input = forward.make_input_vec();
            input.iter_mut().zip(piece).for_each(|(slot, v)| *slot = v - mean);
            let (mut lines, mut out) = (forward.make_output_vec(), back.make_output_vec());
            if forward.process(&mut input, &mut lines).is_err() {
                return vec![0f32; PIECE];
            }
            lines.iter_mut().for_each(|c| *c = Complex32::new(c.norm_sqr(), 0.0));
            if back.process(&mut lines, &mut out).is_err() || out[0] <= 0.0 {
                return vec![0f32; PIECE];
            }
            out.truncate(PIECE);
            // Loud pieces count for more, but not in proportion.
            let weight = out[0].sqrt() / out[0];
            for (lag, v) in out.iter_mut().enumerate() {
                let overlap = piece.len().saturating_sub(lag).max(PIECE / 8) as f32 / piece.len() as f32;
                *v *= weight / overlap;
            }
            out
        })
        .reduce(
            || vec![0f32; PIECE],
            |mut a, b| {
                a.iter_mut().zip(&b).for_each(|(a, b)| *a += b);
                a
            },
        );
    let total = sums[0].max(1e-9);
    sums.into_iter().map(|v| v / total).collect()
}

impl Echo {
    fn of(onsets: &Onsets) -> Self {
        let mut bands: Vec<Vec<f32>> = onsets.bands.par_iter().map(|band| echo(band)).collect();
        Self {
            bands: std::array::from_fn(|n| std::mem::take(&mut bands[n])),
            all: echo(&onsets.all),
            kicks: echo(&onsets.kicks),
            snares: echo(&onsets.snares),
        }
    }

    /// The value after a number of seconds. Looks a little to both sides, because a beat
    /// is never exactly as long as a whole number of steps.
    fn at(series: &[f32], seconds: f64) -> f64 {
        let lag = seconds * RATE;
        let whole = lag as usize;
        let part = (lag - whole as f64) as f32;
        match series.get(whole..whole + 2) {
            Some(pair) => f64::from(pair[0] * (1.0 - part) + pair[1] * part),
            None => 0.0,
        }
    }

    /// How well a tempo explains the repetition: the average after 1, 2, 3… beats, and
    /// again after whole bars. The right one, its half and its double all do well here.
    fn meter(&self, bpm: f64) -> f64 {
        let beat = 60.0 / bpm;
        let series = || self.bands.iter().chain([&self.all]);
        let after = |beats: f64| series().map(|s| Self::at(s, beat * beats)).sum::<f64>() / 5.0;
        let beats = (1..=8).map(|n| after(f64::from(n))).sum::<f64>() / 8.0;
        beats + 0.5 * (after(4.0) + after(8.0))
    }

    /// The most likely tempo, to within about a tenth of a percent.
    fn best_tempo(&self, hints: &Hints) -> Option<f64> {
        const STEP: f64 = 1.001;
        // Below 75 BPM, eight beats are longer than the pieces the echo is made of.
        let count = (2.0f64.ln() / STEP.ln()).ceil() as i32 + 1;
        let tempos: Vec<f64> = (0..=count).map(|n| 78.0 * STEP.powi(n)).collect();
        let (bpm, strength) =
            tempos.iter().map(|t| (*t, self.meter(*t) + self.meter(*t * 2.0))).max_by(|a, b| a.1.total_cmp(&b.1))?;
        if strength < 0.25 {
            return None;
        }
        [0.5, 1.0, 2.0]
            .map(|times| bpm * times)
            .into_iter()
            .filter(|t| (SLOWEST..=FASTEST).contains(t))
            .max_by(|a, b| self.pulse(*a, hints).total_cmp(&self.pulse(*b, hints)))
    }

    /// Is this the beat people would tap along to, rather than twice or half of it?
    fn pulse(&self, bpm: f64, hints: &Hints) -> f64 {
        let beat = 60.0 / bpm;
        // The snare falls on every second beat…
        let backbeat = Self::at(&self.snares, beat * 2.0) - Self::at(&self.snares, beat);
        // …and in most music to dance to the kick falls on every beat, but not in between.
        let every =
            |beat: f64| (1..=3).map(|n| Self::at(&self.kicks, beat * f64::from(n))).fold(1.0, f64::min).max(0.0);
        let kick = every(beat) - every(beat / 2.0);

        let (centre, width) = hints.genre.as_deref().and_then(usual).unwrap_or((124.0, 0.55));
        let mut score = 1.5 * backbeat + 0.9 * kick - 0.5 * ((bpm / centre).log2() / width).powi(2);
        if hints.bpm.is_some_and(|said| (bpm / said - 1.0).abs() < 0.04) {
            score += 0.35;
        }
        score
    }
}

/// Usual tempo of a genre and how far it strays, in octaves.
fn usual(genre: &str) -> Option<(f64, f64)> {
    let genre: String = genre.to_lowercase().chars().filter(|c| c.is_alphanumeric()).collect();
    const GENRES: [(&str, f64, f64); 22] = [
        ("drumbass", 174.0, 0.15),
        ("drumandbass", 174.0, 0.15),
        ("drumnbass", 174.0, 0.15),
        ("dnb", 174.0, 0.15),
        ("jungle", 168.0, 0.15),
        ("liquidfunk", 174.0, 0.15),
        ("hardcore", 175.0, 0.25),
        ("gabber", 180.0, 0.25),
        ("hardstyle", 152.0, 0.15),
        ("dubstep", 140.0, 0.12),
        ("trance", 137.0, 0.15),
        ("techno", 132.0, 0.2),
        ("deephouse", 122.0, 0.12),
        ("house", 125.0, 0.12),
        ("garage", 131.0, 0.12),
        ("reggaeton", 94.0, 0.2),
        ("dembow", 115.0, 0.25),
        ("trap", 142.0, 0.25),
        ("hiphop", 92.0, 0.3),
        ("rap", 92.0, 0.35),
        ("disco", 118.0, 0.15),
        ("reggae", 80.0, 0.3),
    ];
    GENRES.iter().find(|(name, ..)| genre.contains(name)).map(|(_, bpm, width)| (*bpm, *width))
}

// ---- Step 3: precision -------------------------------------------------------------

/// Pieces to compare the position of the beat in, in onset steps.
const LOOK: usize = 1024;

/// Position (as an angle) and strength of a pulse, for pieces all along the track.
fn pulse(onsets: &[f32], frequency: f64) -> Vec<(f64, Complex64)> {
    let turn = -std::f64::consts::TAU * frequency / RATE;
    (0..onsets.len().saturating_sub(LOOK))
        .step_by(LOOK / 2)
        .map(|start| {
            let piece = &onsets[start..start + LOOK];
            let mut angle = Complex64::from_polar(1.0, turn * start as f64);
            let step = Complex64::from_polar(1.0, turn);
            let (mut sum, mut power) = (Complex64::default(), 0f64);
            for (n, value) in piece.iter().enumerate() {
                // Fades in and out, like the window for the spectra.
                let fade = 0.5 - 0.5 * (std::f64::consts::TAU * n as f64 / LOOK as f64).cos();
                sum += angle * (f64::from(*value) * fade);
                power += f64::from(*value) * fade;
                angle *= step;
            }
            let centre = (start as f64 + LOOK as f64 / 2.0) / RATE;
            (centre, if power > 1e-9 { sum / power } else { Complex64::default() })
        })
        .collect()
}

/// How well all pieces agree if the pulse were `shift` Hz faster: 1 is perfect.
fn agreement(pieces: &[(f64, Complex64)], shift: f64) -> f64 {
    let (mut sum, mut total) = (Complex64::default(), 0f64);
    for (time, pulse) in pieces {
        sum += pulse * Complex64::from_polar(1.0, -std::f64::consts::TAU * shift * time);
        total += pulse.norm();
    }
    if total > 0.0 { sum.norm() / total } else { 0.0 }
}

/// The exact tempo near `rough`, from the beat staying in place all through the track.
fn follow(onsets: &[f32], rough: f64) -> Tempo {
    /// Beats, half beats and quarter beats. The accents often move to another part of the
    /// beat half-way, and then the beat itself seems to jump; the quarters do not.
    const LEVELS: [f64; 3] = [1.0, 2.0, 4.0];
    let length = onsets.len() as f64 / RATE;
    let mut bpm = rough;
    let mut steady = 0.0;
    // The second round starts closer, which makes the pieces themselves more precise.
    for reach in [0.0035, 0.0006] {
        let beat = bpm / 60.0;
        let pulses = LEVELS.map(|level| (level, pulse(onsets, beat * level)));
        // Small enough to never step over the top.
        let step = 0.06 / (std::f64::consts::TAU * LEVELS[2] * length);
        let steps = (beat * reach / step).ceil() as i64;
        let agreements = |shift: f64| pulses.each_ref().map(|(level, pieces)| agreement(pieces, shift * level));
        // Squared, so one level that is certain beats three that are not.
        let score = |n: i64| agreements(n as f64 * step).iter().map(|a| a * a).sum::<f64>();
        let scores: Vec<f64> = (-steps..=steps).into_par_iter().map(score).collect();
        let Some(best) = (0..scores.len()).max_by(|a, b| scores[*a].total_cmp(&scores[*b])) else { break };
        // The top lies between the steps; a parabola through three of them finds it.
        let edge = |n: usize| scores.get(n).copied().unwrap_or(scores[best]);
        let (left, top, right) = (edge(best.wrapping_sub(1)), scores[best], edge(best + 1));
        let bend = left - 2.0 * top + right;
        let nudge = if bend < 0.0 { (0.5 * (left - right) / bend).clamp(-0.5, 0.5) } else { 0.0 };
        let shift = (best as f64 - steps as f64 + nudge) * step;
        bpm = (beat + shift) * 60.0;
        steady = agreements(shift).into_iter().fold(0.0, f64::max);
    }
    let steady = steady > 0.5;
    // Music made on a computer has a round tempo. The longer the track, the more certain
    // the measurement, and the less there is to round.
    let slack = if steady { (6.0 / length).clamp(0.02, 0.12) } else { 0.0 };
    let round = bpm.round();
    let bpm = if (bpm - round).abs() <= slack { round } else { (bpm * 100.0).round() / 100.0 };
    Tempo { bpm, steady }
}
