//! Everything that talks to yt-dlp.
//!
//! yt-dlp only fetches: metadata, track lists and the untouched audio stream. All
//! post-processing happens in one ffmpeg run afterwards ([transcode](crate::transcode)).

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use serde::Deserialize;
use serde::de::DeserializeOwned;
use tokio_util::sync::CancellationToken;
use url::Url;

use crate::error::{Error, Result};
use crate::innertube::Hit;
use crate::model::{Format, TrackMeta, release_date};
use crate::naming::Upload;
use crate::process::{Cmd, Pipe, run_lines};
use crate::tools::{ToolKind, Toolset};
use crate::util::redact_urls;

const INFO: &str = "CRATE_INFO ";
const ITEM: &str = "CRATE_ITEM ";
const PROGRESS: &str = "CRATE_PROGRESS ";
/// YouTube makes clients wait a few seconds before a download starts, and yt-dlp is
/// silent while it retries; only then does silence mean that something is stuck.
const IDLE: Duration = Duration::from_secs(120);

/// The part of yt-dlp's metadata Crate uses.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct Info {
    pub id: Option<String>,
    pub title: Option<String>,
    pub track: Option<String>,
    pub artist: Option<String>,
    pub artists: Option<Vec<String>>,
    pub album: Option<String>,
    pub album_artist: Option<String>,
    pub track_number: Option<u32>,
    pub release_year: Option<u32>,
    /// "20210304"
    pub release_date: Option<String>,
    pub genre: Option<String>,
    pub genres: Option<Vec<String>>,
    pub description: Option<String>,
    pub uploader: Option<String>,
    pub channel: Option<String>,
    pub duration: Option<f64>,
    pub thumbnail: Option<String>,
    pub webpage_url: Option<String>,
    pub acodec: Option<String>,
    pub abr: Option<f64>,
    pub asr: Option<f64>,
    pub extractor_key: Option<String>,
    pub format_id: Option<String>,
}

const INFO_FIELDS: &str = "id,title,track,artist,artists,album,album_artist,track_number,release_year,release_date,\
genre,genres,description,uploader,channel,duration,thumbnail,webpage_url,acodec,abr,asr,extractor_key,format_id";

impl Info {
    /// Does this come with proper music metadata (as opposed to being any old video)?
    pub fn is_music(&self) -> bool {
        self.track.is_some() && (self.artist.is_some() || self.artists.is_some())
    }

    pub fn uploader(&self) -> Option<&str> {
        self.uploader.as_deref().or(self.channel.as_deref())
    }

    /// SoundCloud hands out 30 seconds of a track that needs a subscription.
    pub fn is_preview(&self) -> bool {
        self.extractor_key.as_deref() == Some("Soundcloud")
            && self.format_id.as_deref().is_some_and(|f| f.contains("preview"))
    }

    fn released(&self) -> Option<String> {
        let full = self.release_date.as_deref().filter(|d| d.len() == 8 && d.is_ascii());
        full.and_then(|d| release_date(&format!("{}-{}-{}", &d[..4], &d[4..6], &d[6..])))
            .or_else(|| self.release_year.map(|y| y.to_string()))
    }

    /// Uploads by labels end with "℗ 2009 Name of the label".
    fn label(&self) -> Option<String> {
        let text = self.description.as_deref().filter(|d| d.starts_with("Provided to YouTube by "))?;
        let line = text.lines().find_map(|l| l.trim().strip_prefix('℗'))?.trim();
        let name = line.trim_start_matches(|c: char| c.is_ascii_digit() || c.is_whitespace());
        // What follows says who it is licensed to.
        let end = [", under", ", a division", " under exclusive", ", distributed", ", licensed", " marketed by"]
            .iter()
            .filter_map(|mark| name.find(mark))
            .min()
            .unwrap_or(name.len());
        let name = name[..end].trim();
        (!name.is_empty() && name.chars().count() <= 100).then(|| name.to_owned())
    }

