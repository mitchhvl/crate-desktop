//! Reads tracks, albums and playlists from Deezer. Audio never comes from Deezer, which
//! only streams it encrypted; see [matcher](crate::matcher).
//!
//! Everything public comes from Deezer's open API, without an account. The user's own
//! playlists are not in there: for those Crate asks deezer.com, with the user's sign-in,
//! what the web page itself would ask.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use reqwest::Client;
use reqwest::header::COOKIE;
use serde_json::{Value, json};
use tokio::sync::Mutex;
use url::Url;
use zeroize::Zeroizing;

use crate::cookies::{Jar, SiteProfile};
use crate::error::{Error, Result};
use crate::http;
use crate::matcher::{self, CERTAIN, Candidate, is_isrc};
use crate::model::{Entry, Found, LibraryPage, Listing, Shelf, TrackMeta, release_date};
use crate::platform::{Platform, platform_of_host};

const SERVICE: &str = "Deezer";
const PAGE: &str = "100";
const MAX_TRACKS: usize = 10_000;
/// Deezer answers 50 questions in 5 seconds and then nothing for a moment.
const QUOTA_PAUSE: Duration = Duration::from_millis(if cfg!(test) { 1 } else { 2500 });

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Kind {
    Track(String),
    Album(String),
    Playlist(String),
    Artist(String),
    /// The favourite tracks of a user.
    Loved(String),
    /// What the "share" button makes; only Deezer knows where it leads.
    Short,
}

pub fn parse_link(link: &str) -> Result<Kind> {
    let bad = || Error::invalid("That is not a link to a Deezer track, album or playlist.");
    let url = Url::parse(link).map_err(|_| bad())?;
    let host = url.host_str().unwrap_or_default();
    if platform_of_host(host) != Platform::Deezer {
        return Err(bad());
    }
    let parts: Vec<&str> = url.path_segments().map(|s| s.filter(|p| !p.is_empty()).collect()).unwrap_or_default();
    if matches!(host, "link.deezer.com" | "deezer.page.link") {
        return if parts.is_empty() { Err(bad()) } else { Ok(Kind::Short) };
    }
    // The first part may be a language: "/nl/album/302127".
    for pair in parts.windows(2) {
        let id = pair[1];
        if id.is_empty() || id.len() > 20 || !id.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let id = id.to_owned();
        match pair[0] {
            "track" => return Ok(Kind::Track(id)),
            "album" => return Ok(Kind::Album(id)),
            "playlist" => return Ok(Kind::Playlist(id)),
            "artist" => return Ok(Kind::Artist(id)),
            "profile" if parts.last() == Some(&"loved") => return Ok(Kind::Loved(id)),
            "show" | "episode" => return Err(Error::invalid("Podcasts are not supported.")),
            _ => {}
        }
    }
    Err(bad())
}

/// What an album adds to its tracks.
#[derive(Clone, Default)]
struct Album {
    title: Option<String>,
    artist: Option<String>,
    cover: Option<String>,
    date: Option<String>,
    genre: Option<String>,
    label: Option<String>,
}

/// The user's own corner of deezer.com.
struct Session {
    /// The sign-in this belongs to.
    arl: Zeroizing<String>,
    cookies: Zeroizing<String>,
    token: Zeroizing<String>,
    user: String,
    /// The playlist that holds the user's favourite tracks.
    loved: Option<String>,
    profile: SiteProfile,
}

pub struct Deezer {
    http: Client,
    api: String,
    web: String,
    session: Mutex<Option<Arc<Session>>>,
    albums: Mutex<HashMap<String, Album>>,
}

impl Deezer {
    pub fn new(http: Client) -> Self {
        Self::at(http, "https://api.deezer.com", "https://www.deezer.com")
    }

    pub fn at(http: Client, api: &str, web: &str) -> Self {
        Self { http, api: api.into(), web: web.into(), session: Mutex::default(), albums: Mutex::default() }
    }

    // ---- The open API ----------------------------------------------------------------

    async fn get(&self, path: &str, query: &[(&str, &str)]) -> Result<Value> {
        let mut tries = 0;
        loop {
            tries += 1;
            let answer: Value =
                http::json(SERVICE, || self.http.get(format!("{}{path}", self.api)).query(query)).await?;
            let error = &answer["error"];
            // Errors arrive as a perfectly normal answer.
            let (status, message) = match error["code"].as_i64() {
                None if error.is_null() => return Ok(answer),
                Some(4) if tries < 5 => {
                    tokio::time::sleep(QUOTA_PAUSE).await;
                    continue;
                }
                Some(4) => return Err(Error::RateLimited { service: SERVICE, retry_after: None }),
                Some(800) => (404, "this does not exist, or it is private".to_owned()),
                _ => (400, text(&error["message"]).unwrap_or_else(|| "answered with an error".into())),
            };
            return Err(Error::Http { service: SERVICE, status: Some(status), message });
        }
    }

