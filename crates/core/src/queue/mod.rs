//! The download queue.
//!
//! The unit of work is a track, not a job: a playlist of 200 songs runs as many
//! downloads side by side as the settings allow. Jobs in the same lane take turns, so a
//! single song added behind a long playlist does not have to wait for it.
//!
//! A track moves through: known already? → find the audio → download → convert and tag
//! → move into the library. The download slot is given up as soon as the network part
//! is done, so converting never holds up the next download.
//!
//! What is there already is settled while a list is still being read, so adding a list again
//! only brings in what is new.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;
use zeroize::Zeroizing;

use crate::analysis::{self, Hints};
use crate::core::Core;
use crate::cover;
use crate::error::{Error, Result, about};
use crate::fsx::{check_download_dir, move_into_library};
use crate::history::{self, Record};
use crate::innertube;
use crate::key::Key;
use crate::matcher::{self, Finder, Match};
use crate::model::{Audio, Format, Found, Quality, Status, TrackMeta};
use crate::naming::{folder_name, song_key, track_stem};
use crate::platform::{Link, Platform, Shape};
use crate::playlist_file;
use crate::settings::Settings;
use crate::source::AudioSource;
use crate::tags;
use crate::tools::{ToolKind, Toolset};
use crate::transcode::Transcode;
use crate::util::{jitter, now_ms};
use crate::ytdlp::{Download, Event, Fetched, Info, Item, YtDlp};
use crate::ytmusic;

#[cfg(all(test, unix))]
mod tests;

pub type JobId = u32;

const MAX_ATTEMPTS: u8 = 3;
/// Stop trying after a service has turned us away this many times in a row.
const MAX_STRIKES: u32 = 4;
/// Share of the progress bar that belongs to the download; converting is the rest.
const DOWNLOAD_SHARE: f64 = 0.9;

/// Tracks that share a limit on parallel downloads.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
enum Lane {
    /// YouTube, and every site that is not SoundCloud.
    Youtube,
    Soundcloud,
}

impl Lane {
    const ALL: [Self; 2] = [Self::Youtube, Self::Soundcloud];

    fn of(site: Platform) -> Self {
        if site == Platform::Soundcloud { Self::Soundcloud } else { Self::Youtube }
    }

    fn limit(self, s: &Settings) -> usize {
        match self {
            Self::Youtube => s.yt_concurrent,
            Self::Soundcloud => s.soundcloud_concurrent,
        }
    }
}

#[derive(Default)]
struct LaneState {
    running: usize,
    /// Job that was served last; the next one gets the next turn.
    last_job: JobId,
    paused_until: Option<Instant>,
    /// Refusals in a row without a success in between.
    strikes: u32,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct Options {
    #[serde(rename = "fmt")]
    pub format: Format,
    pub bitrate: Option<u32>,
    pub subfolder: Option<String>,
    /// Where to get the audio of music that is only known by name; the setting decides
    /// if this is not given.
    pub source: Option<AudioSource>,
}

impl Options {
    fn bitrate(&self) -> u32 {
        self.bitrate.unwrap_or(320).clamp(32, 1411)
    }

    fn folder(&self) -> Result<Option<String>> {
        let Some(name) = self.subfolder.as_deref().map(str::trim).filter(|n| !n.is_empty()) else { return Ok(None) };
        if name.chars().count() > 200 {
            return Err(Error::invalid("The subfolder name is too long."));
        }
        Ok(Some(folder_name(name)))
    }
}

#[derive(Default)]
struct Failure {
    message: String,
    log: Option<String>,
    /// It was not where we looked, but it may be somewhere else.
    no_match: bool,
}

impl From<&Error> for Failure {
    fn from(err: &Error) -> Self {
        Self { message: err.to_string(), log: err.log().map(str::to_owned), no_match: matches!(err, Error::NoMatch(_)) }
    }
}

impl From<String> for Failure {
    fn from(message: String) -> Self {
        Self { message, ..Self::default() }
    }
}

struct Track {
    meta: Option<TrackMeta>,
    audio: Audio,
    status: Status,
    progress: f64,
    speed: Option<f64>,
    eta: Option<f64>,
    file: Option<PathBuf>,
    /// It was downloaded before, but its file is not where it was.
    gone: bool,
    failure: Option<Failure>,
    matched: Option<Match>,
    quality: Option<Quality>,
    attempts: u8,
    not_before: Option<Instant>,
}

impl Track {
    fn new(audio: Audio, meta: Option<TrackMeta>) -> Self {
        Self {
            meta,
            audio,
            status: Status::Queued,
            progress: 0.0,
            speed: None,
            eta: None,
            file: None,
            gone: false,
            failure: None,
            matched: None,
            quality: None,
            attempts: 0,
            not_before: None,
        }
    }

    fn reset(&mut self) {
        *self = Self::new(self.audio.clone(), self.meta.take());
    }

    /// Everything it can be recognised by.
    fn keys(&self) -> Vec<String> {
        let page = match &self.audio {
            Audio::Page(url) => Some(url.as_str()),
            Audio::Match => None,
        };
        history::keys(self.meta.as_ref(), page)
    }

    /// There is no need to download it.
    fn skip(&mut self, file: Option<PathBuf>) {
        self.status = Status::Skipped;
        self.progress = 1.0;
        self.gone = file.is_none();
        self.file = file;
    }
}

struct Job {
    id: JobId,
    /// `None` for a selection of recognised tracks, which has no page of its own.
    link: Option<Link>,
    platform: Platform,
    title: Option<String>,
    owner: Option<String>,
    cover: Option<String>,
    is_list: bool,
    total: Option<usize>,
    note: Option<String>,
    format: Format,
    bitrate: u32,
    subfolder: Option<String>,
    /// Where to get the audio of tracks that are only known by name.
    source: AudioSource,
    /// Folder named after the playlist, for sites where the list itself is the source.
    folder: Option<String>,
    tracks: Vec<Track>,
    /// Get everything that is not in the folder, also what was downloaded before.
    again: bool,
    /// The list for DJ software.
    playlist_file: Option<PathBuf>,
    /// Still finding out what is behind the link.
    looking_up: bool,
    failure: Option<Failure>,
    signed_in: bool,
    created_at: i64,
    started: Option<Instant>,
    finished_at: Option<i64>,
    cancel: CancellationToken,
    /// Goes up on every retry, so stragglers from an earlier run are ignored.
    run: u32,
    /// Every track before this index has been started.
    next: usize,
}

impl Job {
    fn is_finished(&self) -> bool {
        !self.looking_up && self.tracks.iter().all(|t| t.status.is_final())
    }

    fn status(&self) -> Status {
        if self.looking_up && self.tracks.is_empty() {
            return Status::Fetching;
        }
        if self.failure.is_some() {
            return Status::Failed;
        }
        let has = |s: Status| self.tracks.iter().any(|t| t.status == s);
        if self.is_finished() {
            return if has(Status::Cancelled) || self.cancel.is_cancelled() {
                Status::Cancelled
            } else if has(Status::Completed) {
                Status::Completed
            } else if has(Status::Failed) || self.tracks.is_empty() {
                Status::Failed
            } else {
                Status::Skipped
            };
        }
        for status in [Status::Downloading, Status::Converting, Status::Fetching] {
            if has(status) {
                return status;
            }
        }
        // Between two tracks of a list that is under way.
        if self.tracks.iter().any(|t| t.status.is_final()) { Status::Downloading } else { Status::Queued }
    }

    fn lane(&self, track: &Track) -> Lane {
        Lane::of(match track.audio {
            Audio::Page(_) => self.platform,
            Audio::Match => self.source.platform(),
        })
    }

