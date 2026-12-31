//! Signing in to sites that have no official way for other apps to do so.
//!
//! The user gets a window with the site's own page. It has nothing to do with their
//! browser: it starts empty, forgets everything once it closes, and none of Crate's
//! commands are open to it (`capabilities/main.json` is for the main window only).
//! Crate only looks whether the site has signed the user in, keeps the cookies of that
//! one site, and closes the window. What is typed into the page stays there.

use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use crate_core::cookies::{Cookie, is_sign_in};
use crate_core::engine::Engine;
use crate_core::platform::{Platform, host_is};
use crate_core::{Error, Result};
use tauri::webview::{NewWindowFeatures, NewWindowResponse, PageLoadEvent};
use tauri::{AppHandle, Manager, Url, WebviewUrl, WebviewWindow, WebviewWindowBuilder, Wry};
use tokio::sync::Notify;

const LOOK_EVERY: Duration = Duration::from_millis(700);
/// Sites hand out a few more cookies right after the ones that matter.
const SETTLE: Duration = Duration::from_millis(1500);
/// "Sign in with …" opens another window; there is no need for more than this.
const POPUPS: usize = 3;

/// The sites the user is signing in to right now. That starts before there is a window, so it
/// can also be called off before then.
#[derive(Default)]
pub struct SignIns(Mutex<BTreeMap<Platform, Arc<Notify>>>);

/// One of them, until this goes away.
struct Going<'a> {
    all: &'a SignIns,
    platform: Platform,
    stop: Arc<Notify>,
}

impl SignIns {
    fn lock(&self) -> MutexGuard<'_, BTreeMap<Platform, Arc<Notify>>> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Nothing if the user is signing in there already.
    fn begin(&self, platform: Platform) -> Option<Going<'_>> {
        match self.lock().entry(platform) {
            Entry::Occupied(_) => None,
            Entry::Vacant(free) => Some(Going { all: self, platform, stop: free.insert(Arc::default()).clone() }),
        }
    }

    fn has(&self, platform: Platform) -> bool {
        self.lock().contains_key(&platform)
    }

    /// Returns whether there was something to call off.
    fn cancel(&self, platform: Platform) -> bool {
        self.lock().get(&platform).map(|stop| stop.notify_one()).is_some()
    }
}

impl Going<'_> {
    /// Wait a moment, unless the user calls it off or has done so already.
    async fn pause(&self, time: Duration) -> Result<()> {
        match tokio::time::timeout(time, self.stop.notified()).await {
            Ok(()) => Err(Error::Cancelled),
            Err(_) => Ok(()),
        }
    }
}

impl Drop for Going<'_> {
    fn drop(&mut self) {
        self.all.lock().remove(&self.platform);
    }
}

/// Where signing in starts, and the site the cookies have to be from.
fn page(platform: Platform) -> Result<(&'static str, &'static str)> {
    match platform {
        // What the "Sign in" button on YouTube leads to.
        Platform::Youtube => Ok((
            "https://accounts.google.com/ServiceLogin?service=youtube&continue=https%3A%2F%2Fwww.youtube.com\
             %2Fsignin%3Faction_handle_signin%3Dtrue%26app%3Ddesktop%26next%3D%252F",
            "youtube.com",
        )),
        Platform::Soundcloud => Ok(("https://soundcloud.com/signin", "soundcloud.com")),
        Platform::Deezer => Ok(("https://www.deezer.com/login", "deezer.com")),
        Platform::Bandcamp => Ok(("https://bandcamp.com/login", "bandcamp.com")),
        _ => Err(Error::NotFound("This sign-in")),
    }
}

fn label(platform: Platform) -> String {
    format!("signin-{}", platform.name().to_lowercase().replace(' ', "-"))
}

/// The sign-in window of this site and everything it has opened.
fn windows(app: &AppHandle, platform: Platform) -> Vec<WebviewWindow> {
    let label = label(platform);
    let popup = format!("{label}-");
    app.webview_windows().into_iter().filter(|(l, _)| *l == label || l.starts_with(&popup)).map(|(_, w)| w).collect()
}

/// Bring the sign-in window to the front. Returns whether the user is signing in there at all.
pub fn show(app: &AppHandle, platform: Platform) -> bool {
    for window in windows(app, platform) {
        let _ = window.unminimize();
        let _ = window.set_focus();
    }
    app.state::<SignIns>().has(platform)
}

/// Call off signing in to this site. Returns whether the user was doing that at all. The window
/// is closed by whoever opened it: Tauri does not expect one to go away while it is being made.
pub fn cancel(app: &AppHandle, platform: Platform) -> bool {
    app.state::<SignIns>().cancel(platform)
}

