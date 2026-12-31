//! Everything the queue, the scanner and the playlists share.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use tokio::sync::{Mutex, Notify};
use zeroize::Zeroizing;

use crate::cookies::{CookieStore, Jar, SITES, SiteProfile};
use crate::deezer::Deezer;
use crate::error::{Error, Result};
use crate::fsx::write_private;
use crate::history::History;
use crate::innertube::InnerTube;
use crate::library::Library;
use crate::logs::LogBuffer;
use crate::model::Found;
use crate::oauth::Account;
use crate::paths::AppPaths;
use crate::platform::Platform;
use crate::settings::{Legacy, SettingsStore};
use crate::soundcloud::SoundCloud;
use crate::spotify::{Credentials, Spotify};
use crate::tidal::Tidal;
use crate::tools::Tools;
use crate::vault::Vault;

const SPOTIFY_SECRET: &str = "spotify";
/// How long to trust that a site still knows the user.
const CHECK_EVERY: Duration = Duration::from_secs(3600);
/// When to ask again if there was no answer.
const CHECK_AGAIN: Duration = Duration::from_secs(300);
/// How long to wait for that answer while the user is waiting for something else.
pub const QUICK_CHECK: Duration = Duration::from_secs(3);
pub const PATIENT_CHECK: Duration = Duration::from_secs(12);

pub struct Core {
    pub paths: AppPaths,
    pub settings: SettingsStore,
    pub vault: Vault,
    pub cookies: CookieStore,
    pub tools: Arc<Tools>,
    pub library: Arc<Library>,
    pub history: Arc<History>,
    pub http: reqwest::Client,
    pub spotify: Spotify,
    pub tidal: Tidal,
    pub deezer: Deezer,
    pub soundcloud: SoundCloud,
    pub tube: InnerTube,
    pub logs: LogBuffer,
    /// Rung whenever something changed that the UI may want to show.
    pub changed: Arc<Notify>,
    /// Something about the accounts is among those changes.
    pub accounts_changed: AtomicBool,
    /// When Crate last asked each site whether it still knows the user.
    checks: HashMap<Platform, Mutex<Option<Instant>>>,
}

/// The services Crate talks to.
pub(crate) struct Services {
    pub spotify: Spotify,
    pub tidal: Tidal,
    pub deezer: Deezer,
    pub soundcloud: SoundCloud,
    pub tube: InnerTube,
}

impl Services {
    pub fn new(http: &reqwest::Client, vault: &Vault) -> Self {
        Self {
            spotify: Spotify::new(http.clone(), vault.clone()),
            tidal: Tidal::new(http.clone(), vault.clone()),
            deezer: Deezer::new(http.clone()),
            soundcloud: SoundCloud::new(http.clone()),
            tube: InnerTube::new(http.clone()),
        }
    }
}

impl Core {
    pub fn open(paths: AppPaths, logs: LogBuffer) -> Result<(Arc<Self>, Legacy)> {
        let vault = Vault::open(paths.vault_dir());
        let http = crate::http::client()?;
        let tools = Tools::new(paths.tools_dir(), &paths.cache, http.clone());
        let services = Services::new(&http, &vault);
        Ok(Self::assemble(paths, logs, vault, http, tools, services))
    }

    pub(crate) fn assemble(
        paths: AppPaths,
        logs: LogBuffer,
        vault: Vault,
        http: reqwest::Client,
        tools: Tools,
        services: Services,
    ) -> (Arc<Self>, Legacy) {
        let (settings, legacy) = SettingsStore::open(paths.settings());
        let Services { spotify, tidal, deezer, soundcloud, tube } = services;
        let core = Self {
            settings,
            cookies: CookieStore::open(paths.cookies_index(), vault.clone()),
            tools: Arc::new(tools),
            library: Arc::default(),
            history: Arc::new(History::at(paths.history())),
            spotify,
            tidal,
            deezer,
            soundcloud,
            tube,
            http,
            vault,
            paths,
            changed: logs.bell(),
            accounts_changed: AtomicBool::new(false),
            checks: SITES.map(|(site, _)| (site, Mutex::default())).into(),
            logs,
        };
        let core = Arc::new(core);
        for account in [&core.spotify.account, &core.tidal.account] {
            let this = Arc::downgrade(&core);
            account.on_change(move || {
                if let Some(core) = this.upgrade() {
                    core.announce_accounts();
                }
            });
        }
        (core, legacy)
    }

    /// Read what a link leads to, at a service that says which tracks there are but does not
    /// hand out the audio.
    pub async fn resolve(&self, service: Platform, url: &str, on_found: &mut (dyn FnMut(Found) + Send)) -> Result<()> {
        match service {
            Platform::Spotify => {
                let credentials = self.spotify_credentials().await?;
                self.spotify.resolve(url, credentials.as_ref(), on_found).await
            }
            Platform::Tidal => self.tidal.resolve(url, on_found).await,
            Platform::Deezer => {
                let jar = self.jar(Platform::Deezer).await?;
                self.deezer.resolve(url, jar.as_ref(), on_found).await
            }
            _ => Err(Error::NotFound("This list")),
        }
    }