    fn dir(&self, root: &Path) -> PathBuf {
        let mut dir = root.to_owned();
        dir.extend(self.subfolder.iter().chain(&self.folder));
        dir
    }
}

/// What the UI shows on a queue card.
#[derive(Debug, Clone, Serialize)]
pub struct JobView {
    pub id: JobId,
    pub platform: Platform,
    pub status: Status,
    pub title: Option<String>,
    pub owner: Option<String>,
    pub thumbnail: Option<String>,
    pub is_list: bool,
    pub fmt: Format,
    pub bitrate: u32,
    /// Where the audio comes from, for tracks that are only known by name.
    pub source: Option<AudioSource>,
    /// 0–100.
    pub progress: f64,
    pub speed: Option<f64>,
    pub eta: Option<f64>,
    pub total: usize,
    pub done: usize,
    pub skipped: usize,
    /// How many of those were downloaded before, but are not in the folder any more.
    pub gone: usize,
    pub failed: usize,
    pub looking_up: bool,
    /// Titles being worked on right now.
    pub active: Vec<String>,
    pub quality: Option<Quality>,
    /// The least and the most of what the tracks of a list came in with.
    pub kbps: Option<(u32, u32)>,
    pub bpm: Option<f64>,
    pub key: Option<Key>,
    pub signed_in: bool,
    pub uncertain: usize,
    /// Tracks that may well be found at another source.
    pub elsewhere: usize,
    pub note: Option<String>,
    pub error: Option<String>,
    pub error_log: Option<String>,
    /// Subfolder of the download folder, if there is one.
    pub folder: Option<String>,
    /// The name of the list for DJ software, once it is there.
    pub playlist_file: Option<String>,
    pub created_at: i64,
    pub finished_at: Option<i64>,
    pub can_open_source: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct TrackView {
    pub index: usize,
    pub title: Option<String>,
    pub artist: Option<String>,
    pub status: Status,
    pub progress: f64,
    pub error: Option<String>,
    pub error_log: Option<String>,
    pub file: Option<String>,
    pub gone: bool,
    /// What the audio was matched to, for tracks that are only known by name.
    pub matched: Option<String>,
    pub uncertain: bool,
    pub quality: Option<Quality>,
    pub bpm: Option<f64>,
    pub key: Option<Key>,
}

#[derive(Debug, Default)]
pub struct Changes {
    pub jobs: Vec<JobView>,
    pub removed: Vec<JobId>,
    pub tracks: Vec<(JobId, Vec<TrackView>)>,
}

#[derive(Default)]
struct State {
    jobs: BTreeMap<JobId, Job>,
    last_id: JobId,
    lanes: HashMap<Lane, LaneState>,
    /// Songs being downloaded right now, so doubles in a list are not fetched twice.
    claimed: HashSet<String>,
    timer: Option<Instant>,
    closing: bool,
    dirty_jobs: BTreeSet<JobId>,
    dirty_tracks: BTreeMap<JobId, BTreeSet<usize>>,
    removed: Vec<JobId>,
    /// Jobs whose track list is open in the UI.
    watched: HashSet<JobId>,
}

pub struct Queue {
    core: Arc<Core>,
    state: Mutex<State>,
    converting: Semaphore,
    lookups: Semaphore,
    /// The download folder and when it was last found to be usable.
    folder_ok: tokio::sync::Mutex<Option<(PathBuf, Instant)>>,
    /// First pause after being rate limited; repeated refusals make it longer.
    pause: Duration,
    this: Weak<Queue>,
}

/// A download slot in a lane. Dropping it lets the next track start.
struct Slot {
    queue: Arc<Queue>,
    lane: Lane,
}

impl Drop for Slot {
    fn drop(&mut self) {
        {
            let mut state = self.queue.lock();
            let lane = state.lanes.entry(self.lane).or_default();
            lane.running = lane.running.saturating_sub(1);
        }
        self.queue.pump();
    }
}

impl Slot {
    /// Keep the slot busy for the pause the user configured, then release it.
    fn release_after(self, pause: Duration) {
        if !pause.is_zero() {
            tokio::spawn(async move {
                tokio::time::sleep(pause).await;
                drop(self);
            });
        }
    }
}

/// Marks a song as being downloaded.
struct Claim {
    queue: Arc<Queue>,
    key: String,
}

impl Drop for Claim {
    fn drop(&mut self) {
        self.queue.lock().claimed.remove(&self.key);
    }
}

enum Outcome {
    Saved {
        path: PathBuf,
        quality: Quality,
    },
    /// Already in the library.
    Exists(PathBuf),
    /// Downloaded before. The user has done something with the file since.
    Gone,
    /// The same song is being downloaded by another track; look again in a moment.
    Busy,
}

/// Identifies one track within one run of a job.
#[derive(Clone, Copy)]
struct Ticket {
    job: JobId,
    run: u32,
    index: usize,
}

impl Queue {
    pub fn new(core: Arc<Core>) -> Arc<Self> {
        Self::with_pause(core, Duration::from_secs(30))
    }

