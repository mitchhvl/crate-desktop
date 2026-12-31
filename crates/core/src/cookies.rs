//! Cookies that let Crate act as a signed-in user, for sites without an official way to
//! sign in. They come from Crate's own sign-in window or from a `cookies.txt` file.
//!
//! These are as powerful as a password, so Crate keeps as few as possible: only the
//! supported sites, never the wider Google account, encrypted at rest, and written out
//! as a private temporary file just for the duration of one download.

use std::fmt::Write as _;
use std::path::PathBuf;
use std::sync::RwLock;

use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

use crate::error::{Error, Result};
use crate::fsx::write_private;
use crate::platform::{Platform, host_is};
use crate::util::now_ms;
use crate::vault::Vault;

const HTTP_ONLY: &str = "#HttpOnly_";
const MAX_INPUT: usize = 5_000_000;

#[derive(Clone, PartialEq, Eq)]
pub struct Cookie {
    pub http_only: bool,
    pub domain: String,
    pub path: String,
    pub secure: bool,
    /// Seconds since the epoch; `None` for session cookies.
    pub expires: Option<i64>,
    pub name: String,
    pub value: String,
}

impl Cookie {
    /// Nothing in here that could add a line or a field to a file or a request.
    fn is_clean(&self) -> bool {
        let host = !self.domain.is_empty()
            && self.domain.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-'));
        let clean = |s: &str| !s.chars().any(char::is_control);
        host && !self.name.is_empty() && clean(&self.path) && clean(&self.name) && clean(&self.value)
    }

    /// Does the browser send this cookie to `host`?
    fn is_for(&self, host: &str) -> bool {
        match self.domain.strip_prefix('.') {
            Some(domain) => host_is(host, domain),
            None => host == self.domain,
        }
    }
}

/// Parse the Netscape `cookies.txt` format. HttpOnly cookies are marked with a prefix
/// that looks like a comment; skipping those (as the old version did) silently drops
/// exactly the ones that matter for a login.
fn parse(text: &str) -> Vec<Cookie> {
    text.lines()
        .filter_map(|line| {
            let line = line.trim_end_matches('\r');
            let (http_only, line) = match line.strip_prefix(HTTP_ONLY) {
                Some(rest) => (true, rest),
                None if line.starts_with('#') => return None,
                None => (false, line),
            };
            let mut parts = line.splitn(7, '\t');
            let domain = parts.next()?.trim().to_ascii_lowercase();
            let _include_subdomains = parts.next()?;
            let path = parts.next()?;
            let secure = parts.next()?.eq_ignore_ascii_case("true");
            // Some exporters write fractional seconds.
            let expires = parts.next()?.trim().split('.').next()?.parse::<i64>().ok().filter(|e| *e > 0);
            let name = parts.next()?;
            let value = parts.next()?;
            let (path, name, value) = (path.to_owned(), name.to_owned(), value.to_owned());
            Some(Cookie { http_only, domain, path, secure, expires, name, value }).filter(Cookie::is_clean)
        })
        .collect()
}

fn render(cookies: &[Cookie]) -> Zeroizing<String> {
    let mut out = String::from("# Netscape HTTP Cookie File\n");
    for c in cookies {
        let _ = writeln!(
            out,
            "{}{}\t{}\t{}\t{}\t{}\t{}\t{}",
            if c.http_only { HTTP_ONLY } else { "" },
            c.domain,
            if c.domain.starts_with('.') { "TRUE" } else { "FALSE" },
            c.path,
            if c.secure { "TRUE" } else { "FALSE" },
            c.expires.unwrap_or(0),
            c.name,
            c.value
        );
    }
    Zeroizing::new(out)
}

/// Sites whose cookies are of any use. Spotify and TIDAL are missing on purpose: those
/// have an official way to sign in.
pub const SITES: [(Platform, &str); 4] = [
    (Platform::Youtube, "youtube.com"),
    (Platform::Soundcloud, "soundcloud.com"),
    (Platform::Deezer, "deezer.com"),
    (Platform::Bandcamp, "bandcamp.com"),
];

