//! All playlists of the user: what they are called, and what is in them. A copy of that stays on
//! this computer, so that searching takes no time and only what changed has to be read again.

use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use tokio::sync::OnceCell;
use tokio_util::sync::CancellationToken;

use super::service::{Contents, Listed, Place, Service, Track};
use super::{Trouble, side_by_side};
use crate::core::Core;
use crate::cover;
use crate::error::{Error, Result};
use crate::fsx::write_private;
use crate::matcher::words;
use crate::model::{Entry, Listing, TrackMeta};
use crate::naming::Upload;
use crate::util::now_ms;

const VERSION: u32 = 1;
/// Which playlists there are is asked again after this long.
const LATELY: Duration = Duration::from_secs(60);
/// While someone is searching, it is not worth looking more often than this.
const SEARCH_PAUSE: Duration = Duration::from_secs(180);
/// Not every service says that a playlist has changed. Those are read again this often, in
/// milliseconds.
const HOUR: i64 = 60 * 60 * 1000;
/// Someone with a lot of playlists should not use up what a service allows: after this many,
/// there is some time between them.
const AT_ONCE: usize = 12;
const BETWEEN: Duration = Duration::from_millis(300);
/// Search results on one page.
const MOST_LISTS: usize = 20;
const MOST_TRACKS: usize = 60;

/// A playlist as it was when it was last read.
struct Read {
    /// What the service had as a mark just before that.
    mark: Option<String>,
    /// When, in milliseconds.
    at: i64,
    /// The service did not show all of it.
    partial: bool,
    tracks: Vec<Track>,
    /// The words of each track, to search in.
    words: Vec<String>,
}

impl Read {
    fn new(mark: Option<String>, at: i64, partial: bool, tracks: Vec<Track>) -> Self {
        let plain = |track: &Track| {
            let meta = &track.meta;
            let upload = meta.upload.as_ref().map(|u| u.title.as_str());
            let texts = meta.artists.iter().map(String::as_str).chain([meta.title.as_str()]);
            plain(&texts.chain(meta.album.as_deref()).chain(upload).collect::<Vec<_>>().join(" "))
        };
        Self { mark, at, partial, words: tracks.iter().map(plain).collect(), tracks }
    }
}

/// With a space in front of every word, so that it shows where one starts.
fn plain(text: &str) -> String {
    words(text).into_iter().fold(String::new(), |all, word| all + " " + &word)
}

struct Known {
    listed: Listed,
    read: Option<Arc<Read>>,
    /// Crate changed it after that.
    old: bool,
}

#[derive(Default)]
struct Shelf {
    lists: Vec<Known>,
    /// When the service was asked which playlists there are.
    listed_at: Option<Instant>,
    /// When everything was read or found to be the same, and whether that went for what is in
    /// the playlists too.
    checked: Option<(Instant, bool)>,
    /// How many playlists were read and how many there are to read, while that is going on.
    reading: Option<(usize, usize)>,
    error: Option<String>,
    /// Counts how often everything was forgotten, so that answers that were still on their way
    /// then do not end up here.
    era: u32,
}

impl Shelf {
    fn take(&mut self, found: Vec<Listed>, at: Instant) {
        let before = std::mem::take(&mut self.lists).into_iter();
        let mut before: HashMap<_, _> = before.map(|k| (k.listed.place.url.clone(), (k.read, k.old))).collect();
        let known = |listed: Listed| {
            let (read, old) = before.remove(&listed.place.url).unwrap_or_default();
            Known { listed, read, old }
        };
        self.lists = found.into_iter().map(known).collect();
        self.listed_at = Some(at);
    }

    fn find(&mut self, place: &Place) -> Option<&mut Known> {
        self.lists.iter_mut().find(|known| known.listed.place.is(place))
    }
}

/// What the user has that answers to a search.
#[derive(Debug, Default, Serialize)]
pub struct Hits {
    pub playlists: Vec<Entry>,
    pub tracks: Vec<Entry>,
    /// How many tracks there are besides these.
    pub more: usize,
    #[serde(flatten)]
    pub progress: Progress,
}

