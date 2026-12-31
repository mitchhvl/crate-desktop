//! Measures the tempo and the key of a track, from the audio itself.
//!
//! What music services say about these is often missing and sometimes wrong, and close is
//! not good enough for mixing. Services are only asked for a hint in the one thing that
//! is a matter of taste: whether something is 87 or 174 BPM.

mod key;
#[cfg(test)]
mod synth;
mod tempo;

use std::path::Path;

use crate::error::{Error, Result};
use crate::key::Key;

pub use tempo::{Hints, Tempo};

/// What the audio has to be converted to: mono, 16 bits, at this rate.
pub const SAMPLE_RATE: usize = 22_050;
/// Longer than this and it is a mix, which has no single tempo or key.
pub const LONGEST: f64 = 20.0 * 60.0;
/// Shorter than this there is nothing to measure.
const SHORTEST: usize = 8 * SAMPLE_RATE;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Measured {
    pub tempo: Option<Tempo>,
    pub key: Option<Key>,
}

/// Measure 16-bit mono audio. Takes a few hundredths of a second, on all cores.
pub fn measure(audio: &[i16], hints: &Hints) -> Measured {
    if audio.len() < SHORTEST {
        return Measured { tempo: None, key: None };
    }
    let audio: Vec<f32> = audio.iter().map(|s| f32::from(*s) / 32_768.0).collect();
    let (tempo, key) = rayon::join(|| tempo::measure(&audio, hints), || key::measure(&audio));
    Measured { tempo, key }
}

/// The same for a file with raw samples, as [`crate::transcode`] writes them.
pub async fn measure_file(path: &Path, hints: Hints) -> Result<Measured> {
    let path = path.to_owned();
    tokio::task::spawn_blocking(move || {
        let raw = std::fs::read(&path).map_err(Error::io("could not read the audio to measure"))?;
        let audio: Vec<i16> = raw.as_chunks::<2>().0.iter().map(|b| i16::from_le_bytes(*b)).collect();
        Ok(measure(&audio, &hints))
    })
    .await
    .map_err(|_| Error::invalid("measuring the tempo failed"))?
}

/// A window that fades in and out, so the edges of a piece of audio do not sound like a
/// click.
fn hann(size: usize) -> Vec<f32> {
    (0..size).map(|n| 0.5 - 0.5 * (std::f32::consts::TAU * n as f32 / size as f32).cos()).collect()
}

#[cfg(test)]
mod tests {
    use rayon::prelude::*;

    use super::synth::{Noise, STYLES, Song, Style};
    use super::*;

    /// Tempos that are not whole numbers have to come out just as well.
    fn tempos((low, high): (f64, f64)) -> [f64; 5] {
        [low, (low + (high - low) * 0.31).floor() + 0.37, ((low + high) / 2.0).round(), high - 0.43, high]
    }

    /// Run a check on many pieces of music at once and list what went wrong.
    fn check<T: Sync>(cases: &[T], test: impl Fn(&T) -> Option<String> + Sync + Send) {
        let wrong: Vec<String> = cases.par_iter().filter_map(test).collect();
        assert!(wrong.is_empty(), "{} of {} wrong:\n{}", wrong.len(), cases.len(), wrong.join("\n"));
    }

    #[test]
    fn tempo_is_exact_in_every_style() {
        let cases: Vec<(Style, f64)> =
            STYLES.iter().flat_map(|style| tempos(style.range).map(|bpm| (*style, bpm))).collect();
        check(&cases, |(style, bpm)| {
            let tempo = tempo::measure(&Song::at(*bpm).render(style), &Hints::default());
            let right = tempo.is_some_and(|t| (t.bpm - bpm).abs() < 0.02 && t.steady);
            (!right).then(|| format!("{} at {bpm:.2}: {tempo:?}", style.name))
        });
    }

    #[test]
    fn the_key_is_found_in_all_of_them() {
        let cases: Vec<i32> = (0..24).collect();
        check(&cases, |n| {
            let (tonic, minor) = (n % 12, *n >= 12);
            let sharp = (f64::from(*n) / 12.0 - 1.0) as f32 * 0.35;
            let song = Song { tonic: 52 + tonic, minor, sharp, seconds: 40.0, ..Song::at(125.0) };
            let key = key::measure(&song.render(&STYLES[0]));
            let want = Key::new(((52 + tonic) % 12) as u8, minor);
            (key != Some(want)).then(|| format!("{} ({sharp:+.2}): {key:?}", want.name()))
        });
    }

    #[test]
    fn people_are_not_machines() {
        // A few milliseconds early or late does not matter…
        let sloppy = Song { sloppy: 0.008, ..Song::at(104.37) }.render(&STYLES[14]);
        let tempo = tempo::measure(&sloppy, &Hints::default()).unwrap();
        assert!((tempo.bpm - 104.37).abs() < 0.03, "{tempo:?}");
        // …but speeding up along the way does, and then the average is what there is.
        let drifting = Song { drift: 0.05, ..Song::at(104.0) }.render(&STYLES[14]);
        let tempo = tempo::measure(&drifting, &Hints::default()).unwrap();
        assert!(!tempo.steady && (tempo.bpm - 104.0).abs() < 2.5, "{tempo:?}");
    }

    #[test]
    fn a_hint_only_picks_between_half_and_double() {
        let audio = Song::at(87.0).render(&STYLES[8]);
        let with = |bpm: Option<f64>, genre: Option<&str>| {
            tempo::measure(&audio, &Hints { bpm, genre: genre.map(str::to_owned) }).unwrap().bpm
        };
        assert_eq!(with(None, None), 87.0);
        assert_eq!(with(None, Some("Drum & Bass")), 174.0);
        assert_eq!(with(Some(120.0), Some("Hip-Hop/Rap")), 87.0);
    }

    #[test]
    fn silence_and_noise_have_no_key() {
        let hints = Hints::default();
        let silence = vec![0i16; 30 * SAMPLE_RATE];
        assert_eq!(measure(&silence, &hints), Measured { tempo: None, key: None });
        assert_eq!(measure(&silence[..100], &hints), Measured { tempo: None, key: None });
        let mut noise = Noise(7);
        let hiss: Vec<i16> = (0..30 * SAMPLE_RATE).map(|_| (noise.next() * 8000.0) as i16).collect();
        assert_eq!(measure(&hiss, &hints).tempo, None);
    }
}
