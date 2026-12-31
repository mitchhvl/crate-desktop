//! User settings: a small, human-readable JSON file. Secrets never go in here, they
//! live in the [vault](crate::vault).

use std::path::PathBuf;
use std::sync::{Arc, RwLock};

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use zeroize::Zeroizing;

use crate::error::{Error, Result};
use crate::fsx::write_private;
use crate::key::KeyNotation;
use crate::paths::default_download_dir;
use crate::source::AudioSource;
use crate::tidal::{BASICS, SCOPES};

/// Files without a version were written by the Python releases.
const VERSION: u64 = 3;

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Settings {
    pub download_dir: String,
    /// Where to get the audio of music that is only known by name.
    pub audio_source: AudioSource,
    /// Parallel tracks from YouTube, YouTube Music, Bandcamp and other sites.
    pub yt_concurrent: usize,
    pub soundcloud_concurrent: usize,
    /// Random pause between downloads from the same service, in seconds.
    pub sleep_min: f64,
    pub sleep_max: f64,
    pub fragment_downloads: usize,
    pub embed_cover: bool,
    /// Ask Deezer for the label, genre and so on of a track.
    pub look_up: bool,
    /// Measure tempo and key.
    pub measure: bool,
    pub key_notation: KeyNotation,
    /// Make a playlist file of every list, for DJ software.
    pub playlist_files: bool,
    pub spotify_client_id: String,
    pub tidal_client_id: String,
    pub tidal_redirect_uri: String,
    /// What to ask TIDAL for; some apps cannot get everything.
    pub tidal_scopes: Vec<String>,
    /// Size of everything in the window; 1 is normal.
    pub zoom: f64,
    pub show_logs: bool,
    pub account_prompt_dismissed: bool,
}

pub const DEFAULT_TIDAL_REDIRECT: &str = "http://127.0.0.1:8765/callback";

impl Default for Settings {
    fn default() -> Self {
        Self {
            download_dir: default_download_dir().to_string_lossy().into_owned(),
            audio_source: AudioSource::Ask,
            yt_concurrent: 4,
            soundcloud_concurrent: 3,
            sleep_min: 0.0,
            sleep_max: 2.0,
            fragment_downloads: 4,
            embed_cover: true,
            look_up: true,
            measure: true,
            key_notation: KeyNotation::Musical,
            playlist_files: true,
            spotify_client_id: String::new(),
            tidal_client_id: String::new(),
            tidal_redirect_uri: DEFAULT_TIDAL_REDIRECT.into(),
            tidal_scopes: BASICS.map(str::to_owned).to_vec(),
            zoom: 1.0,
            show_logs: false,
            account_prompt_dismissed: false,
        }
    }
}

/// A partial update from the UI. Unknown fields are an error rather than being ignored.
#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SettingsPatch {
    pub download_dir: Option<String>,
    pub audio_source: Option<AudioSource>,
    pub yt_concurrent: Option<usize>,
    pub soundcloud_concurrent: Option<usize>,
    pub sleep_min: Option<f64>,
    pub sleep_max: Option<f64>,
    pub fragment_downloads: Option<usize>,
    pub embed_cover: Option<bool>,
    pub look_up: Option<bool>,
    pub measure: Option<bool>,
    pub key_notation: Option<KeyNotation>,
    pub playlist_files: Option<bool>,
    pub spotify_client_id: Option<String>,
    pub tidal_client_id: Option<String>,
    pub tidal_redirect_uri: Option<String>,
    pub tidal_scopes: Option<Vec<String>>,
    pub zoom: Option<f64>,
    pub show_logs: Option<bool>,
    pub account_prompt_dismissed: Option<bool>,
}

