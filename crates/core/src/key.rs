//! Musical keys, and the ways DJs write them down.

use serde::{Serialize, Serializer};

/// A key such as "A minor".
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Key {
    /// Semitones above C: 0 to 11.
    pub tonic: u8,
    pub minor: bool,
}

// The spelling rekordbox uses, so the same key never shows up under two names.
const MAJOR: [&str; 12] = ["C", "Db", "D", "Eb", "E", "F", "F#", "G", "Ab", "A", "Bb", "B"];
const MINOR: [&str; 12] = ["Cm", "Dbm", "Dm", "Ebm", "Em", "Fm", "F#m", "Gm", "Abm", "Am", "Bbm", "Bm"];

impl Key {
    pub const fn new(tonic: u8, minor: bool) -> Self {
        Self { tonic: tonic % 12, minor }
    }

    /// "Am" or "C".
    pub fn name(self) -> &'static str {
        let names = if self.minor { &MINOR } else { &MAJOR };
        names[usize::from(self.tonic % 12)]
    }

    /// The number on the Camelot wheel: "8A" for A minor. Keys whose numbers are next to
    /// each other mix well.
    pub fn camelot(self) -> String {
        let major = if self.minor { self.tonic + 3 } else { self.tonic };
        // A fifth up is one hour further on the wheel.
        let hour = (u16::from(major) * 7 + 7) % 12 + 1;
        format!("{hour}{}", if self.minor { 'A' } else { 'B' })
    }

    /// Reads "A", "Bb", "FSharp", "Eb" and the like.
    pub fn tonic_of(name: &str) -> Option<u8> {
        let mut letters = name.chars();
        let base = match letters.next()?.to_ascii_uppercase() {
            'C' => 0,
            'D' => 2,
            'E' => 4,
            'F' => 5,
            'G' => 7,
            'A' => 9,
            'B' => 11,
            _ => return None,
        };
        match letters.as_str() {
            "" => Some(base),
            "#" | "♯" | "Sharp" | "sharp" => Some((base + 1) % 12),
            "b" | "♭" | "Flat" | "flat" => Some((base + 11) % 12),
            _ => None,
        }
    }
}

/// Both notations, for the window.
impl Serialize for Key {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(&format_args!("{} · {}", self.camelot(), self.name()))
    }
}

/// How the key is written into files.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum KeyNotation {
    /// "Am": understood by every DJ program.
    #[default]
    Musical,
    /// "8A": what Mixed In Key writes.
    Camelot,
}

impl KeyNotation {
    pub fn write(self, key: Key) -> String {
        match self {
            Self::Musical => key.name().to_owned(),
            Self::Camelot => key.camelot(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_wheel_goes_round() {
        let wheel = [
            ("Abm", "1A"),
            ("Ebm", "2A"),
            ("Bbm", "3A"),
            ("Fm", "4A"),
            ("Cm", "5A"),
            ("Gm", "6A"),
            ("Dm", "7A"),
            ("Am", "8A"),
            ("Em", "9A"),
            ("Bm", "10A"),
            ("F#m", "11A"),
            ("Dbm", "12A"),
            ("B", "1B"),
            ("F#", "2B"),
            ("Db", "3B"),
            ("Ab", "4B"),
            ("Eb", "5B"),
            ("Bb", "6B"),
            ("F", "7B"),
            ("C", "8B"),
            ("G", "9B"),
            ("D", "10B"),
            ("A", "11B"),
            ("E", "12B"),
        ];
        let mut seen = std::collections::HashSet::new();
        for (name, number) in wheel {
            let minor = name.ends_with('m');
            let key = Key::new(Key::tonic_of(name.trim_end_matches('m')).unwrap(), minor);
            assert_eq!((key.name(), key.camelot().as_str()), (name, number));
            seen.insert(key);
        }
        assert_eq!(seen.len(), 24);
        assert_eq!((Key::tonic_of("CSharp"), Key::tonic_of("Bb"), Key::tonic_of("Cb")), (Some(1), Some(10), Some(11)));
        assert_eq!((Key::tonic_of("UNKNOWN"), Key::tonic_of("")), (None, None));
        assert_eq!(serde_json::to_string(&Key::new(9, true)).unwrap(), "\"8A · Am\"");
    }
}