fn site_of(domain: &str) -> Option<Platform> {
    let host = domain.trim_start_matches('.');
    SITES.iter().find(|(_, site)| host_is(host, site)).map(|(platform, _)| *platform)
}

/// Cookies that prove a sign-in: all groups must be present, any name per group will do.
fn sign_in_cookies(platform: Platform) -> &'static [&'static [&'static str]] {
    match platform {
        Platform::Youtube => &[&["LOGIN_INFO"], &["SAPISID", "__Secure-1PAPISID", "__Secure-3PAPISID"]],
        Platform::Soundcloud => &[&["oauth_token"]],
        Platform::Deezer => &[&["arl"]],
        Platform::Bandcamp => &[&["identity"]],
        _ => &[],
    }
}

/// Would these cookies make Crate a signed-in user of this site?
pub fn is_sign_in(platform: Platform, cookies: &[Cookie]) -> bool {
    let ours: Vec<_> =
        cookies.iter().filter(|c| c.is_clean() && site_of(&c.domain) == Some(platform)).cloned().collect();
    sign_in_status(platform, &ours).0
}

fn sign_in_status(platform: Platform, cookies: &[Cookie]) -> (bool, Option<i64>) {
    let groups = sign_in_cookies(platform);
    let signed_in =
        !groups.is_empty() && groups.iter().all(|names| cookies.iter().any(|c| names.contains(&c.name.as_str())));
    let expires = cookies
        .iter()
        .filter(|c| groups.iter().any(|names| names.contains(&c.name.as_str())))
        .filter_map(|c| c.expires)
        .min();
    (signed_in, expires.map(|s| s.saturating_mul(1000)))
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Entry {
    platform: Platform,
    label: String,
    signed_in: bool,
    expires_at: Option<i64>,
    created_at: i64,
    #[serde(default)]
    profile: Option<SiteProfile>,
}

/// What the site says about the account.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SiteProfile {
    pub name: Option<String>,
    /// Does it come with better sound? `None` if the site did not say.
    pub premium: Option<bool>,
    /// What the site calls the subscription, such as "Go+".
    pub plan: Option<String>,
}

/// What the UI gets to see. There is no way to read the cookies themselves back.
#[derive(Debug, Clone, Serialize)]
pub struct CookieView {
    pub platform: Platform,
    pub label: String,
    pub signed_in: bool,
    pub expired: bool,
    pub expires_at: Option<i64>,
    pub created_at: i64,
    pub profile: Option<SiteProfile>,
}

#[derive(Debug, Serialize)]
pub struct AddReport {
    pub added: Vec<Platform>,
    /// Cookies of other sites, which were thrown away.
    pub ignored: usize,
    pub warning: Option<String>,
}

#[derive(Serialize, Deserialize)]
struct Index {
    version: u32,
    entries: Vec<Entry>,
}

/// Cookies ready for use.
pub struct Jar {
    platform: Platform,
    pub text: Zeroizing<String>,
}

impl Jar {
    /// As the `Cookie` header of a request to `host`.
    pub fn header(&self, host: &str) -> Zeroizing<String> {
        let now = now_ms() / 1000;
        let mut out = Zeroizing::new(String::new());
        for cookie in parse(&self.text).iter().filter(|c| c.is_for(host) && c.expires.is_none_or(|e| e > now)) {
            if !out.is_empty() {
                out.push_str("; ");
            }
            let _ = write!(out, "{}={}", cookie.name, cookie.value);
        }
        out
    }

    pub fn value(&self, name: &str) -> Option<Zeroizing<String>> {
        parse(&self.text).into_iter().find(|c| c.name == name).map(|c| Zeroizing::new(c.value))
    }
}

pub struct CookieStore {
    index_path: PathBuf,
    vault: Vault,
    entries: RwLock<Vec<Entry>>,
}