    pub fn meta(&self) -> TrackMeta {
        let title = self.title.clone().unwrap_or_else(|| "Unknown title".into());
        let mut meta = TrackMeta {
            album: self.album.clone(),
            album_artist: self.album_artist.clone(),
            duration: self.duration,
            number: self.track_number,
            date: self.released(),
            genre: self.genre.clone().or_else(|| self.genres.as_ref()?.first().cloned()).filter(|g| !g.is_empty()),
            label: self.label(),
            cover: self.thumbnail.clone(),
            link: self.webpage_url.clone(),
            ..TrackMeta::default()
        };
        let artists = self.artists.clone().or_else(|| self.artist.clone().map(|a| vec![a])).filter(|a| !a.is_empty());
        match (&self.track, artists) {
            (Some(track), Some(artists)) => {
                meta.title = track.clone();
                meta.artists = artists;
            }
            (_, Some(artists)) => {
                // Bandcamp and SoundCloud repeat the artist in the title: "Artist - Title".
                let prefix = format!("{} - ", artists.join(", "));
                meta.title = title.strip_prefix(&prefix).unwrap_or(&title).to_owned();
                meta.upload = Some(Upload { by: artists.first().cloned(), title });
                meta.artists = artists;
            }
            _ => {
                let read = TrackMeta::from_upload(&title, self.uploader());
                (meta.title, meta.artists, meta.upload) = (read.title, read.artists, read.upload);
            }
        }
        meta
    }
}

/// One entry of a playlist, album or channel.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct Item {
    pub id: Option<String>,
    pub url: Option<String>,
    pub webpage_url: Option<String>,
    pub title: Option<String>,
    pub uploader: Option<String>,
    pub channel: Option<String>,
    pub artist: Option<String>,
    pub duration: Option<f64>,
    pub thumbnails: Option<Vec<Thumbnail>>,
    pub thumbnail: Option<String>,
    pub playlist_title: Option<String>,
    pub playlist_count: Option<usize>,
    pub ie_key: Option<String>,
    pub availability: Option<String>,
    pub view_count: Option<u64>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Thumbnail {
    pub url: String,
}

const ITEM_FIELDS: &str = "id,url,webpage_url,title,uploader,channel,artist,duration,thumbnails,thumbnail,\
playlist_title,playlist_count,ie_key,availability,view_count";

impl Item {
    pub fn page(&self) -> Option<&str> {
        self.webpage_url.as_deref().or(self.url.as_deref()).filter(|u| u.starts_with("http"))
    }