/// How far Crate is with reading the user's playlists.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct Progress {
    pub reading: Option<(usize, usize)>,
    pub error: Option<String>,
}

pub struct Collection {
    dir: PathBuf,
    shelves: Mutex<HashMap<Service, Shelf>>,
    loaded: HashMap<Service, OnceCell<()>>,
    /// Whoever wants to know the same waits for the answer instead of asking again.
    listing: HashMap<Service, tokio::sync::Mutex<()>>,
    busy: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    /// Services about which there is something new to tell.
    news: Mutex<BTreeSet<Service>>,
    stop: CancellationToken,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

impl Collection {
    pub fn at(dir: PathBuf) -> Self {
        Self {
            dir,
            shelves: Mutex::default(),
            loaded: Service::ALL.map(|service| (service, OnceCell::new())).into(),
            listing: Service::ALL.map(|service| (service, tokio::sync::Mutex::default())).into(),
            busy: Mutex::default(),
            news: Mutex::default(),
            stop: CancellationToken::new(),
        }
    }

    fn with<T>(&self, service: Service, look: impl FnOnce(&mut Shelf) -> T) -> T {
        look(lock(&self.shelves).entry(service).or_default())
    }

    fn file(&self, service: Service) -> PathBuf {
        self.dir.join(format!("{}.json", service.key()))
    }

    /// Take what was saved from the disk, the first time it is needed.
    async fn load(&self, service: Service) {
        let read = async {
            let (path, era) = (self.file(service), self.era(service));
            let lists = tokio::task::spawn_blocking(move || open(&path)).await.unwrap_or_default();
            self.with(service, |shelf| {
                if shelf.era == era {
                    shelf.lists = lists;
                }
            });
        };
        self.loaded[&service].get_or_init(|| read).await;
    }

    fn era(&self, service: Service) -> u32 {
        self.with(service, |shelf| shelf.era)
    }

    /// Keep what is known now. Only a convenience: problems are for the log.
    pub async fn save(&self, service: Service) {
        let lists: Vec<_> = self.with(service, |shelf| {
            shelf.lists.iter().map(|known| (known.listed.clone(), known.read.clone(), known.old)).collect()
        });
        let path = self.file(service);
        if lists.is_empty() {
            return discard(&path);
        }
        let done = tokio::task::spawn_blocking(move || {
            let lists = lists.into_iter().map(|(listed, read, old)| SavedList {
                listed,
                read: read.map(|r| SavedRead {
                    mark: r.mark.clone().filter(|_| !old),
                    at: if old { 0 } else { r.at },
                    partial: r.partial,
                    tracks: r.tracks.iter().map(Saved::of).collect(),
                }),
            });
            let json = serde_json::to_vec(&File { version: VERSION, lists: lists.collect() });
            json.map_err(|_| Error::invalid("could not save the playlists"))
                .and_then(|json| write_private(&path, &json))
        });
        if let Ok(Err(err)) = done.await {
            tracing::warn!("{err}");
        }
    }

    /// The user signed out: what is theirs has no place here any more.
    pub fn forget(&self, service: Service) {
        self.with(service, |shelf| *shelf = Shelf { era: shelf.era + 1, ..Shelf::default() });
        discard(&self.file(service));
    }

    /// The next time someone wants to know, ask what there is.
    pub fn look_again(&self, service: Service) {
        self.with(service, |shelf| (shelf.listed_at, shelf.checked, shelf.error) = (None, None, None));
    }

    /// Crate made this playlist or added something to it.
    pub fn touched(&self, place: &Place) {
        self.with(place.service, |shelf| match shelf.find(place) {
            Some(known) => (known.listed.mark, known.old) = (None, true),
            None => {
                let listed = Listed { place: place.clone(), own: true, tracks: None, thumbnail: None, mark: None };
                shelf.lists.push(Known { listed, read: None, old: false });
            }
        });
    }

