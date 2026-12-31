//! Finding out which tracks are in a DJ set: fetch a small version of the audio, listen
//! to a short piece of every part, and put the results in order.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::time::Duration;

use serde::Serialize;
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;

use crate::core::Core;
use crate::cover;
use crate::error::{Error, Result};
use crate::model::TrackMeta;
use crate::naming::{song_key, track_stem};
use crate::platform::{Link, Platform};
use crate::process::{Cmd, capture};
use crate::shazam::fingerprint::{Fingerprint, SAMPLE_RATE};
use crate::shazam::{Shazam, Song};
use crate::tools::ToolKind;
use crate::util::{backoff, now_ms};
use crate::ytdlp::{Download, Event, YtDlp};

pub type ScanId = u32;

/// Seconds of audio per attempt.
const LISTEN: f64 = 12.0;
/// Shares of the progress bar for the download and for the second look at the end.
const DOWNLOAD_SHARE: f64 = 0.15;
const SECOND_LOOK_SHARE: f64 = 0.15;
const MAX_HOURS: f64 = 24.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ScanStatus {
    Queued,
    Downloading,
    Scanning,
    Completed,
    Failed,
    Cancelled,
}

impl ScanStatus {
    pub fn is_final(self) -> bool {
        matches!(self, Self::Completed | Self::Failed | Self::Cancelled)
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct ScanTrack {
    pub artist: String,
    pub title: String,
    /// Seconds from the start of the set.
    pub start: f64,
    pub end: f64,
    pub thumbnail: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ScanView {
    pub id: ScanId,
    pub url: String,
    pub platform: Platform,
    pub status: ScanStatus,
    /// 0–100.
    pub progress: f64,
    pub title: Option<String>,
    pub duration: Option<f64>,
    pub chunk_seconds: u32,
    pub chunks_total: usize,
    pub chunks_done: usize,
    /// About how many seconds the rest takes.
    pub eta: Option<f64>,
    pub tracks: Vec<ScanTrack>,
    pub note: Option<String>,
    pub error: Option<String>,
    pub error_log: Option<String>,
    pub created_at: i64,
    pub finished_at: Option<i64>,
}

struct Scan {
    view: ScanView,
    /// The recognised songs, in the same order as `view.tracks`.
    songs: Vec<Song>,
    cancel: CancellationToken,
}

#[derive(Default)]
struct State {
    scans: BTreeMap<ScanId, Scan>,
    last_id: ScanId,
    dirty: BTreeSet<ScanId>,
    removed: Vec<ScanId>,
}

pub struct Scanner {
    core: Arc<Core>,
    shazam: Shazam,
    state: Mutex<State>,
    /// One set at a time; the next one waits.
    turn: Semaphore,
    this: Weak<Scanner>,
}

impl Scanner {
    pub fn new(core: Arc<Core>) -> Arc<Self> {
        let shazam = Shazam::new(core.http.clone());
        Self::with(core, shazam)
    }

    fn with(core: Arc<Core>, shazam: Shazam) -> Arc<Self> {
        Arc::new_cyclic(|this| Self {
            core,
            shazam,
            state: Mutex::default(),
            turn: Semaphore::new(1),
            this: this.clone(),
        })
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn start(&self, url: &str, chunk_seconds: u32) -> Result<ScanId> {
        let link = Link::parse(url)?;
        if link.platform.is_matched() {
            return Err(Error::invalid(format!(
                "{} links cannot be scanned. Use the set on YouTube, SoundCloud or Mixcloud.",
                link.platform.name()
            )));
        }
        let this = self.this.upgrade().ok_or(Error::Cancelled)?;
        let cancel = CancellationToken::new();
        let id = {
            let mut state = self.lock();
            state.last_id += 1;
            let id = state.last_id;
            let view = ScanView {
                id,
                url: link.url.clone(),
                platform: link.platform,
                status: ScanStatus::Queued,
                progress: 0.0,
                title: None,
                duration: None,
                chunk_seconds: chunk_seconds.clamp(15, 180),
                chunks_total: 0,
                chunks_done: 0,
                eta: None,
                tracks: Vec::new(),
                note: None,
                error: None,
                error_log: None,
                created_at: now_ms(),
                finished_at: None,
            };
            state.scans.insert(id, Scan { view, songs: Vec::new(), cancel: cancel.clone() });
            state.dirty.insert(id);
            id
        };
        self.core.changed.notify_one();
        tokio::spawn(async move {
            let result = tokio::select! {
                () = cancel.cancelled() => return,
                result = this.run(id, &link, &cancel) => result,
            };
            this.update(id, |scan| {
                scan.view.finished_at = Some(now_ms());
                scan.view.eta = None;
                match result {
                    Ok(note) => {
                        scan.view.status = ScanStatus::Completed;
                        scan.view.progress = 100.0;
                        scan.view.note = note;
                        tracing::info!("found {} tracks in the set", scan.view.tracks.len());
                    }
                    Err(err) => {
                        tracing::warn!("scan failed: {err}");
                        scan.view.status = ScanStatus::Failed;
                        scan.view.error = Some(err.to_string());
                        scan.view.error_log = err.log().map(str::to_owned);
                    }
                }
            });
        });
        Ok(id)
    }

    pub fn cancel(&self, id: ScanId) -> Result<()> {
        let mut state = self.lock();
        let scan = state.scans.get_mut(&id).ok_or(Error::NotFound("This scan"))?;
        if !scan.view.status.is_final() {
            scan.cancel.cancel();
            scan.view.status = ScanStatus::Cancelled;
            scan.view.finished_at = Some(now_ms());
            scan.view.eta = None;
            state.dirty.insert(id);
        }
        drop(state);
        self.core.changed.notify_one();
        Ok(())
    }

    /// Take a scan off the list, stopping it if need be.
    pub fn remove(&self, id: ScanId) {
        let mut state = self.lock();
        if let Some(scan) = state.scans.remove(&id) {
            scan.cancel.cancel();
            state.dirty.remove(&id);
            state.removed.push(id);
        }
        drop(state);
        self.core.changed.notify_one();
    }

    pub fn active(&self) -> usize {
        self.lock().scans.values().filter(|s| !s.view.status.is_final()).count()
    }

    pub fn shutdown(&self) {
        for scan in self.lock().scans.values() {
            scan.cancel.cancel();
        }
    }

    pub fn list(&self) -> Vec<ScanView> {
        self.lock().scans.values().map(|s| s.view.clone()).collect()
    }

    pub fn source_url(&self, id: ScanId) -> Result<String> {
        self.lock().scans.get(&id).map(|s| s.view.url.clone()).ok_or(Error::NotFound("This scan"))
    }

    /// The chosen tracks of a scan, ready for the download queue.
    pub fn selection(&self, id: ScanId, chosen: &[usize]) -> Result<(String, Vec<TrackMeta>)> {
        let state = self.lock();
        let scan = state.scans.get(&id).ok_or(Error::NotFound("This scan"))?;
        let chosen: BTreeSet<_> = chosen.iter().copied().collect();
        let tracks = chosen
            .into_iter()
            .filter_map(|i| scan.songs.get(i))
            .map(|song| TrackMeta {
                album: song.album.clone(),
                date: song.year.clone(),
                isrc: song.isrc.clone(),
                ..TrackMeta::new(&song.artist, &song.title)
            })
            .collect();
        Ok((scan.view.title.clone().unwrap_or_else(|| "DJ set".into()), tracks))
    }

    /// Scans that changed since the last call, and the ones that were removed.
    pub fn take_changes(&self) -> Option<(Vec<ScanView>, Vec<ScanId>)> {
        let mut state = self.lock();
        if state.dirty.is_empty() && state.removed.is_empty() {
            return None;
        }
        let dirty = std::mem::take(&mut state.dirty);
        let removed = std::mem::take(&mut state.removed);
        Some((dirty.iter().filter_map(|id| state.scans.get(id)).map(|s| s.view.clone()).collect(), removed))
    }

    fn update(&self, id: ScanId, change: impl FnOnce(&mut Scan)) {
        let mut state = self.lock();
        let Some(scan) = state.scans.get_mut(&id).filter(|s| !s.cancel.is_cancelled()) else { return };
        change(scan);
        state.dirty.insert(id);
        drop(state);
        self.core.changed.notify_one();
    }

    async fn run(&self, id: ScanId, link: &Link, cancel: &CancellationToken) -> Result<Option<String>> {
        let _turn = self.turn.acquire().await.map_err(|_| Error::Cancelled)?;
        let tools = self.core.tools.ready().await;
        let ffmpeg = tools.require(ToolKind::Ffmpeg)?.path.clone();
        self.update(id, |s| s.view.status = ScanStatus::Downloading);

        let work = tempfile::Builder::new()
            .prefix("scan-")
            .tempdir_in(self.core.paths.work_dir())
            .map_err(Error::io("could not create a temporary folder"))?;
        let cookies = self.core.cookie_file(link.platform, work.path()).await?.map(|(_, path)| path);
        let ytdlp = YtDlp::new(tools, self.core.paths.ytdlp_cache());
        let mut attempt = 0;
        let fetched = loop {
            attempt += 1;
            let result = ytdlp
                .download(
                    Download {
                        url: &link.canonical(),
                        format: None,
                        dir: work.path(),
                        cookies: cookies.as_deref(),
                        fragments: self.core.settings.get().fragment_downloads,
                    },
                    cancel,
                    |event| {
                        self.update(id, |s| match event {
                            Event::Info(info) => {
                                s.view.title = info.title.clone();
                                s.view.duration = info.duration;
                            }
                            Event::Progress(p) => {
                                s.view.progress = p.fraction.unwrap_or(0.0) * DOWNLOAD_SHARE * 100.0;
                            }
                        });
                        true
                    },
                )
                .await;
            match result {
                Err(err) if err.is_transient() && attempt < 3 && !matches!(err, Error::RateLimited { .. }) => {
                    tracing::info!("{err}; trying again");
                    tokio::time::sleep(backoff(attempt - 1, Duration::from_secs(10))).await;
                }
                other => break other?.ok_or(Error::Cancelled)?,
            }
        };

        let measured = duration(&ffmpeg, &fetched.path, cancel).await?;
        let total = measured
            .or(fetched.info.duration)
            .filter(|d| *d >= 3.0)
            .ok_or_else(|| Error::invalid("Could not find out how long this set is."))?;
        if total > MAX_HOURS * 3600.0 {
            return Err(Error::invalid("This is longer than 24 hours, which is too much to scan."));
        }
        let mut chunk = 60.0;
        let mut count = 0;
        self.update(id, |s| {
            chunk = f64::from(s.view.chunk_seconds);
            // A few seconds left over at the end belong to the last part.
            count = ((total - LISTEN / 2.0) / chunk).ceil().max(1.0) as usize;
            s.view.status = ScanStatus::Scanning;
            s.view.progress = DOWNLOAD_SHARE * 100.0;
            s.view.duration = Some(total);
            s.view.chunks_total = count;
        });
        let parts = Parts { chunk, count, total };
        let heard = vec![Heard::NotYet; count];
        let audio = &fetched.path;
        Pass { scanner: self, id, ffmpeg: &ffmpeg, audio, parts, cancel, heard, failed: 0, failed_in_a_row: 0 }
            .run()
            .await
    }
}

/// What is known about a part of the set.
#[derive(Debug, Clone, PartialEq)]
enum Heard {
    NotYet,
    Nothing,
    Song(Song),
}

/// One pass through a set, from beginning to end.
struct Pass<'a> {
    scanner: &'a Scanner,
    id: ScanId,
    ffmpeg: &'a Path,
    audio: &'a Path,
    parts: Parts,
    cancel: &'a CancellationToken,
    heard: Vec<Heard>,
    failed: usize,
    failed_in_a_row: usize,
}

impl Pass<'_> {
    /// Every request counts, because Shazam only answers a few per minute. Most tracks
    /// last longer than a part: if the part after the next one is still the same track,
    /// there is no need to ask about the one in between.
    async fn run(mut self) -> Result<Option<String>> {
        let count = self.parts.count;
        let mut stopped = self.listen(0, 0.5).await?;
        let mut at = 0;
        while at + 1 < count && stopped.is_none() {
            if at + 2 < count {
                stopped = self.listen(at + 2, 0.5).await?;
                if self.same(at, at + 2) {
                    self.heard[at + 1] = self.heard[at].clone();
                }
            }
            if self.heard[at + 1] == Heard::NotYet && stopped.is_none() {
                stopped = self.listen(at + 1, 0.5).await?;
            }
            at = (at + 2).min(count - 1);
            self.show(at + 1, 0.0).await;
        }

        // Where nothing was recognised, another spot may do better. A single unclear part
        // between two known tracks is just the DJ mixing them.
        let unclear: Vec<_> = (0..count).filter(|i| self.deserves_second_look(*i)).collect();
        for (n, index) in unclear.iter().enumerate() {
            if stopped.is_some() {
                break;
            }
            // Found out in the meantime.
            if self.heard[*index] == Heard::Nothing {
                stopped = self.listen(*index, 1.0 / 6.0).await?;
            }
            self.show(count, (n + 1) as f64 / unclear.len() as f64).await;
        }

        let missed = self.failed + self.heard.iter().filter(|h| **h == Heard::NotYet).count();
        match stopped {
            Some(err) if self.heard.iter().all(|h| !matches!(h, Heard::Song(_))) => Err(err),
            Some(err) => Ok(Some(format!("{missed} of {count} parts could not be checked ({err})."))),
            None if missed > 0 => Ok(Some(format!("{missed} of {count} parts could not be checked."))),
            None => Ok(None),
        }
    }

    fn same(&self, a: usize, b: usize) -> bool {
        matches!((&self.heard[a], &self.heard[b]), (Heard::Song(a), Heard::Song(b)) if key(a) == key(b))
    }

    fn deserves_second_look(&self, index: usize) -> bool {
        let unclear = |i: usize| self.heard.get(i).is_some_and(|h| *h == Heard::Nothing);
        let length = self.parts.end(index) - self.parts.start(index);
        unclear(index)
            && length >= 2.5 * LISTEN
            && (length >= 90.0 || unclear(index + 1) || index.checked_sub(1).is_some_and(unclear))
    }

    /// Listen to a part around a point between 0 (its start) and 1 (its end). Returns an
    /// error if it makes no sense to go on, and fails if the scan itself cannot continue.
    async fn listen(&mut self, index: usize, point: f64) -> Result<Option<Error>> {
        match self.recognize(index, point).await {
            Ok(song) => {
                self.failed_in_a_row = 0;
                self.heard[index] = song.map_or(Heard::Nothing, Heard::Song);
                Ok(None)
            }
            Err(Error::Cancelled) => Err(Error::Cancelled),
            // Shazam wants us to stop, after minutes of patience.
            Err(err @ Error::RateLimited { .. }) => Ok(Some(err)),
            Err(err) => {
                tracing::warn!("part {} of the set could not be checked: {err}", index + 1);
                self.failed += 1;
                self.failed_in_a_row += 1;
                // Do not ask about this part again, but leave the ones around it alone.
                self.heard[index] = Heard::Nothing;
                Ok((self.failed_in_a_row >= self.parts.count.min(3)).then_some(err))
            }
        }
    }

    async fn recognize(&self, index: usize, point: f64) -> Result<Option<Song>> {
        let (start, end) = (self.parts.start(index), self.parts.end(index));
        let at = (start + (end - start) * point - LISTEN / 2.0).clamp(start, (end - LISTEN).max(start));
        let samples = decode(self.ffmpeg, self.audio, at, LISTEN.min(end - at), self.cancel).await?;
        if samples.len() < 3 * SAMPLE_RATE {
            return Ok(None);
        }
        let print = tokio::task::spawn_blocking(move || Fingerprint::of(&samples))
            .await
            .map_err(|_| Error::invalid("the fingerprint could not be made"))?;
        self.scanner.shazam.recognize(&print).await
    }

    /// Pass on the parts up to `until`. `second_look` goes from 0 to 1 in the last phase.
    async fn show(&self, until: usize, second_look: f64) {
        let count = self.parts.count;
        let known = self.heard.iter().filter(|h| **h != Heard::NotYet).count();
        let unclear = (0..count).filter(|i| self.deserves_second_look(*i)).count();
        // Skipping parts saves about one in five requests.
        let requests = if second_look > 0.0 { unclear } else { (count - known) * 4 / 5 + unclear };
        let left = self.scanner.shazam.time_for(requests).await;
        self.scanner.update(self.id, |scan| {
            scan.songs.clear();
            scan.view.tracks.clear();
            for (index, heard) in self.heard.iter().enumerate().take(until) {
                if let Heard::Song(song) = heard {
                    scan.add(song.clone(), self.parts.start(index), self.parts.end(index), self.parts.chunk);
                }
            }
            scan.view.chunks_done = known;
            scan.view.eta = Some(left.as_secs_f64());
            let main = (1.0 - DOWNLOAD_SHARE - SECOND_LOOK_SHARE) * known as f64 / count as f64;
            scan.view.progress = (DOWNLOAD_SHARE + main + SECOND_LOOK_SHARE * second_look) * 100.0;
        });
    }
}

#[derive(Clone, Copy)]
struct Parts {
    /// Seconds per part.
    chunk: f64,
    count: usize,
    total: f64,
}

impl Parts {
    fn start(self, index: usize) -> f64 {
        index as f64 * self.chunk
    }

    fn end(self, index: usize) -> f64 {
        if index + 1 == self.count { self.total } else { (index + 1) as f64 * self.chunk }
    }
}

/// Songs with the same key are the same song.
fn key(song: &Song) -> String {
    song_key(&track_stem(Some(&song.artist), &song.title))
}

impl Scan {
    /// Add a recognised part. The same song shortly after itself is one and the same,
    /// also when something in between was not recognised or was mixed over it.
    fn add(&mut self, song: Song, start: f64, end: f64, chunk: f64) {
        let new = key(&song);
        let recent = self.songs.iter().zip(&mut self.view.tracks).rev().take(3);
        for (known, track) in recent {
            if key(known) == new && start - track.end <= 2.0 * chunk {
                track.end = end;
                return;
            }
        }
        self.view.tracks.push(ScanTrack {
            artist: song.artist.clone(),
            title: song.title.clone(),
            start,
            end,
            thumbnail: song.cover.as_deref().map(cover::thumbnail),
        });
        self.songs.push(song);
    }
}

/// Safe input options for ffmpeg; see [transcode](crate::transcode).
fn ffmpeg_input(ffmpeg: &Path) -> Cmd {
    Cmd::new(ffmpeg).args(["-nostdin", "-hide_banner"])
}

async fn decode(ffmpeg: &Path, audio: &Path, at: f64, length: f64, cancel: &CancellationToken) -> Result<Vec<i16>> {
    let cmd = ffmpeg_input(ffmpeg)
        .args(["-loglevel", "error"])
        .args(crate::transcode::INPUT_RULES)
        // Before "-i" this jumps straight to the right place instead of decoding up to it.
        .args(["-ss", &format!("{at:.3}"), "-t", &format!("{length:.3}"), "-i"])
        .arg(audio)
        .args(["-map", "0:a:0", "-ac", "1", "-ar", "16000", "-f", "s16le", "pipe:1"]);
    let output = capture(&cmd, cancel, Duration::from_secs(60), 4 << 20).await?;
    if !output.status.success() && output.stdout.is_empty() {
        return Err(Error::Tool { message: "ffmpeg could not read part of the set".into(), log: output.stderr });
    }
    Ok(output.stdout.as_chunks().0.iter().map(|sample| i16::from_le_bytes(*sample)).collect())
}

/// Seconds of audio in a file, as ffmpeg reports it.
async fn duration(ffmpeg: &Path, audio: &Path, cancel: &CancellationToken) -> Result<Option<f64>> {
    // Without an output ffmpeg describes the input and stops with an error code.
    let cmd = ffmpeg_input(ffmpeg).args(crate::transcode::INPUT_RULES).arg("-i").arg(audio);
    let output = capture(&cmd, cancel, Duration::from_secs(60), 1 << 20).await?;
    Ok(parse_duration(&output.stderr))
}

fn parse_duration(report: &str) -> Option<f64> {
    let text = report.split("Duration: ").nth(1)?.split(',').next()?;
    let mut seconds = 0.0;
    for part in text.trim().split(':') {
        seconds = seconds * 60.0 + part.parse::<f64>().ok()?;
    }
    Some(seconds)
}

#[cfg(all(test, unix))]
#[allow(clippy::unwrap_used)]
mod tests {
    use std::os::unix::fs::PermissionsExt;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use serde_json::json;

    use super::*;
    use crate::core::Services;
    use crate::logs::LogBuffer;
    use crate::paths::AppPaths;
    use crate::testing::{Reply, serve};
    use crate::tools::{Tool, Tools, Toolset};
    use crate::vault::in_memory;

    #[test]
    fn durations_are_read() {
        let report = "Input #0, matroska,webm\n  Duration: 01:02:03.50, start: -0.007000, bitrate: 52 kb/s\n";
        assert_eq!(parse_duration(report), Some(3723.5));
        assert_eq!(parse_duration("  Duration: N/A, bitrate: N/A"), None);
        assert_eq!(parse_duration("nothing"), None);
    }

    fn song(title: &str) -> Song {
        Song { artist: "Artist".into(), title: title.into(), ..Song::default() }
    }

    #[test]
    fn neighbouring_results_are_one_track() {
        let view = ScanView {
            id: 1,
            url: String::new(),
            platform: Platform::Youtube,
            status: ScanStatus::Scanning,
            progress: 0.0,
            title: None,
            duration: None,
            chunk_seconds: 60,
            chunks_total: 0,
            chunks_done: 0,
            eta: None,
            tracks: vec![],
            note: None,
            error: None,
            error_log: None,
            created_at: 0,
            finished_at: None,
        };
        let mut scan = Scan { view, songs: vec![], cancel: CancellationToken::new() };
        // Something unrecognised at 2, and A mixed into B at 4; C comes back much later.
        for (part, title) in [(0, "C"), (1, "A"), (3, "a!"), (4, "B"), (5, "A"), (6, "B"), (20, "C")] {
            scan.add(song(title), f64::from(part) * 60.0, f64::from(part + 1) * 60.0, 60.0);
        }
        let found: Vec<_> = scan.view.tracks.iter().map(|t| (t.title.as_str(), t.start, t.end)).collect();
        assert_eq!(found, [("C", 0.0, 60.0), ("A", 60.0, 360.0), ("B", 240.0, 420.0), ("C", 1200.0, 1260.0)]);
    }

    /// yt-dlp delivers "audio"; ffmpeg says how long it is and plays the test signal,
    /// except at the given places, where there is silence.
    async fn scanner(recognise: bool, silent: &[&str]) -> (Arc<Scanner>, Arc<AtomicUsize>, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let sound: Vec<u8> =
            crate::shazam::fingerprint::tests::signal(12).iter().flat_map(|s| s.to_le_bytes()).collect();
        std::fs::write(dir.path().join("sound"), sound).unwrap();
        let script = |name: &str, body: &str| {
            let path = dir.path().join(name);
            std::fs::write(&path, body.replace("$DIR", dir.path().to_str().unwrap())).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
            path
        };
        let tool =
            |kind, path| Some(Tool { kind, program: "x".into(), path, version: "2099.01.01".into(), managed: false });
        let set = Toolset {
            ytdlp: tool(
                ToolKind::Ytdlp,
                script(
                    "yt-dlp",
                    "#!/bin/sh\nwhile [ $# -gt 0 ]; do [ \"$1\" = --output ] && out=$(dirname \"$2\"); shift; done\n\
                     echo 'CRATE_INFO {\"title\":\"Live set\",\"duration\":100}'\necho x > \"$out/audio.webm\"\n",
                ),
            ),
            ffmpeg: tool(
                ToolKind::Ffmpeg,
                script(
                    "ffmpeg",
                    &format!(
                        "#!/bin/sh\ncase \"$*\" in\n{}*-ss*) cat \"$DIR/sound\";;\n\
                         *) echo '  Duration: 00:04:00.00, start' >&2; exit 1;;\nesac\n",
                        silent
                            .iter()
                            .map(|at| format!("*'-ss {at}'*) head -c 384000 /dev/zero;;\n"))
                            .collect::<String>()
                    ),
                ),
            ),
            js: None,
        };
        let calls = Arc::new(AtomicUsize::new(0));
        let count = calls.clone();
        let base = serve(move |_| {
            count.fetch_add(1, Ordering::SeqCst);
            if recognise {
                Reply::json(&json!({"track": {"title": "Song", "subtitle": "Artist"}}).to_string())
            } else {
                Reply::status(403)
            }
        })
        .await;
        let (http, vault) = (reqwest::Client::new(), in_memory(dir.path()));
        let services = Services::new(&http, &vault);
        let (core, _) = Core::assemble(
            AppPaths::at(&dir.path().join("app")).unwrap(),
            LogBuffer::default(),
            vault,
            http.clone(),
            Tools::fixed(dir.path().to_owned(), set),
            services,
        );
        (Scanner::with(core, Shazam::at(http, &base)), calls, dir)
    }

    async fn finish(scanner: &Scanner, id: ScanId) -> ScanView {
        for _ in 0..1000 {
            let view = scanner.list().into_iter().find(|s| s.id == id).unwrap();
            if view.status.is_final() {
                return view;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("the scan does not finish");
    }

    #[tokio::test]
    async fn a_set_from_link_to_track_list() {
        let (scanner, calls, _dir) = scanner(true, &[]).await;
        assert!(scanner.start("https://open.spotify.com/track/4uLU6hMCjMI75M1A2tKUQC", 60).is_err());
        let id = scanner.start("https://www.youtube.com/watch?v=dQw4w9WgXcQ", 60).unwrap();
        let view = finish(&scanner, id).await;
        assert_eq!((view.status, view.progress, view.chunks_done), (ScanStatus::Completed, 100.0, 4), "{view:?}");
        assert_eq!((view.title.as_deref(), view.duration, view.eta), (Some("Live set"), Some(240.0), None));
        assert_eq!(view.tracks.len(), 1);
        assert_eq!((view.tracks[0].start, view.tracks[0].end), (0.0, 240.0));
        // Parts 1 and 3 are the same track, so nobody asked about part 2.
        assert_eq!(calls.load(Ordering::SeqCst), 3);
        let (title, tracks) = scanner.selection(id, &[0, 0, 7]).unwrap();
        assert_eq!((title.as_str(), tracks.len(), tracks[0].title.as_str()), ("Live set", 1, "Song"));
        scanner.take_changes();
        scanner.remove(id);
        assert_eq!(scanner.take_changes().unwrap().1, [id]);
    }

    #[tokio::test]
    async fn unclear_parts_get_a_second_look() {
        // Silence in the middle of parts 2 and 3, so both are tried at another spot.
        let (scanner, calls, _dir) = scanner(true, &["84.000", "144.000"]).await;
        let id = scanner.start("https://www.youtube.com/watch?v=dQw4w9WgXcQ", 60).unwrap();
        let view = finish(&scanner, id).await;
        assert_eq!((view.tracks.len(), view.chunks_done, view.note), (1, 4, None));
        assert_eq!(calls.load(Ordering::SeqCst), 4);

        // One silent part between two known tracks is left alone.
        let (scanner, calls, _dir) = self::scanner(true, &["84.000", "24.000"]).await;
        let id = scanner.start("https://www.youtube.com/watch?v=dQw4w9WgXcQ", 60).unwrap();
        finish(&scanner, id).await;
        assert_eq!(calls.load(Ordering::SeqCst), 4);
        let (scanner, calls, _dir) = self::scanner(true, &["144.000", "204.000", "124.000", "184.000"]).await;
        let id = scanner.start("https://www.youtube.com/watch?v=dQw4w9WgXcQ", 60).unwrap();
        let view = finish(&scanner, id).await;
        assert_eq!((view.tracks.len(), view.tracks[0].end), (1, 120.0));
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn a_scan_without_any_answers_fails() {
        let (scanner, _, _dir) = scanner(false, &[]).await;
        let id = scanner.start("https://www.youtube.com/watch?v=dQw4w9WgXcQ", 15).unwrap();
        let view = finish(&scanner, id).await;
        assert_eq!(view.status, ScanStatus::Failed);
        assert!(view.error.unwrap().contains("Shazam"));
        assert!(view.chunks_done < 16, "gave up early");
        let id = scanner.start("https://www.youtube.com/watch?v=dQw4w9WgXcQ", 15).unwrap();
        scanner.cancel(id).unwrap();
        assert_eq!(finish(&scanner, id).await.status, ScanStatus::Cancelled);
    }
}
