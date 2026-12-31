//! The engine as the app sees it: one object that owns everything, answers requests and
//! reports changes.

use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;

use crate::cookies::{self, AddReport, Cookie, CookieView};
use crate::core::{Core, PATIENT_CHECK, QUICK_CHECK};
use crate::cover;
use crate::error::{Error, Result};
use crate::fsx::check_download_dir;
use crate::innertube::Hit;
use crate::logs::{LogBuffer, LogLine};
use crate::model::{Entry, LibraryPage, Shelf};
use crate::oauth::{Account, Login, Profile};
use crate::paths::AppPaths;
use crate::platform::{Link, Platform};
use crate::playlists::{
    Copier, CopyId, CopyView, Hits, PairView, Place, Plan, Progress, RoundChange, RoundView, RowChanges, Service,
};
use crate::queue::{JobId, JobView, Options, Queue, TrackView};
use crate::scan::{ScanId, ScanView, Scanner};
use crate::settings::{Settings, SettingsPatch};
use crate::source::{self, AudioSource, SourceView};
use crate::spotify::Credentials;
use crate::tools::{ToolKind, ToolView};
use crate::ytdlp::YtDlp;

/// Changes are collected for this long, so a hundred progress ticks become one update.
/// Short enough to look immediate, long enough to cost nothing.
const BATCH: Duration = Duration::from_millis(80);

#[derive(Debug, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Event {
    Jobs {
        jobs: Vec<JobView>,
        removed: Vec<JobId>,
    },
    /// Changed tracks of a job whose track list is open.
    Tracks {
        job: JobId,
        tracks: Vec<TrackView>,
    },
    Scans {
        scans: Vec<ScanView>,
        removed: Vec<ScanId>,
    },
    Copies {
        copies: Vec<CopyView>,
        removed: Vec<CopyId>,
    },
    /// Changed tracks of a playlist copy whose track list is open.
    CopyRows(RowChanges),
    /// Playlists that belong together.
    Pairs {
        pairs: Vec<PairView>,
        plans: Vec<Plan>,
    },
    /// Syncing all of them.
    Round(RoundChange),
    /// How far Crate is with reading the user's playlists, for searching in them.
    Reading {
        service: Service,
        #[serde(flatten)]
        progress: Progress,
    },
    Logs {
        lines: Vec<LogLine>,
    },
    Accounts {
        accounts: Accounts,
    },
    Install {
        tool: ToolKind,
        progress: f64,
    },
}

type Sink = Box<dyn Fn(Event) + Send + Sync>;

/// Everything the UI needs to draw itself from scratch.
#[derive(Debug, Serialize)]
pub struct Snapshot {
    pub version: &'static str,
    pub os: &'static str,
    pub settings: Settings,
    pub accounts: Accounts,
    pub jobs: Vec<JobView>,
    pub scans: Vec<ScanView>,
    pub copies: Vec<CopyView>,
    pub pairs: Vec<PairView>,
    pub plans: Vec<Plan>,
    pub round: Option<RoundView>,
}

#[derive(Debug, Serialize)]
pub struct Accounts {
    pub cookies: Vec<CookieView>,
    pub spotify: LinkedAccount,
    /// Are there keys that work without signing in?
    pub spotify_keys: bool,
    pub tidal: LinkedAccount,
    /// Where audio can come from, and how good it is with these accounts.
    pub sources: Vec<SourceView>,
    /// Where the key that protects all of this is kept, such as "macOS Keychain".
    pub keeper: &'static str,
}

#[derive(Debug, Serialize)]
pub struct LinkedAccount {
    pub linked: bool,
    /// The service does not accept it any more; the user has to sign in again.
    pub ended: bool,
    pub signing_in: bool,
    pub profile: Option<Profile>,
    /// What the user allowed, if that is known.
    pub scopes: Option<Vec<String>>,
}

impl LinkedAccount {
    async fn of(account: &Account) -> Self {
        Self {
            linked: account.is_linked(),
            ended: account.is_ended(),
            signing_in: account.is_signing_in(),
            profile: account.known_profile().await,
            scopes: account.known_scopes().await,
        }
    }
}