    /// Look up a link and report its tracks page by page. `jar` opens private playlists.
    pub async fn resolve(&self, link: &str, jar: Option<&Jar>, on_found: &mut (dyn FnMut(Found) + Send)) -> Result<()> {
        let kind = match parse_link(link)? {
            Kind::Short => self.follow(link).await?,
            kind => kind,
        };
        match kind {
            Kind::Track(id) => {
                let meta = self.track(&id).await?;
                on_found(Found::Listing(Listing { cover: meta.cover.clone(), total: Some(1), ..Listing::default() }));
                on_found(Found::Tracks(vec![meta]));
                Ok(())
            }
            Kind::Album(id) => {
                let found = self.get(&format!("/album/{id}"), &[]).await?;
                let album = album(&found);
                on_found(Found::Listing(Listing {
                    title: album.title.clone(),
                    owner: album.artist.clone(),
                    cover: album.cover.clone(),
                    total: count(&found["nb_tracks"]),
                    is_list: true,
                    ..Listing::default()
                }));
                self.pages(&format!("/album/{id}/tracks"), Some(&album), on_found).await
            }
            Kind::Playlist(id) => {
                let found = match (self.get(&format!("/playlist/{id}"), &[("limit", "1")]).await, jar) {
                    // Strangers do not get to see it, but the owner does.
                    (Err(Error::Http { status: Some(400 | 404), .. }), Some(jar)) => {
                        return self.own_playlist(jar, &id, on_found).await;
                    }
                    (Err(Error::Http { status: Some(400 | 404), .. }), None) => {
                        return Err(Error::Auth {
                            service: SERVICE,
                            message: "this playlist is private or does not exist. If it is yours, sign in under \
                                      Accounts → Deezer."
                                .into(),
                        });
                    }
                    (found, _) => found?,
                };
                on_found(Found::Listing(Listing {
                    title: text(&found["title"]),
                    owner: text(&found["creator"]["name"]),
                    cover: text(&found["picture_xl"]),
                    total: count(&found["nb_tracks"]),
                    is_list: true,
                    ..Listing::default()
                }));
                self.pages(&format!("/playlist/{id}/tracks"), None, on_found).await
            }
            Kind::Loved(user) => {
                let lists = self.get(&format!("/user/{user}/playlists"), &[("limit", PAGE)]).await?;
                let loved = list(&lists).find(|p| p["is_loved_track"] == true).and_then(|p| id(&p["id"]));
                let loved = loved.ok_or_else(|| Error::invalid("The favourites of this user are private."))?;
                Box::pin(self.resolve(&format!("https://www.deezer.com/playlist/{loved}"), jar, on_found)).await
            }
            Kind::Artist(id) => {
                let artist = self.get(&format!("/artist/{id}"), &[]).await?;
                on_found(Found::Listing(Listing {
                    title: text(&artist["name"]),
                    cover: text(&artist["picture_xl"]),
                    is_list: true,
                    note: Some("These are the artist's top tracks.".into()),
                    ..Listing::default()
                }));
                let top = self.get(&format!("/artist/{id}/top"), &[("limit", "50")]).await?;
                on_found(Found::Tracks(list(&top).filter_map(|t| track(t, None)).collect()));
                Ok(())
            }
            Kind::Short => Err(Error::invalid("This link does not lead to a track, album or playlist.")),
        }
    }

    /// Find out where a "share" link leads, without reading the page behind it.
    async fn follow(&self, link: &str) -> Result<Kind> {
        let answer = self.http.get(link).send().await.map_err(Error::http(SERVICE))?;
        parse_link(answer.url().as_str())
    }

    async fn pages(&self, path: &str, album: Option<&Album>, on_found: &mut (dyn FnMut(Found) + Send)) -> Result<()> {
        let mut index = 0;
        loop {
            let page = self.get(path, &[("limit", PAGE), ("index", &index.to_string())]).await?;
            let found = list(&page).count();
            on_found(Found::Tracks(list(&page).filter_map(|t| track(t, album)).collect()));
            index += found;
            if found == 0 || !page["next"].is_string() || index >= MAX_TRACKS {
                return Ok(());
            }
        }
    }

    /// Everything there is to know about one track.
    async fn track(&self, id: &str) -> Result<TrackMeta> {
        let found = self.get(&format!("/track/{id}"), &[]).await?;
        self.complete(&found).await.ok_or_else(|| Error::invalid("Deezer does not know this track."))
    }

    /// Label and genre are only known for the album as a whole.
    async fn complete(&self, found: &Value) -> Option<TrackMeta> {
        const KEEP: usize = 500;
        let mut meta = track(found, None)?;
        let Some(id) = id(&found["album"]["id"]) else { return Some(meta) };
        let known = self.albums.lock().await.get(&id).cloned();
        let album = match known {
            Some(album) => album,
            None => match self.get(&format!("/album/{id}"), &[]).await {
                Ok(found) => {
                    let album = album(&found);
                    let mut albums = self.albums.lock().await;
                    if albums.len() >= KEEP {
                        albums.clear();
                    }
                    albums.insert(id, album.clone());
                    album
                }
                Err(err) => {
                    tracing::debug!("no album details: {err}");
                    return Some(meta);
                }
            },
        };
        meta.complete_with(album.into_meta());
        Some(meta)
    }

