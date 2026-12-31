//! Search on YouTube and YouTube Music through the same JSON interface their own web
//! pages use. Answers in about half a second, where starting yt-dlp for the same
//! search takes two to three times as long. With the user's sign-in, it also answers
//! for their own account; see [ytmusic](crate::ytmusic).

use std::fmt::Write as _;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use reqwest::Client;
use reqwest::header::{AUTHORIZATION, COOKIE};
use serde::Serialize;
use serde_json::{Value, json};
use sha1::{Digest, Sha1};
use tokio::time::Instant;
use zeroize::Zeroizing;

use crate::cookies::{Jar, SiteProfile};
use crate::cover::thumbnail;
use crate::error::{Error, Result};
use crate::platform::is_video_id;
use crate::util::{now_ms, utc_date_compact};

const BROWSER: &str = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) \
Chrome/142.0.0.0 Safari/537.36";
/// Search filters as the web pages send them.
const SONGS_ONLY: &str = "EgWKAQIIAWoMEA4QChADEAQQCRAF";
const VIDEOS_ONLY: &str = "EgIQAQ%3D%3D";

/// A song on YouTube Music or a video on YouTube.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct Hit {
    pub id: String,
    pub title: String,
    pub artists: Vec<String>,
    pub album: Option<String>,
    pub duration: Option<f64>,
    pub thumbnail: Option<String>,
    pub views: Option<u64>,
    pub explicit: bool,
    /// From the music catalogue, with real artist and title fields.
    pub is_song: bool,
    /// The complete address, for sites other than YouTube.
    pub page: Option<String>,
}

impl Hit {
    pub fn url(&self) -> String {
        if let Some(page) = &self.page {
            page.clone()
        } else if self.is_song {
            format!("https://music.youtube.com/watch?v={}", self.id)
        } else {
            format!("https://www.youtube.com/watch?v={}", self.id)
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Site {
    Music,
    Youtube,
}

impl Site {
    fn name(self) -> &'static str {
        match self {
            Self::Music => "YouTube Music",
            Self::Youtube => "YouTube",
        }
    }

    fn host(self) -> &'static str {
        match self {
            Self::Music => "music.youtube.com",
            Self::Youtube => "www.youtube.com",
        }
    }

    fn context(self) -> Value {
        let (name, version) = match self {
            Self::Music => ("WEB_REMIX", format!("1.{}.01.00", utc_date_compact())),
            Self::Youtube => ("WEB", format!("2.{}.00.00", utc_date_compact())),
        };
        json!({ "client": { "clientName": name, "clientVersion": version, "hl": "en", "gl": "US" } })
    }
}

/// Is this a question, or does it change something? Then it is never sent twice.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Ask {
    Read,
    Change,
}

/// Both sites share one account, which is under this name in the Accounts tab.
pub(crate) const ACCOUNT: &str = "YouTube";

/// What refusals to search are filed under: downloads can go on meanwhile.
pub const SEARCH: &str = "YouTube's search";

/// Searching goes at a walking pace, and not at all for a while when YouTube has had
/// enough of it. Whoever keeps knocking then is only kept out longer.
struct Pace {
    /// Time between two searches, once the first few are done.
    every: Duration,
    state: Mutex<PaceState>,
}

#[derive(Default)]
struct PaceState {
    /// When the next search would be due if none of them came early.
    due: Option<Instant>,
    closed_until: Option<Instant>,
    /// Refusals without an answer in between.
    refusals: u32,
}

impl Pace {
    /// This many can go right away after a quiet time.
    const AT_ONCE: u32 = 8;
    const LONGEST: Duration = Duration::from_secs(3600);