fn secret_name(platform: Platform) -> &'static str {
    match platform {
        Platform::Soundcloud => "cookies-soundcloud",
        Platform::Bandcamp => "cookies-bandcamp",
        Platform::Deezer => "cookies-deezer",
        _ => "cookies-youtube",
    }
}

fn store_platform(platform: Platform) -> Option<Platform> {
    match platform {
        Platform::Youtube | Platform::YoutubeMusic => Some(Platform::Youtube),
        Platform::Soundcloud | Platform::Bandcamp | Platform::Deezer => Some(platform),
        _ => None,
    }
}

impl CookieStore {
    pub fn open(index_path: PathBuf, vault: Vault) -> Self {
        let entries = std::fs::read(&index_path)
            .ok()
            .and_then(|raw| serde_json::from_slice::<Index>(&raw).ok())
            .map(|index| index.entries)
            .unwrap_or_default()
            .into_iter()
            .filter(|e| vault.contains(secret_name(e.platform)))
            .collect();
        Self { index_path, vault, entries: RwLock::new(entries) }
    }

    pub fn list(&self) -> Vec<CookieView> {
        let now = now_ms();
        self.read()
            .iter()
            .map(|e| CookieView {
                platform: e.platform,
                label: e.label.clone(),
                signed_in: e.signed_in,
                expired: e.expires_at.is_some_and(|t| t < now),
                expires_at: e.expires_at,
                created_at: e.created_at,
                profile: e.profile.clone(),
            })
            .collect()
    }

    /// What is known about the account that is signed in.
    pub fn profile(&self, platform: Platform) -> Option<SiteProfile> {
        let platform = store_platform(platform)?;
        self.read().iter().find(|e| e.platform == platform).and_then(|e| e.profile.clone())
    }

    /// The site knows this sign-in, and this is what it says about the account.
    pub fn confirm(&self, platform: Platform, mut profile: SiteProfile) -> Result<()> {
        let platform = store_platform(platform);
        let Some(mut entry) = self.read().iter().find(|e| Some(e.platform) == platform).cloned() else {
            return Ok(());
        };
        // What the site leaves open may have shown before, in the sound it delivered.
        let same = |known: &SiteProfile| known.name.is_none() || known.name == profile.name;
        if let Some(known) = entry.profile.filter(|known| profile.premium.is_none() && same(known)) {
            (profile.premium, profile.plan) = (known.premium, known.plan);
        }
        entry.signed_in = true;
        entry.profile = Some(profile);
        self.upsert(entry)
    }

    /// Was there a sign-in here, but does it not work any more?
    pub fn is_signed_out(&self, platform: Platform) -> bool {
        store_platform(platform)
            .is_some_and(|p| self.list().iter().any(|e| e.platform == p && (!e.signed_in || e.expired)))
    }

    /// Is there a usable sign-in for this platform?
    pub fn is_signed_in(&self, platform: Platform) -> bool {
        store_platform(platform)
            .is_some_and(|p| self.list().iter().any(|e| e.platform == p && e.signed_in && !e.expired))
    }