    /// The user's cookies for a site as a file in `dir`, the only form yt-dlp takes them in.
    pub async fn cookie_file(&self, site: Platform, dir: &Path) -> Result<Option<(Jar, PathBuf)>> {
        let Some(jar) = self.jar(site).await? else { return Ok(None) };
        let path = dir.join("cookies.txt");
        write_private(&path, jar.text.as_bytes())?;
        Ok(Some((jar, path)))
    }

    /// Let the UI know that there is something new about an account.
    pub fn announce_accounts(&self) {
        self.accounts_changed.store(true, Ordering::Relaxed);
        self.changed.notify_one();
    }

    /// The user's cookies for a site, if it still accepts them. Sites end a sign-in long
    /// before the date that is in the cookies, so every now and then Crate asks.
    pub async fn jar(&self, site: Platform) -> Result<Option<Jar>> {
        let site = if site == Platform::YoutubeMusic { Platform::Youtube } else { site };
        if self.cookies.is_signed_in(site)
            && let Some(check) = self.checks.get(&site)
        {
            // Whoever comes next waits for the answer instead of asking the same.
            let mut checked = check.lock().await;
            let pause = if self.cookies.profile(site).is_some() { CHECK_EVERY } else { CHECK_AGAIN };
            if checked.is_none_or(|at| at.elapsed() > pause) {
                let _ = self.ask_about_account(site, QUICK_CHECK).await;
                *checked = Some(Instant::now());
            }
        }
        self.cookies.jar(site).await
    }

    /// Ask a site whether it still knows the user, whose account it is and what it is worth.
    pub async fn check_account(&self, site: Platform, patience: Duration) -> Result<()> {
        let Some(check) = self.checks.get(&site) else { return Ok(()) };
        let mut checked = check.lock().await;
        let result = self.ask_about_account(site, patience).await;
        *checked = Some(Instant::now());
        result
    }

    async fn ask_about_account(&self, site: Platform, patience: Duration) -> Result<()> {
        let Some(jar) = self.cookies.stored(site).await? else { return Ok(()) };
        let name = site.name();
        let ask = async {
            match site {
                Platform::Youtube => self.tube.profile(&jar).await.map(Some),
                Platform::Soundcloud => self.soundcloud.profile(&jar).await.map(Some),
                Platform::Deezer => self.deezer.profile(&jar).await.map(Some),
                // Bandcamp has nothing to tell.
                _ => Ok(None),
            }
        };
        let late = || Error::Http { service: name, status: None, message: "did not answer in time".into() };
        let found = match tokio::time::timeout(patience, ask).await.unwrap_or_else(|_| Err(late())) {
            Ok(None) => return Ok(()),
            Ok(Some(profile)) => Ok(profile),
            Err(err) => Err(err),
        };
        match &found {
            Ok(profile) => {
                let worth = match profile.premium {
                    Some(true) => ", with better sound",
                    Some(false) => ", without better sound",
                    None => "",
                };
                tracing::info!("{name} knows the account{worth}");
                self.cookies.confirm(site, profile.clone())?;
            }
            Err(Error::SignedOut(_)) => {
                if self.cookies.is_signed_in(site) {
                    tracing::warn!("{name} does not accept the saved sign-in any more");
                }
                self.cookies.mark_signed_out(site)?;
            }
            // This says nothing about the sign-in.
            Err(err) => tracing::info!("could not check the {name} account: {err}"),
        }
        self.announce_accounts();
        found.map(drop)
    }

    /// Check everything that was saved. A site that had enough of a sign-in may turn out to
    /// have been confused, so that is tried again too.
    pub async fn check_accounts(&self) {
        let sites = async {
            for account in self.cookies.list() {
                let _ = self.check_account(account.platform, PATIENT_CHECK).await;
            }
        };
        let session = async |account: &Account| {
            if account.is_linked() {
                if let Err(err) = account.access(None).await {
                    tracing::info!("{err}");
                }
                // Now it is known whose account it is.
                self.announce_accounts();
            }
        };
        tokio::join!(sites, session(&self.spotify.account), session(&self.tidal.account));
    }

    /// Pass on what a site answered to a question of the user, and take note if it was that
    /// it does not know them.
    pub fn heard<T>(&self, site: Platform, answer: Result<T>) -> Result<T> {
        if matches!(answer, Err(Error::SignedOut(_))) {
            if let Err(err) = self.cookies.mark_signed_out(site) {
                tracing::debug!("{err}");
            }
            self.announce_accounts();
        }
        answer
    }

    /// A download came in better quality than anyone gets for free.
    pub fn learned_premium(&self, site: Platform) {
        let site = if site == Platform::YoutubeMusic { Platform::Youtube } else { site };
        let profile = self.cookies.profile(site).unwrap_or_default();
        if profile.premium == Some(true) {
            return;
        }
        let plan = profile.plan.clone().or_else(|| Some("Premium".into()));
        match self.cookies.confirm(site, SiteProfile { premium: Some(true), plan, ..profile }) {
            Ok(()) => self.announce_accounts(),
            Err(err) => tracing::debug!("{err}"),
        }
    }