    fn new(every: Duration) -> Arc<Self> {
        Arc::new(Self { every, state: Mutex::default() })
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, PaceState> {
        self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn is_open(&self) -> Result<()> {
        let left = self.lock().closed_until.map(|until| until.saturating_duration_since(Instant::now()));
        match left.filter(|left| !left.is_zero()) {
            Some(left) => Err(Error::RateLimited { service: SEARCH, retry_after: Some(left) }),
            None => Ok(()),
        }
    }

    /// Wait for a turn.
    async fn turn(&self) -> Result<()> {
        self.is_open()?;
        let early = self.every * (Self::AT_ONCE - 1);
        let wait = {
            let mut state = self.lock();
            let now = Instant::now();
            let due = state.due.map_or(now, |due| due.max(now));
            state.due = Some(due + self.every);
            due.saturating_duration_since(now).saturating_sub(early)
        };
        if !wait.is_zero() {
            tokio::time::sleep(wait).await;
            // Somebody else may have been turned away meanwhile.
            self.is_open()?;
        }
        Ok(())
    }

    /// Take the answer to heart.
    fn heard<T>(&self, answer: Result<T>) -> Result<T> {
        match answer {
            Err(Error::RateLimited { retry_after, .. }) => {
                self.is_open()?;
                let mut state = self.lock();
                state.refusals += 1;
                let pause = retry_after.unwrap_or(Duration::from_secs(120)) * state.refusals;
                let pause = pause.min(Self::LONGEST);
                state.closed_until = Some(Instant::now() + pause);
                tracing::warn!("YouTube does not want to be searched for now; waiting {} seconds", pause.as_secs());
                Err(Error::RateLimited { service: SEARCH, retry_after: Some(pause) })
            }
            Ok(answer) => {
                self.lock().refusals = 0;
                Ok(answer)
            }
            other => other,
        }
    }
}

#[derive(Clone)]
pub struct InnerTube {
    http: Client,
    music: String,
    youtube: String,
    pace: Arc<Pace>,
}

impl InnerTube {
    pub fn new(http: Client) -> Self {
        let pace = Pace::new(Duration::from_secs(1));
        Self { pace, ..Self::at(http, "https://music.youtube.com", "https://www.youtube.com") }
    }

    /// Somewhere else, as fast as it goes.
    pub fn at(http: Client, music: &str, youtube: &str) -> Self {
        Self { http, music: music.into(), youtube: youtube.into(), pace: Pace::new(Duration::ZERO) }
    }

    async fn search(&self, site: Site, query: &str, filter: &str) -> Result<Value> {
        let body = json!({ "query": clean(query)?, "params": filter });
        self.pace.turn().await?;
        self.pace.heard(self.ask(site, "search", body, None, Ask::Read).await)
    }

    pub async fn songs(&self, query: &str) -> Result<Vec<Hit>> {
        let answer = self.search(Site::Music, query, SONGS_ONLY).await?;
        Ok(find_all(&answer, "musicResponsiveListItemRenderer").into_iter().filter_map(song).collect())
    }

    pub async fn videos(&self, query: &str) -> Result<Vec<Hit>> {
        let answer = self.search(Site::Youtube, query, VIDEOS_ONLY).await?;
        Ok(find_all(&answer, "videoRenderer").into_iter().filter_map(video).collect())
    }

    /// Whose account is this, and does it have Premium? Fails with [`Error::SignedOut`] if
    /// YouTube does not know the sign-in any more, which the cookies themselves do not show.
    pub async fn profile(&self, jar: &Jar) -> Result<SiteProfile> {
        let home = json!({ "browseId": "FEwhat_to_watch" });
        let (menu, home) = tokio::join!(
            self.ask(Site::Music, "account/account_menu", json!({}), Some(jar), Ask::Read),
            self.ask(Site::Youtube, "browse", home, Some(jar), Ask::Read),
        );
        // Not everyone can use YouTube Music, so one of the two is enough.
        let (menu, home) = match (menu, home) {
            (Err(err @ Error::SignedOut(_)), _) | (_, Err(err @ Error::SignedOut(_))) | (Err(err), Err(_)) => {
                return Err(err);
            }
            (menu, home) => (menu.unwrap_or_default(), home.unwrap_or_default()),
        };
        let header = find_all(&menu, "activeAccountHeaderRenderer").into_iter().next();
        let name = header.and_then(|h| text(&h["accountName"]).or_else(|| text(&h["channelHandle"])));
        if name.is_none() && is_signed_in(&menu).or_else(|| is_signed_in(&home)) != Some(true) {
            let message = "did not say whose account this is".into();
            return Err(Error::Http { service: "YouTube", status: None, message });
        }
        let premium = has_premium(&menu, &home);
        let plan = (premium == Some(true)).then(|| "Premium".to_owned());
        Ok(SiteProfile { name, premium, plan })
    }

    pub(crate) async fn ask(
        &self,
        site: Site,
        path: &str,
        mut body: Value,
        jar: Option<&Jar>,
        kind: Ask,
    ) -> Result<Value> {
        let base = if site == Site::Music { &self.music } else { &self.youtube };
        body["context"] = site.context();
        let origin = format!("https://{}", site.host());
        let user = jar.map(|jar| Ok::<_, Error>((jar.header(site.host()), sign(jar, &origin)?))).transpose()?;
        let more = if path.contains('?') { '&' } else { '?' };
        let request = || {
            let mut request = self
                .http
                .post(format!("{base}/youtubei/v1/{path}{more}prettyPrint=false"))
                .header("User-Agent", BROWSER)
                .header("Origin", &origin)
                .header("Referer", format!("{origin}/"))
                .header("X-Goog-Api-Format-Version", "1");
            if let Some((cookies, signature)) = &user {
                request = request
                    .header(COOKIE, cookies.as_str())
                    .header(AUTHORIZATION, signature.as_str())
                    .header("X-Goog-AuthUser", "0")
                    .header("X-Origin", &origin);
            }
            request.json(&body)
        };
        let answer = match kind {
            Ask::Read => crate::http::json(site.name(), request).await,
            Ask::Change => crate::http::change(site.name(), request).await,
        }?;
        // To cookies it does not accept, YouTube answers as if to a stranger.
        if user.is_some() && is_signed_in(&answer) == Some(false) {
            return Err(Error::SignedOut(ACCOUNT));
        }
        Ok(answer)
    }
}

/// Did YouTube recognise the user? Every answer says so, for its own statistics.
pub(crate) fn is_signed_in(answer: &Value) -> Option<bool> {
    let services = answer["responseContext"]["serviceTrackingParams"].as_array()?;
    let mut params = services.iter().filter_map(|service| service["params"].as_array()).flatten();
    match params.find(|param| param["key"] == "logged_in")?["value"].as_str()? {
        "1" => Some(true),
        "0" => Some(false),
        _ => None,
    }
}

/// Does this account get the better sound? `None` if there is no telling.
fn has_premium(menu: &Value, home: &Value) -> Option<bool> {
    // The logo at the top of the page is a different one for subscribers.
    let logo = &home["topbar"]["desktopTopbarRenderer"]["logo"]["topbarLogoRenderer"];
    let tooltip = text(&logo["tooltipText"]).unwrap_or_default().to_lowercase();
    if logo["iconImage"]["iconType"] == "YOUTUBE_PREMIUM_LOGO" || tooltip.contains("premium") {
        return Some(true);
    }
    // Whoever does not have it yet, gets it offered in the menu. If that is missing it can
    // be the subscription for music only, which does not come with the logo.
    let offered = find_all(menu, "browseId").into_iter().any(|id| id == "SPunlimited");
    offered.then_some(false)
}

/// YouTube wants proof that whoever sends the cookies can also read them.
fn sign(jar: &Jar, origin: &str) -> Result<Zeroizing<String>> {
    let now = now_ms() / 1000;
    let mut out = Zeroizing::new(String::new());
    let third = jar.value("__Secure-3PAPISID");
    let first = jar.value("SAPISID").or_else(|| third.clone());
    for (scheme, secret) in
        [("SAPISIDHASH", first), ("SAPISID1PHASH", jar.value("__Secure-1PAPISID")), ("SAPISID3PHASH", third)]
    {
        let Some(secret) = secret else { continue };
        let text = Zeroizing::new(format!("{now} {} {origin}", secret.as_str()));
        if !out.is_empty() {
            out.push(' ');
        }
        let _ = write!(out, "{scheme} {now}_");
        for byte in Sha1::digest(text.as_bytes()) {
            let _ = write!(out, "{byte:02x}");
        }
    }
    if out.is_empty() { Err(Error::SignedOut(ACCOUNT)) } else { Ok(out) }
}

fn clean(query: &str) -> Result<String> {
    let query: String = query.chars().map(|c| if c.is_control() { ' ' } else { c }).take(300).collect();
    let query = query.trim();
    if query.is_empty() { Err(Error::invalid("Type something to search for.")) } else { Ok(query.to_owned()) }
}

/// Collect every object stored under `key`, wherever the page layout has put it.
pub(crate) fn find_all<'a>(value: &'a Value, key: &str) -> Vec<&'a Value> {
    fn walk<'a>(value: &'a Value, key: &str, out: &mut Vec<&'a Value>) {
        match value {
            Value::Object(map) => match map.get(key) {
                Some(found) => out.push(found),
                None => map.values().for_each(|v| walk(v, key, out)),
            },
            Value::Array(list) => list.iter().for_each(|v| walk(v, key, out)),
            _ => {}
        }
    }
    let mut out = Vec::new();
    walk(value, key, &mut out);
    out
}