    fn with_pause(core: Arc<Core>, pause: Duration) -> Arc<Self> {
        let cores = std::thread::available_parallelism().map_or(4, std::num::NonZero::get);
        Arc::new_cyclic(|this| Self {
            core,
            state: Mutex::default(),
            // ffmpeg uses about one core per track; leave room for everything else.
            converting: Semaphore::new((cores / 2).max(2)),
            lookups: Semaphore::new(4),
            folder_ok: tokio::sync::Mutex::default(),
            pause,
            this: this.clone(),
        })
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn arc(&self) -> Option<Arc<Self>> {
        self.this.upgrade()
    }

    // ---- What the UI can ask for ----------------------------------------------------

    /// Is this something to download?
    pub fn check(&self, url: &str) -> Result<Link> {
        let link = Link::parse(url)?;
        match link.platform {
            Platform::Spotify => drop(crate::spotify::parse_link(&link.url)?),
            Platform::Deezer => drop(crate::deezer::parse_link(&link.url)?),
            Platform::Tidal => {
                crate::tidal::parse_link(&link.url)?;
                if !self.core.tidal.account.is_linked() {
                    return Err(Error::invalid("Link your TIDAL account first, under Accounts → TIDAL."));
                }
            }
            _ => {}
        }
        Ok(link)
    }

    pub fn add_link(&self, url: &str, options: &Options) -> Result<JobId> {
        let link = self.check(url)?;
        let platform = link.platform;
        let id = self.insert(Some(link), platform, options)?;
        self.begin(id);
        Ok(id)
    }

    /// Start working on a new or restarted job.
    fn begin(&self, id: JobId) {
        {
            let mut state = self.lock();
            let Some(job) = state.jobs.get_mut(&id) else { return };
            let single = job.link.as_ref().filter(|l| !l.platform.is_matched() && l.shape() == Shape::Single);
            let Some(page) = single.map(Link::canonical) else {
                drop(state);
                return self.look_up(id);
            };
            // One track, so there is nothing to look up first.
            job.tracks = vec![Track::new(Audio::Page(page), None)];
            job.looking_up = false;
        }
        self.pump();
    }

    /// Queue tracks that are known by name, such as the ones recognised in a DJ set.
    pub fn add_tracks(&self, title: &str, tracks: Vec<TrackMeta>, options: &Options) -> Result<JobId> {
        if tracks.is_empty() {
            return Err(Error::invalid("Select at least one track."));
        }
        let id = self.insert(None, self.source(options).platform(), options)?;
        {
            let mut state = self.lock();
            if let Some(job) = state.jobs.get_mut(&id) {
                job.title = Some(title.to_owned());
                job.is_list = true;
                job.looking_up = false;
                // These were picked by hand.
                job.again = true;
                job.tracks = tracks.into_iter().map(|t| Track::new(Audio::Match, Some(t))).collect();
            }
        }
        self.touch(id);
        self.pump();
        Ok(id)
    }

    fn source(&self, options: &Options) -> AudioSource {
        match options.source.unwrap_or(self.core.settings.get().audio_source) {
            // Asking is up to the UI; without an answer, the best match will do.
            AudioSource::Ask => AudioSource::Auto,
            source => source,
        }
    }

    fn insert(&self, link: Option<Link>, platform: Platform, options: &Options) -> Result<JobId> {
        let subfolder = options.folder()?;
        let source = self.source(options);
        let mut state = self.lock();
        if state.closing {
            return Err(Error::invalid("Crate is closing."));
        }
        state.last_id += 1;
        let id = state.last_id;
        state.jobs.insert(
            id,
            Job {
                id,
                link,
                platform,
                title: None,
                owner: None,
                cover: None,
                is_list: false,
                total: None,
                note: None,
                format: options.format,
                bitrate: options.bitrate(),
                subfolder,
                source,
                folder: None,
                tracks: Vec::new(),
                again: false,
                playlist_file: None,
                looking_up: true,
                failure: None,
                signed_in: false,
                created_at: now_ms(),
                started: None,
                finished_at: None,
                cancel: CancellationToken::new(),
                run: 1,
                next: 0,
            },
        );
        drop(state);
        self.touch(id);
        Ok(id)
    }

    pub fn cancel(&self, id: JobId) -> Result<()> {
        {
            let mut state = self.lock();
            let job = state.jobs.get_mut(&id).ok_or(Error::NotFound("This download"))?;
            job.cancel.cancel();
            job.looking_up = false;
            let mut changed = Vec::new();
            for (index, track) in job.tracks.iter_mut().enumerate().filter(|(_, t)| !t.status.is_final()) {
                track.status = Status::Cancelled;
                (track.speed, track.eta) = (None, None);
                changed.push(index);
            }
            job.finished_at.get_or_insert_with(now_ms);
            state.dirty_tracks.entry(id).or_default().extend(changed);
        }
        self.touch(id);
        Ok(())
    }

    /// Try again, possibly at another source. Tracks that succeeded are left alone.
    pub fn retry(&self, id: JobId, source: Option<AudioSource>) -> Result<()> {
        self.restart(id, |job| {
            // A failure of the job as a whole means the list may be incomplete.
            let start_over = job.failure.is_some() || job.tracks.is_empty();
            job.source = source.unwrap_or(job.source);
            for track in job.tracks.iter_mut().filter(|t| matches!(t.status, Status::Failed | Status::Cancelled)) {
                // A page without the whole track: look for it by name instead.
                if source.is_some() && track.meta.is_some() && track.failure.as_ref().is_some_and(|f| f.no_match) {
                    track.audio = Audio::Match;
                }
                track.reset();
            }
            start_over
        })
    }

    /// Get what was downloaded before too, if it is not in the folder any more.
    pub fn download_again(&self, id: JobId) -> Result<()> {
        self.restart(id, |job| {
            job.again = true;
            job.tracks.iter_mut().filter(|t| t.gone).for_each(Track::reset);
            false
        })
    }

    /// Read the list once more and get what was added to it since.
    pub fn look_for_new(&self, id: JobId) -> Result<()> {
        self.restart(id, |_| true)
    }

    /// Start a finished job once more. `prepare` says whether to read the list again.
    fn restart(&self, id: JobId, prepare: impl FnOnce(&mut Job) -> bool) -> Result<()> {
        let look_up = {
            let mut state = self.lock();
            let job = state.jobs.get_mut(&id).ok_or(Error::NotFound("This download"))?;
            if !job.is_finished() {
                return Err(Error::invalid("This download is still running."));
            }
            job.run += 1;
            job.cancel = CancellationToken::new();
            job.finished_at = None;
            job.started = None;
            job.next = 0;
            let look_up = prepare(job) && job.link.is_some();
            job.failure = None;
            if look_up {
                job.tracks.clear();
                job.looking_up = true;
            }
            // The user asked for it: do not make them wait out an old pause.
            for lane in state.lanes.values_mut() {
                lane.paused_until = None;
                lane.strikes = 0;
            }
            look_up
        };
        self.touch_all(id);
        if look_up {
            self.begin(id)
        } else {
            self.pump()
        }
        Ok(())
    }

    pub fn clear_finished(&self) {
        let mut state = self.lock();
        let gone: Vec<_> = state.jobs.values().filter(|j| j.is_finished()).map(|j| j.id).collect();
        for id in &gone {
            state.jobs.remove(id);
            state.dirty_jobs.remove(id);
            state.dirty_tracks.remove(id);
            state.watched.remove(id);
        }
        state.removed.extend(gone);
        drop(state);
        self.core.changed.notify_one();
    }

    pub fn active_jobs(&self) -> usize {
        self.lock().jobs.values().filter(|j| !j.is_finished()).count()
    }

    pub fn list(&self) -> Vec<JobView> {
        let state = self.lock();
        state.jobs.values().map(|j| view(j, &state)).collect()
    }

    /// The tracks of a job, and from now on their changes too.
    pub fn watch(&self, id: JobId) -> Result<Vec<TrackView>> {
        let root = PathBuf::from(&self.core.settings.get().download_dir);
        let mut state = self.lock();
        let job = state.jobs.get(&id).ok_or(Error::NotFound("This download"))?;
        let tracks = job.tracks.iter().enumerate().map(|(i, t)| track_view(i, t, &root)).collect();
        state.watched.insert(id);
        state.dirty_tracks.remove(&id);
        Ok(tracks)
    }

    pub fn unwatch(&self, id: JobId) {
        let mut state = self.lock();
        state.watched.remove(&id);
        state.dirty_tracks.remove(&id);
    }

    /// Page of the source, to open in the browser.
    pub fn source_url(&self, id: JobId) -> Result<String> {
        let state = self.lock();
        let job = state.jobs.get(&id).ok_or(Error::NotFound("This download"))?;
        let url = job.link.as_ref().map(|l| match l.url.strip_prefix("spotify:") {
            Some(uri) => format!("https://open.spotify.com/{}", uri.replace(':', "/")),
            None => l.url.clone(),
        });
        url.ok_or(Error::NotFound("A web page for this download"))
    }

    /// The list for DJ software.
    pub fn playlist_file(&self, id: JobId) -> Result<PathBuf> {
        let file = self.lock().jobs.get(&id).and_then(|job| job.playlist_file.clone());
        file.ok_or(Error::NotFound("A playlist file for this download"))
    }

    /// Where to find the result: the file of a track, or the folder of a list.
    pub fn location(&self, id: JobId, track: Option<usize>) -> Result<PathBuf> {
        let state = self.lock();
        let job = state.jobs.get(&id).ok_or(Error::NotFound("This download"))?;
        if let Some(index) = track {
            return job.tracks.get(index).and_then(|t| t.file.clone()).ok_or(Error::NotFound("This file"));
        }
        let mut saved = job.tracks.iter().rev().filter_map(|t| t.file.as_deref());
        Ok(match saved.next() {
            Some(file) if !job.is_list => file.to_owned(),
            Some(file) => file.parent().unwrap_or(file).to_owned(),
            None => PathBuf::from(&self.core.settings.get().download_dir),
        })
    }

    /// Stop everything, for when the app closes.
    pub fn shutdown(&self) {
        let ids: Vec<_> = {
            let mut state = self.lock();
            state.closing = true;
            state.jobs.values().filter(|j| !j.is_finished()).map(|j| j.id).collect()
        };
        for id in ids {
            let _ = self.cancel(id);
        }
    }

    /// Everything that changed since the last call.
    pub fn take_changes(&self) -> Option<Changes> {
        let root = PathBuf::from(&self.core.settings.get().download_dir);
        let mut state = self.lock();
        if state.dirty_jobs.is_empty() && state.removed.is_empty() && state.dirty_tracks.is_empty() {
            return None;
        }
        let ids = std::mem::take(&mut state.dirty_jobs);
        let tracks = std::mem::take(&mut state.dirty_tracks);
        let removed = std::mem::take(&mut state.removed);
        let jobs = ids.iter().filter_map(|id| state.jobs.get(id)).map(|j| view(j, &state)).collect();
        let tracks = tracks
            .into_iter()
            .filter(|(id, _)| state.watched.contains(id))
            .filter_map(|(id, changed)| {
                let job = state.jobs.get(&id)?;
                let changed = changed.into_iter().filter_map(|i| Some(track_view(i, job.tracks.get(i)?, &root)));
                Some((id, changed.collect()))
            })
            .collect();
        Some(Changes { jobs, removed, tracks })
    }

    // ---- Bookkeeping ----------------------------------------------------------------

    fn touch(&self, id: JobId) {
        self.lock().dirty_jobs.insert(id);
        self.core.changed.notify_one();
    }

    fn touch_all(&self, id: JobId) {
        let mut state = self.lock();
        let count = state.jobs.get(&id).map_or(0, |j| j.tracks.len());
        state.dirty_tracks.entry(id).or_default().extend(0..count);
        drop(state);
        self.touch(id);
    }

    /// Change a job, unless it has moved on to another run in the meantime.
    fn with_job<T>(&self, id: JobId, run: u32, change: impl FnOnce(&mut Job) -> T) -> Option<T> {
        let mut state = self.lock();
        let job = state.jobs.get_mut(&id).filter(|j| j.run == run && !j.cancel.is_cancelled())?;
        let result = change(job);
        state.dirty_jobs.insert(id);
        drop(state);
        self.core.changed.notify_one();
        Some(result)
    }

    fn with_track<T>(&self, t: Ticket, change: impl FnOnce(&mut Track) -> T) -> Option<T> {
        let mut state = self.lock();
        let job = state.jobs.get_mut(&t.job).filter(|j| j.run == t.run && !j.cancel.is_cancelled())?;
        let result = change(job.tracks.get_mut(t.index)?);
        state.dirty_jobs.insert(t.job);
        if state.watched.contains(&t.job) {
            state.dirty_tracks.entry(t.job).or_default().insert(t.index);
        }
        drop(state);
        self.core.changed.notify_one();
        Some(result)
    }

    // ---- Looking up what is behind a link -------------------------------------------

    fn look_up(&self, id: JobId) {
        let Some(this) = self.arc() else { return };
        let Some((link, run, cancel)) =
            self.lock().jobs.get(&id).and_then(|j| Some((j.link.clone()?, j.run, j.cancel.clone())))
        else {
            return;
        };
        tokio::spawn(async move {
            let result = tokio::select! {
                () = cancel.cancelled() => return,
                result = this.find_tracks(id, run, &link, &cancel) => result,
            };
            this.with_job(id, run, |job| {
                job.looking_up = false;
                if let Err(err) = &result {
                    tracing::warn!("{}: {err}", link.platform.name());
                    job.failure = Some(err.into());
                } else if job.tracks.is_empty() {
                    job.failure = Some("There is nothing to download here.".to_owned().into());
                }
            });
            this.settle(id, run);
            this.pump();
        });
    }

    async fn find_tracks(&self, id: JobId, run: u32, link: &Link, cancel: &CancellationToken) -> Result<()> {
        let _permit = self.lookups.acquire().await.map_err(|_| Error::Cancelled)?;
        let root = PathBuf::from(&self.core.settings.get().download_dir);
        self.check_folder(&root).await?;
        let tools = self.core.tools.ready().await;
        tools.require(ToolKind::Ytdlp)?;
        tools.require(ToolKind::Ffmpeg)?;
        self.core.library.refresh(&root).await;

        let mut checks = tokio::task::JoinSet::new();
        let mut add = |tracks| {
            let added = self.with_job(id, run, |job| {
                let first = job.tracks.len();
                job.tracks.extend(tracks);
                first..job.tracks.len()
            });
            if let (Some(this), Some(added)) = (self.arc(), added) {
                let root = root.clone();
                checks.spawn_blocking(move || {
                    this.skip_known(id, run, added, &root);
                    this.pump();
                });
            }
        };
        let result = self.read_list(id, run, link, cancel, tools, &mut add).await;
        while checks.join_next().await.is_some() {}
        result
    }

    async fn read_list(
        &self,
        id: JobId,
        run: u32,
        link: &Link,
        cancel: &CancellationToken,
        tools: Arc<Toolset>,
        add: &mut (dyn FnMut(Vec<Track>) + Send),
    ) -> Result<()> {
        if link.platform == Platform::YoutubeMusic
            && let Some(playlist) = ytmusic::playlist_id(&link.url)
        {
            // YouTube Music itself tells more about its songs than yt-dlp passes on, in less
            // time.
            let jar = self.core.jar(link.platform).await?;
            let mut count = 0usize;
            let mut announced = 0;
            let mut on_found = |found| match found {
                Found::Listing(listing) => {
                    announced = listing.total.unwrap_or(0);
                    self.with_job(id, run, |job| {
                        job.signed_in = jar.is_some();
                        job.is_list = true;
                        job.folder = listing.title.as_deref().map(folder_name);
                        job.title = listing.title;
                        job.total = listing.total;
                    });
                }
                Found::Tracks(tracks) => {
                    count += tracks.len();
                    let page = |t: &TrackMeta| t.link.clone().map_or(Audio::Match, Audio::Page);
                    add(tracks.into_iter().map(|t| Track::new(page(&t), Some(t))).collect());
                }
            };
            match self.core.tube.playlist(&playlist, jar.as_ref(), &mut on_found).await {
                Err(err) if count == 0 => tracing::info!("{err}; leaving this playlist to yt-dlp"),
                result => {
                    self.with_job(id, run, |job| left_out(job, count, announced.saturating_sub(count)));
                    return result;
                }
            }
        }
        match link.platform {
            Platform::Spotify | Platform::Tidal | Platform::Deezer => {
                let mut on_found = |found| match found {
                    Found::Listing(listing) => {
                        self.with_job(id, run, |job| {
                            job.title = listing.title;
                            job.owner = listing.owner;
                            job.cover = listing.cover;
                            job.total = listing.total;
                            job.is_list = listing.is_list;
                            job.note = listing.note;
                        });
                    }
                    Found::Tracks(tracks) => {
                        add(tracks.into_iter().map(|t| Track::new(Audio::Match, Some(t))).collect());
                    }
                };
                self.core.resolve(link.platform, &link.url, &mut on_found).await
            }
            platform => {
                let work = tempfile::tempdir_in(self.core.paths.work_dir()).map_err(Error::io("no room to work in"))?;
                let cookies = self.core.cookie_file(platform, work.path()).await?;
                let ytdlp = YtDlp::new(tools, self.core.paths.ytdlp_cache());
                let mut gone = 0usize;
                let mut count = 0usize;
                ytdlp
                    .list(&link.url, cookies.as_ref().map(|c| c.1.as_path()), cancel, |item: Item| {
                        if is_gone(&item) {
                            gone += 1;
                            return true;
                        }
                        // Somebody's likes can have whole playlists among them.
                        if platform == Platform::Soundcloud && item.page().is_some_and(|page| page.contains("/sets/")) {
                            return true;
                        }
                        let list_title = item.playlist_title.clone();
                        let meta = item.meta();
                        let page = item.page().map_or_else(|| link.url.clone(), str::to_owned);
                        count += 1;
                        self.with_job(id, run, |job| {
                            job.signed_in = cookies.is_some();
                            if let Some(title) = list_title.filter(|_| !job.is_list) {
                                job.is_list = true;
                                job.folder = Some(folder_name(&title));
                                job.title = Some(title);
                                job.cover = meta.as_ref().and_then(|m| m.cover.clone());
                            }
                            job.total = item.playlist_count.filter(|n| *n >= job.tracks.len());
                        });
                        add(vec![Track::new(Audio::Page(page), meta)]);
                        !cancel.is_cancelled()
                    })
                    .await?;
                self.with_job(id, run, |job| left_out(job, count, gone));
                Ok(())
            }
        }
    }

    /// Find out before downloading anything that there is nowhere to save it.
    async fn check_folder(&self, root: &Path) -> Result<()> {
        const TRUSTED: Duration = Duration::from_secs(5);
        let recently =
            |c: &Option<(PathBuf, Instant)>| c.as_ref().is_some_and(|(dir, at)| dir == root && at.elapsed() < TRUSTED);
        let mut checked = self.folder_ok.lock().await;
        if recently(&checked) {
            return Ok(());
        }
        let dir = root.to_owned();
        tokio::task::spawn_blocking(move || check_download_dir(&dir))
            .await
            .map_err(|_| Error::Folder("Could not check the download folder.".into()))?
            .map_err(|err| Error::Folder(err.to_string()))?;
        *checked = Some((root.to_owned(), Instant::now()));
        Ok(())
    }

    // ---- Scheduling -----------------------------------------------------------------

    /// Start as many tracks as there are free slots.
    pub fn pump(&self) {
        let Some(this) = self.arc() else { return };
        let settings = self.core.settings.get();
        let mut start = Vec::new();
        let wake = {
            let mut state = self.lock();
            if state.closing {
                return;
            }
            let now = Instant::now();
            let mut wake: Option<Instant> = None;
            for lane in Lane::ALL {
                let limit = lane.limit(&settings);
                loop {
                    let current = state.lanes.entry(lane).or_default();
                    // After a refusal, feel the way with one track before going back
                    // to full speed.
                    let allowed = if current.strikes > 0 { 1 } else { limit };
                    if current.running >= allowed {
                        break;
                    }
                    if let Some(until) = current.paused_until.filter(|u| *u > now) {
                        wake = Some(wake.map_or(until, |w| w.min(until)));
                        break;
                    }
                    current.paused_until = None;
                    let last = current.last_job;
                    let Some((id, index)) = next_track(&mut state, lane, last, now, &mut wake) else { break };
                    let Some(job) = state.jobs.get_mut(&id) else { break };
                    job.started.get_or_insert(now);
                    job.tracks[index].status = Status::Fetching;
                    let ticket = Ticket { job: id, run: job.run, index };
                    let cancel = job.cancel.child_token();
                    state.dirty_jobs.insert(id);
                    state.dirty_tracks.entry(id).or_default().insert(index);
                    let current = state.lanes.entry(lane).or_default();
                    current.running += 1;
                    current.last_job = id;
                    start.push((ticket, lane, cancel));
                }
            }
            // One timer is enough; keep the earliest.
            let sooner = wake.filter(|w| state.timer.is_none_or(|t| *w < t || t <= now));
            if sooner.is_some() {
                state.timer = sooner;
            }
            sooner
        };
        for (ticket, lane, cancel) in start {
            let queue = this.clone();
            tokio::spawn(async move {
                let slot = Slot { queue: queue.clone(), lane };
                let result = tokio::select! {
                    () = cancel.cancelled() => Err(Error::Cancelled),
                    result = queue.process(ticket, slot, &cancel) => result,
                };
                queue.finish(ticket, lane, result);
            });
        }
        if let Some(at) = wake {
            tokio::spawn(async move {
                tokio::time::sleep_until(at.into()).await;
                this.pump();
            });
        }
        self.core.changed.notify_one();
    }

    /// Record the result of a track and decide what happens next.
    fn finish(&self, ticket: Ticket, lane: Lane, result: Result<Outcome>) {
        let mut job_failure = None;
        // When to try again, if it was another lane that got blocked.
        let mut wait = None;
        {
            let mut state = self.lock();
            match &result {
                Ok(Outcome::Saved { .. }) => {
                    state.lanes.entry(lane).or_default().strikes = 0;
                }
                Err(Error::RateLimited { service, retry_after }) if *service == innertube::SEARCH => {
                    // Only looking for tracks has to wait, not downloading them.
                    wait = Some(Instant::now() + retry_after.unwrap_or(self.pause));
                }
                Err(Error::RateLimited { service, retry_after }) => {
                    let affected = if *service == "SoundCloud" { Lane::Soundcloud } else { Lane::Youtube };
                    let now = Instant::now();
                    let current = state.lanes.entry(affected).or_default();
                    // Several downloads running into the same wall count once.
                    if current.paused_until.is_none_or(|u| u <= now) {
                        current.strikes += 1;
                        let strikes = current.strikes;
                        let pause = retry_after.unwrap_or(self.pause * strikes * strikes);
                        tracing::warn!("{service} is rate limiting; pausing for {} seconds", pause.as_secs());
                        current.paused_until = Some(now + pause);
                        if strikes >= MAX_STRIKES {
                            job_failure = Some(turned_away(service));
                        }
                    }
                    wait = current.paused_until.filter(|_| affected != lane);
                }
                _ => {}
            }
        }
        let retry = self
            .with_track(ticket, |track| {
                (track.speed, track.eta) = (None, None);
                track.not_before = None;
                match result {
                    Ok(Outcome::Saved { path, quality }) => {
                        track.status = Status::Completed;
                        track.progress = 1.0;
                        track.file = Some(path);
                        track.quality = Some(quality);
                    }
                    Ok(Outcome::Exists(path)) => track.skip(Some(path)),
                    Ok(Outcome::Gone) => track.skip(None),
                    Ok(Outcome::Busy) => {
                        track.status = Status::Queued;
                        track.not_before = Some(Instant::now() + Duration::from_secs(2));
                        return true;
                    }
                    Err(Error::Cancelled) => track.status = Status::Cancelled,
                    Err(err) => {
                        track.attempts += 1;
                        track.progress = 0.0;
                        let limited = matches!(err, Error::RateLimited { .. });
                        if err.is_transient() && track.attempts < MAX_ATTEMPTS {
                            tracing::info!("{err}; trying again (attempt {})", track.attempts + 1);
                            track.status = Status::Queued;
                            if limited {
                                track.not_before = wait;
                            } else {
                                track.not_before = Some(
                                    Instant::now()
                                        + crate::util::backoff(track.attempts.into(), Duration::from_secs(20)),
                                );
                            }
                            return true;
                        }
                        track.status = Status::Failed;
                        track.failure = Some(match &err {
                            Error::RateLimited { service, .. } => turned_away(service).into(),
                            other => other.into(),
                        });
                        tracing::warn!("failed: {}: {err}", track.meta.as_ref().map_or("track", |m| m.title.as_str()));
                        // Without a place to save to or the tools to work with, every
                        // other track would fail the same way.
                        let hopeless = match &err {
                            Error::ToolMissing(_) | Error::Folder(_) => true,
                            Error::Io { source, .. } => matches!(
                                source.kind(),
                                std::io::ErrorKind::StorageFull | std::io::ErrorKind::ReadOnlyFilesystem
                            ),
                            _ => false,
                        };
                        if hopeless {
                            job_failure = Some(err.to_string());
                        }
                    }
                }
                false
            })
            .unwrap_or(false);
        if retry {
            let mut state = self.lock();
            if let Some(job) = state.jobs.get_mut(&ticket.job) {
                job.next = job.next.min(ticket.index);
            }
        }
        if let Some(message) = job_failure {
            self.with_job(ticket.job, ticket.run, |job| {
                for track in job.tracks.iter_mut().filter(|t| t.status == Status::Queued) {
                    track.status = Status::Failed;
                    track.failure = Some(message.clone().into());
                }
            });
            self.touch_all(ticket.job);
        }
        self.settle(ticket.job, ticket.run);
        self.pump();
    }

    /// Settle the tracks that are there already, or that the user has had before. It takes no
    /// network traffic to find out, so they do not have to wait for their turn.
    fn skip_known(&self, id: JobId, run: u32, added: Range<usize>, root: &Path) {
        let waiting = self.with_job(id, run, |job| {
            let again = job.again || !job.is_list;
            let tracks = added.filter_map(|index| {
                let track = job.tracks.get(index).filter(|t| t.status == Status::Queued)?;
                Some((index, track.keys(), again))
            });
            tracks.collect::<Vec<_>>()
        });
        let mut found = Vec::new();
        let mut files = Vec::new();
        for (index, keys, again) in waiting.unwrap_or_default() {
            match self.known(&keys, root, again) {
                Some(Outcome::Exists(path)) => {
                    files.push(Record::new(keys, path.clone()));
                    found.push((index, Some(path)));
                }
                Some(Outcome::Gone) => found.push((index, None)),
                _ => {}
            }
        }
        if found.is_empty() {
            return;
        }
        self.core.history.add(files);
        let indexes: Vec<usize> = found.iter().map(|(index, _)| *index).collect();
        self.with_job(id, run, |job| {
            for (index, file) in found {
                let Some(track) = job.tracks.get_mut(index).filter(|t| t.status == Status::Queued) else { continue };
                track.skip(file);
                if job.cover.is_none() {
                    job.cover = track.meta.as_ref().and_then(|m| m.cover.clone());
                }
            }
        });
        let mut state = self.lock();
        if state.watched.contains(&id) {
            state.dirty_tracks.entry(id).or_default().extend(indexes);
        }
    }

    /// Is there any need to download this? `again` means that having had it before is no
    /// reason not to.
    fn known(&self, keys: &[String], root: &Path, again: bool) -> Option<Outcome> {
        let songs: Vec<String> = keys.iter().filter_map(|k| k.strip_prefix(history::SONG)).map(str::to_owned).collect();
        if let Some(path) = self.core.library.find(&songs) {
            return Some(Outcome::Exists(path));
        }
        let earlier = self.core.history.find(keys, root)?;
        if earlier.is_there() { Some(Outcome::Exists(earlier.file.clone())) } else { (!again).then_some(Outcome::Gone) }
    }

    /// Write the list for DJ software.
    fn write_playlist(&self, id: JobId, run: u32) {
        let settings = self.core.settings.get();
        let Some(this) = self.arc().filter(|_| settings.playlist_files) else { return };
        let Some((title, source, entries)) = self.with_job(id, run, |job| {
            let title = job.title.clone().unwrap_or_else(|| job.platform.name().to_owned());
            let entries = job.tracks.iter().filter_map(|track| {
                let (file, meta) = (track.file.clone()?, track.meta.as_ref());
                Some(playlist_file::Entry {
                    title: meta.map_or_else(|| shown_path(&file, Path::new("")), |m| m.title.clone()),
                    artist: meta.and_then(TrackMeta::artist),
                    seconds: meta.and_then(|m| m.duration),
                    file,
                })
            });
            let source = history::list_key(job.link.as_ref(), &title);
            (title, source, entries.collect::<Vec<_>>())
        }) else {
            return;
        };
        if entries.is_empty() {
            return;
        }
        tokio::task::spawn_blocking(move || {
            let root = Path::new(&settings.download_dir);
            match playlist_file::save(root, &title, &source, &entries, &this.core.history) {
                Ok(path) => drop(this.with_job(id, run, |job| job.playlist_file = Some(path))),
                Err(err) => tracing::warn!("no playlist file for “{title}”: {err}"),
            }
        });
    }

    /// Mark the job as finished once nothing is left to do.
    fn settle(&self, id: JobId, run: u32) {
        let complete_list = self.with_job(id, run, |job| {
            if !job.is_finished() || job.finished_at.is_some() {
                return false;
            }
            job.finished_at = Some(now_ms());
            let count = |s| job.tracks.iter().filter(|t| t.status == s).count();
            tracing::info!(
                "finished “{}”: {} saved, {} already there, {} failed",
                job.title.as_deref().unwrap_or("download"),
                count(Status::Completed),
                count(Status::Skipped),
                count(Status::Failed)
            );
            job.is_list && job.failure.is_none()
        });
        if complete_list == Some(true) {
            self.write_playlist(id, run);
        }
    }

    // ---- One track ------------------------------------------------------------------

    fn claim(&self, key: &str) -> Option<Claim> {
        let queue = self.arc()?;
        self.lock().claimed.insert(key.to_owned()).then(|| Claim { queue, key: key.to_owned() })
    }

    async fn process(&self, ticket: Ticket, slot: Slot, cancel: &CancellationToken) -> Result<Outcome> {
        let settings = self.core.settings.get();
        let root = PathBuf::from(&settings.download_dir);
        let Some((audio, known, mut keys, again, format, bitrate, platform, source, dir)) = ({
            let state = self.lock();
            state.jobs.get(&ticket.job).and_then(|job| {
                let track = job.tracks.get(ticket.index)?;
                let (audio, meta) = (track.audio.clone(), track.meta.clone());
                // Someone who asks for one track wants to have it, whatever happened before.
                let again = job.again || !job.is_list;
                let to = job.dir(&root);
                Some((audio, meta, track.keys(), again, job.format, job.bitrate, job.platform, job.source, to))
            })
        }) else {
            return Err(Error::Cancelled);
        };
        self.check_folder(&root).await?;
        let tools = self.core.tools.ready().await;
        let ffmpeg = tools.require(ToolKind::Ffmpeg)?.path.clone();
        self.core.library.refresh(&root).await;

        // For tracks from a catalogue the name is final. Claim it before looking, or another
        // track could save the same song in between.
        let mut claim = None;
        if let (Audio::Match, Some(meta)) = (&audio, &known) {
            let key = song_key(&track_stem(meta.artist().as_deref(), &meta.title));
            claim = self.claim(&key);
            if claim.is_none() {
                return Ok(Outcome::Busy);
            }
            if let Some(path) = self.core.library.find([&key]) {
                return Ok(self.exists(keys, path));
            }
        }
        match self.known(&keys, &root, again) {
            Some(Outcome::Exists(path)) => return Ok(self.exists(keys, path)),
            Some(outcome) => return Ok(outcome),
            None => {}
        }
        let ytdlp = YtDlp::new(tools, self.core.paths.ytdlp_cache());
        let (url, matched, site) = match &audio {
            Audio::Page(url) => (url.clone(), None, platform),
            Audio::Match => {
                let meta = known.as_ref().ok_or(Error::NotFound("The name of this track"))?;
                let finder = Finder { tube: &self.core.tube, soundcloud: Some((&ytdlp, cancel)) };
                let matched = matcher::find(finder, source, meta).await?;
                tracing::debug!("“{}” → {} ({:.2})", meta.title, matched.url, matched.score);
                self.with_track(ticket, |t| t.matched = Some(matched.clone()));
                // It may have been downloaded from there under another name.
                if !matched.uncertain
                    && let Some(outcome) = self.known(&history::keys(None, Some(&matched.url)), &root, again)
                {
                    return Ok(match outcome {
                        Outcome::Exists(path) => self.exists(keys, path),
                        other => other,
                    });
                }
                let site = Link::parse(&matched.url)?.platform;
                (matched.url.clone(), Some(matched), site)
            }
        };

        let work = tempfile::Builder::new()
            .prefix("track-")
            .tempdir_in(self.core.paths.work_dir())
            .map_err(Error::io("could not create a temporary folder"))?;
        let cookies = self.core.cookie_file(site, work.path()).await?;
        let signed_out = cookies.is_none() && self.core.cookies.is_signed_out(site);
        self.with_job(ticket.job, ticket.run, |job| {
            job.signed_in = cookies.is_some();
            if signed_out {
                let account = if site.is_youtube() { innertube::ACCOUNT } else { site.name() };
                job.note.get_or_insert_with(|| {
                    format!(
                        "{account} does not accept your sign-in any more, so this comes in the quality everyone gets. \
                         Sign in again under Accounts → {account}."
                    )
                });
            }
        });

        let mut plan: Option<Plan> = None;
        let mut stopped = None;
        let fetched = ytdlp
            .download(
                Download {
                    url: &url,
                    format: Some(format),
                    dir: work.path(),
                    cookies: cookies.as_ref().map(|c| c.1.as_path()),
                    fragments: settings.fragment_downloads,
                },
                cancel,
                |event| match event {
                    Event::Info(info) => {
                        let next = Plan::new(info, known.as_ref().filter(|_| audio == Audio::Match), matched.as_ref());
                        self.announce(ticket, &next.meta);
                        if info.is_preview() {
                            stopped = Some(Err(Error::NoMatch(
                                "SoundCloud only lets you hear 30 seconds of this track, so Crate did not save it."
                                    .into(),
                            )));
                            return false;
                        }
                        if claim.is_none() {
                            claim = self.claim(&next.keys[0]);
                            if claim.is_none() {
                                stopped = Some(Ok(Outcome::Busy));
                                return false;
                            }
                            // By now there is more to recognise it by.
                            keys.extend(history::keys(Some(&next.meta), Some(&url)));
                            let there = self.core.library.find(&next.keys).map(Outcome::Exists);
                            if let Some(outcome) = there.or_else(|| self.known(&keys, &root, again)) {
                                stopped = Some(Ok(outcome));
                                return false;
                            }
                        }
                        // The site often makes us wait before the audio starts; use that
                        // time to get everything else.
                        plan = Some(next.with_extras(&self.core, &settings, work.path(), &ffmpeg, cancel));
                        true
                    }
                    Event::Progress(p) => {
                        self.with_track(ticket, |t| {
                            t.status = Status::Downloading;
                            t.progress = p.fraction.unwrap_or(0.0) * DOWNLOAD_SHARE;
                            t.speed = p.speed;
                            t.eta = p.eta;
                        });
                        true
                    }
                },
            )
            .await?;
        if let Some((jar, path)) = &cookies
            && let Ok(now) = std::fs::read_to_string(path).map(Zeroizing::new)
            && let Err(err) = self.core.cookies.renew(jar, &now).await
        {
            tracing::debug!("could not keep the renewed cookies: {err}");
        }
        let (Some(Fetched { info, path }), Some(plan)) = (fetched, plan) else {
            return match stopped {
                Some(Ok(Outcome::Exists(path))) => Ok(self.exists(keys, path)),
                other => other.unwrap_or(Err(Error::Cancelled)),
            };
        };
        if cookies.is_some() && site.is_youtube() && info.abr.is_some_and(|kbps| kbps > 200.0) {
            self.core.learned_premium(site);
        }

        self.with_track(ticket, |t| {
            t.status = Status::Converting;
            t.progress = DOWNLOAD_SHARE;
            (t.speed, t.eta) = (None, None);
        });
        let _permit = self.converting.acquire().await.map_err(|_| Error::Cancelled)?;
        // The network part is over: let the next download start.
        slot.release_after(jitter(settings.sleep_min, settings.sleep_max));

        let Plan { mut meta, stem, extras, .. } = plan;
        let length = meta.duration.unwrap_or(0.0);
        let codec = info.acodec.as_deref().filter(|c| *c != "none");
        let converted = Transcode {
            input: &path,
            dir: work.path(),
            format,
            bitrate,
            codec,
            source_kbps: info.abr,
            sample_rate: info.asr.map(|r| r.round() as u32).filter(|r| *r > 0),
            expected: meta.duration,
            measure: settings.measure && length <= analysis::LONGEST,
        }
        .run(&ffmpeg, cancel, |seconds| {
            if length > 0.0 {
                let share = (seconds / length).clamp(0.0, 1.0) * (1.0 - DOWNLOAD_SHARE);
                self.with_track(ticket, |t| t.progress = DOWNLOAD_SHARE + share);
            }
        })
        .await?;

        let mut cover = None;
        if let Some(extras) = extras
            && let Ok(extras) = extras.await
        {
            cover = extras.cover;
            if let Some(about) = extras.about {
                matcher::adopt_name(&mut meta, &about);
                meta.complete_with(about);
            }
        }
        if let Some(samples) = &converted.samples {
            let hints = Hints { bpm: meta.bpm, genre: meta.genre.clone() };
            match analysis::measure_file(samples, hints).await {
                Ok(measured) => {
                    // The tempo of this very recording beats what a service has on file.
                    // With the key it is the other way around: that takes an ear.
                    meta.bpm = measured.tempo.map(|t| t.bpm).or(meta.bpm);
                    meta.key = meta.key.or(measured.key);
                }
                Err(err) => tracing::warn!("no tempo for “{}”: {err}", meta.title),
            }
        }
        self.with_track(ticket, |t| t.meta = Some(meta.clone()));
        let quality = Quality {
            codec: codec.map(|c| if c.starts_with("mp4a") { "aac".into() } else { c.to_owned() }),
            kbps: info.abr.map(|k| k.round() as u32).filter(|k| *k > 0),
            sample_rate: info.asr.map(|r| r.round() as u32).filter(|r| *r > 0),
            original: converted.copied,
        };
        // Last chance to stop; from here on it is only a move. Run it to the end even
        // if the download is cancelled now, so no half-copied file is left behind.
        if cancel.is_cancelled() {
            return Err(Error::Cancelled);
        }
        // If this is not the right song after all, its page should not count as downloaded.
        let page = (!matched.is_some_and(|m| m.uncertain)).then_some(url);
        keys.extend(history::keys(Some(&meta), page.as_deref()));
        let (library, history) = (self.core.library.clone(), self.core.history.clone());
        let saved = tokio::task::spawn_blocking(move || {
            // Keep the folder (and the claim) alive until the file is in place.
            let (_work, _claim) = (work, claim);
            if let Err(err) = tags::write(&converted.path, format, &meta, settings.key_notation, cover) {
                // A track without tags is better than no track.
                tracing::warn!("{err}: {}", err.log().unwrap_or_default());
            }
            let path = move_into_library(&converted.path, &dir, &stem, format.ext())?;
            library.add(&path);
            history.add(vec![Record::new(keys, path.clone())]);
            Ok::<_, Error>(path)
        })
        .await
        .map_err(|_| Error::invalid("saving the file was interrupted"))?;
        match saved {
            Ok(path) => Ok(Outcome::Saved { path, quality }),
            Err(err) => {
                // Say it plainly if the drive has disappeared in the meantime.
                *self.folder_ok.lock().await = None;
                self.check_folder(&root).await?;
                Err(err)
            }
        }
    }

    /// It is there already. Remember by what it was recognised, for when the file moves.
    fn exists(&self, keys: Vec<String>, path: PathBuf) -> Outcome {
        let (history, record) = (self.core.history.clone(), Record::new(keys, path.clone()));
        tokio::task::spawn_blocking(move || history.add(vec![record]));
        Outcome::Exists(path)
    }

    /// Show the real title as soon as it is known.
    fn announce(&self, ticket: Ticket, meta: &TrackMeta) {
        self.with_track(ticket, |t| t.meta = Some(meta.clone()));
        self.with_job(ticket.job, ticket.run, |job| {
            if !job.is_list {
                job.title = Some(meta.title.clone());
                job.owner = meta.artist();
            }
            // A list without a cover of its own borrows the one of its first track.
            if job.cover.is_none() {
                job.cover = meta.cover.clone();
            }
        });
    }
}

/// Decisions made once the site has told us what the track is.
struct Plan {
    meta: TrackMeta,
    stem: String,
    keys: Vec<String>,
    album_art: bool,
    extras: Option<tokio::task::JoinHandle<Extras>>,
}

/// What comes next to the audio.
#[derive(Default)]
struct Extras {
    about: Option<TrackMeta>,
    cover: Option<Vec<u8>>,
}

impl Plan {
    fn new(info: &Info, catalogue: Option<&TrackMeta>, matched: Option<&Match>) -> Self {
        let mut meta = info.meta();
        if let Some(known) = catalogue {
            // The catalogue knows best what a track is called; the video only provides
            // what is missing, and how long the audio is supposed to be.
            let video = std::mem::replace(&mut meta, known.clone());
            meta.duration = video.duration.or(meta.duration);
            meta.cover = matched.and_then(|m| m.cover.clone()).or(meta.cover);
            meta.complete_with(video);
        }
        let stem = track_stem(meta.artist().as_deref(), &meta.title);
        let mut keys = vec![song_key(&stem)];
        if catalogue.is_none() {
            // How earlier versions named videos without music metadata.
            let title = info.title.as_deref().unwrap_or_default();
            keys.push(song_key(&format!("{} - {title}", info.uploader().unwrap_or("Unknown"))));
        }
        keys.dedup();
        Self { meta, stem, keys, album_art: catalogue.is_some() || info.is_music(), extras: None }
    }