#[derive(Debug, Default, Serialize)]
pub struct Added {
    pub count: usize,
    /// Links that could not be added, with the reason.
    pub refused: Vec<String>,
    /// Nothing was added yet: the user has to say where the audio should come from.
    pub choose_source: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Source {
    Youtube,
    YoutubeMusic,
    Spotify,
    Tidal,
    Deezer,
    Soundcloud,
}

impl Source {
    /// Whose playlists the user has there.
    fn service(self) -> Service {
        match self {
            // Both show the same ones.
            Self::Youtube | Self::YoutubeMusic => Service::YoutubeMusic,
            Self::Spotify => Service::Spotify,
            Self::Tidal => Service::Tidal,
            Self::Deezer => Service::Deezer,
            Self::Soundcloud => Service::Soundcloud,
        }
    }
}

pub struct Engine {
    pub core: Arc<Core>,
    pub queue: Arc<Queue>,
    pub scanner: Arc<Scanner>,
    pub copier: Arc<Copier>,
    sink: Mutex<Option<Sink>>,
    /// Next log line to send, while the Logs tab is open.
    logs_from: Mutex<Option<u64>>,
    installing: Mutex<Option<(ToolKind, f64)>>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

impl Engine {
    /// Must be called inside a Tokio runtime. Returns at once; slower work, such as
    /// looking for yt-dlp and ffmpeg, continues in the background.
    pub fn start(paths: AppPaths, logs: LogBuffer) -> Result<Arc<Self>> {
        let (core, legacy) = Core::open(paths, logs)?;
        let engine = Arc::new(Self {
            queue: Queue::new(core.clone()),
            scanner: Scanner::new(core.clone()),
            copier: Copier::new(core.clone()),
            core: core.clone(),
            sink: Mutex::default(),
            logs_from: Mutex::default(),
            installing: Mutex::default(),
        });
        tokio::spawn(async move {
            let cleaner = core.clone();
            let _ = tokio::task::spawn_blocking(move || cleaner.paths.clean_work_dir()).await;
            tokio::join!(core.tools.discover(), async {
                core.migrate(legacy).await;
                core.check_accounts().await;
            });
        });
        let this = engine.clone();
        tokio::spawn(async move {
            loop {
                this.core.changed.notified().await;
                if this.core.accounts_changed.swap(false, Ordering::Relaxed) {
                    let accounts = this.accounts().await;
                    this.send(Event::Accounts { accounts });
                }
                this.flush();
                tokio::time::sleep(BATCH).await;
            }
        });
        Ok(engine)
    }

    // ---- Keeping the UI up to date ---------------------------------------------------

    /// Send everything that changes from now on to `sink`, and return how things stand.
    pub async fn subscribe(&self, sink: impl Fn(Event) + Send + Sync + 'static) -> Snapshot {
        *lock(&self.logs_from) = None;
        *lock(&self.sink) = Some(Box::new(sink));
        let (pairs, plans) = self.copier.pairs();
        Snapshot {
            version: env!("CARGO_PKG_VERSION"),
            os: std::env::consts::OS,
            settings: Settings::clone(&self.core.settings.get()),
            accounts: self.accounts().await,
            jobs: self.queue.list(),
            scans: self.scanner.list(),
            copies: self.copier.list(),
            pairs,
            plans,
            round: self.copier.round(),
        }
    }

    fn send(&self, event: Event) {
        if let Some(send) = lock(&self.sink).as_ref() {
            send(event);
        }
    }

    fn flush(&self) {
        let sink = lock(&self.sink);
        let Some(send) = sink.as_ref() else { return };
        if let Some(changes) = self.queue.take_changes() {
            if !changes.jobs.is_empty() || !changes.removed.is_empty() {
                send(Event::Jobs { jobs: changes.jobs, removed: changes.removed });
            }
            for (job, tracks) in changes.tracks {
                send(Event::Tracks { job, tracks });
            }
        }
        if let Some((scans, removed)) = self.scanner.take_changes() {
            send(Event::Scans { scans, removed });
        }
        if let Some(changes) = self.copier.take_changes() {
            send(Event::Copies { copies: changes.copies, removed: changes.removed });
            for rows in changes.rows {
                send(Event::CopyRows(rows));
            }
        }
        if let Some((pairs, plans)) = self.copier.take_pairs() {
            send(Event::Pairs { pairs, plans });
        }
        if let Some(round) = self.copier.take_round() {
            send(Event::Round(round));
        }
        for (service, progress) in self.copier.collection.take_news() {
            send(Event::Reading { service, progress });
        }
        if let Some((tool, progress)) = lock(&self.installing).take() {
            send(Event::Install { tool, progress });
        }
        if let Some(from) = lock(&self.logs_from).as_mut() {
            let (lines, next) = self.core.logs.since(*from);
            *from = next;
            if !lines.is_empty() {
                send(Event::Logs { lines });
            }
        }
    }