fn close(app: &AppHandle, platform: Platform) {
    for window in windows(app, platform) {
        if let Err(err) = window.destroy() {
            tracing::warn!("could not close the sign-in window: {err}");
        }
    }
}

/// Only the web itself. Frames inside a page may be made on the spot.
fn may_go(url: &Url) -> bool {
    matches!(url.scheme(), "https" | "about" | "blob")
}

/// Always say whose page this is, as there is no address bar.
fn title(platform: Platform, url: &Url) -> String {
    match url.host_str().filter(|_| url.scheme() == "https") {
        Some(host) => format!("Sign in to {} – {host}", platform.name()),
        None => format!("Sign in to {}", platform.name()),
    }
}

fn build(
    app: &AppHandle,
    platform: Platform,
    label: &str,
    url: Url,
    opener: Option<NewWindowFeatures>,
) -> tauri::Result<WebviewWindow> {
    let handle = app.clone();
    let mut window = WebviewWindowBuilder::new(app, label, WebviewUrl::External(url.clone()))
        .title(title(platform, &url))
        // SoundCloud's page is not made for anything narrower.
        .inner_size(if platform == Platform::Soundcloud { 1000.0 } else { 500.0 }, 720.0)
        // Nothing of an earlier sign-in, and nothing left behind.
        .incognito(true)
        .on_navigation(may_go)
        .on_download(|_, _| false)
        .on_page_load(move |window, page| {
            if page.event() == PageLoadEvent::Started {
                let _ = window.set_title(&title(platform, page.url()));
            }
        })
        .on_new_window(move |url, features| open_popup(&handle, platform, url, features));
    window = match opener {
        Some(features) => window.window_features(features),
        None => window.center(),
    };
    window.build()
}

/// Signing in with an account from elsewhere happens in a window of its own, which has
/// to know the one that opened it.
fn open_popup(app: &AppHandle, platform: Platform, url: Url, features: NewWindowFeatures) -> NewWindowResponse<Wry> {
    let open = windows(app, platform).len();
    if !may_go(&url) || open > POPUPS {
        return NewWindowResponse::Deny;
    }
    let free = (1..=POPUPS).map(|n| format!("{}-{n}", label(platform))).find(|l| app.get_webview_window(l).is_none());
    let Some(label) = free else { return NewWindowResponse::Deny };
    match build(app, platform, &label, url, Some(features)) {
        Ok(window) => NewWindowResponse::Create { window },
        Err(err) => {
            tracing::warn!("could not open the window the site asked for: {err}");
            NewWindowResponse::Deny
        }
    }
}

/// Let the user sign in to a site, and keep what proves it.
pub async fn sign_in(app: &AppHandle, engine: &Engine, platform: Platform) -> Result<()> {
    let (start, site) = page(platform)?;
    let Some(going) = app.state::<SignIns>().inner().begin(platform) else {
        // Whoever started that is still waiting for the outcome.
        show(app, platform);
        return Err(Error::Cancelled);
    };
    // Our own test starts on an empty page, to not depend on the internet.
    let instead = if cfg!(debug_assertions) { std::env::var("CRATE_SIGN_IN_PAGE").ok() } else { None };
    let start = Url::parse(instead.as_deref().unwrap_or(start)).map_err(|_| Error::NotFound("This sign-in"))?;
    // This waits for the thread that draws the windows, so it has to happen elsewhere. That also
    // keeps us going if it fails because the window was closed right away.
    let handle = app.clone();
    let made = tauri::async_runtime::spawn_blocking(move || build(&handle, platform, &label(platform), start, None));
    let window = made
        .await
        .map_err(|_| Error::Cancelled)?
        .map_err(|err| Error::invalid(format!("Could not open the sign-in window: {err}")))?;
    let result = wait_for_sign_in(engine, &going, site, &window).await;
    close(app, platform);
    result
}

async fn wait_for_sign_in(
    engine: &Engine,
    going: &Going<'_>,
    site: &'static str,
    window: &WebviewWindow,
) -> Result<()> {
    let platform = going.platform;
    let mut seen = BTreeSet::new();
    let mut refused = Vec::new();
    loop {
        going.pause(LOOK_EVERY).await?;
        let cookies = cookies(window, site).await?;
        let names: BTreeSet<_> = cookies.iter().map(|c| c.name.clone()).collect();
        if names != seen {
            // Names only; the values are what is secret about them.
            tracing::debug!("{} cookies so far: {names:?}", platform.name());
            seen = names;
        }
        if !is_sign_in(platform, &cookies) {
            continue;
        }
        going.pause(SETTLE).await?;
        let cookies = self::cookies(window, site).await?;
        // A site that did not accept them is only asked again once it has given new ones.
        if cookies == refused {
            continue;
        }
        if engine.accept_cookies(platform, cookies.clone()).await? {
            tracing::info!("signed in to {}", platform.name());
            return Ok(());
        }
        refused = cookies;
    }
}

