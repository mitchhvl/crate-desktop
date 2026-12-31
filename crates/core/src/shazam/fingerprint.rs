//! The audio fingerprint Shazam works with: the loudest points of a spectrogram, per
//! frequency band, packed into a small binary message.
//!
//! Follows the algorithm as published in ShazamIO (MIT License, © dotX12), including
//! its odd-looking constants: the server only recognises fingerprints made this way.

use std::sync::{Arc, LazyLock};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use realfft::{RealFftPlanner, RealToComplex};

pub const SAMPLE_RATE: usize = 16_000;

const SIZE: usize = 2048;
const HOP: usize = 128;
const BINS: usize = SIZE / 2 + 1;
const ROWS: usize = 256;
/// Every peak is compared with what comes shortly after it, so it can only be judged
/// this many steps later.
const DELAY: usize = 46;

static FFT: LazyLock<Arc<dyn RealToComplex<f64>>> = LazyLock::new(|| RealFftPlanner::new().plan_fft_forward(SIZE));

/// A Hann window without the zeros at both ends.
static WINDOW: LazyLock<Vec<f64>> = LazyLock::new(|| {
    (1..=SIZE).map(|n| 0.5 - 0.5 * (std::f64::consts::TAU * n as f64 / (SIZE + 1) as f64).cos()).collect()
});

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Peak {
    /// Time, in steps of 128 samples.
    pass: u32,
    magnitude: u16,
    /// Frequency, in 1/64 of a spectrum line.
    bin: u16,
}

pub struct Fingerprint {
    samples: usize,
    /// 250–520, 520–1450, 1450–3500 and 3500–5500 Hz.
    bands: [Vec<Peak>; 4],
}

/// The most recent spectra, newest at `row(-1)`.
struct History {
    data: Vec<f64>,
    next: usize,
}

impl History {
    fn new() -> Self {
        Self { data: vec![0.0; ROWS * BINS], next: 0 }
    }

    fn slot(&self, back: usize) -> usize {
        (self.next + ROWS - back) % ROWS * BINS
    }

    /// The spectrum added `back` steps ago; 1 is the latest.
    fn row(&self, back: usize) -> &[f64] {
        let at = self.slot(back);
        &self.data[at..at + BINS]
    }

    fn row_mut(&mut self, back: usize) -> &mut [f64] {
        let at = self.slot(back);
        &mut self.data[at..at + BINS]
    }

    fn push(&mut self, row: &[f64]) {
        let at = self.next * BINS;
        self.data[at..at + BINS].copy_from_slice(row);
        self.next = (self.next + 1) % ROWS;
    }
}

impl Fingerprint {
    /// Fingerprint 16 kHz mono audio.
    pub fn of(audio: &[i16]) -> Self {
        let mut out = Self { samples: 0, bands: Default::default() };
        let mut ring = [0.0; SIZE];
        let mut input = vec![0.0; SIZE];
        let mut spectrum = FFT.make_output_vec();
        let mut scratch = FFT.make_scratch_vec();
        let mut power = [0.0; BINS];
        let mut spread = [0.0; BINS];
        let (mut exact, mut blurred) = (History::new(), History::new());

        for (step, hop) in audio.as_chunks::<HOP>().0.iter().enumerate() {
            let at = step * HOP % SIZE;
            for (slot, sample) in ring[at..at + HOP].iter_mut().zip(hop) {
                *slot = f64::from(*sample);
            }
            let (newer, older) = ring.split_at(at + HOP);
            for ((x, sample), w) in input.iter_mut().zip(older.iter().chain(newer)).zip(WINDOW.iter()) {
                *x = sample * w;
            }
            // Fails only for buffers of the wrong size, and these come from the plan.
            if FFT.process_with_scratch(&mut input, &mut spectrum, &mut scratch).is_err() {
                break;
            }
            for (p, c) in power.iter_mut().zip(&spectrum) {
                *p = (c.norm_sqr() / f64::from(1 << 17)).max(1e-10);
            }
            exact.push(&power);

            // Blur towards lower frequencies, then back in time.
            spread.copy_from_slice(&power);
            for (i, value) in spread.iter_mut().enumerate().take(BINS - 3) {
                *value = power[i].max(power[i + 1]).max(power[i + 2]);
            }
            let mut loudest = spread;
            for back in [1, 3, 6] {
                for (old, max) in blurred.row_mut(back).iter_mut().zip(&mut loudest) {
                    *max = max.max(*old);
                    *old = *max;
                }
            }
            blurred.push(&spread);

            let written = step + 1;
            if written >= DELAY {
                out.find_peaks((written - DELAY) as u32, &exact, &blurred);
            }
            out.samples += HOP;
        }
        out
    }

