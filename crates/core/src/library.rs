//! Knows which songs are already in the download folder.
//!
//! The first look walks the whole tree in parallel; after that only folders that
//! changed are read again, so checking a large library (even on a network drive)
//! before every job costs next to nothing.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant, SystemTime};

use crate::naming::file_keys;

const AUDIO: [&str; 12] = ["mp3", "flac", "m4a", "opus", "wav", "ogg", "aac", "aiff", "aif", "alac", "wma", "webm"];
/// Refreshing more often than this is pointless; Crate's own files are added directly.
const FRESH: Duration = Duration::from_secs(3);
/// On a slow drive, spend at most this share of the time on looking: one part in twenty.
const EFFORT: u32 = 20;
/// Parallel reads. Mostly waiting on a disk or a network drive, so more than the number
/// of processor cores is fine.
const READERS: usize = 16;
const MAX_DEPTH: usize = 24;

#[derive(Clone)]
struct Folder {
    modified: SystemTime,
    /// When it was read; a change in the same instant might not show up in `modified`.
    read_at: SystemTime,
    songs: Arc<Vec<(String, PathBuf)>>,
    children: Arc<Vec<PathBuf>>,
}

#[derive(Default)]
struct Index {
    root: PathBuf,
    folders: HashMap<PathBuf, Folder>,
    songs: HashMap<String, PathBuf>,
}

#[derive(Default)]
pub struct Library {
    index: RwLock<Index>,
    /// The folder that was read, and until when that is good enough.
    fresh: tokio::sync::Mutex<Option<(PathBuf, Instant)>>,
}

impl Library {
    /// Bring the index up to date with what is on disk.
    pub async fn refresh(self: &Arc<Self>, root: &Path) {
        let mut fresh = self.fresh.lock().await;
        let began = Instant::now();
        if fresh.as_ref().is_some_and(|(dir, until)| dir == root && began < *until) {
            return;
        }
        let this = self.clone();
        let dir = root.to_owned();
        let _ = tokio::task::spawn_blocking(move || this.scan(&dir)).await;
        *fresh = Some((root.to_owned(), Instant::now() + FRESH.max(began.elapsed() * EFFORT)));
    }

    fn scan(&self, root: &Path) {
        let known = {
            let index = self.index.read().unwrap_or_else(|e| e.into_inner());
            if index.root == root { index.folders.clone() } else { HashMap::new() }
        };
        let started = Instant::now();
        let folders = Mutex::new(HashMap::new());
        match rayon::ThreadPoolBuilder::new().num_threads(READERS).build() {
            Ok(pool) => pool.scope(|scope| visit(scope, root.to_owned(), 0, &known, &folders)),
            Err(_) => rayon::scope(|scope| visit(scope, root.to_owned(), 0, &known, &folders)),
        }
        let folders = folders.into_inner().unwrap_or_else(|e| e.into_inner());
        let mut songs = HashMap::new();
        for folder in folders.values() {
            for (key, path) in folder.songs.iter() {
                songs.entry(key.clone()).or_insert_with(|| path.clone());
            }
        }
        tracing::debug!(
            "library: {} songs in {} folders ({} ms)",
            songs.len(),
            folders.len(),
            started.elapsed().as_millis()
        );
        *self.index.write().unwrap_or_else(|e| e.into_inner()) = Index { root: root.to_owned(), folders, songs };
    }

    /// Look up a song under any of these keys. The file is checked before it is
    /// reported: it may have been deleted a moment ago.
    pub fn find<'a>(&self, keys: impl IntoIterator<Item = &'a String>) -> Option<PathBuf> {
        let index = self.index.read().unwrap_or_else(|e| e.into_inner());
        keys.into_iter()
            .filter(|k| !k.is_empty())
            .find_map(|k| index.songs.get(k).filter(|p| p.metadata().is_ok_and(|m| m.is_file() && m.len() > 0)))
            .cloned()
    }

    /// Register a file Crate has just saved.
    pub fn add(&self, path: &Path) {
        let Some(stem) = path.file_stem() else { return };
        let mut index = self.index.write().unwrap_or_else(|e| e.into_inner());
        for key in file_keys(&stem.to_string_lossy()) {
            index.songs.insert(key, path.to_owned());
        }
    }

    pub fn len(&self) -> usize {
        self.index.read().unwrap_or_else(|e| e.into_inner()).songs.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

fn visit<'s>(
    scope: &rayon::Scope<'s>,
    dir: PathBuf,
    depth: usize,
    known: &'s HashMap<PathBuf, Folder>,
    out: &'s Mutex<HashMap<PathBuf, Folder>>,
) {
    let Some(folder) = read_folder(&dir, known.get(&dir)) else { return };
    let children = folder.children.clone();
    out.lock().unwrap_or_else(|e| e.into_inner()).insert(dir, folder);
    if depth < MAX_DEPTH {
        for child in children.iter().cloned() {
            scope.spawn(move |scope| visit(scope, child, depth + 1, known, out));
        }
    }
}

