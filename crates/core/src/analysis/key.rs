//! Key: which notes are played most, and which scale do they fit?

use std::f32::consts::TAU;
use std::sync::LazyLock;

use rayon::prelude::*;
use realfft::RealFftPlanner;

use super::{SAMPLE_RATE, hann};
use crate::key::Key;

const FRAME: usize = 8192;
const HOP: usize = 4096;
/// Between the lowest bass notes that can still be told apart and the point where only
/// overtones are left.
const RANGE: (f32, f32) = (55.0, 2100.0);

/// How much each note, counted from the tonic, belongs in the key. The minor one is the
/// natural minor scale: dance music hardly ever has the raised seventh of the textbooks.
const MAJOR: [f64; 12] = [1.00, 0.08, 0.42, 0.10, 0.62, 0.42, 0.10, 0.76, 0.08, 0.40, 0.12, 0.30];
const MINOR: [f64; 12] = [1.00, 0.10, 0.38, 0.64, 0.08, 0.44, 0.10, 0.76, 0.36, 0.10, 0.46, 0.12];

/// The same for the lowest notes only. Those mostly play the tonic, which is what tells A
/// minor from C major: the notes of the two are the same.
const BASS: [f64; 12] = [1.00, 0.05, 0.20, 0.30, 0.15, 0.35, 0.05, 0.50, 0.25, 0.12, 0.28, 0.08];
const BASS_TOP: f32 = 250.0;

/// Steps per octave in which notes are collected: ten per semitone, so instruments that
/// are not tuned to exactly 440 Hz can be corrected for.
const FINE: usize = 120;

pub fn measure(audio: &[f32]) -> Option<Key> {
    let fine = collect(audio);
    let (all, bass) = fine.split_at(FINE);
    let offset = tuning(all)?;
    let (all, bass) = (notes(all, offset), notes(bass, offset));
    let best = (0..12u8)
        .flat_map(|tonic| [Key::new(tonic, false), Key::new(tonic, true)])
        .map(|key| {
            let scale = if key.minor { &MINOR } else { &MAJOR };
            let fits = fit(&all, scale, key.tonic);
            // Most music to dance to is in a minor key.
            let bias = if key.minor { 0.03 } else { 0.0 };
            (key, fits, fits + 0.3 * fit(&bass, &BASS, key.tonic) + bias)
        })
        .max_by(|a, b| a.2.total_cmp(&b.2))?;
    // Drums only, or noise: no scale fits.
    (best.1 > 0.45).then_some(best.0)
}

/// The notes in the spectrum, in fine steps from C: first all of them, then the bass.
fn collect(audio: &[f32]) -> Vec<f64> {
    static WINDOW: LazyLock<Vec<f32>> = LazyLock::new(|| hann(FRAME));
    let fft = RealFftPlanner::<f32>::new().plan_fft_forward(FRAME);
    let bin = |hz: f32| (hz * FRAME as f32 / SAMPLE_RATE as f32) as usize;
    let (first, last) = (bin(RANGE.0), bin(RANGE.1));
    let starts: Vec<usize> = (0..audio.len().saturating_sub(FRAME)).step_by(HOP).collect();
    starts
        .par_chunks(32)
        .map(|starts| {
            let (mut input, mut lines) = (fft.make_input_vec(), fft.make_output_vec());
            let mut scratch = fft.make_scratch_vec();
            let mut total = vec![0f64; 2 * FINE];
            for start in starts {
                for ((slot, sample), w) in input.iter_mut().zip(&audio[*start..]).zip(WINDOW.iter()) {
                    *slot = sample * w;
                }
                if fft.process_with_scratch(&mut input, &mut lines, &mut scratch).is_err() {
                    continue;
                }
                let level: Vec<f32> = lines[..last + 40].iter().map(|c| c.norm()).collect();
                let mut frame = vec![0f64; 2 * FINE];
                for n in first..last {
                    let (left, top, right) = (level[n - 1], level[n], level[n + 1]);
                    if top <= left || top < right {
                        continue;
                    }
                    // A note stands out from its surroundings; a drum is a broad hump.
                    let around = &level[n.saturating_sub(12)..n + 13];
                    let floor = around.iter().sum::<f32>() / around.len() as f32;
                    if top < floor * 2.0 {
                        continue;
                    }
                    let bend = left - 2.0 * top + right;
                    let nudge = if bend < 0.0 { 0.5 * (left - right) / bend } else { 0.0 };
                    let hz = (n as f32 + nudge) * SAMPLE_RATE as f32 / FRAME as f32;
                    // A note also sounds an octave, a fifth and so on higher. Give part of
                    // the credit to the notes this one could be an overtone of.
                    let strength = f64::from((top - floor).sqrt());
                    for (overtone, share) in [(1.0, 1.0), (2.0, 0.5), (3.0, 0.35), (4.0, 0.2), (5.0, 0.15)] {
                        let root = hz / overtone;
                        if root < 27.0 {
                            break;
                        }
                        // C is nine semitones below A.
                        let octaves = (root / 440.0).log2() + 0.75;
                        let step = (octaves.rem_euclid(1.0) * FINE as f32).round() as usize % FINE;
                        frame[step] += strength * share;
                        if hz < BASS_TOP && overtone < 1.5 {
                            frame[FINE + step] += strength;
                        }
                    }
                }
                // Loud passages must not drown the quiet ones.
                let sum: f64 = frame[..FINE].iter().sum();
                if sum > 1e-3 {
                    total.iter_mut().zip(&frame).for_each(|(t, f)| *t += f / sum.sqrt());
                }
            }
            total
        })
        .reduce(
            || vec![0f64; 2 * FINE],
            |mut a, b| {
                a.iter_mut().zip(&b).for_each(|(a, b)| *a += b);
                a
            },
        )
}

const PER_NOTE: usize = FINE / 12;

/// How far the music is off from 440 Hz, in fine steps: at most half a semitone.
fn tuning(fine: &[f64]) -> Option<isize> {
    let (mut x, mut y) = (0f64, 0f64);
    for (n, value) in fine.iter().enumerate() {
        let angle = f64::from(TAU) * (n % PER_NOTE) as f64 / PER_NOTE as f64;
        x += value * angle.cos();
        y += value * angle.sin();
    }
    let any = fine.iter().sum::<f64>() > 0.0;
    any.then(|| (y.atan2(x) / f64::from(TAU) * PER_NOTE as f64).round() as isize)
}

/// Add up the fine steps to twelve notes.
fn notes(fine: &[f64], offset: isize) -> [f64; 12] {
    std::array::from_fn(|note| {
        (-3isize..=3)
            .map(|near| {
                let at = (note * PER_NOTE) as isize + offset + near;
                (1.0 - near.unsigned_abs() as f64 / 4.0) * fine[at.rem_euclid(FINE as isize) as usize]
            })
            .sum()
    })
}

/// How well do the notes fit a key? 1 is a perfect fit, 0 is unrelated.
fn fit(notes: &[f64; 12], scale: &[f64; 12], tonic: u8) -> f64 {
    let mean = |v: &[f64; 12]| v.iter().sum::<f64>() / 12.0;
    let (a, b) = (mean(notes), mean(scale));
    let (mut both, mut left, mut right) = (0f64, 0f64, 0f64);
    for n in 0..12 {
        let x = notes[(n + usize::from(tonic)) % 12] - a;
        let y = scale[n] - b;
        both += x * y;
        left += x * x;
        right += y * y;
    }
    if left > 0.0 { both / (left * right).sqrt() } else { 0.0 }
}