    /// The user's Spotify API credentials, if both halves are there.
    pub async fn spotify_credentials(&self) -> Result<Option<Credentials>> {
        let id = self.settings.get().spotify_client_id.clone();
        if id.is_empty() {
            return Ok(None);
        }
        let secret = self.vault.get_string(SPOTIFY_SECRET).await?;
        Ok(secret.map(|secret| Credentials { id, secret }))
    }

    pub fn has_spotify_secret(&self) -> bool {
        self.vault.contains(SPOTIFY_SECRET)
    }

    pub async fn set_spotify_secret(&self, secret: Option<&str>) -> Result<()> {
        self.spotify.reset().await;
        match secret {
            Some(secret) => self.vault.put(SPOTIFY_SECRET, secret).await,
            None => self.vault.remove(SPOTIFY_SECRET),
        }
    }

    /// Move secrets that older versions kept in plain text into the vault. The old copy
    /// is only removed once the new one is safely stored.
    pub async fn migrate(&self, legacy: Legacy) {
        self.cookies.import_legacy(self.paths.cookies_dir()).await;
        let Some(secret) = legacy.spotify_client_secret else { return };
        let secret: Zeroizing<String> = secret;
        let stored = async {
            if !self.has_spotify_secret() {
                self.vault.put(SPOTIFY_SECRET, secret.as_str()).await?;
            }
            self.settings.rewrite()
        };
        match stored.await {
            Ok(()) => tracing::info!("moved the Spotify secret to {}", self.vault.keeper()),
            Err(err) => tracing::warn!("could not secure the Spotify secret yet, will try again next time: {err}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{Reply, serve};
    use crate::tools::Toolset;
    use serde_json::json;
    use std::sync::atomic::AtomicUsize;

    /// Sites end a sign-in when they like, which the cookies do not show.
    #[tokio::test]
    async fn a_sign_in_is_only_used_while_the_site_accepts_it() {
        static ASKED: AtomicUsize = AtomicUsize::new(0);
        static ACCEPTED: AtomicBool = AtomicBool::new(true);
        let base = serve(|_| {
            ASKED.fetch_add(1, Ordering::SeqCst);
            let logged_in = if ACCEPTED.load(Ordering::SeqCst) { "1" } else { "0" };
            Reply::json(
                &json!({"responseContext": {"serviceTrackingParams": [{"params": [
                    {"key": "logged_in", "value": logged_in}]}]}})
                .to_string(),
            )
        })
        .await;
        let dir = tempfile::tempdir().unwrap();
        let paths = AppPaths::at(dir.path()).unwrap();
        let (http, vault) = (reqwest::Client::new(), crate::vault::in_memory(dir.path()));
        let services = Services { tube: InnerTube::at(http.clone(), &base, &base), ..Services::new(&http, &vault) };
        let tools = Tools::fixed(dir.path().to_owned(), Toolset::default());
        let (core, _) = Core::assemble(paths, LogBuffer::default(), vault, http, tools, services);
        let line = |name: &str| format!(".youtube.com\tTRUE\t/\tTRUE\t4000000000\t{name}\tx\n");
        let cookies = line("LOGIN_INFO") + &line("SAPISID");
        core.cookies.add(None, "", &cookies).await.unwrap();

        // Ten tracks at once ask YouTube one time, which takes two questions.
        let mut jars = tokio::task::JoinSet::new();
        for _ in 0..10 {
            let core = core.clone();
            jars.spawn(async move { core.jar(Platform::YoutubeMusic).await.unwrap().is_some() });
        }
        assert!(jars.join_all().await.into_iter().all(|there| there));
        assert_eq!(ASKED.load(Ordering::SeqCst), 2);
        core.learned_premium(Platform::YoutubeMusic);
        assert_eq!(core.cookies.profile(Platform::Youtube).unwrap().premium, Some(true));

        // Then YouTube has had enough of it. From there on Crate is a visitor.
        ACCEPTED.store(false, Ordering::SeqCst);
        assert!(core.jar(Platform::Youtube).await.unwrap().is_some(), "this was asked a moment ago");
        core.check_accounts().await;
        assert!(core.cookies.is_signed_out(Platform::Youtube));
        assert!(core.jar(Platform::Youtube).await.unwrap().is_none());
        assert!(core.cookie_file(Platform::Youtube, dir.path()).await.unwrap().is_none());
        // It may have been a mistake on their side.
        ACCEPTED.store(true, Ordering::SeqCst);
        core.check_accounts().await;
        assert!(core.jar(Platform::Youtube).await.unwrap().is_some());

        let answer = core.heard::<()>(Platform::YoutubeMusic, Err(Error::SignedOut("YouTube")));
        assert!(answer.is_err() && core.cookies.is_signed_out(Platform::Youtube));
        // Any other trouble says nothing about the sign-in.
        core.check_accounts().await;
        let _ = core.heard::<()>(Platform::Youtube, Err(Error::NotFound("x")));
        assert!(core.cookies.is_signed_in(Platform::Youtube));
    }
}