    /// The playlists the user has at a service, as they were at most `age` ago.
    pub async fn lists(&self, core: &Core, service: Service, age: Duration) -> Result<Vec<Listed>> {
        let _turn = self.listing[&service].lock().await;
        self.load(service).await;
        let known = self.with(service, |shelf| {
            let recent = shelf.listed_at.is_some_and(|at| at.elapsed() <= age);
            recent.then(|| shelf.lists.iter().map(|known| known.listed.clone()).collect())
        });
        if let Some(known) = known {
            return Ok(known);
        }
        // From before the question: what changes in the meantime is not in the answer.
        let (now, era) = (Instant::now(), self.era(service));
        let found = service.playlists(core).await?;
        self.with(service, |shelf| {
            if shelf.era == era {
                shelf.take(found.clone(), now);
            }
        });
        Ok(found)
    }

    /// What is in a playlist, and the mark that belongs to it. Unless it changed, there is no
    /// need to read it again. A service that does not say so is asked for all of it, if that
    /// did not happen `since` this moment.
    pub async fn read(
        &self,
        core: &Core,
        place: &Place,
        since: i64,
        cancel: &CancellationToken,
        mut on_more: impl FnMut(&Contents) + Send,
    ) -> Result<(Contents, Option<String>)> {
        let turn = lock(&self.busy).entry(place.url.clone()).or_default().clone();
        let _turn = turn.lock().await;
        // Lists of others can often be read without an account. Then there are no marks.
        let is_told = place.service.tells_changes() && self.lists(core, place.service, LATELY).await.is_ok();
        let known = self.with(place.service, |shelf| {
            shelf.find(place).map(|known| (known.listed.clone(), known.read.clone(), known.old))
        });
        let (listed, before, old) = known.map_or((None, None, true), |(l, read, old)| (Some(l), read, old));
        let mark = listed.as_ref().and_then(|l| l.mark.clone()).filter(|_| is_told);
        let mut names = HashMap::new();
        if let Some(read) = before {
            if !old && if mark.is_some() { read.mark == mark } else { read.at >= since } {
                let title = listed.and_then(|l| l.place.title);
                let (total, partial) = (Some(read.tracks.len()), read.partial);
                let about = Listing { title, total, partial, is_list: true, ..Listing::default() };
                let contents = Contents { about, tracks: read.tracks.clone() };
                on_more(&contents);
                return Ok((contents, mark));
            }
            names.extend(read.tracks.iter().filter_map(|t| Some((t.id.clone()?, t.meta.clone()))));
        }
        let at = now_ms();
        let contents = place.read_again(core, names, cancel, on_more).await?;
        let read = Arc::new(Read::new(mark.clone(), at, contents.about.partial, contents.tracks.clone()));
        self.with(place.service, |shelf| {
            if let Some(known) = shelf.find(place) {
                (known.read, known.old) = (Some(read), false);
            }
        });
        Ok((contents, mark))
    }

    // ---- Searching ---------------------------------------------------------------------

    /// Which of the user's playlists are called something like this, and which have a track
    /// like this in them? Goes by what is known, which may still be on its way.
    pub async fn search(&self, service: Service, query: &str) -> Hits {
        self.load(service).await;
        let wanted = words(query);
        if wanted.is_empty() {
            return Hits::default();
        }
        self.with(service, |shelf| {
            let mut hits = Hits { progress: shelf.progress(), ..Hits::default() };
            let mut tracks: Vec<(u8, &Track, Vec<&str>)> = Vec::new();
            let mut seen = HashMap::new();
            for known in &shelf.lists {
                let title = known.listed.title();
                if rank(&plain(title), &wanted) > 0 && hits.playlists.len() < MOST_LISTS {
                    hits.playlists.push(known.listed.entry());
                }
                let Some(read) = &known.read else { continue };
                for (track, words) in read.tracks.iter().zip(&read.words) {
                    let rank = rank(words, &wanted);
                    let Some(link) = track.meta.link.as_deref().filter(|_| rank > 0) else { continue };
                    let at = *seen.entry(link).or_insert_with(|| {
                        tracks.push((rank, track, Vec::new()));
                        tracks.len() - 1
                    });
                    if !tracks[at].2.contains(&title) {
                        tracks[at].2.push(title);
                    }
                }
            }
            // What starts like this first; apart from that, in the order of the playlists.
            tracks.sort_by_key(|(rank, ..)| std::cmp::Reverse(*rank));
            hits.more = tracks.len().saturating_sub(MOST_TRACKS);
            hits.tracks = tracks.iter().take(MOST_TRACKS).map(|(_, track, within)| found(track, within)).collect();
            hits
        })
    }