    /// Take over the cookies of a `cookies.txt`: those of one site, or of all sites.
    pub async fn add(&self, only: Option<Platform>, label: &str, text: &str) -> Result<AddReport> {
        if text.trim().is_empty() {
            return Err(Error::invalid("Paste the contents of a cookies.txt file first."));
        }
        if text.len() > MAX_INPUT {
            return Err(Error::invalid("That file is too large to be a cookies.txt."));
        }
        let all = parse(text);
        if all.is_empty() {
            return Err(Error::invalid(
                "This is not a cookies.txt file. Export the cookies in “Netscape” format and paste everything.",
            ));
        }
        let mut report = AddReport { added: Vec::new(), ignored: 0, warning: None };
        let wanted = |platform: Platform| only.is_none_or(|only| only == platform);
        report.ignored = all.iter().filter(|c| !site_of(&c.domain).is_some_and(wanted)).count();
        for (platform, _) in SITES.into_iter().filter(|(platform, _)| wanted(*platform)) {
            let cookies: Vec<_> = all.iter().filter(|c| site_of(&c.domain) == Some(platform)).cloned().collect();
            if cookies.is_empty() {
                continue;
            }
            let (signed_in, expires_at) = self.store(platform, label, &cookies).await?;
            if !signed_in {
                report.warning = Some(format!(
                    "No {} sign-in found in these cookies. Sign in on the site first, then export again.",
                    platform.name()
                ));
            } else if expires_at.is_some_and(|t| t < now_ms()) {
                report.warning = Some(format!("The {} sign-in in these cookies has already expired.", platform.name()));
            }
            report.added.push(platform);
        }
        if report.added.is_empty() {
            let sites = only.map_or("YouTube, SoundCloud, Deezer or Bandcamp", Platform::name);
            return Err(Error::invalid(format!(
                "There are no cookies of {sites} in this file. Sign in there first, then export again."
            )));
        }
        Ok(report)
    }

    async fn store(&self, platform: Platform, label: &str, cookies: &[Cookie]) -> Result<(bool, Option<i64>)> {
        let (signed_in, expires_at) = sign_in_status(platform, cookies);
        self.vault.put(secret_name(platform), render(cookies).as_bytes()).await?;
        let label = label.trim();
        self.upsert(Entry {
            platform,
            label: if label.is_empty() { platform.name().to_owned() } else { label.chars().take(120).collect() },
            signed_in,
            expires_at,
            created_at: now_ms(),
            profile: None,
        })?;
        Ok((signed_in, expires_at))
    }

    /// Keep the cookies from the sign-in window, once they amount to a sign-in. Returns
    /// whether they do.
    pub async fn accept(&self, platform: Platform, cookies: Vec<Cookie>) -> Result<bool> {
        if !is_sign_in(platform, &cookies) {
            return Ok(false);
        }
        let ours: Vec<_> =
            cookies.into_iter().filter(|c| c.is_clean() && site_of(&c.domain) == Some(platform)).collect();
        self.store(platform, "", &ours).await?;
        Ok(true)
    }

    /// The site does not know this sign-in any more.
    pub fn mark_signed_out(&self, platform: Platform) -> Result<()> {
        let platform = store_platform(platform);
        let Some(mut entry) = self.read().iter().find(|e| Some(e.platform) == platform).cloned() else {
            return Ok(());
        };
        entry.signed_in = false;
        self.upsert(entry)
    }

    pub fn remove(&self, platform: Platform) -> Result<()> {
        self.vault.remove(secret_name(platform))?;
        let mut entries = self.entries.write().unwrap_or_else(|e| e.into_inner());
        entries.retain(|e| e.platform != platform);
        self.save(&entries)
    }

    /// The cookies of a site, as long as they are good for something. Without a sign-in,
    /// Crate gets more done as a visitor like any other.
    pub async fn jar(&self, platform: Platform) -> Result<Option<Jar>> {
        if self.is_signed_in(platform) { self.stored(platform).await } else { Ok(None) }
    }

    /// The same, also if the site refused them the last time.
    pub async fn stored(&self, platform: Platform) -> Result<Option<Jar>> {
        let Some(platform) = store_platform(platform) else { return Ok(None) };
        if !self.list().iter().any(|e| e.platform == platform && !e.expired) {
            return Ok(None);
        }
        Ok(self.vault.get_string(secret_name(platform)).await?.map(|text| Jar { platform, text }))
    }

    /// Sites renew their session cookies as they are used. Keep the renewed ones, but
    /// only if they still amount to a sign-in, so a site logging us out cannot destroy
    /// a login that works.
    pub async fn renew(&self, used: &Jar, now: &str) -> Result<()> {
        if used.text.as_str() == now {
            return Ok(());
        }
        let cookies: Vec<_> = parse(now).into_iter().filter(|c| site_of(&c.domain) == Some(used.platform)).collect();
        let (signed_in, expires_at) = sign_in_status(used.platform, &cookies);
        let text = render(&cookies);
        if !signed_in || expires_at.is_some_and(|t| t < now_ms()) || text == used.text {
            return Ok(());
        }
        let Some(mut entry) = self.read().iter().find(|e| e.platform == used.platform).cloned() else {
            return Ok(()); // Removed by the user in the meantime.
        };
        self.vault.put(secret_name(used.platform), text.as_bytes()).await?;
        entry.expires_at = expires_at;
        self.upsert(entry)
    }

