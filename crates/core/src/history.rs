//! What Crate has downloaded or come across before. With this, adding a list again only brings
//! in what is new, also after its files were renamed or moved somewhere else.
//!
//! This is kept in a file that is only ever added to; reading it tidies it up.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};

use serde::{Deserialize, Serialize};

use crate::error::Result;
use crate::journal::Journal;
use crate::model::TrackMeta;
use crate::naming::{song_key, track_stem};
use crate::platform::{Link, Platform, is_video_id};
use crate::util::now_ms;

/// Starts the keys that are made of artist and title.
pub const SONG: &str = "song:";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Record {
    /// Everything this is known by: "youtube:dQw4w9WgXcQ", "isrc:USUAN1100772", …
    keys: Vec<String>,
    pub file: PathBuf,
    /// When, in milliseconds.
    at: i64,
    /// Checksum of a file that Crate may want to write again.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sum: Option<String>,
}

impl Record {
    pub fn new(keys: Vec<String>, file: PathBuf) -> Self {
        Self { keys, file, at: now_ms(), sum: None }
    }

    pub fn with_sum(self, sum: String) -> Self {
        Self { sum: Some(sum), ..self }
    }

    pub fn is_there(&self) -> bool {
        self.file.metadata().is_ok_and(|m| m.is_file() && m.len() > 0)
    }
}

#[derive(Default)]
struct Index {
    by_key: HashMap<String, Arc<Record>>,
}

impl Index {
    fn insert(&mut self, record: Record) {
        let record = Arc::new(record);
        for key in &record.keys {
            self.by_key.insert(key.clone(), record.clone());
        }
    }

    /// Every record that is still good for something, oldest first.
    fn records(&self) -> Vec<&Record> {
        let mut seen = HashSet::new();
        let mut all: Vec<&Record> =
            self.by_key.values().filter(|r| seen.insert(Arc::as_ptr(r))).map(|r| r.as_ref()).collect();
        all.sort_by(|a, b| (a.at, &a.keys).cmp(&(b.at, &b.keys)));
        all
    }
}

pub struct History {
    journal: Journal,
    /// Read when it is needed for the first time.
    index: Mutex<Option<Index>>,
}

impl History {
    pub fn at(path: PathBuf) -> Self {
        Self { journal: Journal::at(path), index: Mutex::default() }
    }

    fn lock(&self) -> MutexGuard<'_, Option<Index>> {
        let mut index = self.index.lock().unwrap_or_else(|e| e.into_inner());
        if index.is_none() {
            *index = Some(self.read());
        }
        index
    }

    fn read(&self) -> Index {
        let mut index = Index::default();
        let (all, damaged) = self.journal.read();
        let lines = all.len();
        for record in all {
            index.insert(record);
        }
        let records = index.records();
        if damaged || lines > records.len() * 2 + 100 {
            self.journal.replace(&records);
        }
        tracing::debug!("{} songs were downloaded before", records.len());
        index
    }

    /// What is known under one of these keys, as long as it was saved below this folder:
    /// someone who chooses another folder wants to have the music there.
    pub fn find(&self, keys: &[String], root: &Path) -> Option<Arc<Record>> {
        let index = self.lock();
        let by_key = &index.as_ref()?.by_key;
        keys.iter().filter_map(|k| by_key.get(k)).find(|r| r.file.starts_with(root)).cloned()
    }

    /// Remember files. What is known already is not written down again.
    pub fn add(&self, records: Vec<Record>) {
        let mut index = self.lock();
        let Some(index) = index.as_mut() else { return };
        let mut new = Vec::new();
        for mut record in records {
            record.keys.sort();
            record.keys.dedup();
            let known = |key: &String| {
                index.by_key.get(key).is_some_and(|old| old.file == record.file && old.sum == record.sum)
            };
            if record.keys.iter().all(known) {
                continue;
            }
            // Songs are found under more and more names over time.
            let same_file = |key: &String| index.by_key.get(key).filter(|old| old.file == record.file);
            if let Some(old) = record.keys.iter().find_map(same_file) {
                record.keys = record.keys.iter().chain(&old.keys).cloned().collect();
                record.keys.sort();
                record.keys.dedup();
            }
            new.push(record.clone());
            index.insert(record);
        }
        self.journal.add(&new);
    }

    /// The number of songs it remembers.
    pub fn len(&self) -> usize {
        self.lock().as_ref().map_or(0, |index| index.records().iter().filter(|r| r.sum.is_none()).count())
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn forget(&self) -> Result<()> {
        let mut index = self.lock();
        self.journal.remove()?;
        *index = Some(Index::default());
        Ok(())
    }
}