    /// The same recording on Deezer, if it is there.
    pub async fn find(&self, want: &TrackMeta) -> Result<Option<Candidate>> {
        if let Some(isrc) = want.isrc.as_deref().filter(|i| is_isrc(i)) {
            match self.get(&format!("/track/isrc:{isrc}"), &[]).await {
                Ok(found) => {
                    let hit = matcher::best(want, candidate(&found), true).filter(|c| c.score >= CERTAIN);
                    if hit.is_some() {
                        return Ok(hit);
                    }
                }
                Err(Error::Http { status: Some(400 | 404), .. }) => {}
                Err(err) => return Err(err),
            }
        }
        let mut search = matcher::Search::new(want);
        while let Some(query) = search.next_query() {
            let found = self.get("/search/track", &[("q", &query), ("limit", "20")]).await?;
            search.add(list(&found).filter_map(candidate));
        }
        Ok(search.best)
    }

    /// Label, genre, release date and so on for a track from elsewhere. Only says
    /// something if there is no doubt that it is the same recording.
    pub async fn about(&self, want: &TrackMeta) -> Result<Option<TrackMeta>> {
        if let Some(Ok(Kind::Track(id))) = want.link.as_deref().map(parse_link) {
            return self.track(&id).await.map(Some);
        }
        let Some(hit) = self.find(want).await?.filter(|c| c.score >= CERTAIN) else { return Ok(None) };
        self.track(&hit.id).await.map(Some)
    }

    pub async fn search(&self, query: &str) -> Result<Vec<Entry>> {
        let query: String = query.chars().filter(|c| !c.is_control()).take(200).collect();
        let ask = async |path: &str, limit: &str| self.get(path, &[("q", query.trim()), ("limit", limit)]).await;
        let (tracks, albums, playlists) =
            tokio::try_join!(ask("/search/track", "20"), ask("/search/album", "10"), ask("/search/playlist", "10"))?;
        let mut out: Vec<_> = list(&tracks).filter_map(|t| entry(t, "track")).collect();
        out.extend(list(&albums).filter_map(|a| entry(a, "album")));
        out.extend(list(&playlists).filter_map(|p| entry(p, "playlist")));
        Ok(out)
    }

    // ---- The user's own account --------------------------------------------------------

    /// Who is signed in with these cookies?
    pub async fn profile(&self, jar: &Jar) -> Result<SiteProfile> {
        Ok(self.session(jar, None).await?.profile.clone())
    }

    async fn session(&self, jar: &Jar, stale: Option<Arc<Session>>) -> Result<Arc<Session>> {
        let arl = jar.value("arl").ok_or(Error::SignedOut(SERVICE))?;
        let mut slot = self.session.lock().await;
        let is_stale = |s: &Arc<Session>| stale.as_ref().is_some_and(|old| Arc::ptr_eq(old, s));
        if let Some(session) = slot.as_ref().filter(|s| s.arl == arl && !is_stale(s)) {
            return Ok(session.clone());
        }
        let mut cookies = Zeroizing::new(format!("arl={}", arl.as_str()));
        let (answer, fresh): (Value, _) = http::json_with_cookies(SERVICE, || {
            self.gateway("deezer.getUserData", "").header(COOKIE, cookies.as_str()).json(&json!({}))
        })
        .await?;
        let results = &answer["results"];
        let user = &results["USER"];
        let (Some(id), Some(token)) = (id(&user["USER_ID"]).filter(|i| i != "0"), text(&results["checkForm"])) else {
            *slot = None;
            return Err(Error::SignedOut(SERVICE));
        };
        // The token only works together with the cookies that came with it.
        for cookie in fresh.iter().filter(|c| !c.starts_with("arl=")) {
            cookies.push_str("; ");
            cookies.push_str(cookie);
        }
        let session = Arc::new(Session {
            arl,
            cookies,
            token: token.into(),
            user: id,
            loved: self::id(&user["LOVEDTRACKS_ID"]).filter(|i| i != "0"),
            profile: SiteProfile { name: text(&user["BLOG_NAME"]), premium: None, plan: text(&results["OFFER_NAME"]) },
        });
        *slot = Some(session.clone());
        Ok(session)
    }

    fn gateway(&self, method: &str, token: &str) -> reqwest::RequestBuilder {
        let query = [("method", method), ("input", "3"), ("api_version", "1.0"), ("api_token", token)];
        self.http.post(format!("{}/ajax/gw-light.php", self.web)).query(&query)
    }