    /// Start (or stop) sending log lines; returns what is already there.
    pub fn watch_logs(&self, on: bool) -> Vec<LogLine> {
        let mut from = lock(&self.logs_from);
        if !on {
            *from = None;
            return Vec::new();
        }
        let (lines, next) = self.core.logs.since(0);
        *from = Some(next);
        lines
    }

    pub async fn accounts(&self) -> Accounts {
        Accounts {
            cookies: self.core.cookies.list(),
            spotify: LinkedAccount::of(&self.core.spotify.account).await,
            spotify_keys: self.core.has_spotify_secret() && !self.core.settings.get().spotify_client_id.is_empty(),
            tidal: LinkedAccount::of(&self.core.tidal.account).await,
            sources: source::views(&self.core.cookies),
            keeper: self.core.vault.keeper(),
        }
    }

    /// The account at a service that lets apps sign in the official way.
    pub fn account(&self, platform: Platform) -> Result<&Account> {
        match platform {
            Platform::Spotify => Ok(&self.core.spotify.account),
            Platform::Tidal => Ok(&self.core.tidal.account),
            _ => Err(Error::NotFound("This account")),
        }
    }

    // ---- Downloads -------------------------------------------------------------------

    /// Queue one or more links, separated by spaces or line breaks.
    pub async fn add_links(&self, text: &str, options: &Options) -> Result<Added> {
        const MOST: usize = 500;
        let links: Vec<_> = text.split_whitespace().take(MOST + 1).collect();
        if links.is_empty() {
            return Err(Error::invalid("Paste a link first."));
        }
        if links.len() > MOST {
            return Err(Error::invalid(format!("That is more than {MOST} links at once.")));
        }
        if self.must_choose(options)
            && links.iter().any(|link| self.queue.check(link).is_ok_and(|l| l.platform.is_matched()))
        {
            return Ok(Added { choose_source: true, ..Added::default() });
        }
        let mut added = Added::default();
        for link in &links {
            match self.queue.add_link(link, options) {
                Ok(_) => added.count += 1,
                Err(err) if links.len() == 1 => return Err(err),
                Err(err) => added.refused.push(format!("{link}: {err}")),
            }
        }
        if added.count == 0 {
            return Err(Error::invalid(added.refused.join("\n")));
        }
        Ok(added)
    }

    /// The source of the audio is for the user to decide, but they have not yet.
    fn must_choose(&self, options: &Options) -> bool {
        options.source.unwrap_or(self.core.settings.get().audio_source) == AudioSource::Ask
    }

    /// Queue the chosen tracks of a scanned DJ set.
    pub async fn add_scan(&self, scan: ScanId, chosen: &[usize], options: &Options) -> Result<Added> {
        let (title, tracks) = self.scanner.selection(scan, chosen)?;
        if !tracks.is_empty() && self.must_choose(options) {
            return Ok(Added { choose_source: true, ..Added::default() });
        }
        self.queue.add_tracks(&title, tracks, options)?;
        Ok(Added { count: 1, ..Added::default() })
    }

