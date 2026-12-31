//! One ffmpeg run per track: convert (or copy) the audio and, in the same pass, write the
//! small version that tempo and key are measured from.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::time::Duration;

use tokio_util::sync::CancellationToken;

use crate::analysis::SAMPLE_RATE;
use crate::error::{Error, Result};
use crate::model::Format;
use crate::process::{Cmd, Pipe, run_lines};
use crate::util::redact_urls;

/// Only real media files, only from disk. Without this, a "track" that is really a
/// playlist could make ffmpeg open other files or addresses.
pub const INPUT_RULES: [&str; 4] = [
    "-protocol_whitelist",
    "file",
    "-format_whitelist",
    "matroska,webm,mov,mp4,m4a,mp3,ogg,flac,wav,aac,aiff,mpegts,image2,jpeg_pipe,png_pipe,webp_pipe,ffmetadata",
];

pub struct Transcode<'a> {
    pub input: &'a Path,
    /// Folder for the result and temporary files.
    pub dir: &'a Path,
    pub format: Format,
    pub bitrate: u32,
    pub codec: Option<&'a str>,
    pub source_kbps: Option<f64>,
    pub sample_rate: Option<u32>,
    /// How long the track is supposed to be, in seconds.
    pub expected: Option<f64>,
    /// Is somebody going to measure tempo and key?
    pub measure: bool,
}

pub struct Transcoded {
    pub path: PathBuf,
    /// Seconds of audio in the result.
    pub seconds: f64,
    pub copied: bool,
    /// Mono audio to measure, see [`crate::analysis`].
    pub samples: Option<PathBuf>,
}

/// Can the downloaded stream go into the target file without re-encoding? That is both
/// lossless and practically instant.
fn can_copy(format: Format, codec: &str, source_kbps: Option<f64>, bitrate: u32) -> bool {
    let same = match format {
        Format::Mp3 => codec == "mp3",
        Format::M4a => codec.starts_with("mp4a") || codec == "aac",
        Format::Opus => codec == "opus",
        Format::Flac => codec == "flac",
        Format::Wav | Format::Aiff => false,
    };
    // Someone asking for 128 kbps wants a small file, not a copy of a 320 kbps one.
    same && (format == Format::Flac || source_kbps.is_none_or(|k| k <= f64::from(bitrate) * 1.15))
}

/// The sample rates that rekordbox and most players take in WAV and AIFF files.
const DJ_RATES: [u32; 6] = [44_100, 48_000, 88_200, 96_000, 176_400, 192_000];

fn is_lossless(codec: &str) -> bool {
    codec.starts_with("flac") || codec.starts_with("alac") || codec.starts_with("pcm") || codec.starts_with("wav")
}