    fn find_peaks(&mut self, pass: u32, exact: &History, blurred: &History) {
        let now = exact.row(DELAY);
        let around = blurred.row(DELAY + 3);
        for bin in 10..1015 {
            let power = now[bin];
            if power < 1.0 / 64.0 || power < around[bin - 1] {
                continue;
            }
            // Louder than the neighbouring frequencies…
            let near = [bin - 10, bin - 7, bin - 4, bin - 3, bin + 1, bin + 2, bin + 5, bin + 8];
            if near.iter().any(|n| around[*n] >= power) {
                continue;
            }
            // …and than the same frequency a little earlier and later.
            let moments = [53, 45, 91, 84, 77, 70, 63, 56, 42, 35, 28, 21, 14, 7];
            if moments.iter().any(|back| blurred.row(*back)[bin - 1] >= power) {
                continue;
            }
            let level = |p: f64| p.max(1.0 / 64.0).ln() * 1477.3 + 6144.0;
            let (before, peak, after) = (level(now[bin - 1]), level(power), level(now[bin + 1]));
            let curve = peak * 2.0 - before - after;
            if curve <= 0.0 {
                continue;
            }
            let exact_bin = (bin * 64) as f64 + (after - before) * 32.0 / curve;
            let hz = exact_bin * (SAMPLE_RATE as f64 / 2.0 / 1024.0 / 64.0);
            let band = match hz {
                h if h > 250.0 && h < 520.0 => 0,
                h if h > 520.0 && h < 1450.0 => 1,
                h if h > 1450.0 && h < 3500.0 => 2,
                h if h > 3500.0 && h <= 5500.0 => 3,
                _ => continue,
            };
            self.bands[band].push(Peak { pass, magnitude: peak as u16, bin: exact_bin as u16 });
        }
    }

    /// Nothing to go by, as in silence.
    pub fn is_empty(&self) -> bool {
        self.bands.iter().all(Vec::is_empty)
    }

    pub fn millis(&self) -> usize {
        self.samples * 1000 / SAMPLE_RATE
    }

    fn encode(&self) -> Vec<u8> {
        let mut body = Vec::new();
        for (id, peaks) in (0u32..).zip(&self.bands).filter(|(_, p)| !p.is_empty()) {
            let mut data = Vec::with_capacity(peaks.len() * 5);
            let mut last = 0;
            for peak in peaks {
                if peak.pass - last >= 255 {
                    data.push(0xff);
                    data.extend_from_slice(&peak.pass.to_le_bytes());
                    last = peak.pass;
                }
                data.push((peak.pass - last) as u8);
                data.extend_from_slice(&peak.magnitude.to_le_bytes());
                data.extend_from_slice(&peak.bin.to_le_bytes());
                last = peak.pass;
            }
            body.extend_from_slice(&(0x6003_0040 + id).to_le_bytes());
            body.extend_from_slice(&(data.len() as u32).to_le_bytes());
            data.resize(data.len().next_multiple_of(4), 0);
            body.extend_from_slice(&data);
        }
        let size = body.len() as u32 + 8;
        let samples = (self.samples as f64 + SAMPLE_RATE as f64 * 0.24) as u32;
        let words = [
            size,
            0x9411_9c00,
            0,
            0,
            0,
            3 << 27, // 16 kHz
            0,
            0,
            samples,
            (15 << 19) + 0x40000,
            0x4000_0000,
            size,
        ];
        let mut checked: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
        checked.extend_from_slice(&body);
        let mut message = 0xcafe_2580u32.to_le_bytes().to_vec();
        message.extend_from_slice(&crc32fast::hash(&checked).to_le_bytes());
        message.extend_from_slice(&checked);
        message
    }

    pub fn uri(&self) -> String {
        format!("data:audio/vnd.shazam.sig;base64,{}", STANDARD.encode(self.encode()))
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// Sweeping tones with noise, made with whole numbers only so it is the same on
    /// every computer.
    pub(crate) fn signal(seconds: usize) -> Vec<i16> {
        let (mut seed, mut phase1, mut phase2, mut smooth) = (12345u32, 0u32, 0u32, 0i32);
        (0..(seconds * SAMPLE_RATE) as u32)
            .map(|n| {
                seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12345);
                let noise = ((seed >> 16) & 0x3fff) as i32 - 8192;
                smooth += (noise - smooth) >> 2;
                phase1 = (phase1 + 1200 + (n / 40) % 9000) & 0xffff;
                phase2 = (phase2 + 9000 + (n / 700) * 37 % 11000) & 0xffff;
                let triangle = |p: u32| (p as i32 - 32768).abs() - 16384;
                let gate = i32::from(n / 5000 % 3 != 0);
                (triangle(phase1) / 2 * gate + triangle(phase2) / 3 + smooth / 2) as i16
            })
            .collect()
    }

    #[test]
    fn matches_the_reference_implementation() {
        let print = Fingerprint::of(&signal(6));
        let counts: Vec<_> = print.bands.iter().map(Vec::len).collect();
        let message = print.encode();
        // Computed with ShazamIO's Python implementation for the same signal.
        assert_eq!(counts, [34, 131, 328, 302]);
        assert_eq!((message.len(), crc32fast::hash(&message)), (4068, 0xe11c_2200));
    }

    #[test]
    fn silence_and_short_input() {
        assert!(Fingerprint::of(&[0; SAMPLE_RATE * 3]).is_empty());
        assert!(Fingerprint::of(&[]).is_empty());
        let print = Fingerprint::of(&signal(12)[..SAMPLE_RATE * 12 - 5]);
        assert_eq!(print.millis(), 11_992);
        assert!(print.uri().starts_with("data:audio/vnd.shazam.sig;base64,gCX+y"));
    }
}