    pub async fn search(&self, source: Source, query: &str) -> Result<Vec<Entry>> {
        let query = query.trim();
        if query.is_empty() {
            return Err(Error::invalid("Type something to search for."));
        }
        let entries = |hits: Vec<Hit>| hits.into_iter().map(entry).collect();
        match source {
            Source::Youtube => self.core.tube.videos(query).await.map(entries),
            Source::YoutubeMusic => self.core.tube.songs(query).await.map(entries),
            Source::Tidal => self.core.tidal.search(query).await,
            Source::Deezer => self.core.deezer.search(query).await,
            Source::Soundcloud => {
                let ytdlp = YtDlp::new(self.core.tools.ready().await, self.core.paths.ytdlp_cache());
                ytdlp.soundcloud(query, &CancellationToken::new()).await.map(entries)
            }
            Source::Spotify => {
                let credentials = self.core.spotify_credentials().await?;
                self.core.spotify.search(query, credentials.as_ref()).await
            }
        }
    }

    /// The user's own playlists or albums at a service.
    pub async fn shelf(&self, source: Source, shelf: Shelf, cursor: Option<&str>) -> Result<LibraryPage> {
        if (source, shelf) == (Source::Soundcloud, Shelf::Own) {
            // Crate leaves the others there alone.
            let entry = |place: Place| Entry {
                kind: "playlist",
                title: place.title.unwrap_or_else(|| "Playlist".into()),
                url: place.url,
                ..Entry::default()
            };
            let entries = self.copier.made_at(Service::Soundcloud).into_iter().map(entry).collect();
            return Ok(LibraryPage { entries, next: None });
        }
        source.service().shelf(&self.core, shelf, cursor).await
    }

    /// Search in the playlists of the user. Answers with what is known, and has a look at what
    /// changed in the meantime. `thorough` is for SoundCloud, where finding out what is in a
    /// playlist takes a question for every track.
    pub async fn search_own(&self, source: Source, query: &str, thorough: bool) -> Hits {
        let service = source.service();
        self.copier.collection.refresh(&self.core, service, thorough || service != Service::Soundcloud);
        self.copier.collection.search(service, query).await
    }

    // ---- Settings and accounts -------------------------------------------------------

    pub async fn update_settings(&self, patch: SettingsPatch) -> Result<Settings> {
        if let Some(dir) = patch.download_dir.as_deref().map(str::trim).filter(|d| !d.is_empty()) {
            usable(PathBuf::from(dir)).await?;
        }
        let settings = self.core.settings.update(patch)?;
        // Limits may have gone up.
        self.queue.pump();
        Ok(Settings::clone(&settings))
    }

    /// How many songs Crate remembers having downloaded.
    pub async fn history_size(&self) -> usize {
        let history = self.core.history.clone();
        tokio::task::spawn_blocking(move || history.len()).await.unwrap_or_default()
    }

    /// From now on, only what is in the download folder counts as downloaded.
    pub async fn forget_history(&self) -> Result<()> {
        let history = self.core.history.clone();
        tokio::task::spawn_blocking(move || history.forget()).await.map_err(|_| Error::Cancelled)?
    }

    /// The folder downloads go to, after making sure that it exists.
    pub async fn download_dir(&self) -> Result<PathBuf> {
        usable(PathBuf::from(&self.core.settings.get().download_dir)).await
    }

    /// Take over the cookies of one site from a `cookies.txt`, and see if they still work.
    pub async fn add_cookies(&self, site: Platform, text: &str) -> Result<AddReport> {
        let mut report = self.core.cookies.add(Some(site), "", text).await?;
        self.look_again(site);
        let check = self.core.check_account(site, PATIENT_CHECK).await;
        if report.warning.is_none() && matches!(check, Err(Error::SignedOut(_))) {
            report.warning = Some(format!(
                "{} does not accept this sign-in any more. Browsers renew it while you use the site, and then the file \
                 stops working. Sign in in a private window, export the cookies there and close it right away.",
                site.name()
            ));
        }
        Ok(report)
    }

    /// Cookies from the sign-in window. Returns whether they make the user signed in.
    pub async fn accept_cookies(&self, site: Platform, cookies: Vec<Cookie>) -> Result<bool> {
        if !cookies::is_sign_in(site, &cookies) || !self.core.cookies.accept(site, cookies).await? {
            return Ok(false);
        }
        self.look_again(site);
        // Whose account it is, is nice to know, but not worth a long wait. If there is no
        // answer now, Crate asks again later on.
        let _ = self.core.check_account(site, QUICK_CHECK).await;
        Ok(self.core.cookies.is_signed_in(site))
    }