impl Transcode<'_> {
    fn copies(&self) -> bool {
        self.codec.is_some_and(|c| can_copy(self.format, c, self.source_kbps, self.bitrate))
    }

    fn output(&self) -> PathBuf {
        self.dir.join(format!("out.{}", self.format.ext()))
    }

    fn audio_args(&self) -> Vec<String> {
        if self.copies() {
            return vec!["-c:a".into(), "copy".into()];
        }
        let rate = |max: u32| format!("{}k", self.bitrate.clamp(32, max));
        let list = |args: &[&str]| args.iter().map(|a| (*a).to_owned()).collect::<Vec<_>>();
        let lossy_source = !self.codec.is_some_and(is_lossless);
        let mut args = match self.format {
            Format::Mp3 => list(&["-c:a", "libmp3lame", "-b:a", &rate(320)]),
            Format::M4a => list(&["-c:a", "aac", "-b:a", &rate(320)]),
            Format::Opus => list(&["-c:a", "libopus", "-b:a", &rate(320)]),
            // A lossy stream decodes to floating point; storing that as 24 bits only
            // makes the file bigger, not better.
            Format::Flac if lossy_source => list(&["-c:a", "flac", "-sample_fmt", "s16"]),
            Format::Flac => list(&["-c:a", "flac"]),
            Format::Wav if lossy_source => list(&["-c:a", "pcm_s16le"]),
            Format::Wav => list(&["-c:a", "pcm_s24le"]),
            Format::Aiff if lossy_source => list(&["-c:a", "pcm_s16be"]),
            Format::Aiff => list(&["-c:a", "pcm_s24be"]),
        };
        if matches!(self.format, Format::Wav | Format::Aiff)
            && self.sample_rate.is_some_and(|rate| !DJ_RATES.contains(&rate))
        {
            args.extend(list(&["-ar", "48000"]));
        }
        args
    }

    fn args(&self) -> Vec<OsString> {
        let mut args: Vec<OsString> = Vec::new();
        let mut push = |list: &[&str]| args.extend(list.iter().map(OsString::from));
        push(&["-nostdin", "-hide_banner", "-loglevel", "error", "-nostats", "-progress", "pipe:1", "-y"]);
        push(&INPUT_RULES);
        push(&["-i"]);
        args.push(self.input.into());

        // Start from a clean slate: sites put all kinds of things in the tags. Ours are
        // written afterwards.
        let clean = ["-map", "0:a:0", "-map_chapters", "-1", "-map_metadata", "-1", "-fflags", "+bitexact"];
        let mut push = |list: &[&str]| args.extend(list.iter().map(OsString::from));
        push(&clean);
        let audio = self.audio_args();
        push(&audio.iter().map(String::as_str).collect::<Vec<_>>());
        if self.format == Format::Mp3 {
            push(&["-id3v2_version", "0"]);
        }
        args.push(self.output().into());
        if self.measure {
            let mut push = |list: &[&str]| args.extend(list.iter().map(OsString::from));
            push(&clean);
            push(&["-ac", "1", "-ar", &SAMPLE_RATE.to_string(), "-c:a", "pcm_s16le", "-f", "s16le"]);
            args.push(self.samples().into());
        }
        args
    }

    fn samples(&self) -> PathBuf {
        self.dir.join("samples.raw")
    }

    pub async fn run(
        &self,
        ffmpeg: &Path,
        cancel: &CancellationToken,
        mut on_progress: impl FnMut(f64),
    ) -> Result<Transcoded> {
        let cmd = Cmd::new(ffmpeg).args(self.args()).cwd(self.dir);
        let mut seconds = 0f64;
        let mut errors: Vec<String> = Vec::new();
        let status = run_lines(&cmd, cancel, Duration::from_secs(90), |pipe, line| {
            if pipe == Pipe::Err {
                if errors.len() < 30 {
                    errors.push(redact_urls(line));
                }
            } else if let Some(us) = line.strip_prefix("out_time_us=").and_then(|v| v.parse::<f64>().ok()) {
                seconds = seconds.max(us / 1e6);
                on_progress(seconds);
            }
            true
        })
        .await?;
        let failed = |message: &str| Error::Tool { message: message.into(), log: errors.join("\n") };
        if !status.is_some_and(|s| s.success()) {
            let full = errors.iter().any(|e| e.contains("No space left"));
            return Err(failed(if full { "The disk is full." } else { "ffmpeg could not convert this track" }));
        }
        let path = self.output();
        if !path.metadata().is_ok_and(|m| m.len() > 0) {
            return Err(failed("ffmpeg did not produce a file"));
        }
        // A dropped connection can leave a stream that looks fine but stops half-way.
        if let Some(expected) = self.expected.filter(|d| *d > 20.0)
            && seconds > 0.0
            && seconds < expected * 0.9 - 2.0
        {
            return Err(failed(&format!(
                "The download is incomplete ({} of {} seconds); connection reset?",
                seconds.round(),
                expected.round()
            )));
        }
        let samples = Some(self.samples()).filter(|p| p.exists());
        Ok(Transcoded { path, seconds, copied: self.copies(), samples })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::key::KeyNotation;
    use crate::model::TrackMeta;

    #[test]
    fn streams_are_copied_when_that_is_what_the_user_asked_for() {
        assert!(can_copy(Format::M4a, "mp4a.40.2", Some(129.0), 320));
        assert!(can_copy(Format::Opus, "opus", Some(135.0), 128));
        assert!(can_copy(Format::Mp3, "mp3", Some(128.0), 320));
        assert!(!can_copy(Format::Mp3, "mp3", Some(320.0), 128));
        assert!(!can_copy(Format::Mp3, "opus", Some(128.0), 320));
        assert!(!can_copy(Format::Wav, "pcm_s16le", None, 320));
        assert!(!can_copy(Format::Aiff, "pcm_s16be", None, 320));
    }

    #[test]
    fn lossy_sources_stay_16_bit() {
        let dir = Path::new("/tmp");
        let make = |format, codec| {
            Transcode {
                input: dir,
                dir,
                format,
                bitrate: 1411,
                codec: Some(codec),
                source_kbps: None,
                sample_rate: Some(48_000),
                expected: None,
                measure: false,
            }
            .audio_args()
            .join(" ")
        };
        assert_eq!(make(Format::Flac, "opus"), "-c:a flac -sample_fmt s16");
        assert_eq!(make(Format::Flac, "pcm_s24le"), "-c:a flac");
        assert_eq!(make(Format::Mp3, "opus"), "-c:a libmp3lame -b:a 320k");
        assert_eq!(make(Format::Aiff, "opus"), "-c:a pcm_s16be");
        assert_eq!(make(Format::Aiff, "alac"), "-c:a pcm_s24be");
    }

    fn ffmpeg() -> Option<PathBuf> {
        ["/opt/homebrew/bin/ffmpeg", "/usr/local/bin/ffmpeg", "/usr/bin/ffmpeg"]
            .iter()
            .map(PathBuf::from)
            .find(|p| p.exists())
    }

    /// Exercises the real ffmpeg, if there is one, and has it read back what we wrote.
    #[tokio::test]
    async fn every_format_gets_audio_tags_and_cover() {
        let Some(ffmpeg) = ffmpeg() else { return };
        let dir = tempfile::tempdir().unwrap();
        let run = |args: &[&str], file: &Path, more: &[&str]| {
            let mut cmd = std::process::Command::new(&ffmpeg);
            let done = cmd.args(["-loglevel", "error", "-y"]).args(args).arg(file).args(more).output().unwrap();
            assert!(done.status.success(), "{args:?}: {}", String::from_utf8_lossy(&done.stderr));
            String::from_utf8_lossy(&done.stdout).into_owned()
        };
        let input = dir.path().join("audio.webm");
        let sine =
            ["-f", "lavfi", "-i", "sine=frequency=440:duration=3", "-c:a", "libopus", "-b:a", "64k", "-f", "webm"];
        run(&sine, &input, &[]);
        let picture = dir.path().join("cover.jpg");
        run(&["-f", "lavfi", "-i", "testsrc=size=300x300:duration=1", "-frames:v", "1", "-f", "mjpeg"], &picture, &[]);
        let picture = std::fs::read(picture).unwrap();
        let meta = TrackMeta {
            artists: vec!["Artist \"Q\"".into(), "Zweite Künstlerin".into()],
            album: Some("Al=bum; #1".into()),
            album_artist: Some("Various".into()),
            isrc: Some("USUAN1100772".into()),
            date: Some("2014-03-02".into()),
            number: Some(3),
            genre: Some("Tech House".into()),
            label: Some("Good Label".into()),
            bpm: Some(126.43),
            key: Some(crate::key::Key::new(9, true)),
            ..TrackMeta::new("", "Title\n'x' \\ ü 音 (Someone Remix)")
        };
        let token = CancellationToken::new();
        for format in [Format::Mp3, Format::Flac, Format::M4a, Format::Opus, Format::Wav, Format::Aiff] {
            let job = Transcode {
                input: &input,
                dir: dir.path(),
                format,
                bitrate: 192,
                codec: Some("opus"),
                source_kbps: Some(64.0),
                sample_rate: Some(48_000),
                expected: Some(3.0),
                measure: true,
            };
            let done =
                job.run(&ffmpeg, &token, |_| {}).await.unwrap_or_else(|e| panic!("{format:?}: {e} {:?}", e.log()));
            assert!((done.seconds - 3.0).abs() < 0.2, "{format:?}: {}", done.seconds);
            assert_eq!(done.copied, format == Format::Opus);
            let samples = std::fs::read(done.samples.unwrap()).unwrap();
            assert!((samples.len() as f64 / 2.0 / SAMPLE_RATE as f64 - 3.0).abs() < 0.1, "{}", samples.len());

            let sound = |path: &Path| run(&["-i"], path, &["-map", "0:a", "-f", "md5", "-"]);
            let before = sound(&done.path);
            crate::tags::write(&done.path, format, &meta, KeyNotation::Musical, Some(picture.clone())).unwrap();
            assert_eq!(sound(&done.path), before, "{format:?}: tagging changed the audio");
            let cover = dir.path().join("back.jpg");
            run(&["-i"], &done.path, &["-map", "0:v:0", "-c", "copy", "-f", "mjpeg", cover.to_str().unwrap()]);
            assert_eq!(std::fs::read(&cover).unwrap(), picture, "{format:?}: cover");

            let tags = run(
                &["-i"],
                &done.path,
                &["-map_metadata", "0", "-map_metadata:g", "0:s:a:0", "-f", "ffmetadata", "-"],
            );
            let tags = tags + &run(&["-i"], &done.path, &["-f", "ffmetadata", "-"]);
            let tags = tags.replace('\\', "").to_lowercase();
            for (what, value) in [
                ("title", "title'x'  ü 音 (someone remix)"),
                ("artist", "artist \"q\", zweite künstlerin"),
                ("album", "al=bum; #1"),
                ("album artist", "various"),
                ("isrc", "usuan1100772"),
                ("date", "2014"),
                ("track", "3"),
                ("genre", "tech house"),
                ("label", "good label"),
                ("remixer", "someone"),
                ("tempo", if format == Format::M4a { "126" } else { "126.43" }),
                ("key", "am"),
            ] {
                assert!(
                    tags.lines().any(|l| l.split_once('=').is_some_and(|(_, v)| v.starts_with(value))),
                    "{format:?} {what}: {tags}"
                );
            }
            if matches!(format, Format::Mp3 | Format::Aiff | Format::Wav) {
                let raw = std::fs::read(&done.path).unwrap();
                for id in ["ID3\x03", "TYER", "TBPM", "TKEY", "TPE4", "TPUB", "APIC"] {
                    assert!(raw.windows(id.len()).any(|w| w == id.as_bytes()), "{format:?}: {id:?}");
                }
            }
        }
    }

    /// Plain AIFF, 16 or 24 bits, at a sample rate it knows: anything else and rekordbox
    /// shows the track without being able to play it.
    #[tokio::test]
    async fn aiff_files_are_what_rekordbox_takes() {
        let Some(ffmpeg) = ffmpeg() else { return };
        let dir = tempfile::tempdir().unwrap();
        for (source, rate, codec, bits) in [
            ("a.webm", 48_000, "libopus", 16),
            ("b.m4a", 44_100, "aac", 16),
            ("c.wav", 44_100, "pcm_s24le", 24),
            ("d.wav", 96_000, "pcm_f32le", 24),
            // Now it gets strange.
            ("e.wav", 32_000, "pcm_u8", 24),
            ("f.wav", 11_025, "pcm_s16le", 24),
        ] {
            let input = dir.path().join(source);
            let sine = format!("sine=frequency=440:duration=1:sample_rate={rate}");
            let mut cmd = std::process::Command::new(&ffmpeg);
            let made = cmd.args(["-loglevel", "error", "-y", "-f", "lavfi", "-i", &sine, "-c:a", codec]).arg(&input);
            assert!(made.output().unwrap().status.success(), "{source}");
            let job = Transcode {
                input: &input,
                dir: dir.path(),
                format: Format::Aiff,
                bitrate: 1411,
                codec: Some(codec.trim_start_matches("lib")),
                source_kbps: None,
                sample_rate: Some(rate),
                expected: None,
                measure: false,
            };
            let done = job.run(&ffmpeg, &CancellationToken::new(), |_| {}).await.unwrap();
            let raw = std::fs::read(&done.path).unwrap();
            assert_eq!((&raw[..4], &raw[8..12]), (&b"FORM"[..], &b"AIFF"[..]), "{source}: not compressed");
            let common = &raw[raw.windows(4).position(|w| w == b"COMM").unwrap() + 8..];
            // The sample rate is a floating point number of 80 bits.
            let exponent = u16::from_be_bytes([common[8], common[9]]) - 16_383;
            let mantissa = u64::from_be_bytes(common[10..18].try_into().unwrap());
            let written = (mantissa >> (63 - exponent)) as u32;
            assert_eq!(u16::from_be_bytes([common[6], common[7]]), bits, "{source}");
            assert_eq!(written, if rate < 44_100 { 48_000 } else { rate }, "{source}");
        }
    }

    #[tokio::test]
    async fn a_playlist_posing_as_audio_is_refused() {
        let Some(ffmpeg) = ffmpeg() else { return };
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("audio.m4a");
        std::fs::write(&input, "#EXTM3U\n#EXTINF:10,\nfile:///etc/hosts\n#EXT-X-ENDLIST\n").unwrap();
        let job = Transcode {
            input: &input,
            dir: dir.path(),
            format: Format::Mp3,
            bitrate: 192,
            codec: None,
            source_kbps: None,
            sample_rate: None,
            expected: None,
            measure: false,
        };
        assert!(job.run(&ffmpeg, &CancellationToken::new(), |_| {}).await.is_err());
    }
}