    pub fn meta(&self) -> Option<TrackMeta> {
        let title = self.title.as_deref().filter(|t| !t.is_empty())?;
        let uploader = self.artist.as_deref().or(self.uploader.as_deref()).or(self.channel.as_deref());
        Some(TrackMeta {
            duration: self.duration,
            cover: self
                .thumbnail
                .clone()
                .or_else(|| self.thumbnails.as_ref().and_then(|t| t.last()).map(|t| t.url.clone())),
            link: self.page().map(str::to_owned),
            ..TrackMeta::from_upload(title, uploader)
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Progress {
    /// 0–1, if the size is known.
    pub fraction: Option<f64>,
    /// Bytes per second.
    pub speed: Option<f64>,
    /// Seconds.
    pub eta: Option<f64>,
}

pub enum Event<'a> {
    Info(&'a Info),
    Progress(Progress),
}

pub struct Download<'a> {
    pub url: &'a str,
    /// What the audio is for. `None` fetches a small stream that is good enough to
    /// recognise music by, but not to keep.
    pub format: Option<Format>,
    /// Private folder for this one track.
    pub dir: &'a Path,
    pub cookies: Option<&'a Path>,
    pub fragments: usize,
}

pub struct Fetched {
    pub info: Info,
    pub path: PathBuf,
}

#[derive(Clone)]
pub struct YtDlp {
    tools: Arc<Toolset>,
    cache: PathBuf,
}

impl YtDlp {
    pub fn new(tools: Arc<Toolset>, cache: PathBuf) -> Self {
        Self { tools, cache }
    }

    fn base(&self) -> Result<Cmd> {
        let ytdlp = self.tools.require(ToolKind::Ytdlp)?;
        let mut cmd = Cmd::new(&ytdlp.path)
            // Nothing outside this command line may influence what happens.
            .args(["--ignore-config", "--no-plugin-dirs", "--no-exec", "--no-colors", "--no-warnings"])
            .args(["--socket-timeout", "20", "--retries", "3", "--extractor-retries", "2"])
            .arg("--cache-dir")
            .arg(&self.cache);
        if let Some(js) = &self.tools.js {
            let name = if js.program == "qjs" { "quickjs" } else { &js.program };
            cmd = cmd.args(["--no-js-runtimes", "--js-runtimes"]).arg(format!("{name}:{}", js.path.display()));
        }
        if let Some(ffmpeg) = &self.tools.ffmpeg {
            cmd = cmd.arg("--ffmpeg-location").arg(&ffmpeg.path);
        }
        Ok(cmd)
    }

    /// Download the best audio of a single page, untouched.
    ///
    /// `on_event` may return `false` to stop, which makes this return `None`.
    pub async fn download(
        &self,
        job: Download<'_>,
        cancel: &CancellationToken,
        mut on_event: impl FnMut(Event<'_>) -> bool,
    ) -> Result<Option<Fetched>> {
        // Prefer a stream that can go into the requested file as is.
        let format = match job.format {
            Some(Format::M4a) => "bestaudio[acodec^=mp4a]/bestaudio/best",
            Some(Format::Opus) => "bestaudio[acodec=opus]/bestaudio/best",
            Some(_) => "bestaudio/best",
            None => "bestaudio[abr>=40][abr<=80]/worstaudio[abr>=40]/bestaudio/best",
        };
        let mut cmd = self
            .base()?
            .args(["--no-playlist", "--no-part", "--no-mtime", "--fixup", "never", "--format", format])
            .args(["--extractor-args", "youtube:skip=dash,hls,translated_subs"])
            .args(["--newline", "--progress", "--progress-delta", "0.2", "--fragment-retries", "5"])
            .args(["--concurrent-fragments", &job.fragments.to_string()])
            .args(["--print", &format!("before_dl:{INFO}%(.{{{INFO_FIELDS}}})j")])
            .args([
                "--progress-template",
                &format!(
                    "download:{PROGRESS}%(progress.downloaded_bytes)s %(progress.total_bytes)s \
                     %(progress.total_bytes_estimate)s %(progress.speed)s %(progress.eta)s"
                ),
            ])
            .cwd(job.dir);
        if let Some(cookies) = job.cookies {
            cmd = cmd.arg("--cookies").arg(cookies);
        }
        // "--" ends the options, so no link can ever be taken for one.
        cmd = cmd.arg("--output").arg(job.dir.join("audio.%(ext)s")).arg("--").arg(job.url);

        let mut info = None;
        let mut errors = Diagnostics::default();
        let status = run_lines(&cmd, cancel, IDLE, |pipe, line| {
            if let Some(json) = line.strip_prefix(INFO) {
                let parsed: Info = parse(json);
                let go_on = on_event(Event::Info(&parsed));
                info = Some(parsed);
                return go_on;
            }
            if let Some(numbers) = line.strip_prefix(PROGRESS) {
                return parse_progress(numbers).is_none_or(|p| on_event(Event::Progress(p)));
            }
            errors.add(pipe, line);
            true
        })
        .await
        .map_err(|e| errors.attach(e))?;
        let Some(status) = status else { return Ok(None) };
        if !status.success() {
            return Err(errors.into_error(&self.tools));
        }
        let info = info.ok_or_else(|| Error::Tool {
            message: "yt-dlp finished without downloading anything".into(),
            log: errors.log(),
        })?;
        let path = find_audio(job.dir)?.ok_or_else(|| Error::Tool {
            message: "The download finished but there is no audio file".into(),
            log: errors.log(),
        })?;
        Ok(Some(Fetched { info, path }))
    }

    /// List what is behind a link without downloading it. Items are reported as they
    /// come in, so a list of thousands can start downloading right away.
    pub async fn list(
        &self,
        url: &str,
        cookies: Option<&Path>,
        cancel: &CancellationToken,
        mut on_item: impl FnMut(Item) -> bool,
    ) -> Result<()> {
        let mut cmd = self
            .base()?
            .args(["--flat-playlist", "--lazy-playlist", "--ignore-errors"])
            .args(["--print", &format!("{ITEM}%(.{{{ITEM_FIELDS}}})j")]);
        if let Some(cookies) = cookies {
            cmd = cmd.arg("--cookies").arg(cookies);
        }
        cmd = cmd.arg("--").arg(url);
        let mut errors = Diagnostics::default();
        let mut count = 0usize;
        let status = run_lines(&cmd, cancel, IDLE, |pipe, line| {
            if let Some(json) = line.strip_prefix(ITEM) {
                count += 1;
                return on_item(parse(json));
            }
            errors.add(pipe, line);
            true
        })
        .await
        .map_err(|e| errors.attach(e))?;
        match status {
            Some(status) if !status.success() && count == 0 => Err(errors.into_error(&self.tools)),
            _ => Ok(()),
        }
    }

    /// Look up pages without downloading anything, for lists that only say which tracks are
    /// in them but not what those are called. What cannot be looked up is left out.
    pub async fn details(
        &self,
        pages: &[String],
        cookies: Option<&Path>,
        cancel: &CancellationToken,
        mut on_info: impl FnMut(Info),
    ) -> Result<()> {
        let mut cmd = self
            .base()?
            .args(["--no-playlist", "--skip-download", "--ignore-errors", "--ignore-no-formats-error"])
            // Finding out where the audio is takes three times as long as the rest.
            .args(["--extractor-args", "soundcloud:formats=none_none"])
            .args(["--print", &format!("{INFO}%(.{{{INFO_FIELDS}}})j")]);
        if let Some(cookies) = cookies {
            cmd = cmd.arg("--cookies").arg(cookies);
        }
        cmd = cmd.arg("--").args(pages);
        let mut errors = Diagnostics::default();
        let mut count = 0usize;
        let status = run_lines(&cmd, cancel, IDLE, |pipe, line| {
            match line.strip_prefix(INFO) {
                Some(json) => {
                    count += 1;
                    on_info(parse(json));
                }
                None => errors.add(pipe, line),
            }
            true
        })
        .await
        .map_err(|e| errors.attach(e))?;
        match status {
            Some(status) if !status.success() && count == 0 => Err(errors.into_error(&self.tools)),
            _ => Ok(()),
        }
    }

    /// Search SoundCloud, which has no search that other programs may use as easily.
    pub async fn soundcloud(&self, query: &str, cancel: &CancellationToken) -> Result<Vec<Hit>> {
        let query: String = query.chars().map(|c| if c.is_control() { ' ' } else { c }).take(200).collect();
        let mut found = Vec::new();
        self.list(&format!("scsearch10:{}", query.trim()), None, cancel, |item| {
            found.extend(soundcloud_hit(&item));
            true
        })
        .await?;
        Ok(found)
    }
}

/// SoundCloud lists previews of 30 seconds as if they were the whole track.
const PREVIEW: f64 = 30.5;

fn soundcloud_hit(item: &Item) -> Option<Hit> {
    let page = item.page().filter(|p| Url::parse(p).is_ok_and(|u| u.host_str() == Some("soundcloud.com")))?;
    let duration = item.duration.filter(|d| *d > PREVIEW)?;
    Some(Hit {
        id: item.id.clone()?,
        title: item.title.clone()?,
        artists: item.uploader.clone().into_iter().collect(),
        duration: Some(duration),
        thumbnail: item.thumbnails.as_ref().and_then(|t| t.last()).map(|t| t.url.clone()),
        views: item.view_count,
        page: Some(page.to_owned()),
        ..Hit::default()
    })
}

/// yt-dlp prints `NA` for a missing object and leaves out missing fields; a surprise in
/// one field must not fail the whole download.
fn parse<T: DeserializeOwned + Default>(json: &str) -> T {
    match serde_json::from_str(json) {
        Ok(value) => value,
        Err(err) => {
            tracing::debug!("unexpected yt-dlp metadata: {err}");
            // Drop only the fields with an unexpected type.
            let Ok(serde_json::Value::Object(map)) = serde_json::from_str(json) else { return T::default() };
            let mut kept = serde_json::Map::new();
            for (key, value) in map {
                let single = serde_json::Map::from_iter([(key.clone(), value.clone())]);
                if serde_json::from_value::<T>(single.into()).is_ok() {
                    kept.insert(key, value);
                }
            }
            serde_json::from_value(kept.into()).unwrap_or_default()
        }
    }
}

fn parse_progress(line: &str) -> Option<Progress> {
    let mut numbers = line.split(' ').map(|n| n.parse::<f64>().ok().filter(|n| n.is_finite()));
    let done = numbers.next()??;
    let total = numbers.next()?;
    let estimate = numbers.next()?;
    let speed = numbers.next()?;
    let eta = numbers.next()?;
    let fraction = total.or(estimate).filter(|t| *t > 0.0).map(|t| (done / t).clamp(0.0, 1.0));
    Some(Progress { fraction, speed, eta })
}

fn find_audio(dir: &Path) -> Result<Option<PathBuf>> {
    let entries = std::fs::read_dir(dir).map_err(Error::io("could not read the download"))?;
    Ok(entries
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().starts_with("audio."))
        .find(|e| e.metadata().is_ok_and(|m| m.is_file() && m.len() > 0))
        .map(|e| e.path()))
}

/// Keeps the last lines of output to explain a failure.
#[derive(Default)]
struct Diagnostics {
    lines: std::collections::VecDeque<String>,
    error: Option<String>,
}

impl Diagnostics {
    fn add(&mut self, pipe: Pipe, line: &str) {
        let line = redact_urls(line.trim());
        if line.is_empty() {
            return;
        }
        if pipe == Pipe::Err && line.starts_with("ERROR:") {
            self.error = Some(line.clone());
        }
        if self.lines.len() == 40 {
            self.lines.pop_front();
        }
        self.lines.push_back(line);
    }

    fn log(&self) -> String {
        self.lines.iter().map(String::as_str).collect::<Vec<_>>().join("\n")
    }

    /// Add what we saw to an error that came from the process itself.
    fn attach(&self, err: Error) -> Error {
        match err {
            Error::Tool { message, log } if log.is_empty() => Error::Tool { message, log: self.log() },
            other => other,
        }
    }

    fn into_error(self, tools: &Toolset) -> Error {
        let raw = self.error.clone().or_else(|| self.lines.back().cloned()).unwrap_or_default();
        explain(&raw, self.log(), tools)
    }
}

/// Turn yt-dlp's messages into something that says what to do about it.
fn explain(raw: &str, log: String, tools: &Toolset) -> Error {
    let lower = raw.to_lowercase();
    let has = |needle: &str| lower.contains(needle);
    let limited = has("http error 429") || has("rate-limited") || has("too many requests");
    if limited || (has("sign in to confirm") && has("bot")) {
        tracing::warn!("{raw}");
        let service = if has("[soundcloud") {
            "SoundCloud"
        } else if has("[bandcamp") {
            "Bandcamp"
        } else {
            "YouTube"
        };
        return Error::RateLimited { service, retry_after: None };
    }
    let message = if has("sign in to confirm your age") || has("age-restricted") {
        "Age-restricted: sign in to YouTube under Accounts to download this."
    } else if has("private video") || has("this playlist is private") || has("playlist does not exist") {
        "This is private or does not exist. If it is yours, sign in under Accounts."
    } else if has("members-only") || has("join this channel") {
        "Only for members of this channel. If you are one, sign in under Accounts."
    } else if has("not made this video available in your country")
        || has("not available in your country")
        || has("geo restrict")
    {
        "Not available in your country."
    } else if has("drm") {
        "This is DRM-protected, which Crate does not get around."
    } else if has("video unavailable") || has("no longer available") || has("has been removed") {
        "No longer available on the site."
    } else if has("unsupported url") {
        "Crate cannot download from this link."
    } else if has("no space left") {
        "The disk is full."
    } else {
        ""
    };
    if !message.is_empty() {
        return Error::Tool { message: message.into(), log };
    }
    let mut message = raw.trim_start_matches("ERROR:").trim().to_owned();
    if let Some(end) = message.find("; please report this issue").or_else(|| message.find(" (caused by")) {
        message.truncate(end);
    }
    if message.is_empty() {
        message = "yt-dlp failed without an explanation".into();
    }
    // An old yt-dlp is the most common reason for odd errors.
    if let Some(days) = tools.ytdlp.as_ref().and_then(|t| t.overdue()) {
        message.push_str(&format!(" (your yt-dlp is {days} days old: update it under Settings → Tools)"));
    }
    Error::Tool { message, log }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn metadata_becomes_a_track() {
        let music: Info = parse(
            r#"{"id":"x","title":"Sneaky Snitch","track":"Sneaky Snitch","artist":"Kevin MacLeod",
                "artists":["Kevin MacLeod"],"album":"Mystery","release_year":2014,"duration":137}"#,
        );
        assert!(music.is_music());
        let meta = music.meta();
        assert_eq!((meta.artist().as_deref(), meta.title.as_str()), (Some("Kevin MacLeod"), "Sneaky Snitch"));
        assert_eq!(meta.date.as_deref(), Some("2014"));

        let video: Info = parse(r#"{"title":"Artist A - Song B (Official Video)","uploader":"Label"}"#);
        assert!(!video.is_music());
        assert_eq!(video.meta().artist().as_deref(), Some("Artist A"));
        assert_eq!(video.meta().title, "Song B");

        let bandcamp: Info = parse(r#"{"title":"Band - Tune","artist":"Band","track":null}"#);
        assert_eq!((bandcamp.meta().artist().as_deref(), bandcamp.meta().title.as_str()), (Some("Band"), "Tune"));
    }

    #[test]
    fn surprising_types_cost_one_field_only() {
        let info: Info = parse(r#"{"title":"T","track_number":"three","duration":12.5,"abr":null}"#);
        assert_eq!(info.title.as_deref(), Some("T"));
        assert_eq!(info.track_number, None);
        assert_eq!(info.duration, Some(12.5));
        assert!(parse::<Info>("NA").title.is_none());
    }

    #[test]
    fn progress_lines() {
        assert_eq!(
            parse_progress("50 100 NA 2048.5 3"),
            Some(Progress { fraction: Some(0.5), speed: Some(2048.5), eta: Some(3.0) })
        );
        assert_eq!(parse_progress("50 NA 200 NA NA").unwrap().fraction, Some(0.25));
        assert_eq!(parse_progress("50 NA NA NA NA").unwrap().fraction, None);
        assert_eq!(parse_progress("NA"), None);
    }

    #[test]
    fn errors_are_explained() {
        let explain = |raw: &str| explain(raw, String::new(), &Toolset::default());
        assert!(matches!(
            explain("ERROR: [youtube] x: Sign in to confirm you’re not a bot. Use --cookies"),
            Error::RateLimited { .. }
        ));
        assert!(explain("ERROR: [youtube] x: Sign in to confirm your age").to_string().contains("Age-restricted"));
        assert!(explain("ERROR: Unsupported URL: https://x").to_string().contains("cannot download"));
        assert_eq!(explain("ERROR: [x] y: Odd thing (caused by <HTTPError 500>)").to_string(), "[x] y: Odd thing");
    }

    #[test]
    fn an_old_ytdlp_gets_the_blame_for_odd_errors() {
        let old = Toolset {
            ytdlp: Some(crate::tools::Tool {
                kind: ToolKind::Ytdlp,
                program: "yt-dlp".into(),
                path: "yt-dlp".into(),
                version: "2020.01.01".into(),
                managed: false,
            }),
            ..Toolset::default()
        };
        assert!(explain("ERROR: Odd thing", String::new(), &old).to_string().contains("days old: update it"));
        assert_eq!(explain("ERROR: This is DRM protected", String::new(), &old).to_string().find("days old"), None);
    }
}