    /// Read what is new or has changed, in the background. With `inside` that includes what is
    /// in the playlists.
    pub fn refresh(self: &Arc<Self>, core: &Arc<Core>, service: Service, inside: bool) {
        let start = self.with(service, |shelf| {
            let known = |(at, all): (Instant, bool)| at.elapsed() < SEARCH_PAUSE && (all || !inside);
            if shelf.reading.is_some() || shelf.checked.is_some_and(known) {
                return false;
            }
            (shelf.reading, shelf.error) = (Some((0, 0)), None);
            true
        });
        if !start {
            return;
        }
        let (this, core) = (self.clone(), core.clone());
        tokio::spawn(async move {
            let problem = this.read_all(&core, service, inside).await;
            if let Some(problem) = &problem {
                tracing::info!("could not read all playlists at {}: {problem}", service.name());
            }
            this.with(service, |shelf| {
                (shelf.reading, shelf.checked, shelf.error) = (None, Some((Instant::now(), inside)), problem);
            });
            this.tell(&core, service);
            this.save(service).await;
        });
    }

    /// Returns what got in the way.
    async fn read_all(self: &Arc<Self>, core: &Arc<Core>, service: Service, inside: bool) -> Option<String> {
        if let Err(err) = self.lists(core, service, LATELY).await {
            return Some(err.to_string());
        }
        if !inside {
            return None;
        }
        let hour_ago = now_ms() - HOUR;
        let old = |known: &&Known| {
            let Listed { mark, tracks, .. } = &known.listed;
            let same = |read: &Arc<Read>| if mark.is_some() { read.mark == *mark } else { read.at > hour_ago };
            *tracks != Some(0) && (known.old || !known.read.as_ref().is_some_and(same))
        };
        let places: Vec<_> = self.with(service, |shelf| {
            let places: Vec<_> = shelf.lists.iter().filter(old).map(|known| known.listed.place.clone()).collect();
            shelf.reading = Some((0, places.len()));
            places
        });
        self.tell(core, service);
        let ask = {
            let (this, core, begun) = (self.clone(), core.clone(), tokio::time::Instant::now());
            move |(nr, place): (usize, Place)| {
                let (this, core) = (this.clone(), core.clone());
                let turn = begun + BETWEEN * u32::try_from(nr.saturating_sub(AT_ONCE)).unwrap_or(u32::MAX);
                async move {
                    tokio::time::sleep_until(turn).await;
                    this.read(&core, &place, hour_ago, &this.stop, |_| ()).await.map(drop)
                }
            }
        };
        let mut trouble = Trouble::default();
        side_by_side(places.into_iter().enumerate(), service.readers(), ask, |result| {
            self.with(service, |shelf| shelf.reading = shelf.reading.map(|(done, all)| (done + 1, all)));
            self.tell(core, service);
            // Not every playlist can be read, such as those Spotify makes itself.
            trouble.go_on(&result)
        })
        .await;
        trouble.fatal
    }

    fn tell(&self, core: &Core, service: Service) {
        lock(&self.news).insert(service);
        core.changed.notify_one();
    }

    /// How far it is, for the services where that changed since the last call.
    pub fn take_news(&self) -> Vec<(Service, Progress)> {
        let news = std::mem::take(&mut *lock(&self.news));
        news.into_iter().map(|service| (service, self.with(service, |shelf| shelf.progress()))).collect()
    }