    pub fn remove_cookies(&self, platform: Platform) -> Result<()> {
        self.core.cookies.remove(platform)?;
        self.forget_playlists(platform);
        Ok(())
    }

    /// Sign out of a service that lets apps sign in the official way.
    pub async fn sign_out(&self, platform: Platform) -> Result<()> {
        self.account(platform)?.unlink().await?;
        self.forget_playlists(platform);
        Ok(())
    }

    /// What the user has there is no business of whoever uses Crate next.
    fn forget_playlists(&self, platform: Platform) {
        if let Some(service) = Service::of(platform) {
            self.copier.collection.forget(service);
        }
    }

    /// Someone signed in, maybe someone else than before.
    fn look_again(&self, platform: Platform) {
        if let Some(service) = Service::of(platform) {
            self.copier.collection.look_again(service);
        }
    }

    /// Check the credentials with Spotify and keep them if they work.
    pub async fn set_spotify(&self, id: &str, secret: &str) -> Result<()> {
        let (id, secret) = (id.trim(), secret.trim());
        if id.is_empty() || secret.is_empty() {
            return Err(Error::invalid("Fill in both the Client ID and the Client Secret."));
        }
        let credentials = Credentials { id: id.into(), secret: secret.to_owned().into() };
        self.core.spotify.verify(&credentials).await?;
        self.core.settings.update(SettingsPatch { spotify_client_id: Some(id.into()), ..Default::default() })?;
        self.core.set_spotify_secret(Some(secret)).await
    }

    pub async fn remove_spotify(&self) -> Result<()> {
        self.core.set_spotify_secret(None).await?;
        self.core.settings.update(SettingsPatch { spotify_client_id: Some(String::new()), ..Default::default() })?;
        Ok(())
    }

    /// Sign in to Spotify; `open` shows the sign-in page in the browser.
    pub async fn spotify_login(&self, client_id: &str, open: impl FnOnce(&str) -> Result<()>) -> Result<()> {
        let patch = SettingsPatch { spotify_client_id: Some(client_id.into()), ..Default::default() };
        let before = self.core.settings.get();
        let settings = self.core.settings.update(patch)?;
        if before.spotify_client_id != settings.spotify_client_id {
            // The secret belongs to the previous app.
            self.core.set_spotify_secret(None).await?;
        }
        self.core.spotify.login(&settings.spotify_client_id, open).await?;
        self.look_again(Platform::Spotify);
        Ok(())
    }

    /// Sign in to TIDAL; `open` shows the sign-in page in the browser.
    pub async fn tidal_login(
        &self,
        client_id: &str,
        redirect_uri: &str,
        scopes: Vec<String>,
        open: impl FnOnce(&str) -> Result<()>,
    ) -> Result<()> {
        let settings = self.core.settings.update(SettingsPatch {
            tidal_client_id: Some(client_id.into()),
            tidal_redirect_uri: Some(redirect_uri.into()),
            tidal_scopes: Some(scopes),
            ..Default::default()
        })?;
        let login = Login {
            client_id: &settings.tidal_client_id,
            redirect_uri: &settings.tidal_redirect_uri,
            scopes: &settings.tidal_scopes.join(" "),
        };
        self.core.tidal.login(login, open).await?;
        self.look_again(Platform::Tidal);
        Ok(())
    }

    // ---- Tools -----------------------------------------------------------------------

    pub async fn tools(&self) -> Vec<ToolView> {
        self.core.tools.ready().await;
        self.core.tools.view()
    }

    pub async fn install_tool(&self, kind: ToolKind) -> Result<Vec<ToolView>> {
        let report = |progress| {
            *lock(&self.installing) = Some((kind, progress));
            self.core.changed.notify_one();
        };
        let result = self.core.tools.install(kind, report).await;
        // Also after a failure: progress that arrives later would look like it is still going.
        lock(&self.installing).take();
        result.map(|_| self.core.tools.view())
    }

    // ---- Links to open in the browser ------------------------------------------------

    /// Only pages of the services Crate works with; the UI cannot open anything else.
    pub fn checked_link(&self, url: &str) -> Result<String> {
        let link = Link::parse(url)?;
        if link.platform == Platform::Unknown {
            return Err(Error::invalid("This link does not belong to a supported service."));
        }
        Ok(link.url)
    }