    /// Move the plaintext cookie files of the Python releases into the vault.
    pub async fn import_legacy(&self, dir: PathBuf) {
        #[derive(Deserialize)]
        struct OldEntry {
            filename: String,
            #[serde(default)]
            label: String,
        }
        #[derive(Deserialize)]
        struct OldIndex {
            entries: Vec<serde_json::Value>,
        }
        let Ok(raw) = std::fs::read(&self.index_path) else { return };
        if serde_json::from_slice::<Index>(&raw).is_ok() {
            return;
        }
        let Ok(old) = serde_json::from_slice::<OldIndex>(&raw) else { return };
        let mut done = Vec::new();
        for entry in old.entries.into_iter().filter_map(|e| serde_json::from_value::<OldEntry>(e).ok()) {
            // The name comes from a file on disk; never let it point outside the folder.
            let plain = !entry.filename.is_empty() && !entry.filename.contains(['/', '\\']) && entry.filename != "..";
            let path = dir.join(&entry.filename);
            let Some(text) = plain.then(|| std::fs::read_to_string(&path).ok()).flatten().map(Zeroizing::new) else {
                continue;
            };
            match self.add(None, &entry.label, &text).await {
                Ok(_) | Err(Error::Invalid(_)) => done.push(path),
                Err(err) => {
                    // Keep the plaintext and the old index, and try again next time.
                    tracing::warn!("could not move saved cookies into the vault yet: {err}");
                    let _ = write_private(&self.index_path, &raw);
                    return;
                }
            }
        }
        for path in done {
            if let Err(err) = std::fs::remove_file(&path) {
                tracing::warn!("could not remove an old cookie file: {err}");
            }
        }
        let entries = self.read().clone();
        if let Err(err) = self.save(&entries) {
            tracing::warn!("could not save the cookie index: {err}");
        }
    }

    fn upsert(&self, entry: Entry) -> Result<()> {
        let mut entries = self.entries.write().unwrap_or_else(|e| e.into_inner());
        entries.retain(|e| e.platform != entry.platform);
        entries.push(entry);
        entries.sort_by_key(|e| e.platform);
        self.save(&entries)
    }

    fn save(&self, entries: &[Entry]) -> Result<()> {
        let json = serde_json::to_vec_pretty(&Index { version: 2, entries: entries.to_vec() })
            .map_err(|e| Error::invalid(format!("could not save the cookie index: {e}")))?;
        write_private(&self.index_path, &json)
    }

    fn read(&self) -> std::sync::RwLockReadGuard<'_, Vec<Entry>> {
        self.entries.read().unwrap_or_else(|e| e.into_inner())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vault::in_memory;

    const FAR: i64 = 4_000_000_000;

    fn line(domain: &str, name: &str, expires: i64) -> String {
        format!("{domain}\tTRUE\t/\tTRUE\t{expires}\t{name}\tvalue-of-{name}\n")
    }

    fn youtube_export() -> String {
        ["# Netscape HTTP Cookie File\n".to_owned(), "\n# a comment\n".to_owned()].concat()
            + &format!("#HttpOnly_{}", line(".youtube.com", "LOGIN_INFO", FAR))
            + &line(".youtube.com", "SAPISID", FAR + 5)
            + &line(".google.com", "SID", FAR)
            + &line("bank.example", "session", FAR)
            + &line("evil-youtube.com", "LOGIN_INFO", FAR)
    }

