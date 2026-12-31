use std::path::{Path, PathBuf};

use crate::error::{Error, Result};
use crate::fsx::ensure_private_dir;

/// Where Crate keeps its own files. Deliberately the same folder the Python
/// releases used, so settings and accounts carry over.
#[derive(Debug, Clone)]
pub struct AppPaths {
    pub data: PathBuf,
    pub cache: PathBuf,
}

impl AppPaths {
    /// `CRATE_DATA_DIR` overrides everything (used by tests and portable setups).
    fn custom() -> Option<PathBuf> {
        std::env::var_os("CRATE_DATA_DIR").filter(|v| !v.is_empty()).map(PathBuf::from)
    }

    /// Is this a copy with a data folder of its own?
    pub fn is_isolated() -> bool {
        Self::custom().is_some()
    }

    pub fn discover() -> Result<Self> {
        if let Some(root) = Self::custom() {
            return Self::at(&root);
        }
        let missing = || Error::invalid("could not determine the application data folder");
        let (data, cache) = if cfg!(windows) {
            // platformdirs, which the Python releases used, nests author and app name. The
            // installer puts the program itself in the outer folder, so stay out of that.
            let data = dirs::data_local_dir().ok_or_else(missing)?.join("Crate").join("Crate");
            let cache = data.join("cache");
            (data, cache)
        } else {
            let data = dirs::data_dir().ok_or_else(missing)?.join("Crate");
            (data, dirs::cache_dir().ok_or_else(missing)?.join("Crate"))
        };
        Self { data, cache }.prepare()
    }

    pub fn at(root: &Path) -> Result<Self> {
        Self { data: root.join("data"), cache: root.join("cache") }.prepare()
    }

    fn prepare(self) -> Result<Self> {
        let own = [self.cookies_dir(), self.vault_dir(), self.collection(), self.work_dir()];
        for dir in [&self.data, &self.cache].into_iter().chain(&own) {
            ensure_private_dir(dir)?;
        }
        Ok(self)
    }

    pub fn settings(&self) -> PathBuf {
        self.data.join("settings.json")
    }
    pub fn playlists(&self) -> PathBuf {
        self.data.join("playlists.json")
    }
    pub fn history(&self) -> PathBuf {
        self.data.join("history.jsonl")
    }
    pub fn matches(&self) -> PathBuf {
        self.data.join("matches.jsonl")
    }
    pub fn collection(&self) -> PathBuf {
        self.data.join("collection")
    }
    pub fn cookies_index(&self) -> PathBuf {
        self.data.join("cookies_index.json")
    }
    pub fn cookies_dir(&self) -> PathBuf {
        self.data.join("cookies")
    }
    pub fn vault_dir(&self) -> PathBuf {
        self.data.join("vault")
    }
    pub fn tools_dir(&self) -> PathBuf {
        self.data.join("tools")
    }
    /// Scratch space on the local disk. Audio is fetched and converted here and only
    /// the finished file travels to the download folder, which may be a network share.
    pub fn work_dir(&self) -> PathBuf {
        self.cache.join("work")
    }
    pub fn ytdlp_cache(&self) -> PathBuf {
        self.cache.join("yt-dlp")
    }

    /// Remove leftovers of a previous run that was killed mid-download.
    pub fn clean_work_dir(&self) {
        let Ok(entries) = std::fs::read_dir(self.work_dir()) else { return };
        for entry in entries.flatten() {
            let path = entry.path();
            let removed = if path.is_dir() { std::fs::remove_dir_all(&path) } else { std::fs::remove_file(&path) };
            if let Err(err) = removed {
                tracing::warn!("could not clean up {}: {err}", path.display());
            }
        }
    }
}

pub fn default_download_dir() -> PathBuf {
    dirs::download_dir().or_else(dirs::home_dir).unwrap_or_else(|| PathBuf::from(".")).join("Crate")
}
