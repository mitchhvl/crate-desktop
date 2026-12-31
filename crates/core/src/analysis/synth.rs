//! Makes music with a tempo and key we know for certain, to measure the measuring.

use std::f32::consts::TAU;

use super::SAMPLE_RATE;

/// One bar of sixteenths per instrument: `x` is loud, `o` soft, anything else silent.
#[derive(Clone, Copy)]
pub struct Style {
    pub name: &'static str,
    pub kick: &'static str,
    pub snare: &'static str,
    pub hat: &'static str,
    pub bass: &'static str,
    /// How much later the second of every two sixteenths comes, as a share of one.
    pub swing: f64,
    /// Tempos this style is played at.
    pub range: (f64, f64),
}

const fn style(
    name: &'static str,
    [kick, snare, hat, bass]: [&'static str; 4],
    swing: f64,
    range: (f64, f64),
) -> Style {
    Style { name, kick, snare, hat, bass, swing, range }
}

pub const STYLES: [Style; 16] = [
    style(
        "house",
        ["x---x---x---x---", "----x-------x---", "--x---x---x---x-", "--x---x---x--x--"],
        0.0,
        (118.0, 130.0),
    ),
    style(
        "techno",
        ["x---x---x---x---", "----------------", "oxoxoxoxoxoxoxox", "-oxo-oxo-oxo-oxo"],
        0.0,
        (125.0, 145.0),
    ),
    style(
        "deep house",
        ["x---x---x---x---", "----x--o----x---", "o-x-o-xoo-x-o-xo", "x--x--x---x--x--"],
        0.18,
        (115.0, 125.0),
    ),
    style(
        "trance",
        ["x---x---x---x---", "----x-------x---", "--x---x---x---x-", "-xxx-xxx-xxx-xxx"],
        0.0,
        (130.0, 142.0),
    ),
    style(
        "tech house",
        ["x---x---x---x---", "----x-------x--o", "--x-o-x---x-o-xo", "x-----x-x--x--x-"],
        0.08,
        (122.0, 130.0),
    ),
    style(
        "drum & bass",
        ["x---------x-----", "----x-------x---", "x-x-x-x-x-x-x-x-", "x-----x---x-----"],
        0.0,
        (168.0, 178.0),
    ),
    style(
        "jungle",
        ["x-x-------xx----", "----x--o-o--x--o", "x-x-x-x-x-x-x-x-", "x-----x---x-----"],
        0.05,
        (160.0, 172.0),
    ),
    style(
        "dubstep",
        ["x--------------x", "--------x-------", "x-o-x-o-x-o-x-o-", "x-------x--x----"],
        0.0,
        (138.0, 144.0),
    ),
    style(
        "hip hop",
        ["x------x--x-----", "----x-------x---", "x-x-x-x-x-x-x-x-", "x------x--x-----"],
        0.2,
        (82.0, 100.0),
    ),
    style(
        "reggaeton",
        ["x---x---x---x---", "---x--x----x--x-", "x-x-x-x-x-x-x-x-", "x---x---x---x---"],
        0.0,
        (88.0, 100.0),
    ),
    style(
        "hardstyle",
        ["x---x---x---x---", "----------------", "--x---x---x---x-", "-xxx-xxx-xxx-xxx"],
        0.0,
        (145.0, 156.0),
    ),
    style(
        "hardcore",
        ["x---x---x---x---", "----x-------x---", "--x---x---x---x-", "----------------"],
        0.0,
        (170.0, 205.0),
    ),
    style(
        "disco",
        ["x---x---x---x---", "----x-------x---", "x-x-x-x-x-x-x-x-", "x-x-x-xxx-x-x-xx"],
        0.0,
        (108.0, 124.0),
    ),
    style(
        "uk garage",
        ["x---------x-----", "----x-------x---", "--x---x---x--xx-", "x--x------x--x--"],
        0.3,
        (128.0, 136.0),
    ),
    style("pop", ["x-------x-x-----", "----x-------x---", "x-x-x-x-x-x-x-x-", "x-x-x-x-x-x-x-x-"], 0.0, (96.0, 128.0)),
    style(
        "afro house",
        ["x---x---x---x---", "---x--x---x---x-", "x-xxx-xxx-xxx-xx", "x-----x---x-----"],
        0.1,
        (118.0, 125.0),
    ),
];

pub struct Noise(pub u32);

impl Noise {
    /// Between -1 and 1.
    pub fn next(&mut self) -> f32 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 17;
        self.0 ^= self.0 << 5;
        self.0 as f32 / u32::MAX as f32 * 2.0 - 1.0
    }
}

pub fn hertz(note: i32) -> f32 {
    440.0 * 2f32.powf((note - 69) as f32 / 12.0)
}