    /// Search page for a track found in a DJ set.
    pub fn scan_track_link(&self, scan: ScanId, index: usize) -> Result<String> {
        let (_, tracks) = self.scanner.selection(scan, &[index])?;
        let track = tracks.first().ok_or(Error::NotFound("This track"))?;
        let query = format!("{} {}", track.artist().unwrap_or_default(), track.title);
        url::Url::parse_with_params("https://www.youtube.com/results", [("search_query", query.trim())])
            .map(String::from)
            .map_err(|_| Error::NotFound("This track"))
    }

    /// Is there work that closing the app would interrupt?
    pub fn is_busy(&self) -> bool {
        self.queue.active_jobs() + self.scanner.active() + self.copier.active() > 0
    }

    /// Stop everything and clean up. Blocks for a moment.
    pub fn shutdown(&self) {
        *lock(&self.sink) = None;
        self.core.tidal.account.cancel_login();
        self.core.spotify.account.cancel_login();
        self.queue.shutdown();
        self.scanner.shutdown();
        self.copier.shutdown();
        crate::process::wait_for_all(Duration::from_secs(2));
        self.core.paths.clean_work_dir();
    }
}

async fn usable(dir: PathBuf) -> Result<PathBuf> {
    tokio::task::spawn_blocking(move || check_download_dir(&dir).map(|()| dir))
        .await
        .map_err(|_| Error::invalid("could not check the folder"))?
}

fn entry(hit: Hit) -> Entry {
    Entry {
        kind: "track",
        url: hit.url(),
        title: hit.title,
        subtitle: Some(hit.artists.join(", ")).filter(|a| !a.is_empty()),
        duration: hit.duration,
        thumbnail: hit.thumbnail.as_deref().map(cover::thumbnail),
        views: hit.views,
        explicit: hit.explicit,
        ..Entry::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn requests_from_the_ui() {
        let dir = tempfile::tempdir().unwrap();
        let engine = Engine::start(AppPaths::at(dir.path()).unwrap(), LogBuffer::default()).unwrap();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let snapshot = engine
            .subscribe(move |event| {
                let _ = tx.send(serde_json::to_value(&event).unwrap());
            })
            .await;
        let json = serde_json::to_string(&snapshot).unwrap();
        assert!(json.contains("\"accounts\"") && !json.contains("secret\":\""));

        assert!(engine.add_links("  ", &Options::default()).await.is_err());
        assert!(engine.search(Source::Spotify, "x").await.unwrap_err().to_string().contains("needs an account"));
        // Nobody has said yet where the audio should come from.
        let spotify = "https://open.spotify.com/track/4cOdK2wGLETKBW3PvgPWqT";
        let added = engine.add_links(spotify, &Options::default()).await.unwrap();
        assert!(added.choose_source && added.count == 0 && engine.queue.list().is_empty());
        assert!(engine.checked_link("https://evil.example/").is_err());
        assert!(engine.checked_link("file:///etc/passwd").is_err());
        assert!(engine.checked_link("https://www.youtube.com/watch?v=dQw4w9WgXcQ").is_ok());
        assert!(!engine.is_busy());

        let music = dir.path().join("music").to_string_lossy().into_owned();
        let patch = SettingsPatch { download_dir: Some(music.clone()), ..Default::default() };
        assert_eq!(engine.update_settings(patch).await.unwrap().download_dir, music);

        // Log lines only arrive while someone is looking.
        engine.core.logs.push(tracing::Level::INFO, "test", "before");
        assert_eq!(engine.watch_logs(true).last().unwrap().message, "before");
        engine.core.logs.push(tracing::Level::INFO, "test", "after");
        let event = tokio::time::timeout(Duration::from_secs(5), rx.recv()).await.unwrap().unwrap();
        assert_eq!((&event["type"], &event["lines"][0]["message"]), (&"logs".into(), &"after".into()));
        engine.shutdown();
        assert!(engine.add_links("https://youtu.be/dQw4w9WgXcQ", &Options::default()).await.is_err());
    }
}