    fn store() -> (tempfile::TempDir, CookieStore) {
        let dir = tempfile::tempdir().unwrap();
        let store = CookieStore::open(dir.path().join("cookies_index.json"), in_memory(dir.path()));
        (dir, store)
    }

    #[tokio::test]
    async fn keeps_only_what_is_needed() {
        let (dir, store) = store();
        let report = store.add(None, "", &youtube_export()).await.unwrap();
        assert_eq!(report.added, [Platform::Youtube]);
        assert_eq!(report.ignored, 3);
        assert!(report.warning.is_none());
        let jar = store.jar(Platform::YoutubeMusic).await.unwrap().unwrap();
        assert!(jar.text.contains("#HttpOnly_.youtube.com\tTRUE\t/\tTRUE\t4000000000\tLOGIN_INFO"));
        assert!(!jar.text.contains("google.com") && !jar.text.contains("bank") && !jar.text.contains("evil"));
        assert!(store.is_signed_in(Platform::YoutubeMusic) && !store.is_signed_in(Platform::Tidal));
        assert!(!store.is_signed_in(Platform::Soundcloud));
        assert_eq!(
            jar.header("music.youtube.com").as_str(),
            "LOGIN_INFO=value-of-LOGIN_INFO; SAPISID=value-of-SAPISID"
        );
        assert!(jar.header("youtube.com.evil.example").is_empty());
        assert_eq!(jar.value("SAPISID").unwrap().as_str(), "value-of-SAPISID");
        // Nothing readable anywhere on disk.
        for file in std::fs::read_dir(dir.path()).unwrap() {
            let raw = std::fs::read(file.unwrap().path()).unwrap();
            assert!(!raw.windows(8).any(|w| w == b"value-of"));
        }
    }

    #[tokio::test]
    async fn one_export_can_hold_several_sites() {
        let (_dir, store) = store();
        let text = youtube_export() + &line(".soundcloud.com", "oauth_token", FAR);
        assert_eq!(store.add(None, "mine", &text).await.unwrap().added, [Platform::Youtube, Platform::Soundcloud]);
        store.remove(Platform::Youtube).unwrap();
        assert!(store.jar(Platform::Youtube).await.unwrap().is_none());
        assert!(store.jar(Platform::Soundcloud).await.unwrap().is_some());
    }

    #[tokio::test]
    async fn the_sign_in_window_is_done_once_there_is_a_sign_in() {
        let (_dir, store) = store();
        let cookie = |domain: &str, name: &str, value: &str| Cookie {
            http_only: true,
            domain: domain.into(),
            path: "/".into(),
            secure: true,
            expires: None,
            name: name.into(),
            value: value.into(),
        };
        let visitor = vec![cookie(".deezer.com", "sid", "x"), cookie(".evil.example", "arl", "x")];
        assert!(!store.accept(Platform::Deezer, visitor.clone()).await.unwrap());
        assert!(store.list().is_empty());
        let mut user = visitor;
        user.extend([cookie(".deezer.com", "arl", "secret"), cookie(".deezer.com", "odd", "a\n.evil\tTRUE")]);
        assert!(store.accept(Platform::Deezer, user).await.unwrap());
        assert!(store.is_signed_in(Platform::Deezer));
        let jar = store.jar(Platform::Deezer).await.unwrap().unwrap();
        assert_eq!(jar.header("www.deezer.com").as_str(), "sid=x; arl=secret");

        let profile = SiteProfile { name: Some("me".into()), premium: Some(true), plan: None };
        store.confirm(Platform::Deezer, profile.clone()).unwrap();
        assert_eq!(store.profile(Platform::Deezer), Some(profile.clone()));
        assert_eq!(store.profile(Platform::Soundcloud), None);

        // Once the site has had enough of it, the cookies stay behind for another try.
        store.mark_signed_out(Platform::Deezer).unwrap();
        assert!(store.is_signed_out(Platform::Deezer) && !store.is_signed_out(Platform::Soundcloud));
        assert!(store.jar(Platform::Deezer).await.unwrap().is_none());
        assert!(store.stored(Platform::Deezer).await.unwrap().is_some());
        store.confirm(Platform::Deezer, profile.clone()).unwrap();
        assert!(store.is_signed_in(Platform::Deezer) && !store.is_signed_out(Platform::Deezer));
        // "Do not know" does not make a subscription disappear, but "no" does.
        store.confirm(Platform::Deezer, SiteProfile { premium: None, ..profile.clone() }).unwrap();
        assert_eq!(store.profile(Platform::Deezer), Some(profile.clone()));
        store.confirm(Platform::Deezer, SiteProfile { premium: Some(false), ..profile }).unwrap();
        assert_eq!(store.profile(Platform::Deezer).unwrap().premium, Some(false));
    }