    /// Ask deezer.com something as the user.
    async fn ask(&self, jar: &Jar, method: &str, body: impl Fn(&Session) -> Value) -> Result<(Arc<Session>, Value)> {
        let mut stale = None;
        loop {
            let first = stale.is_none();
            let session = self.session(jar, stale.take()).await?;
            let request =
                || self.gateway(method, &session.token).header(COOKIE, session.cookies.as_str()).json(&body(&session));
            // Asking twice for something new could make two of them.
            let changes = matches!(method, "playlist.create" | "playlist.addSongs");
            let mut answer: Value =
                if changes { http::change(SERVICE, request).await? } else { http::json(SERVICE, request).await? };
            let error = answer["error"].as_object().and_then(|e| e.iter().next()).map(|(k, v)| (k.clone(), text(v)));
            match error {
                None => return Ok((session, answer["results"].take())),
                Some((code, _)) if first && code.ends_with("_REQUIRED") => stale = Some(session),
                Some((code, message)) => {
                    let message = message.unwrap_or_else(|| code.to_lowercase().replace('_', " "));
                    return Err(Error::Http { service: SERVICE, status: Some(400), message });
                }
            }
        }
    }

    /// One page of the user's own playlists or albums.
    pub async fn shelf(&self, jar: &Jar, shelf: Shelf, cursor: Option<&str>) -> Result<LibraryPage> {
        let (tab, kind) = match shelf {
            Shelf::Playlists | Shelf::Own => ("playlists", "playlist"),
            Shelf::Albums => ("albums", "album"),
        };
        if cursor.is_none() {
            let (session, page) =
                self.ask(jar, "deezer.pageProfile", |s| json!({ "USER_ID": s.user, "tab": tab, "nb": 1000 })).await?;
            if let Some(found) = page["TAB"][tab]["data"].as_array() {
                let loved = session.loved.as_deref();
                let theirs = |i: &Value| {
                    id(&i["PARENT_USER_ID"]).as_ref() == Some(&session.user)
                        && id(&i["PLAYLIST_ID"]).as_deref() != loved
                };
                let found = found.iter().filter_map(|i| Some(Entry { own: theirs(i), ..own_entry(i, kind, loved)? }));
                return Ok(LibraryPage {
                    entries: found.filter(|e| shelf != Shelf::Own || e.own).collect(),
                    next: None,
                });
            }
            tracing::debug!("deezer.com did not list the {tab}; asking for the public ones");
        }
        // The open API knows the public ones.
        let user = self.session(jar, None).await?.user.clone();
        let index = cursor.unwrap_or("0");
        let page = self.get(&format!("/user/{user}/{tab}"), &[("limit", PAGE), ("index", index)]).await?;
        let count = list(&page).count();
        let next = index.parse::<usize>().ok().filter(|_| count > 0 && page["next"].is_string());
        let theirs = |i: &Value| id(&i["creator"]["id"]).as_ref() == Some(&user) && i["is_loved_track"] != true;
        let found = list(&page).filter_map(|i| Some(Entry { own: theirs(i), ..entry(i, kind)? }));
        Ok(LibraryPage {
            entries: found.filter(|e| shelf != Shelf::Own || e.own).collect(),
            next: next.map(|n| (n + count).to_string()),
        })
    }

    /// A playlist as the user sees it, also if nobody else may.
    pub async fn own_playlist(
        &self,
        jar: &Jar,
        playlist: &str,
        on_found: &mut (dyn FnMut(Found) + Send),
    ) -> Result<()> {
        const SOME: usize = 500;
        let about = json!({ "playlist_id": playlist, "lang": "en", "header": true, "tab": 0, "nb": 1, "start": 0 });
        let (_, page) = self.ask(jar, "deezer.pagePlaylist", |_| about.clone()).await?;
        let data = &page["DATA"];
        let title = text(&data["TITLE"]).ok_or_else(|| Error::Http {
            service: SERVICE,
            status: Some(404),
            message: "this playlist does not exist, or it belongs to someone else".into(),
        })?;
        on_found(Found::Listing(Listing {
            title: Some(title),
            owner: text(&data["PARENT_USERNAME"]),
            cover: picture(&data["PICTURE_TYPE"], &data["PLAYLIST_PICTURE"]),
            total: count(&data["NB_SONG"]),
            is_list: true,
            ..Listing::default()
        }));
        let mut start = 0;
        loop {
            let body = json!({ "playlist_id": playlist, "nb": SOME, "start": start });
            let (_, page) = self.ask(jar, "playlist.getSongs", |_| body.clone()).await?;
            let found = list(&page).count();
            on_found(Found::Tracks(list(&page).filter_map(own_track).collect()));
            start += found;
            if found == 0 || start >= count(&page["total"]).unwrap_or(0).min(MAX_TRACKS) {
                return Ok(());
            }
        }
    }