/// Everything by which a track can be recognised later on, the most certain first. `page` is
/// where the audio comes from, if that is known.
pub fn keys(meta: Option<&TrackMeta>, page: Option<&str>) -> Vec<String> {
    let link = meta.and_then(|m| m.link.as_deref());
    let mut keys: Vec<String> = page.into_iter().chain(link).filter_map(page_key).collect();
    if let Some(meta) = meta {
        let isrc = meta.isrc.as_deref().unwrap_or_default().replace('-', "").to_ascii_uppercase();
        if isrc.len() == 12 && isrc.bytes().all(|b| b.is_ascii_alphanumeric()) {
            keys.push(format!("isrc:{isrc}"));
        }
        // Without an artist, a title says too little.
        if let Some(artist) = meta.artist() {
            let song = song_key(&track_stem(Some(&artist), &meta.title));
            if !song.is_empty() {
                keys.push(format!("{SONG}{song}"));
            }
        }
    }
    keys.dedup();
    keys
}

/// By which a list can be recognised; its address can have all kinds of things added to it.
pub fn list_key(link: Option<&Link>, title: &str) -> String {
    let Some(link) = link else { return format!("set:{title}") };
    let url = url::Url::parse(&link.url).ok();
    let path: Vec<&str> = match link.url.strip_prefix("spotify:") {
        Some(uri) => uri.split(':').collect(),
        None => {
            url.as_ref().and_then(url::Url::path_segments).into_iter().flatten().filter(|p| !p.is_empty()).collect()
        }
    };
    match (link.platform, &url) {
        (Platform::Youtube | Platform::YoutubeMusic, Some(url)) => {
            let list = url.query_pairs().find(|(k, _)| k == "list").map(|(_, v)| v.into_owned());
            format!("youtube:{}", list.unwrap_or_else(|| path.join("/")))
        }
        // The kind of list and its number, without a language in front of it.
        (Platform::Spotify | Platform::Tidal | Platform::Deezer, _) => {
            format!("{}:{}", link.platform.name().to_lowercase(), path[path.len().saturating_sub(2)..].join("/"))
        }
        (Platform::Soundcloud, _) => format!("soundcloud:{}", path.join("/").to_lowercase()),
        _ => link.url.clone(),
    }
}