fn add(out: &mut [f32], at: f64, seconds: f32, mut sound: impl FnMut(f32) -> f32) {
    let start = (at * SAMPLE_RATE as f64).round() as usize;
    let count = (seconds * SAMPLE_RATE as f32) as usize;
    for (n, slot) in out.iter_mut().skip(start).take(count).enumerate() {
        *slot += sound(n as f32 / SAMPLE_RATE as f32);
    }
}

/// `tonic` is a MIDI note; `sharp` detunes everything, in semitones.
pub struct Song {
    pub bpm: f64,
    pub seconds: f64,
    pub tonic: i32,
    pub minor: bool,
    pub sharp: f32,
    /// How far each hit is off, in seconds: people are not machines.
    pub sloppy: f64,
    /// How much faster the track is at the end than at the beginning.
    pub drift: f64,
}

impl Song {
    pub fn at(bpm: f64) -> Self {
        Self { bpm, seconds: 90.0, tonic: 57, minor: true, sharp: 0.0, sloppy: 0.0, drift: 0.0 }
    }

    /// With an intro of drums only and a break without any, as club tracks have.
    pub fn render(&self, style: &Style) -> Vec<f32> {
        let mut out = vec![0f32; (self.seconds * SAMPLE_RATE as f64) as usize];
        let mut noise = Noise(0x2545_f491);
        let hit = |pattern: &str, step: usize| match pattern.as_bytes().get(step % 16) {
            Some(b'x') => 1.0f32,
            Some(b'o') => 0.45,
            _ => 0.0,
        };
        let chords: [[i32; 3]; 4] = if self.minor {
            [[0, 3, 7], [0, 3, 7], [-4, 0, 3], [-2, 2, 5]]
        } else {
            [[0, 4, 7], [0, 4, 7], [5, 9, 12], [-5, -1, 2]]
        };
        let mut time = 0.31;
        let mut step = 0usize;
        while time < self.seconds {
            let now = self.bpm * (1.0 + self.drift * (time / self.seconds - 0.5));
            let length = 60.0 / now / 4.0;
            let bar = step / 16;
            let late = if step % 2 == 1 { style.swing * length } else { 0.0 };
            let at = time + late + f64::from(noise.next()) * self.sloppy;
            let (drums, melody) = (bar % 16 < 10 || bar % 16 >= 12, bar >= 4);
            if drums {
                let kick = hit(style.kick, step);
                if kick > 0.0 {
                    add(&mut out, at, 0.25, |t| {
                        let phase = 50.0 * t + 90.0 * 0.03 * (1.0 - (-t / 0.03).exp());
                        kick * 0.9 * (TAU * phase).sin() * (-t / 0.09).exp()
                    });
                }
                let snare = hit(style.snare, step);
                if snare > 0.0 {
                    let mut last = 0.0;
                    add(&mut out, at, 0.2, |t| {
                        let white = noise.next();
                        let bright = white - 0.4 * last;
                        last = white;
                        snare * (0.35 * bright * (-t / 0.05).exp() + 0.25 * (TAU * 190.0 * t).sin() * (-t / 0.04).exp())
                    });
                }
                let hat = hit(style.hat, step);
                if hat > 0.0 {
                    let mut last = 0.0;
                    add(&mut out, at, 0.08, |t| {
                        let white = noise.next();
                        let bright = white - last;
                        last = white;
                        hat * 0.14 * bright * (-t / 0.02).exp()
                    });
                }
            }
            if melody {
                let chord = chords[bar / 2 % 4];
                let bass = hit(style.bass, step);
                if bass > 0.0 {
                    let hz = hertz(self.tonic - 24 + chord[0]) * 2f32.powf(self.sharp / 12.0);
                    add(&mut out, at, length as f32 * 0.9, |t| {
                        bass * 0.3 * ((TAU * hz * t).sin() + 0.4 * (TAU * hz * 2.0 * t).sin()) * (-t / 0.2).exp()
                    });
                }
                if step.is_multiple_of(8) {
                    for (n, note) in chord.iter().enumerate() {
                        let hz = hertz(self.tonic + note) * 2f32.powf(self.sharp / 12.0);
                        add(&mut out, at, length as f32 * 7.5, |t| {
                            let fade = (t / 0.02).min(1.0) * (-t / 0.6).exp();
                            let wave: f32 = (1..6).map(|h| (TAU * hz * h as f32 * t + n as f32).sin() / h as f32).sum();
                            0.06 * wave * fade
                        });
                    }
                }
            }
            time += length;
            step += 1;
        }
        out.iter_mut().for_each(|s| *s = (*s + noise.next() * 0.002).clamp(-1.0, 1.0));
        out
    }
}