/// Text comes in one piece, or in pieces that each have a link of their own.
pub(crate) fn text(value: &Value) -> Option<String> {
    let whole = value["simpleText"].as_str().map(str::to_owned);
    let text = whole.or_else(|| Some(value["runs"].as_array()?.iter().filter_map(|r| r["text"].as_str()).collect()));
    text.filter(|t: &String| !t.trim().is_empty())
}

/// The page a piece of text links to.
pub(crate) fn page_of(run: &Value) -> &str {
    run["navigationEndpoint"]["browseEndpoint"]["browseId"].as_str().unwrap_or_default()
}

/// A song in search results or in a playlist.
pub(crate) fn song(item: &Value) -> Option<Hit> {
    let column =
        |n: usize| item["flexColumns"][n]["musicResponsiveListItemFlexColumnRenderer"]["text"]["runs"].as_array();
    let title_run = column(0)?.first()?;
    let id = item["playlistItemData"]["videoId"]
        .as_str()
        .or_else(|| title_run["navigationEndpoint"]["watchEndpoint"]["videoId"].as_str())
        .filter(|id| is_video_id(id))?;
    let mut hit = Hit {
        id: id.to_owned(),
        title: column(0)?.iter().filter_map(|r| r["text"].as_str()).collect(),
        is_song: true,
        explicit: item["badges"].to_string().contains("MUSIC_EXPLICIT_BADGE"),
        thumbnail: item["thumbnail"]["musicThumbnailRenderer"]["thumbnail"]["thumbnails"]
            .as_array()
            .and_then(|t| t.last())
            .and_then(|t| t["url"].as_str())
            .map(thumbnail),
        ..Hit::default()
    };
    // "Artist, Artist & Artist • Album • 3:45": the links tell which is which.
    // Now and then YouTube Music does not say who made it.
    let runs = column(1).map(Vec::as_slice).unwrap_or_default();
    for run in runs {
        let Some(text) = run["text"].as_str() else { continue };
        let target = page_of(run);
        if target.starts_with("MPRE") {
            hit.album = Some(text.to_owned());
        } else if target.starts_with("UC") {
            hit.artists.push(text.to_owned());
        } else if let Some(seconds) = clock(text) {
            hit.duration = Some(seconds);
        }
    }
    // Playlists have a column for each; in search results the third one is something else.
    let album = column(2).and_then(|runs| runs.first()).filter(|run| page_of(run).starts_with("MPRE"));
    if hit.album.is_none() {
        hit.album = album.and_then(|run| run["text"].as_str()).map(str::to_owned);
    }
    if hit.duration.is_none() {
        let length = &item["fixedColumns"][0]["musicResponsiveListItemFixedColumnRenderer"]["text"];
        hit.duration = self::text(length).and_then(|t| clock(&t));
    }
    if hit.artists.is_empty() {
        // Artists without a page of their own are plain text in front of the first dot.
        let text: String = runs.iter().filter_map(|r| r["text"].as_str()).collect();
        let names = text.split(" • ").next().unwrap_or_default();
        hit.artists = names.split([',', '&']).map(str::trim).filter(|n| !n.is_empty()).map(str::to_owned).collect();
    }
    Some(hit)
}