fn read_folder(dir: &Path, known: Option<&Folder>) -> Option<Folder> {
    let modified = dir.metadata().ok()?.modified().ok()?;
    if let Some(known) = known.filter(|k| k.modified == modified)
        // Some file systems only store whole seconds, or even two.
        && known.read_at.duration_since(modified).is_ok_and(|age| age > Duration::from_secs(3))
    {
        return Some(known.clone());
    }
    let read_at = SystemTime::now();
    let mut songs = Vec::new();
    let mut children = Vec::new();
    for entry in std::fs::read_dir(dir).ok()?.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.starts_with('.') {
            continue;
        }
        // Links are not followed: they can point in circles.
        let Ok(kind) = entry.file_type() else { continue };
        if kind.is_dir() {
            children.push(entry.path());
        } else if kind.is_file()
            && let Some((stem, ext)) = name.rsplit_once('.')
            && AUDIO.iter().any(|a| ext.eq_ignore_ascii_case(a))
        {
            songs.extend(file_keys(stem).map(|key| (key, entry.path())));
        }
    }
    Some(Folder { modified, read_at, songs: Arc::new(songs), children: Arc::new(children) })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::naming::song_key;

    fn touch(path: &Path) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, "x").unwrap();
    }

    async fn rescan(lib: &Arc<Library>, root: &Path) {
        *lib.fresh.lock().await = None;
        lib.refresh(root).await;
    }

    #[tokio::test]
    async fn finds_songs_anywhere_in_any_format() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        touch(&root.join("Daft Punk - One More Time.flac"));
        touch(&root.join("Sets/2024/03 - 米津玄師 - Lemon.mp3"));
        touch(&root.join("Artist - Notes.txt"));
        touch(&root.join(".trash/Gone - Song.mp3"));
        std::fs::write(root.join("Empty - File.mp3"), "").unwrap();
        let lib = Arc::new(Library::default());
        lib.refresh(root).await;
        let has = |name: &str| lib.find(&[song_key(name)]).is_some();
        assert!(has("daft punk - ONE more time"));
        assert!(has("米津玄師 - Lemon"));
        assert!(!has("Someone - Lemon") && !has("Artist - Notes") && !has("Gone - Song"));
        assert!(!has("Empty - File"), "a zero-byte leftover is not a song");
        assert!(!has(""));
    }

    #[tokio::test]
    async fn notices_changes() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let lib = Arc::new(Library::default());
        touch(&root.join("a/A - One.mp3"));
        lib.refresh(root).await;
        touch(&root.join("a/B - Two.mp3"));
        assert!(lib.find(&[song_key("B - Two")]).is_none());
        rescan(&lib, root).await;
        assert!(lib.find(&[song_key("B - Two")]).is_some());
        std::fs::remove_file(root.join("a/A - One.mp3")).unwrap();
        assert!(lib.find(&[song_key("A - One")]).is_none(), "checked against the disk");
        let saved = root.join("C - Three.mp3");
        touch(&saved);
        lib.add(&saved);
        assert_eq!(lib.find(&[song_key("C - Three")]), Some(saved));
    }

    /// Not a benchmark, but it does keep an accidental slowdown from going unnoticed.
    #[tokio::test]
    async fn large_libraries_are_quick() {
        let dir = tempfile::tempdir().unwrap();
        for album in 0..100 {
            let folder = dir.path().join(format!("Album {album}"));
            std::fs::create_dir(&folder).unwrap();
            for n in 0..50 {
                std::fs::write(folder.join(format!("Artist {album} - Song {n}.mp3")), "x").unwrap();
            }
        }
        let lib = Arc::new(Library::default());
        let started = Instant::now();
        lib.refresh(dir.path()).await;
        assert_eq!(lib.len(), 5000);
        assert!(started.elapsed() < Duration::from_secs(5), "{:?}", started.elapsed());
    }
}