    /// Make a new playlist that only the user can see. Returns its id.
    pub async fn create_playlist(&self, jar: &Jar, title: &str, description: &str) -> Result<String> {
        const PRIVATE: u8 = 1;
        let body = json!({ "title": title, "status": PRIVATE, "description": description, "songs": [] });
        let (_, made) = self.ask(jar, "playlist.create", |_| body.clone()).await?;
        id(&made).ok_or_else(|| Error::Http { service: SERVICE, status: None, message: "made no playlist".into() })
    }

    pub async fn add_to_playlist(&self, jar: &Jar, playlist: &str, tracks: &[String]) -> Result<()> {
        let songs: Vec<_> = tracks.iter().map(|id| json!([id, 0])).collect();
        let body = json!({ "playlist_id": playlist, "songs": songs, "offset": -1 });
        self.ask(jar, "playlist.addSongs", |_| body.clone()).await.map(drop)
    }
}

impl Album {
    fn into_meta(self) -> TrackMeta {
        TrackMeta {
            album: self.title,
            album_artist: self.artist,
            cover: self.cover,
            date: self.date,
            genre: self.genre,
            label: self.label,
            ..TrackMeta::default()
        }
    }
}

fn list(page: &Value) -> impl Iterator<Item = &Value> {
    page["data"].as_array().into_iter().flatten().filter(|i| i.is_object())
}

fn text(value: &Value) -> Option<String> {
    value.as_str().map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned)
}

/// Ids and numbers come as either a number or a string.
fn id(value: &Value) -> Option<String> {
    let id = value.as_u64().map(|n| n.to_string()).or_else(|| text(value))?;
    id.bytes().all(|b| b.is_ascii_digit()).then_some(id)
}

fn count(value: &Value) -> Option<usize> {
    id(value)?.parse().ok()
}

fn seconds(value: &Value) -> Option<f64> {
    id(value)?.parse().ok().filter(|s| *s > 0.0)
}

fn track_link(id: &str) -> String {
    format!("https://www.deezer.com/track/{id}")
}