    #[tokio::test]
    async fn useless_input_is_refused_or_flagged() {
        let (_dir, store) = store();
        assert!(store.add(None, "", "").await.is_err());
        assert!(store.add(None, "", "hello world").await.is_err());
        assert!(store.add(None, "", &line(".example.com", "a", FAR)).await.is_err());
        // Asked for one site, the others do not come along.
        let err = store.add(Some(Platform::Deezer), "", &youtube_export()).await.unwrap_err();
        assert!(err.to_string().contains("no cookies of Deezer") && store.list().is_empty());
        let anonymous = store.add(None, "", &line(".youtube.com", "PREF", FAR)).await.unwrap();
        assert!(anonymous.warning.unwrap().contains("No YouTube sign-in"));
        assert!(!store.is_signed_in(Platform::Youtube));
        let expired = line(".youtube.com", "LOGIN_INFO", 1_000) + &line(".youtube.com", "SAPISID", 1_000);
        assert!(store.add(None, "", &expired).await.unwrap().warning.unwrap().contains("expired"));
        assert!(store.jar(Platform::Youtube).await.unwrap().is_none(), "expired cookies are not used");
    }

    #[tokio::test]
    async fn renewed_cookies_are_kept_but_a_logout_is_not() {
        let (_dir, store) = store();
        store.add(None, "", &youtube_export()).await.unwrap();
        let jar = store.jar(Platform::Youtube).await.unwrap().unwrap();
        store.renew(&jar, &line(".youtube.com", "PREF", FAR)).await.unwrap();
        let same = store.jar(Platform::Youtube).await.unwrap().unwrap();
        assert_eq!(same.text, jar.text);
        let renewed = jar.text.replace("4000000005", "4000000099") + &line(".google.com", "SID", FAR);
        store.renew(&jar, &renewed).await.unwrap();
        let after = store.jar(Platform::Youtube).await.unwrap().unwrap();
        assert!(after.text.contains("4000000099") && !after.text.contains("google.com"));
    }

    #[tokio::test]
    async fn plaintext_files_of_the_old_version_are_moved() {
        let (dir, store) = store();
        let cookies = dir.path().join("cookies");
        std::fs::create_dir(&cookies).unwrap();
        std::fs::write(cookies.join("abc.txt"), youtube_export()).unwrap();
        std::fs::write(dir.path().join("outside.txt"), youtube_export()).unwrap();
        std::fs::write(
            dir.path().join("cookies_index.json"),
            r#"{"entries":[{"id":"abc","label":"Premium","platform":"youtube","filename":"abc.txt",
                "domains":[],"created_at":"2026-05-01T10:00:00"},
                {"id":"x","filename":"../outside.txt","label":"x"}]}"#,
        )
        .unwrap();
        store.import_legacy(cookies.clone()).await;
        assert!(!cookies.join("abc.txt").exists());
        assert!(dir.path().join("outside.txt").exists());
        assert_eq!(store.list().len(), 1);
        assert_eq!(store.list()[0].label, "Premium");
        let reopened: Index =
            serde_json::from_slice(&std::fs::read(dir.path().join("cookies_index.json")).unwrap()).unwrap();
        assert_eq!(reopened.entries.len(), 1);
    }
}