/// The same page has many addresses.
fn page_key(url: &str) -> Option<String> {
    let link = Link::parse(url).ok()?;
    if link.platform == Platform::Spotify
        && let Some(id) = link.url.strip_prefix("spotify:track:")
    {
        return Some(format!("spotify:{id}"));
    }
    let canonical = link.canonical();
    let parsed = url::Url::parse(&canonical).ok()?;
    let path: Vec<&str> = parsed.path_segments()?.filter(|p| !p.is_empty()).collect();
    let after = |name: &str| path.iter().position(|p| *p == name).and_then(|at| path.get(at + 1)).copied();
    let id = match link.platform {
        Platform::Youtube | Platform::YoutubeMusic => {
            let id = parsed.query_pairs().find(|(k, _)| k == "v").map(|(_, v)| v.into_owned());
            return id.filter(|id| is_video_id(id)).map(|id| format!("youtube:{id}"));
        }
        Platform::Spotify => format!("spotify:{}", after("track")?),
        Platform::Tidal => format!("tidal:{}", after("track")?),
        Platform::Deezer => format!("deezer:{}", after("track")?),
        Platform::Soundcloud => format!("soundcloud:{}", path.join("/").to_lowercase()),
        _ => {
            let query = parsed.query().map(|q| format!("?{q}")).unwrap_or_default();
            format!("page:{}{}{query}", parsed.host_str()?, parsed.path().trim_end_matches('/'))
        }
    };
    Some(id)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_same_page_has_one_key() {
        let key = |url: &str| page_key(url).unwrap_or_default();
        for url in [
            "https://www.youtube.com/watch?v=dQw4w9WgXcQ&t=10",
            "https://youtu.be/dQw4w9WgXcQ?si=x",
            "https://music.youtube.com/watch?v=dQw4w9WgXcQ&list=RDAMVM1",
        ] {
            assert_eq!(key(url), "youtube:dQw4w9WgXcQ", "{url}");
        }
        assert_eq!(key("https://open.spotify.com/intl-nl/track/4uLU6?si=1"), "spotify:4uLU6");
        assert_eq!(key("spotify:track:4uLU6"), "spotify:4uLU6");
        assert_eq!(key("https://tidal.com/browse/track/77"), "tidal:77");
        assert_eq!(key("https://www.deezer.com/en/track/5"), "deezer:5");
        assert_eq!(key("https://soundcloud.com/Some-One/Track?in=x/sets/y"), "soundcloud:some-one/track");
        assert_eq!(key("https://someone.bandcamp.com/track/x/"), "page:someone.bandcamp.com/track/x");
        assert_eq!(key("https://radio.example/play?id=7#top"), "page:radio.example/play?id=7");
        assert_eq!(key("https://open.spotify.com/playlist/4uLU6"), "");
        assert_eq!(key("nothing"), "");
    }

    #[test]
    fn the_same_list_has_one_key() {
        let key = |url: &str| list_key(Some(&Link::parse(url).unwrap()), "My list");
        assert_eq!(key("https://open.spotify.com/playlist/37i9?si=ab"), "spotify:playlist/37i9");
        assert_eq!(key("https://open.spotify.com/intl-nl/playlist/37i9"), "spotify:playlist/37i9");
        assert_eq!(key("spotify:playlist:37i9"), "spotify:playlist/37i9");
        assert_eq!(key("https://www.deezer.com/en/playlist/9"), "deezer:playlist/9");
        assert_eq!(key("https://tidal.com/browse/playlist/ab-1?u"), "tidal:playlist/ab-1");
        assert_eq!(key("https://music.youtube.com/playlist?list=PL1&si=x"), "youtube:PL1");
        assert_eq!(key("https://www.youtube.com/watch?v=dQw4w9WgXcQ&list=PL1"), "youtube:PL1");
        assert_eq!(key("https://www.youtube.com/@Some/videos"), "youtube:@Some/videos");
        assert_eq!(key("https://soundcloud.com/Me/sets/Mix?si=1"), "soundcloud:me/sets/mix");
        assert_eq!(list_key(None, "My list"), "set:My list");
    }

    #[test]
    fn songs_are_known_by_their_codes_and_their_name() {
        let meta = TrackMeta {
            isrc: Some("us-uan-11-00772".into()),
            link: Some("https://www.deezer.com/track/5".into()),
            ..TrackMeta::new("Artist", "Title (feat. Somebody)")
        };
        let all = keys(Some(&meta), Some("https://youtu.be/dQw4w9WgXcQ"));
        assert_eq!(all[..3], ["youtube:dQw4w9WgXcQ", "deezer:5", "isrc:USUAN1100772"]);
        assert!(all.len() == 4 && all[3].starts_with("song:artist"), "{all:?}");
        assert!(keys(Some(&TrackMeta { title: "Intro".into(), ..TrackMeta::default() }), None).is_empty());
    }

    #[test]
    fn it_remembers_between_runs() {
        let dir = tempfile::tempdir().unwrap();
        let (root, path) = (dir.path().join("music"), dir.path().join("history.jsonl"));
        let key = |k: &str| vec![k.to_owned()];
        let record =
            |keys: &[&str], name: &str| Record::new(keys.iter().map(|k| (*k).to_owned()).collect(), root.join(name));
        let history = History::at(path.clone());
        assert!(history.is_empty() && !path.exists());
        history.add(vec![record(&["youtube:a", "song:a"], "A.mp3"), record(&["youtube:b"], "B.mp3")]);
        history.add(vec![record(&["youtube:b"], "B.mp3")]);
        let written = || std::fs::read_to_string(&path).unwrap();
        assert_eq!(written().lines().count(), 2, "nothing new, nothing written");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        }

        // The last line got lost halfway, and there is nonsense in the middle.
        std::fs::write(&path, written().replacen('\n', "\nnonsense\n", 1) + "{\"keys\":[\"youtube:c").unwrap();
        let history = History::at(path.clone());
        assert_eq!(history.len(), 2);
        assert_eq!(written().lines().count(), 2, "tidied up");
        let found = history.find(&key("song:a"), &root).unwrap();
        assert!(found.file.ends_with("A.mp3") && !found.is_there());
        assert!(history.find(&key("song:a"), &dir.path().join("elsewhere")).is_none());
        assert!(history.find(&key("youtube:c"), &root).is_none());

        // The same file under another name, and then the same name for another file.
        history.add(vec![record(&["spotify:a", "song:a"], "A.mp3")]);
        history.add(vec![record(&["youtube:b"], "Better/B.flac")]);
        let history = History::at(path.clone());
        assert_eq!(history.find(&key("spotify:a"), &root), history.find(&key("youtube:a"), &root));
        assert!(history.find(&key("youtube:b"), &root).unwrap().file.ends_with("B.flac"));
        assert_eq!(history.len(), 2);

        history.forget().unwrap();
        assert!(history.is_empty() && !path.exists());
        history.forget().unwrap();
    }

    #[test]
    fn a_long_history_is_quick() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("history.jsonl");
        let history = History::at(path.clone());
        let song = |n: u32, name: &str| Record::new(vec![format!("youtube:{n}"), format!("song:{n}")], name.into());
        history.add((0..20_000).map(|n| song(n, "/m/x.mp3")).collect());
        history.add((0..20_000).map(|n| song(n, "/m/y.mp3")).collect());
        let started = std::time::Instant::now();
        let history = History::at(path);
        assert_eq!(history.len(), 20_000);
        assert!(started.elapsed().as_secs() < 5, "{:?}", started.elapsed());
    }
}