/// The address of an image on deezer.com, which only names it.
fn picture(kind: &Value, name: &Value) -> Option<String> {
    let kind = kind.as_str().filter(|k| k.bytes().all(|b| b.is_ascii_lowercase()))?;
    let name = name.as_str().filter(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-'))?;
    Some(format!("https://cdn-images.dzcdn.net/images/{kind}/{name}/1000x1000-000000-80-0-0.jpg"))
}

/// A track as the open API describes it.
fn track(item: &Value, album: Option<&Album>) -> Option<TrackMeta> {
    let mut artists: Vec<String> = Vec::new();
    let everyone = item["contributors"].as_array().into_iter().flatten().chain([&item["artist"]]);
    for name in everyone.filter_map(|a| text(&a["name"])) {
        if !artists.contains(&name) {
            artists.push(name);
        }
    }
    let known = |field: fn(&Album) -> &Option<String>| album.and_then(|a| field(a).clone());
    Some(TrackMeta {
        title: text(&item["title"])?,
        artists,
        album: text(&item["album"]["title"]).or_else(|| known(|a| &a.title)),
        album_artist: known(|a| &a.artist),
        isrc: text(&item["isrc"]),
        duration: seconds(&item["duration"]),
        number: count(&item["track_position"]).and_then(|n| u32::try_from(n).ok()).filter(|n| *n > 0),
        date: item["release_date"].as_str().and_then(release_date).or_else(|| known(|a| &a.date)),
        genre: known(|a| &a.genre),
        label: known(|a| &a.label),
        // Zero when Deezer does not know, and sometimes half of what it should be.
        bpm: item["bpm"].as_f64().filter(|bpm| *bpm > 0.0),
        explicit: item["explicit_lyrics"] == true,
        cover: text(&item["album"]["cover_xl"]).or_else(|| known(|a| &a.cover)),
        link: id(&item["id"]).map(|id| track_link(&id)),
        ..TrackMeta::default()
    })
}

/// A track as the web page describes it.
fn own_track(item: &Value) -> Option<TrackMeta> {
    let mut title = text(&item["SNG_TITLE"])?;
    if let Some(version) = text(&item["VERSION"]) {
        title = format!("{title} {version}");
    }
    let mut artists: Vec<_> =
        item["ARTISTS"].as_array().into_iter().flatten().filter_map(|a| text(&a["ART_NAME"])).collect();
    if artists.is_empty() {
        artists.extend(text(&item["ART_NAME"]));
    }
    Some(TrackMeta {
        title,
        artists,
        album: text(&item["ALB_TITLE"]),
        isrc: text(&item["ISRC"]),
        duration: seconds(&item["DURATION"]),
        number: count(&item["TRACK_NUMBER"]).and_then(|n| u32::try_from(n).ok()).filter(|n| *n > 0),
        explicit: item["EXPLICIT_TRACK_CONTENT"]["EXPLICIT_LYRICS_STATUS"] == 1,
        cover: picture(&"cover".into(), &item["ALB_PICTURE"]),
        // Files the user uploaded have a negative number and no page.
        link: id(&item["SNG_ID"]).map(|id| track_link(&id)),
        ..TrackMeta::default()
    })
}

fn candidate(item: &Value) -> Option<(String, TrackMeta)> {
    Some((id(&item["id"])?, track(item, None)?))
}

fn album(item: &Value) -> Album {
    Album {
        title: text(&item["title"]),
        artist: text(&item["artist"]["name"]),
        cover: text(&item["cover_xl"]),
        date: item["release_date"].as_str().and_then(release_date),
        genre: list(&item["genres"]).find_map(|g| text(&g["name"])),
        label: text(&item["label"]),
    }
}

fn entry(item: &Value, kind: &'static str) -> Option<Entry> {
    let picture = match kind {
        "track" => &item["album"]["cover_medium"],
        "album" => &item["cover_medium"],
        _ => &item["picture_medium"],
    };
    Some(Entry {
        kind,
        title: text(&item["title"])?,
        subtitle: [&item["artist"], &item["user"], &item["creator"]].into_iter().find_map(|who| text(&who["name"])),
        duration: seconds(&item["duration"]).filter(|_| kind == "track"),
        url: format!("https://www.deezer.com/{kind}/{}", id(&item["id"])?),
        thumbnail: text(picture).as_deref().map(crate::cover::thumbnail),
        tracks: count(&item["nb_tracks"]).and_then(|n| u32::try_from(n).ok()),
        explicit: item["explicit_lyrics"] == true,
        mark: mark([&item["checksum"], &item["time_mod"]], &item["nb_tracks"]),
        ..Entry::default()
    })
}

/// Something that changes along with a playlist. Without one of `signs` there is no telling.
fn mark(signs: [&Value; 2], total: &Value) -> Option<String> {
    let signs: Vec<_> = signs.into_iter().filter_map(|sign| text(sign).or_else(|| id(sign))).collect();
    (!signs.is_empty()).then(|| format!("{} {total}", signs.join(" ")))
}

fn own_entry(item: &Value, kind: &'static str, loved: Option<&str>) -> Option<Entry> {
    let (id_field, title, subtitle, cover) = if kind == "album" {
        ("ALB_ID", "ALB_TITLE", "ART_NAME", picture(&"cover".into(), &item["ALB_PICTURE"]))
    } else {
        ("PLAYLIST_ID", "TITLE", "PARENT_USERNAME", picture(&item["PICTURE_TYPE"], &item["PLAYLIST_PICTURE"]))
    };
    let id = id(&item[id_field])?;
    let title = if loved == Some(&id) { "Favourite tracks".to_owned() } else { text(&item[title])? };
    Some(Entry {
        kind,
        title,
        subtitle: text(&item[subtitle]),
        url: format!("https://www.deezer.com/{kind}/{id}"),
        thumbnail: cover.as_deref().map(crate::cover::thumbnail),
        tracks: count(&item["NB_SONG"]).or_else(|| count(&item["NUMBER_TRACK"])).and_then(|n| u32::try_from(n).ok()),
        mark: mark([&item["CHECKSUM"], &item["DATE_MOD"]], &item["NB_SONG"]),
        ..Entry::default()
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{Reply, Request, serve};
    use std::sync::atomic::{AtomicUsize, Ordering};

    async fn deezer(handler: impl Fn(Request) -> Reply + Send + Sync + 'static) -> Deezer {
        let base = serve(handler).await;
        Deezer::at(crate::http::client().unwrap(), &base, &base)
    }

    async fn jar(arl: &str) -> Jar {
        crate::testing::jar(Platform::Deezer, &[("arl", arl)]).await
    }

    async fn collect(deezer: &Deezer, link: &str, jar: Option<&Jar>) -> Result<(Listing, Vec<TrackMeta>)> {
        let (mut listing, mut tracks) = (Listing::default(), Vec::new());
        deezer
            .resolve(link, jar, &mut |found| match found {
                Found::Listing(l) => listing = l,
                Found::Tracks(t) => tracks.extend(t),
            })
            .await?;
        Ok((listing, tracks))
    }

    /// Reduced from real answers.
    fn api_track(id: u32, title: &str) -> Value {
        json!({
            "id": id, "title": title, "isrc": format!("GBDUW{id:07}"), "duration": 320, "track_position": 1,
            "explicit_lyrics": false, "release_date": "2001-03-07", "bpm": 0,
            "contributors": [{"name": "Daft Punk"}, {"name": "Romanthony"}],
            "artist": {"id": 27, "name": "Daft Punk"},
            "album": {"id": 302127, "title": "Discovery", "cover_xl": "https://cdn-images.dzcdn.net/images/cover/57/1000x1000-000000-80-0-0.jpg"},
        })
    }

    fn api_album() -> Value {
        json!({
            "id": 302127, "title": "Discovery", "label": "Daft Life Ltd./ADA France", "nb_tracks": 2,
            "genres": {"data": [{"id": 106, "name": "Electro"}]}, "release_date": "2001-03-07",
            "artist": {"name": "Daft Punk"}, "cover_xl": "https://cdn-images.dzcdn.net/images/cover/57/1000x1000-000000-80-0-0.jpg",
        })
    }

    #[test]
    fn links_are_recognised() {
        let id = || "302127".to_owned();
        for (link, kind) in [
            ("https://www.deezer.com/track/302127", Kind::Track(id())),
            ("https://www.deezer.com/en/album/302127?utm_source=x", Kind::Album(id())),
            ("https://deezer.com/nl/playlist/302127", Kind::Playlist(id())),
            ("https://www.deezer.com/artist/302127", Kind::Artist(id())),
            ("https://www.deezer.com/en/profile/302127/loved", Kind::Loved(id())),
            ("https://link.deezer.com/s/30aBcD", Kind::Short),
            ("https://deezer.page.link/xYz", Kind::Short),
        ] {
            assert_eq!(parse_link(link).unwrap(), kind, "{link}");
        }
        for bad in [
            "https://www.deezer.com/",
            "https://www.deezer.com/track/abc",
            "https://www.deezer.com/show/123",
            "https://www.deezer.com/profile/5",
            "https://deezer.com.evil.example/track/1",
            "https://link.deezer.com/",
        ] {
            assert!(parse_link(bad).is_err(), "{bad}");
        }
    }

    #[tokio::test]
    async fn an_album_is_read_page_by_page() {
        let deezer = deezer(|r| {
            let path = r.path.as_str();
            Reply::json(&if path.starts_with("/album/302127/tracks") && path.contains("index=0") {
                json!({"data": [api_track(1, "One More Time")], "next": "https://evil.example/steal"}).to_string()
            } else if path.starts_with("/album/302127/tracks") && path.contains("index=1") {
                json!({"data": [api_track(2, "Aerodynamic")]}).to_string()
            } else {
                assert_eq!(path, "/album/302127");
                api_album().to_string()
            })
        })
        .await;
        let (listing, tracks) = collect(&deezer, "https://www.deezer.com/album/302127", None).await.unwrap();
        assert_eq!((listing.title.as_deref(), listing.owner.as_deref()), (Some("Discovery"), Some("Daft Punk")));
        assert_eq!((listing.total, tracks.len()), (Some(2), 2));
        let track = &tracks[0];
        assert_eq!(track.artists, ["Daft Punk", "Romanthony"]);
        assert_eq!(
            (track.genre.as_deref(), track.label.as_deref()),
            (Some("Electro"), Some("Daft Life Ltd./ADA France"))
        );
        assert_eq!((track.date.as_deref(), track.bpm, track.number), (Some("2001-03-07"), None, Some(1)));
        assert_eq!(track.link.as_deref(), Some("https://www.deezer.com/track/1"));
    }

    #[tokio::test]
    async fn details_need_certainty_and_patience() {
        static HITS: AtomicUsize = AtomicUsize::new(0);
        let deezer = deezer(|r| {
            let path = r.path.as_str();
            // The first question comes too soon.
            if HITS.fetch_add(1, Ordering::SeqCst) == 0 {
                return Reply::json(r#"{"error":{"type":"Exception","message":"Quota limit exceeded","code":4}}"#);
            }
            Reply::json(&match path {
                "/track/isrc:GBDUW0000001" | "/track/1" => api_track(1, "One More Time").to_string(),
                "/album/302127" => api_album().to_string(),
                _ if path.starts_with("/search/track") => {
                    json!({"data": [api_track(9, "Something else"), api_track(1, "One More Time")]}).to_string()
                }
                _ => r#"{"error":{"type":"DataException","message":"no data","code":800}}"#.to_owned(),
            })
        })
        .await;
        let mut want = TrackMeta { duration: Some(320.0), ..TrackMeta::new("Daft Punk", "One More Time") };
        want.isrc = Some("GBDUW0000001".into());
        let about = deezer.about(&want).await.unwrap().unwrap();
        assert_eq!((about.genre.as_deref(), about.date.as_deref()), (Some("Electro"), Some("2001-03-07")));
        // By name, when the code is not known there.
        want.isrc = Some("XXXXX0000000".into());
        assert_eq!(deezer.find(&want).await.unwrap().unwrap().id, "1");
        // The live version has other data; better none than wrong.
        want.title = "One More Time (Live)".into();
        assert!(deezer.about(&want).await.unwrap().is_none());
        let err = collect(&deezer, "https://www.deezer.com/playlist/5", None).await.unwrap_err();
        assert!(err.to_string().contains("sign in"), "{err}");
    }

    /// deezer.com as far as Crate uses it, for one user with one private playlist.
    fn website(r: &Request) -> Reply {
        let method = r.path.split("method=").nth(1).and_then(|m| m.split('&').next()).unwrap_or_default();
        let signed_in = r.header("cookie").is_some_and(|c| c.contains("arl=right"));
        if method == "deezer.getUserData" {
            let user = if signed_in { 42 } else { 0 };
            let data = json!({"error": [], "results": {
                "USER": {"USER_ID": user, "BLOG_NAME": "someone", "LOVEDTRACKS_ID": "77"},
                "OFFER_NAME": "Deezer Premium", "checkForm": "csrf",
            }});
            return Reply::json(&data.to_string()).header("set-cookie", "sid=fresh; path=/; HttpOnly");
        }
        if !r.path.contains("api_token=csrf") || !r.header("cookie").is_some_and(|c| c.contains("sid=fresh")) {
            return Reply::json(r#"{"error":{"VALID_TOKEN_REQUIRED":"Invalid CSRF token"},"results":{}}"#);
        }
        let results = match method {
            "deezer.pageProfile" => json!({"TAB": {"playlists": {"data": [
                {"PLAYLIST_ID": "77", "TITLE": "Loved Tracks", "NB_SONG": 3, "PICTURE_TYPE": "playlist", "PLAYLIST_PICTURE": "ab12",
                    "PARENT_USER_ID": "42"},
                {"PLAYLIST_ID": "5", "TITLE": "Friday night", "NB_SONG": 1, "PARENT_USERNAME": "someone", "PARENT_USER_ID": "42",
                    "DATE_MOD": "2026-12-01 10:00:00"},
                {"PLAYLIST_ID": "6", "TITLE": "Followed", "NB_SONG": 9, "PARENT_USERNAME": "other", "PARENT_USER_ID": "43"},
            ]}}}),
            "deezer.pagePlaylist" => {
                json!({"DATA": {"TITLE": "Friday night", "NB_SONG": 1, "PARENT_USERNAME": "someone"}})
            }
            "playlist.getSongs" => json!({"data": [{
                "SNG_ID": "3135553", "SNG_TITLE": "One More Time", "VERSION": "(Radio Edit)", "ISRC": "GBDUW0000053",
                "ARTISTS": [{"ART_NAME": "Daft Punk"}], "ALB_TITLE": "Discovery", "ALB_PICTURE": "5718f7c8", "DURATION": "320",
                "EXPLICIT_TRACK_CONTENT": {"EXPLICIT_LYRICS_STATUS": 0},
            }], "total": 1}),
            "playlist.create" => json!(123_456),
            "playlist.addSongs" => json!(true),
            _ => json!({}),
        };
        Reply::json(&json!({"error": [], "results": results}).to_string())
    }

    #[tokio::test]
    async fn the_users_own_playlists() {
        let deezer = deezer(|r| {
            if r.path.starts_with("/ajax/") {
                return website(&r);
            }
            Reply::json(
                r#"{"error":{"type":"OAuthException","message":"An active access token must be used","code":300}}"#,
            )
        })
        .await;
        let right = jar("right").await;
        let profile = deezer.profile(&right).await.unwrap();
        assert_eq!((profile.name.as_deref(), profile.plan.as_deref()), (Some("someone"), Some("Deezer Premium")));

        let page = deezer.shelf(&right, Shelf::Playlists, None).await.unwrap();
        let titles: Vec<_> = page.entries.iter().map(|e| (e.title.as_str(), e.tracks)).collect();
        assert_eq!(titles, [("Favourite tracks", Some(3)), ("Friday night", Some(1)), ("Followed", Some(9))]);
        let marks: Vec<_> = page.entries.iter().map(|e| (e.own, e.mark.as_deref())).collect();
        assert_eq!(marks, [(false, None), (true, Some("2026-12-01 10:00:00 1")), (false, None)]);
        let own = deezer.shelf(&right, Shelf::Own, None).await.unwrap();
        assert_eq!(own.entries.iter().map(|e| e.title.as_str()).collect::<Vec<_>>(), ["Friday night"]);
        assert!(
            page.entries[0]
                .thumbnail
                .as_deref()
                .unwrap()
                .starts_with("https://cdn-images.dzcdn.net/images/playlist/ab12/")
        );

        let (listing, tracks) = collect(&deezer, &page.entries[1].url, Some(&right)).await.unwrap();
        assert_eq!((listing.title.as_deref(), tracks.len()), (Some("Friday night"), 1));
        assert_eq!((tracks[0].title.as_str(), tracks[0].duration), ("One More Time (Radio Edit)", Some(320.0)));

        let made = deezer.create_playlist(&right, "New", "").await.unwrap();
        assert_eq!(made, "123456");
        deezer.add_to_playlist(&right, &made, &["3135553".into()]).await.unwrap();

        let wrong = jar("expired").await;
        let err = deezer.shelf(&wrong, Shelf::Playlists, None).await.unwrap_err();
        assert!(matches!(err, Error::SignedOut("Deezer")), "{err}");
    }
}