    pub fn shutdown(&self) {
        self.stop.cancel();
    }
}

impl Shelf {
    fn progress(&self) -> Progress {
        Progress { reading: self.reading, error: self.error.clone() }
    }
}

impl Listed {
    fn entry(&self) -> Entry {
        Entry {
            kind: "playlist",
            title: self.title().to_owned(),
            url: self.place.url.clone(),
            thumbnail: self.thumbnail.clone(),
            tracks: self.tracks,
            ..Entry::default()
        }
    }
}

/// 0 if not all words are in it, 2 if words in it start with all of them.
fn rank(text: &str, wanted: &[String]) -> u8 {
    if !wanted.iter().all(|word| text.contains(word.as_str())) {
        return 0;
    }
    let starts = |word: &String| text.match_indices(word.as_str()).any(|(at, _)| text[..at].ends_with(' '));
    1 + u8::from(wanted.iter().all(starts))
}

fn found(track: &Track, within: &[&str]) -> Entry {
    const NAMES: usize = 3;
    let meta = &track.meta;
    let mut names = within[..within.len().min(NAMES)].join(", ");
    if within.len() > NAMES {
        names += &format!(" and {} more", within.len() - NAMES);
    }
    Entry {
        kind: "track",
        title: meta.title.clone(),
        subtitle: meta.artist(),
        duration: meta.duration,
        url: meta.link.clone().unwrap_or_default(),
        thumbnail: meta.cover.as_deref().map(cover::thumbnail),
        explicit: meta.explicit,
        within: Some(names),
        ..Entry::default()
    }
}

// ---- On the disk -----------------------------------------------------------------------

#[derive(Serialize, Deserialize)]
struct File {
    version: u32,
    lists: Vec<SavedList>,
}

#[derive(Serialize, Deserialize)]
struct SavedList {
    #[serde(flatten)]
    listed: Listed,
    read: Option<SavedRead>,
}

#[derive(Serialize, Deserialize)]
struct SavedRead {
    mark: Option<String>,
    at: i64,
    partial: bool,
    tracks: Vec<Saved>,
}

/// What is kept of a track: enough to recognise it and to show it.
#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
struct Saved {
    #[serde(skip_serializing_if = "Option::is_none")]
    id: Option<String>,
    title: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    artists: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    album: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    isrc: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    duration: Option<f64>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    explicit: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    cover: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    link: Option<String>,
    /// The name of an upload, and who uploaded it.
    #[serde(skip_serializing_if = "Option::is_none")]
    upload: Option<(String, Option<String>)>,
}

impl Saved {
    fn of(track: &Track) -> Self {
        let meta = track.meta.clone();
        Self {
            id: track.id.clone(),
            title: meta.title,
            artists: meta.artists,
            album: meta.album,
            isrc: meta.isrc,
            duration: meta.duration,
            explicit: meta.explicit,
            cover: meta.cover,
            link: meta.link,
            upload: meta.upload.map(|upload| (upload.title, upload.by)),
        }
    }

    fn track(self) -> Track {
        let meta = TrackMeta {
            title: self.title,
            artists: self.artists,
            album: self.album,
            isrc: self.isrc,
            duration: self.duration,
            explicit: self.explicit,
            cover: self.cover,
            link: self.link,
            upload: self.upload.map(|(title, by)| Upload { title, by }),
            ..TrackMeta::default()
        };
        Track { id: self.id, meta }
    }
}

fn discard(path: &Path) {
    if let Err(err) = std::fs::remove_file(path)
        && err.kind() != std::io::ErrorKind::NotFound
    {
        tracing::warn!("could not remove {}: {err}", path.display());
    }
}

/// It can always be read again from the services, so a file that is no good does not matter.
fn open(path: &Path) -> Vec<Known> {
    let Ok(raw) = std::fs::read(path) else { return Vec::new() };
    let lists = match serde_json::from_slice::<File>(&raw) {
        Ok(file) if file.version == VERSION => file.lists,
        _ => {
            tracing::info!("{} is of no use any more", path.display());
            return Vec::new();
        }
    };
    let known = |saved: SavedList| Known {
        old: false,
        listed: saved.listed,
        read: saved
            .read
            .map(|r| Arc::new(Read::new(r.mark, r.at, r.partial, r.tracks.into_iter().map(Saved::track).collect()))),
    };
    lists.into_iter().map(known).collect()
}