fn is_client_id(s: &str) -> bool {
    s.len() <= 128 && s.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

impl Settings {
    fn validate(&self) -> Result<()> {
        let range = |name: &str, value: usize, max: usize| {
            if (1..=max).contains(&value) {
                Ok(())
            } else {
                Err(Error::invalid(format!("{name} must be between 1 and {max}.")))
            }
        };
        range("Parallel YouTube downloads", self.yt_concurrent, 8)?;
        range("Parallel SoundCloud downloads", self.soundcloud_concurrent, 8)?;
        range("Fragments per download", self.fragment_downloads, 16)?;
        for pause in [self.sleep_min, self.sleep_max] {
            if !(0.0..=60.0).contains(&pause) {
                return Err(Error::invalid("Pauses must be between 0 and 60 seconds."));
            }
        }
        if !(0.5..=2.0).contains(&self.zoom) {
            return Err(Error::invalid("The size must be between 50% and 200%."));
        }
        if self.sleep_max < self.sleep_min {
            return Err(Error::invalid("The longest pause must be at least as long as the shortest."));
        }
        if self.download_dir.trim().is_empty() || self.download_dir.len() > 4096 || self.download_dir.contains('\0') {
            return Err(Error::invalid("Choose a download folder."));
        }
        if !is_client_id(&self.spotify_client_id) {
            return Err(Error::invalid("That does not look like a Spotify Client ID."));
        }
        if !is_client_id(&self.tidal_client_id) {
            return Err(Error::invalid("That does not look like a TIDAL Client ID."));
        }
        crate::oauth::redirect::check(&self.tidal_redirect_uri)?;
        if self.tidal_scopes.is_empty() {
            return Err(Error::invalid("Choose at least one scope for TIDAL."));
        }
        if self.tidal_scopes.iter().any(|scope| !SCOPES.contains(&scope.as_str())) {
            return Err(Error::invalid("That is not a TIDAL scope Crate can use."));
        }
        Ok(())
    }

    fn apply(&mut self, patch: SettingsPatch) {
        macro_rules! set {
            ($($field:ident),+) => { $( if let Some(v) = patch.$field { self.$field = v; } )+ };
        }
        set!(
            download_dir,
            audio_source,
            yt_concurrent,
            soundcloud_concurrent,
            sleep_min,
            sleep_max,
            fragment_downloads,
            embed_cover,
            look_up,
            measure,
            key_notation,
            playlist_files,
            spotify_client_id,
            tidal_client_id,
            tidal_redirect_uri,
            tidal_scopes,
            zoom,
            show_logs,
            account_prompt_dismissed
        );
        for text in [
            &mut self.download_dir,
            &mut self.spotify_client_id,
            &mut self.tidal_client_id,
            &mut self.tidal_redirect_uri,
        ] {
            let trimmed = text.trim();
            if trimmed.len() != text.len() {
                *text = trimmed.to_owned();
            }
        }
        if self.tidal_redirect_uri.is_empty() {
            self.tidal_redirect_uri = DEFAULT_TIDAL_REDIRECT.into();
        }
    }
}

pub struct SettingsStore {
    path: PathBuf,
    current: RwLock<Arc<Settings>>,
}

/// What an old settings file contained that does not belong in there any more.
#[derive(Default)]
pub struct Legacy {
    pub spotify_client_secret: Option<Zeroizing<String>>,
}

impl SettingsStore {
    /// Load settings, keeping every field that is usable. One bad value costs you that
    /// value, never the whole file; an unreadable file is set aside, not overwritten.
    pub fn open(path: PathBuf) -> (Self, Legacy) {
        let mut legacy = Legacy::default();
        let mut settings = Settings::default();
        match std::fs::read(&path) {
            Ok(raw) => match serde_json::from_slice::<Map<String, Value>>(&raw) {
                Ok(map) => {
                    settings = from_map(&map);
                    legacy.spotify_client_secret = map
                        .get("spotify_client_secret")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .map(|s| Zeroizing::new(s.to_owned()));
                }
                Err(err) => {
                    let aside = path.with_extension("json.invalid");
                    tracing::warn!("settings.json is not valid ({err}); kept as {}", aside.display());
                    let _ = std::fs::rename(&path, &aside);
                }
            },
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => tracing::warn!("could not read settings.json: {err}"),
        }
        (Self { path, current: RwLock::new(Arc::new(settings)) }, legacy)
    }

    pub fn get(&self) -> Arc<Settings> {
        self.current.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub fn update(&self, patch: SettingsPatch) -> Result<Arc<Settings>> {
        // Hold the lock across the write so two quick changes cannot overtake each other.
        let mut current = self.current.write().unwrap_or_else(|e| e.into_inner());
        let mut next = Settings::clone(&current);
        next.apply(patch);
        next.validate()?;
        self.write(&next)?;
        *current = Arc::new(next);
        Ok(current.clone())
    }

    /// Rewrite the file in the current format. Called once the secrets of an old file
    /// are safe in the vault: this is what removes them from disk.
    pub fn rewrite(&self) -> Result<()> {
        let current = self.current.write().unwrap_or_else(|e| e.into_inner());
        self.write(&current)
    }

    fn write(&self, settings: &Settings) -> Result<()> {
        #[derive(Serialize)]
        struct File<'a> {
            version: u64,
            #[serde(flatten)]
            settings: &'a Settings,
        }
        let json = serde_json::to_vec_pretty(&File { version: VERSION, settings })
            .map_err(|e| Error::invalid(format!("could not save settings: {e}")))?;
        write_private(&self.path, &json)
    }
}

fn from_map(map: &Map<String, Value>) -> Settings {
    let mut s = Settings::default();

    /// Take over one field if it has the right type and the result still validates.
    fn field<T: DeserializeOwned + Clone>(
        map: &Map<String, Value>,
        settings: &mut Settings,
        key: &str,
        slot: impl Fn(&mut Settings) -> &mut T,
    ) {
        let Some(raw) = map.get(key) else { return };
        let Ok(value) = T::deserialize(raw) else {
            tracing::warn!("ignoring invalid setting “{key}”");
            return;
        };
        let previous = std::mem::replace(slot(settings), value);
        if settings.validate().is_err() {
            tracing::warn!("ignoring out-of-range setting “{key}”");
            *slot(settings) = previous;
        }
    }

    field(map, &mut s, "download_dir", |s| &mut s.download_dir);
    field(map, &mut s, "audio_source", |s| &mut s.audio_source);
    field(map, &mut s, "yt_concurrent", |s| &mut s.yt_concurrent);
    field(map, &mut s, "soundcloud_concurrent", |s| &mut s.soundcloud_concurrent);
    // The upper bound goes first: a file with min 5 and max 10 is valid as a pair,
    // but min 5 is not valid next to the default maximum of 2.
    field(map, &mut s, "sleep_max", |s| &mut s.sleep_max);
    field(map, &mut s, "sleep_min", |s| &mut s.sleep_min);
    field(map, &mut s, "fragment_downloads", |s| &mut s.fragment_downloads);
    field(map, &mut s, "embed_cover", |s| &mut s.embed_cover);
    field(map, &mut s, "look_up", |s| &mut s.look_up);
    field(map, &mut s, "measure", |s| &mut s.measure);
    field(map, &mut s, "key_notation", |s| &mut s.key_notation);
    field(map, &mut s, "playlist_files", |s| &mut s.playlist_files);
    field(map, &mut s, "spotify_client_id", |s| &mut s.spotify_client_id);
    field(map, &mut s, "tidal_client_id", |s| &mut s.tidal_client_id);
    field(map, &mut s, "tidal_redirect_uri", |s| &mut s.tidal_redirect_uri);
    let version = map.get("version").and_then(Value::as_u64).unwrap_or(1);
    // Before version 3, Crate asked for everything it knew, which TIDAL refuses unless the
    // user switched on all of it.
    if version >= 3 {
        field(map, &mut s, "tidal_scopes", |s| &mut s.tidal_scopes);
    }
    field(map, &mut s, "zoom", |s| &mut s.zoom);
    field(map, &mut s, "show_logs", |s| &mut s.show_logs);
    field(map, &mut s, "account_prompt_dismissed", |s| &mut s.account_prompt_dismissed);

    if version < 2 {
        // These used to count whole jobs and now count tracks. Someone who never touched
        // the old defaults gets the new ones; a deliberate choice is left alone.
        let new = Settings::default();
        if s.yt_concurrent == 3 {
            s.yt_concurrent = new.yt_concurrent;
        }
        if s.soundcloud_concurrent == 2 {
            s.soundcloud_concurrent = new.soundcloud_concurrent;
        }
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    fn open(json: &str) -> (tempfile::TempDir, SettingsStore, Legacy) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        std::fs::write(&path, json).unwrap();
        let (store, legacy) = SettingsStore::open(path);
        (dir, store, legacy)
    }

    #[test]
    fn python_settings_carry_over_and_lose_the_secret() {
        let (dir, store, legacy) = open(
            r#"{"download_dir":"/Volumes/x/library","yt_concurrent":3,"spotify_concurrent":6,
                "soundcloud_concurrent":2,"sleep_min":3.0,"sleep_max":7.5,"fragment_downloads":8,
                "embed_cover":false,"spotify_client_id":"abc123","spotify_client_secret":"s3cret",
                "show_logs":true,"account_prompt_dismissed":true}"#,
        );
        let s = store.get();
        assert_eq!(s.download_dir, "/Volumes/x/library");
        assert_eq!((s.yt_concurrent, s.soundcloud_concurrent), (4, 3));
        assert_eq!((s.sleep_min, s.sleep_max, s.fragment_downloads), (3.0, 7.5, 8));
        assert!(!s.embed_cover && s.show_logs && s.account_prompt_dismissed);
        assert_eq!(legacy.spotify_client_secret.unwrap().as_str(), "s3cret");

        store.rewrite().unwrap();
        let on_disk = std::fs::read_to_string(dir.path().join("settings.json")).unwrap();
        assert!(!on_disk.contains("s3cret") && !on_disk.contains("secret"), "{on_disk}");
        let (again, legacy) = SettingsStore::open(dir.path().join("settings.json"));
        assert_eq!(*again.get(), *s);
        assert!(legacy.spotify_client_secret.is_none());
    }

    #[test]
    fn one_bad_value_does_not_cost_the_rest() {
        let (_dir, store, _) = open(r#"{"version":2,"yt_concurrent":99,"embed_cover":"yes","fragment_downloads":2}"#);
        let s = store.get();
        assert_eq!(s.yt_concurrent, Settings::default().yt_concurrent);
        assert!(s.embed_cover);
        assert_eq!(s.fragment_downloads, 2);
    }

    #[test]
    fn a_broken_file_is_kept_aside() {
        let (dir, store, _) = open("{not json");
        assert_eq!(*store.get(), Settings::default());
        assert_eq!(std::fs::read_to_string(dir.path().join("settings.json.invalid")).unwrap(), "{not json");
    }

    #[test]
    fn updates_are_validated_and_persisted() {
        let (dir, store, _) = open("{}");
        let patch = |json: &str| serde_json::from_str::<SettingsPatch>(json).unwrap();
        assert!(store.update(patch(r#"{"yt_concurrent":0}"#)).is_err());
        assert!(store.update(patch(r#"{"sleep_min":5}"#)).is_err());
        assert!(store.update(patch(r#"{"spotify_client_id":"a b; rm"}"#)).is_err());
        assert!(store.update(patch(r#"{"tidal_redirect_uri":"http://evil.example/cb"}"#)).is_err());
        assert!(store.update(patch(r#"{"tidal_scopes":["playlists.read","r_usr"]}"#)).is_err());
        assert!(store.update(patch(r#"{"tidal_scopes":[]}"#)).is_err());
        assert!(store.update(patch(r#"{"zoom":0.1}"#)).is_err());
        assert!(serde_json::from_str::<SettingsPatch>(r#"{"nope":1}"#).is_err());
        assert!(serde_json::from_str::<SettingsPatch>(r#"{"audio_source":"tidal"}"#).is_err());
        assert_eq!(store.get().audio_source, AudioSource::Ask);
        store
            .update(patch(r#"{"yt_concurrent":6,"tidal_client_id":"  AbC-1  ","audio_source":"soundcloud"}"#))
            .unwrap();
        store.update(patch(r#"{"tidal_scopes":["search.read"]}"#)).unwrap();
        let (again, _) = SettingsStore::open(dir.path().join("settings.json"));
        assert_eq!((again.get().yt_concurrent, again.get().audio_source), (6, AudioSource::Soundcloud));
        assert_eq!(
            (again.get().tidal_client_id.as_str(), &again.get().tidal_scopes[..]),
            ("AbC-1", &["search.read".to_owned()][..])
        );
    }

    #[test]
    fn older_versions_asked_tidal_for_too_much() {
        let all = r#"{"version":2,"tidal_client_id":"x",
            "tidal_scopes":["user.read","playlists.read","playlists.write","collection.read","search.read"]}"#;
        let (_dir, store, _) = open(all);
        assert_eq!(store.get().tidal_scopes, ["playlists.read", "playlists.write", "collection.read"]);
        assert_eq!(store.get().tidal_client_id, "x");
    }
}