fn video(item: &Value) -> Option<Hit> {
    let id = item["videoId"].as_str().filter(|id| is_video_id(id))?;
    Some(Hit {
        id: id.to_owned(),
        title: text(&item["title"])?,
        artists: text(&item["ownerText"]).or_else(|| text(&item["longBylineText"])).into_iter().collect(),
        // Live streams have no length; those cannot be downloaded as a track.
        duration: text(&item["lengthText"]).and_then(|t| clock(&t)),
        thumbnail: Some(format!("https://i.ytimg.com/vi/{id}/mqdefault.jpg")),
        views: text(&item["viewCountText"])
            .and_then(|t| t.chars().filter(char::is_ascii_digit).collect::<String>().parse().ok()),
        ..Hit::default()
    })
}

/// "3:45" or "1:02:03" in seconds.
fn clock(text: &str) -> Option<f64> {
    let parts: Vec<u32> = text.trim().split(':').map(|p| p.parse().ok()).collect::<Option<_>>()?;
    match parts[..] {
        [m, s] if s < 60 => Some(f64::from(m * 60 + s)),
        [h, m, s] if m < 60 && s < 60 && h < 1000 => Some(f64::from(h * 3600 + m * 60 + s)),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{Reply, serve};
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[tokio::test(start_paused = true)]
    async fn searching_goes_at_a_walking_pace() {
        let pace = Pace::new(Duration::from_secs(1));
        let started = Instant::now();
        let mut at = Vec::new();
        for _ in 0..12 {
            pace.turn().await.unwrap();
            at.push(started.elapsed().as_secs());
        }
        assert_eq!(at, [0, 0, 0, 0, 0, 0, 0, 0, 1, 2, 3, 4]);
        // After a quiet minute there is room for a few quick ones again.
        tokio::time::sleep(Duration::from_secs(60)).await;
        let started = Instant::now();
        for _ in 0..8 {
            pace.turn().await.unwrap();
        }
        assert_eq!(started.elapsed().as_secs(), 0);
        // Being turned away again and again takes longer every time, up to a point.
        let refused = || Err::<(), _>(Error::RateLimited { service: "x", retry_after: Some(Duration::from_secs(600)) });
        for minutes in [10, 20, 30, 40, 50, 60, 60] {
            let Err(Error::RateLimited { service: SEARCH, retry_after: Some(pause) }) = pace.heard(refused()) else {
                panic!("not refused")
            };
            assert_eq!(pause.as_secs() / 60, minutes);
            assert!(pace.turn().await.is_err());
            tokio::time::sleep(pause).await;
            pace.turn().await.unwrap();
        }
        pace.heard(Ok(())).unwrap();
        assert_eq!(pace.lock().refusals, 0);
    }

    #[tokio::test]
    async fn no_more_searches_after_a_refusal() {
        static HITS: AtomicUsize = AtomicUsize::new(0);
        let base = serve(|r| {
            if r.path.contains("/browse") {
                return Reply::json("{}");
            }
            HITS.fetch_add(1, Ordering::SeqCst);
            let sorry = "<h1>We're sorry...</h1> ... your computer or network may be sending automated queries.";
            Reply::bytes(sorry.into()).with_status(403)
        })
        .await;
        let tube = InnerTube::at(Client::new(), &base, &base);
        for _ in 0..3 {
            let err = tube.songs("a").await.unwrap_err();
            assert!(err.to_string().contains("YouTube's search is turning Crate away"), "{err}");
            assert!(err.to_string().contains("10 minutes"), "{err}");
        }
        assert!(tube.clone().videos("b").await.is_err());
        assert_eq!(HITS.load(Ordering::SeqCst), 1);
        // Reading playlists is something else.
        assert!(tube.ask(Site::Music, "browse", json!({}), None, Ask::Read).await.is_ok());
    }

    /// Shape taken from a real response, reduced to what the parser looks at.
    fn song_item(id: &str, title: &str, second_line: &Value) -> Value {
        json!({"musicResponsiveListItemRenderer": {
            "thumbnail": {"musicThumbnailRenderer": {"thumbnail": {"thumbnails": [
                {"url": "https://yt3.googleusercontent.com/abc=w60-h60-l90-rj"},
                {"url": "https://yt3.googleusercontent.com/abc=w120-h120-l90-rj"}]}}},
            "flexColumns": [
                {"musicResponsiveListItemFlexColumnRenderer": {"text": {"runs": [{"text": title,
                    "navigationEndpoint": {"watchEndpoint": {"videoId": id}}}]}}},
                {"musicResponsiveListItemFlexColumnRenderer": {"text": {"runs": second_line}}},
            ],
            "badges": [{"musicInlineBadgeRenderer": {"icon": {"iconType": "MUSIC_EXPLICIT_BADGE"}}}],
            "playlistItemData": {"videoId": id},
        }})
    }

    fn link(text: &str, id: &str) -> Value {
        json!({"text": text, "navigationEndpoint": {"browseEndpoint": {"browseId": id}}})
    }

    #[tokio::test]
    async fn songs_are_parsed() {
        let dot = json!({"text": " • "});
        let answer = json!({"contents": {"deep": [{"shelf": {"contents": [
            song_item("Pk9vPMurHVo", "Sneaky Snitch", &json!([
                link("Kevin MacLeod", "UCxyz"), {"text": " & "}, link("Friend", "UCabc"), dot,
                link("Mystery", "MPREb_1"), dot, {"text": "2:17"}])),
            song_item("aaaaaaaaaaa", "Plain", &json!([{"text": "One, Two"}, dot, {"text": "1:02:03"}])),
            song_item("not an id", "Broken", &json!([{"text": "x"}])),
            {"musicResponsiveListItemRenderer": {"unexpected": true}},
        ]}}]}});
        let answer = answer.to_string();
        let base = serve(move |r| {
            assert_eq!((r.method.as_str(), r.header("origin").is_some()), ("POST", true));
            let sent: Value = serde_json::from_str(&r.body).unwrap();
            assert_eq!(sent["query"], "kevin \u{1f600}");
            Reply::json(&answer)
        })
        .await;
        let tube = InnerTube::at(Client::new(), &base, &base);
        let hits = tube.songs(" kevin \u{1f600}\n").await.unwrap();
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0].artists, ["Kevin MacLeod", "Friend"]);
        assert_eq!((hits[0].album.as_deref(), hits[0].duration), (Some("Mystery"), Some(137.0)));
        assert!(hits[0].explicit && hits[0].is_song);
        assert_eq!(hits[1].artists, ["One", "Two"]);
        assert_eq!(hits[1].duration, Some(3723.0));
        assert!(tube.songs("  ").await.is_err());
    }

    /// What every answer says about whoever asked.
    fn to(logged_in: &str, mut answer: Value) -> Value {
        answer["responseContext"] = json!({"serviceTrackingParams": [
            {"service": "GFEEDBACK", "params": [{"key": "browse_id", "value": "x"}]},
            {"service": "GUIDED_HELP", "params": [{"key": "logged_in", "value": logged_in}]}]});
        answer
    }

    #[tokio::test]
    async fn the_account_and_what_it_is_worth() {
        let cookies = [("LOGIN_INFO", "x"), ("SAPISID", "abc/def")];
        let jar = crate::testing::jar(crate::platform::Platform::Youtube, &cookies).await;
        let menu = |name: Option<&str>, offer: bool| {
            let link =
                |id: &str| json!({"compactLinkRenderer": {"navigationEndpoint": {"browseEndpoint": {"browseId": id}}}});
            let header = name.map(|n| json!({"activeAccountHeaderRenderer": {"accountName": {"runs": [{"text": n}]}}}));
            json!({"header": header, "items": [link("UCme"), offer.then(|| link("SPunlimited"))]})
        };
        let home = |icon: &str, tooltip: &str| {
            json!({"topbar": {"desktopTopbarRenderer": {"logo": {"topbarLogoRenderer":
                {"iconImage": {"iconType": icon}, "tooltipText": {"runs": [{"text": tooltip}]}}}}}})
        };
        let plain = || home("YOUTUBE_LOGO", "YouTube Home");
        let ask = async |menu: Value, home: Value| {
            let base = serve(move |r| {
                assert!(r.header("authorization").unwrap().starts_with("SAPISIDHASH "));
                let menu_asked = r.path.starts_with("/youtubei/v1/account/account_menu");
                assert_eq!(menu_asked, r.body.contains("WEB_REMIX"), "the menu comes from YouTube Music");
                let answer = if menu_asked { &menu } else { &home };
                if answer.is_null() { Reply::status(403) } else { Reply::json(&answer.to_string()) }
            })
            .await;
            InnerTube::at(Client::new(), &base, &base).profile(&jar).await
        };
        let premium = async |menu, home| ask(menu, home).await.unwrap().premium;

        let found =
            ask(to("1", menu(Some("Sam"), false)), to("1", home("YOUTUBE_PREMIUM_LOGO", "YouTube Premium Home")));
        let found = found.await.unwrap();
        assert_eq!(
            (found.name.as_deref(), found.premium, found.plan.as_deref()),
            (Some("Sam"), Some(true), Some("Premium"))
        );
        // Offered in the menu: then it is not there yet.
        assert_eq!(premium(to("1", menu(Some("Sam"), true)), to("1", plain())).await, Some(false));
        // Premium for music only does not show, but the first download will tell.
        assert_eq!(premium(to("1", menu(Some("Sam"), false)), to("1", plain())).await, None);
        // A menu that looks different, or one of the two pages that is not there.
        assert_eq!(premium(to("1", menu(None, false)), to("1", home("YOUTUBE_PREMIUM_LOGO", ""))).await, Some(true));
        assert_eq!(premium(Value::Null, to("1", home("YOUTUBE_PREMIUM_LOGO", ""))).await, Some(true));
        assert_eq!(premium(to("1", menu(Some("Sam"), true)), Value::Null).await, Some(false));

        // The cookies look fine, but YouTube does not know them any more.
        let err = ask(to("0", menu(None, true)), to("0", plain())).await.unwrap_err();
        assert!(matches!(err, Error::SignedOut("YouTube")), "{err}");
        assert!(err.to_string().contains("Sign in again under Accounts → YouTube"), "{err}");
        // Without any sign of it, that is not for Crate to decide.
        for (menu, home) in [(json!({}), json!({})), (Value::Null, Value::Null)] {
            let err = ask(menu, home).await.unwrap_err();
            assert!(matches!(err, Error::Http { .. }), "{err}");
        }
    }

    #[tokio::test]
    async fn videos_are_parsed() {
        let answer = json!({"x": [{"videoRenderer": {
            "videoId": "LrM_Y39Gmhk",
            "title": {"runs": [{"text": "Kevin MacLeod: "}, {"text": "Monkeys"}]},
            "ownerText": {"runs": [{"text": "Archive"}]},
            "lengthText": {"simpleText": "2:11"},
            "viewCountText": {"simpleText": "1,324,948 views"}}}]})
        .to_string();
        let base = serve(move |_| Reply::json(&answer)).await;
        let hits = InnerTube::at(Client::new(), &base, &base).videos("x").await.unwrap();
        assert_eq!(hits[0].title, "Kevin MacLeod: Monkeys");
        assert_eq!((hits[0].duration, hits[0].views), (Some(131.0), Some(1_324_948)));
        assert_eq!(hits[0].url(), "https://www.youtube.com/watch?v=LrM_Y39Gmhk");
    }
}