    /// Look up what else there is to know, and get the cover.
    fn with_extras(
        mut self,
        core: &Arc<Core>,
        settings: &Settings,
        dir: &Path,
        ffmpeg: &Path,
        cancel: &CancellationToken,
    ) -> Self {
        const PATIENCE: Duration = Duration::from_secs(12);
        let (look_up, embed) = (settings.look_up, settings.embed_cover);
        if !look_up && !embed {
            return self;
        }
        let (core, meta, album_art) = (core.clone(), self.meta.clone(), self.album_art);
        let (dir, ffmpeg, cancel) = (dir.to_owned(), ffmpeg.to_owned(), cancel.clone());
        self.extras = Some(tokio::spawn(async move {
            let mut extras = Extras::default();
            if look_up {
                match tokio::time::timeout(PATIENCE, core.deezer.about(&meta)).await {
                    Ok(Ok(about)) => extras.about = about,
                    Ok(Err(err)) => tracing::debug!("no more details about “{}”: {err}", meta.title),
                    Err(_) => tracing::debug!("no more details about “{}”: this takes too long", meta.title),
                }
            }
            // The real cover beats a frame from a video.
            let found = extras.about.as_ref().and_then(|a| a.cover.clone());
            let (url, album_art) = match (album_art, meta.cover, found) {
                (false, _, Some(found)) => (Some(found), true),
                (_, ours, found) => (ours.or(found), album_art),
            };
            if let Some(url) = url.filter(|_| embed) {
                match cover::fetch(&core.http, &url, album_art, &dir, &ffmpeg, &cancel).await {
                    Ok(cover) => extras.cover = Some(cover),
                    Err(err) => tracing::debug!("no cover: {err}"),
                }
            }
            extras
        }));
        self
    }
}

fn turned_away(service: &str) -> String {
    format!(
        "{service} is turning Crate away because of too many downloads. Wait a while and press Retry; \
         signing in under Accounts usually helps."
    )
}

/// The number of tracks a site announces includes what turns out to be unavailable.
fn left_out(job: &mut Job, count: usize, gone: usize) {
    job.total = Some(count);
    if gone > 0 {
        job.note = Some(format!("{gone} private or deleted tracks were left out."));
    }
}

fn is_gone(item: &Item) -> bool {
    let title = item.title.as_deref().unwrap_or_default();
    matches!(title, "[Private video]" | "[Deleted video]" | "[Unavailable video]")
        || matches!(item.availability.as_deref(), Some("private" | "needs_auth" | "subscriber_only"))
}

/// The next queued track in a lane, giving every job a turn.
fn next_track(
    state: &mut State,
    lane: Lane,
    last: JobId,
    now: Instant,
    wake: &mut Option<Instant>,
) -> Option<(JobId, usize)> {
    let after: Vec<JobId> = state.jobs.range(last + 1..).map(|(id, _)| *id).collect();
    let before: Vec<JobId> = state.jobs.range(..=last).map(|(id, _)| *id).collect();
    for id in after.into_iter().chain(before) {
        let Some(job) = state.jobs.get_mut(&id) else { continue };
        if job.cancel.is_cancelled() || job.failure.is_some() {
            continue;
        }
        let mut passed_over = None;
        for index in job.next..job.tracks.len() {
            let track = &job.tracks[index];
            if track.status != Status::Queued {
                continue;
            }
            if job.lane(track) != lane {
                passed_over.get_or_insert(index);
                continue;
            }
            if let Some(at) = track.not_before.filter(|at| *at > now) {
                *wake = Some(wake.map_or(at, |w| w.min(at)));
                passed_over.get_or_insert(index);
                continue;
            }
            job.next = passed_over.unwrap_or(index + 1);
            return Some((id, index));
        }
        job.next = passed_over.unwrap_or(job.tracks.len());
    }
    None
}

fn shown_path(path: &Path, root: &Path) -> String {
    path.strip_prefix(root).unwrap_or(path).to_string_lossy().into_owned()
}

fn view(job: &Job, state: &State) -> JobView {
    let status = job.status();
    let count = |s| job.tracks.iter().filter(|t| t.status == s).count();
    let (done, skipped, failed) = (count(Status::Completed), count(Status::Skipped), count(Status::Failed));
    let finished = done + skipped + failed + count(Status::Cancelled);
    let total = job.total.unwrap_or(0).max(job.tracks.len());
    let running: Vec<&Track> = job.tracks.iter().filter(|t| t.status.is_running()).collect();
    let part: f64 = running.iter().map(|t| t.progress).sum();
    let speed: f64 = running.iter().filter_map(|t| t.speed).sum();
    let progress = if status == Status::Completed || status == Status::Skipped {
        100.0
    } else if total == 0 {
        0.0
    } else {
        (finished as f64 + part) / total as f64 * 100.0
    };
    let single = job.tracks.first().filter(|_| !job.is_list);
    let eta = if job.is_list {
        // Going by the pace so far, once there is something to go by.
        job.started.filter(|_| done >= 2 && !status.is_final()).map(|started| {
            let pace = started.elapsed().as_secs_f64() / (done as f64 + part);
            pace * (total.saturating_sub(finished) as f64 - part).max(0.0)
        })
    } else {
        single.and_then(|t| t.eta)
    };
    let failure = job.failure.as_ref().or_else(|| single.and_then(|t| t.failure.as_ref()));
    let waiting = (!status.is_final() && running.is_empty())
        .then(|| job.tracks.iter().filter(|t| !t.status.is_final()).min_by_key(|t| t.not_before))
        .flatten()
        .and_then(|next| {
            let left =
                |until: Option<Instant>| until?.checked_duration_since(Instant::now()).filter(|d| d.as_secs() > 0);
            let lane = left(state.lanes.get(&job.lane(next)).and_then(|lane| lane.paused_until));
            // A short pause between two attempts is nothing to write about.
            let own = left(next.not_before).filter(|d| d.as_secs() > 30);
            let why = if lane.is_some() { "The site is limiting downloads" } else { "The site is limiting searches" };
            lane.or(own).map(|left| format!("{why}. Crate continues by itself in {}.", about(Some(left))))
        });
    JobView {
        id: job.id,
        platform: job.platform,
        status,
        title: job.title.clone(),
        owner: job.owner.clone(),
        thumbnail: job.cover.as_deref().map(cover::thumbnail),
        is_list: job.is_list,
        fmt: job.format,
        bitrate: job.bitrate,
        source: job.tracks.iter().any(|t| t.audio == Audio::Match).then_some(job.source),
        progress: progress.clamp(0.0, 100.0),
        speed: (speed > 0.0).then_some(speed),
        eta,
        total,
        done,
        skipped,
        gone: job.tracks.iter().filter(|t| t.gone).count(),
        failed,
        looking_up: job.looking_up,
        active: running
            .iter()
            .take(4)
            .filter_map(|t| t.meta.as_ref())
            .map(|m| match m.artist() {
                Some(artist) => format!("{artist} - {}", m.title),
                None => m.title.clone(),
            })
            .collect(),
        quality: single.and_then(|t| t.quality.clone()),
        kbps: job.tracks.iter().filter(|_| job.is_list).filter_map(|t| t.quality.as_ref()?.kbps).fold(
            None,
            |range, kbps| match range {
                Some((least, most)) => Some((kbps.min(least), kbps.max(most))),
                None => Some((kbps, kbps)),
            },
        ),
        bpm: single.and_then(measured).and_then(|m| m.bpm),
        key: single.and_then(measured).and_then(|m| m.key),
        signed_in: job.signed_in,
        uncertain: job.tracks.iter().filter(|t| t.matched.as_ref().is_some_and(|m| m.uncertain)).count(),
        elsewhere: job
            .tracks
            .iter()
            .filter(|t| t.meta.is_some() && t.failure.as_ref().is_some_and(|f| f.no_match))
            .filter(|t| t.audio != Audio::Match || !matches!(job.source, AudioSource::Auto | AudioSource::Ask))
            .count(),
        note: waiting.or_else(|| job.note.clone()),
        error: failure.map(|f| f.message.clone()),
        error_log: failure.and_then(|f| f.log.clone()),
        folder: Some(job.dir(Path::new("")).to_string_lossy().into_owned()).filter(|f| !f.is_empty()),
        playlist_file: job.playlist_file.as_ref().and_then(|p| Some(p.file_name()?.to_string_lossy().into_owned())),
        created_at: job.created_at,
        finished_at: job.finished_at,
        can_open_source: job.link.is_some(),
    }
}

fn track_view(index: usize, track: &Track, root: &Path) -> TrackView {
    TrackView {
        index,
        title: track.meta.as_ref().map(|m| m.title.clone()),
        artist: track.meta.as_ref().and_then(TrackMeta::artist),
        status: track.status,
        progress: track.progress * 100.0,
        error: track.failure.as_ref().map(|f| f.message.clone()),
        error_log: track.failure.as_ref().and_then(|f| f.log.clone()),
        file: track.file.as_deref().map(|f| shown_path(f, root)),
        gone: track.gone,
        matched: track.matched.as_ref().map(|m| format!("{} - {}", m.artist, m.title)),
        uncertain: track.matched.as_ref().is_some_and(|m| m.uncertain),
        quality: track.quality.clone(),
        bpm: measured(track).and_then(|m| m.bpm),
        key: measured(track).and_then(|m| m.key),
    }
}

/// Tempo and key are shown once they are certain, not while they are hearsay.
fn measured(track: &Track) -> Option<&TrackMeta> {
    track.meta.as_ref().filter(|_| track.status == Status::Completed)
}
