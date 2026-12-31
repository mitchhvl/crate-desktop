//! Measures tempo and key of audio files, to see how well that works on real music:
//!
//! `cargo run --release -p crate-core --example measure -- ~/Music/*.mp3`

use std::path::PathBuf;
use std::process::Command;
use std::time::Instant;

use crate_core::analysis::{Hints, SAMPLE_RATE, measure};

fn main() {
    let files: Vec<PathBuf> = std::env::args_os().skip(1).map(PathBuf::from).collect();
    for file in files {
        let rate = SAMPLE_RATE.to_string();
        let output = Command::new("ffmpeg")
            .args(["-nostdin", "-v", "error", "-i"])
            .arg(&file)
            .args(["-map", "0:a:0", "-ac", "1", "-ar", &rate, "-f", "s16le", "-"])
            .output();
        let Ok(output) = output else {
            eprintln!("ffmpeg is needed to read audio files");
            return;
        };
        let audio: Vec<i16> = output.stdout.as_chunks::<2>().0.iter().map(|b| i16::from_le_bytes(*b)).collect();
        let began = Instant::now();
        let measured = measure(&audio, &Hints::default());
        let tempo = measured.tempo.map_or("-".into(), |t| format!("{:.2}{}", t.bpm, if t.steady { "" } else { " ~" }));
        let key = measured.key.map_or("-".into(), |k| format!("{} {}", k.camelot(), k.name()));
        let name = file.file_stem().unwrap_or_default().to_string_lossy();
        println!("{tempo:>9}  {key:<8}  {:>4} ms  {name}", began.elapsed().as_millis());
    }
}