/// The cookies of one site. Fails as cancelled once the window is gone.
async fn cookies(window: &WebviewWindow, site: &'static str) -> Result<Vec<Cookie>> {
    if window.app_handle().get_webview_window(window.label()).is_none() {
        return Err(Error::Cancelled);
    }
    let window = window.clone();
    // This waits for the thread that draws the windows, so it has to happen elsewhere.
    let found = tauri::async_runtime::spawn_blocking(move || window.cookies()).await;
    let found = found.map_err(|_| Error::Cancelled)?.map_err(|err| {
        tracing::debug!("the sign-in window did not answer: {err}");
        Error::Cancelled
    })?;
    Ok(found
        .into_iter()
        .filter_map(|c| {
            // The library drops the dot that says "and everything below it", so take it
            // that way: the site made these cookies for itself.
            let domain = c.domain().filter(|d| host_is(d, site))?;
            Some(Cookie {
                http_only: c.http_only().unwrap_or(false),
                domain: format!(".{domain}"),
                path: c.path().unwrap_or("/").to_owned(),
                secure: c.secure().unwrap_or(true),
                expires: c.expires_datetime().map(|t| t.unix_timestamp()),
                name: c.name().to_owned(),
                value: c.value().to_owned(),
            })
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_window_only_shows_the_web() {
        let url = |u: &str| Url::parse(u).unwrap();
        for good in ["https://accounts.google.com/x", "about:blank", "about:srcdoc", "blob:https://x.example/1"] {
            assert!(may_go(&url(good)), "{good}");
        }
        for bad in
            ["http://soundcloud.com/", "file:///etc/passwd", "tauri://localhost/", "data:text/html,x", "itms://x"]
        {
            assert!(!may_go(&url(bad)), "{bad}");
        }
        assert_eq!(
            title(Platform::Deezer, &url("https://account.deezer.com/en/")),
            "Sign in to Deezer – account.deezer.com"
        );
        assert_eq!(title(Platform::Deezer, &url("about:blank")), "Sign in to Deezer");
    }

    /// Tauri goes by the name of the window, so the pages in these windows get nothing.
    #[test]
    fn only_our_own_window_may_use_the_app() {
        let json = |text: &str| serde_json::from_str::<serde_json::Value>(text).unwrap();
        let capability = json(include_str!("../capabilities/main.json"));
        assert_eq!(capability["windows"], serde_json::json!([crate::shell::WINDOW]));
        assert!(capability.get("webviews").is_none() && capability.get("remote").is_none());
        let config = json(include_str!("../tauri.conf.json"));
        assert_eq!(config["app"]["security"]["capabilities"], serde_json::json!(["main"]));
    }

    /// It takes a while before there is a window, and someone may change their mind by then.
    #[tokio::test]
    async fn signing_in_can_be_called_off_before_there_is_a_window() {
        let all = SignIns::default();
        assert!(!all.cancel(Platform::Deezer) && !all.has(Platform::Deezer));
        let going = all.begin(Platform::Deezer).unwrap();
        assert!(all.begin(Platform::Deezer).is_none() && all.begin(Platform::Bandcamp).is_some());
        assert!(going.pause(Duration::ZERO).await.is_ok());
        assert!(!all.cancel(Platform::Bandcamp) && all.cancel(Platform::Deezer));
        assert!(matches!(going.pause(Duration::from_secs(60)).await, Err(Error::Cancelled)));
        drop(going);
        assert!(!all.has(Platform::Deezer));
        // What was called off then, says nothing about the next time.
        assert!(all.begin(Platform::Deezer).unwrap().pause(Duration::ZERO).await.is_ok());
    }

    #[test]
    fn every_site_has_a_page_to_start() {
        for (platform, _) in crate_core::cookies::SITES {
            let (start, site) = page(platform).unwrap();
            let start = Url::parse(start).unwrap();
            assert!(may_go(&start) && crate_core::cookies::SITES.contains(&(platform, site)));
        }
        assert!(page(Platform::Spotify).is_err() && page(Platform::Unknown).is_err());
        assert_eq!(label(Platform::Youtube), "signin-youtube");
    }
}
