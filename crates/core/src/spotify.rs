//! Reads tracks, albums and playlists from Spotify. Audio never comes from Spotify; see
//! [matcher](crate::matcher).
//!
//! This uses the official Web API, either signed in as the user or with only the keys of
//! their developer app. Without those, or for playlists the API does not hand out, it
//! falls back to the public embed page.

use std::time::{Duration, Instant};

use reqwest::{Client, RequestBuilder};
use serde::Deserialize;
use serde_json::Value;
use tokio::sync::Mutex;
use url::Url;
use zeroize::Zeroizing;

use crate::error::{Error, Result};
use crate::http::{bytes, change, json};
use crate::matcher::{self, CERTAIN, Candidate, is_isrc};
use crate::model::{Entry, Found, LibraryPage, Listing, Shelf, TrackMeta, release_date};
use crate::oauth::{Account, Login, Profile, Provider};
use crate::vault::Vault;

const SERVICE: &str = "Spotify";
const SCOPES: &str = "playlist-read-private playlist-read-collaborative user-library-read \
                      playlist-modify-private playlist-modify-public";
/// The address users register for their app. Spotify accepts any other port as well, so
/// a program that already uses this one is not in the way.
const REDIRECT_PORT: u16 = 8000;
/// Needed to make a playlist that only the user can see, and to add to one.
pub const WRITE_SCOPE: &str = "playlist-modify-private";
const PAGE: usize = 50;
const MAX_TRACKS: usize = 10_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Track,
    Album,
    Playlist,
    Artist,
    /// The tracks the user has liked.
    Liked,
}

impl Kind {
    fn name(self) -> &'static str {
        match self {
            Self::Track => "track",
            Self::Album => "album",
            Self::Playlist => "playlist",
            Self::Artist => "artist",
            Self::Liked => "collection",
        }
    }
}

/// "https://open.spotify.com/intl-nl/track/ID?si=…" or "spotify:track:ID".
pub fn parse_link(link: &str) -> Result<(Kind, String)> {
    let parts: Vec<String> = if let Some(uri) = link.strip_prefix("spotify:") {
        uri.split(':').map(str::to_owned).collect()
    } else {
        Url::parse(link)
            .ok()
            .and_then(|u| u.path_segments().map(|s| s.map(str::to_owned).collect()))
            .unwrap_or_default()
    };
    for pair in parts.windows(2) {
        if pair[0] == "collection" && pair[1] == "tracks" {
            return Ok((Kind::Liked, String::new()));
        }
        let kind = match pair[0].as_str() {
            "track" => Kind::Track,
            "album" => Kind::Album,
            "playlist" => Kind::Playlist,
            "artist" => Kind::Artist,
            "episode" | "show" => return Err(Error::invalid("Podcasts are not supported.")),
            _ => continue,
        };
        let id = &pair[1];
        if (16..=40).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_alphanumeric()) {
            return Ok((kind, id.clone()));
        }
    }
    Err(Error::invalid("That is not a link to a Spotify track, album or playlist."))
}

pub struct Credentials {
    pub id: String,
    pub secret: Zeroizing<String>,
}

struct Token {
    client_id: String,
    value: Zeroizing<String>,
    expires: Instant,
}

/// What to ask the API with.
#[derive(Clone, Copy)]
enum Access<'a> {
    /// The user's own account.
    Account,
    /// Only the developer app: everything that is public.
    App(&'a Credentials),
}

pub struct Spotify {
    http: Client,
    accounts: String,
    api: String,
    web: String,
    token: Mutex<Option<Token>>,
    pub account: Account,
}

impl Spotify {
    pub fn new(http: Client, vault: Vault) -> Self {
        Self::at(http, vault, "https://accounts.spotify.com", "https://api.spotify.com/v1", "https://open.spotify.com")
    }

    pub fn at(http: Client, vault: Vault, accounts: &str, api: &str, web: &str) -> Self {
        let provider = Provider {
            service: SERVICE,
            secret: "spotify-account",
            authorize: format!("{accounts}/authorize"),
            token: format!("{accounts}/api/token"),
        };
        Self {
            account: Account::new(http.clone(), vault, provider),
            http,
            accounts: accounts.into(),
            api: api.into(),
            web: web.into(),
            token: Mutex::default(),
        }
    }

    /// Sign in; `open` shows Spotify's own page in the browser.
    pub async fn login(&self, client_id: &str, open: impl FnOnce(&str) -> Result<()>) -> Result<()> {
        let redirect_uri = format!("http://127.0.0.1:{}/", free_port().await?);
        self.account.login(Login { client_id, redirect_uri: &redirect_uri, scopes: SCOPES }, open).await?;
        self.account.set_profile(self.fetch_profile().await).await;
        Ok(())
    }

    async fn fetch_profile(&self) -> Result<Profile> {
        let me = self.get(Access::Account, "/me", &[]).await?;
        Ok(Profile { username: text(&me["display_name"]).or_else(|| text(&me["id"])), country: text(&me["country"]) })
    }

    fn access<'a>(&self, credentials: Option<&'a Credentials>) -> Option<Access<'a>> {
        if self.account.is_linked() { Some(Access::Account) } else { credentials.map(Access::App) }
    }

    /// Forget the current session, for when the credentials change.
    pub async fn reset(&self) {
        *self.token.lock().await = None;
    }

    /// Check credentials by signing in with them.
    pub async fn verify(&self, credentials: &Credentials) -> Result<()> {
        self.reset().await;
        self.token(credentials).await.map(drop)
    }

    async fn token(&self, credentials: &Credentials) -> Result<Zeroizing<String>> {
        // Holding the lock while signing in means parallel jobs share one sign-in.
        let mut slot = self.token.lock().await;
        if let Some(token) = slot.as_ref().filter(|t| t.client_id == credentials.id && t.expires > Instant::now()) {
            return Ok(token.value.clone());
        }
        #[derive(Deserialize)]
        struct Answer {
            access_token: String,
            expires_in: u64,
        }
        let answer: Answer = json(SERVICE, || {
            self.http
                .post(format!("{}/api/token", self.accounts))
                .basic_auth(&credentials.id, Some(credentials.secret.as_str()))
                .form(&[("grant_type", "client_credentials")])
        })
        .await
        .map_err(|err| match err {
            Error::Http { status: Some(400 | 401), .. } => Error::Auth {
                service: SERVICE,
                message: "the Client ID or secret is not correct. Check them under Accounts.".into(),
            },
            other => other,
        })?;
        let value = Zeroizing::new(answer.access_token);
        *slot = Some(Token {
            client_id: credentials.id.clone(),
            value: value.clone(),
            expires: Instant::now() + Duration::from_secs(answer.expires_in.saturating_sub(60)),
        });
        Ok(value)
    }

    async fn get(&self, access: Access<'_>, path: &str, query: &[(&str, String)]) -> Result<Value> {
        self.ask(access, |token| self.http.get(format!("{}{path}", self.api)).bearer_auth(token).query(query)).await
    }

    async fn ask(&self, access: Access<'_>, request: impl Fn(&str) -> RequestBuilder) -> Result<Value> {
        let token = match access {
            Access::Account => self.account.access(None).await?,
            Access::App(credentials) => self.token(credentials).await?,
        };
        match json(SERVICE, || request(&token)).await {
            // Revoked or expired earlier than announced: renew once.
            Err(Error::Http { status: Some(401), .. }) if matches!(access, Access::Account) => {
                let token = self.account.access(Some(&token)).await?;
                json(SERVICE, || request(&token)).await
            }
            other => other,
        }
    }

    /// Look up a link and report its tracks page by page.
    pub async fn resolve(
        &self,
        link: &str,
        credentials: Option<&Credentials>,
        on_found: &mut (dyn FnMut(Found) + Send),
    ) -> Result<()> {
        let (kind, id) = parse_link(link)?;
        if kind == Kind::Liked && !self.account.is_linked() {
            return Err(Error::Auth {
                service: SERVICE,
                message: "sign in under Accounts → Spotify to use your liked songs.".into(),
            });
        }
        // Artist pages are not a list the API still offers; the embed page has their
        // top tracks.
        let (Some(access), false) = (self.access(credentials), kind == Kind::Artist) else {
            return self.read_embed(kind, &id, None, on_found).await;
        };
        let mut started = false;
        let mut report = |found| {
            started = true;
            on_found(found);
        };
        match self.read_api(kind, &id, access, &mut report).await {
            Err(err) if !started && kind != Kind::Liked && !matches!(err, Error::RateLimited { .. }) => {
                tracing::warn!("{err}; trying Spotify's public page instead");
                match self.read_embed(kind, &id, Some(&err), on_found).await {
                    // Wrong credentials are the more useful thing to report.
                    Err(_) => Err(err),
                    ok => ok,
                }
            }
            other => other,
        }
    }

    async fn read_api(
        &self,
        kind: Kind,
        id: &str,
        access: Access<'_>,
        on_found: &mut (dyn FnMut(Found) + Send),
    ) -> Result<()> {
        if kind == Kind::Track {
            let track = self.get(access, &format!("/tracks/{id}"), &[]).await?;
            let meta = api_track(&track, None).ok_or_else(|| Error::invalid("Spotify does not know this track."))?;
            on_found(Found::Listing(Listing { cover: meta.cover.clone(), total: Some(1), ..Listing::default() }));
            on_found(Found::Tracks(vec![meta]));
            return Ok(());
        }
        let base = format!("/{}s/{id}", kind.name());
        let about = match kind {
            Kind::Liked => serde_json::json!({ "name": "Liked songs" }),
            Kind::Playlist => {
                let fields = [("fields", "name,owner(display_name),images".to_owned())];
                self.get(access, &base, &fields).await?
            }
            _ => self.get(access, &base, &[]).await?,
        };
        let album = (kind == Kind::Album).then_some(&about);
        let mut listing = Listing {
            title: text(&about["name"]),
            owner: text(&about["owner"]["display_name"]).or_else(|| text(&about["artists"][0]["name"])),
            cover: text(&about["images"][0]["url"]),
            is_list: true,
            ..Listing::default()
        };
        // The playlist endpoint was renamed in 2026; older API modes only have the old one.
        let mut path = match kind {
            Kind::Playlist => format!("{base}/items"),
            Kind::Liked => "/me/tracks".to_owned(),
            _ => format!("{base}/tracks"),
        };
        let mut offset = 0;
        loop {
            let query = [("limit", PAGE.to_string()), ("offset", offset.to_string())];
            let page = match self.get(access, &path, &query).await {
                Err(Error::Http { status: Some(404 | 403), .. })
                    if offset == 0 && kind == Kind::Playlist && path.ends_with("/items") =>
                {
                    path = format!("{base}/tracks");
                    continue;
                }
                other => other?,
            };
            let items = page["items"].as_array().cloned().unwrap_or_default();
            if offset == 0 {
                listing.total = page["total"].as_u64().and_then(|t| usize::try_from(t).ok());
                on_found(Found::Listing(listing.clone()));
            }
            let tracks: Vec<_> = items
                .iter()
                .filter_map(|item| {
                    let track = [&item["item"], &item["track"]].into_iter().find(|t| t.is_object()).unwrap_or(item);
                    api_track(track, album)
                })
                .collect();
            on_found(Found::Tracks(tracks));
            offset += items.len();
            if items.is_empty() || page["next"].is_null() || offset >= MAX_TRACKS {
                return Ok(());
            }
        }
    }

    async fn read_embed(
        &self,
        kind: Kind,
        id: &str,
        why: Option<&Error>,
        on_found: &mut (dyn FnMut(Found) + Send),
    ) -> Result<()> {
        let page = bytes(SERVICE, || self.http.get(format!("{}/embed/{}/{id}", self.web, kind.name()))).await?;
        let page = String::from_utf8_lossy(&page);
        let entity = embedded_entity(&page).ok_or_else(|| Error::Http {
            service: SERVICE,
            status: None,
            message: "this link could not be read. Sign in under Accounts → Spotify and try again.".into(),
        })?;
        let cover =
            largest_image(&entity["visualIdentity"]["image"]).or_else(|| largest_image(&entity["coverArt"]["sources"]));
        if kind == Kind::Track {
            let artists = entity["artists"].as_array().map(|a| a.iter().filter_map(|a| text(&a["name"])).collect());
            let meta = TrackMeta {
                title: text(&entity["title"]).or_else(|| text(&entity["name"])).unwrap_or_default(),
                artists: artists.unwrap_or_default(),
                duration: millis(&entity["duration"]),
                date: entity["releaseDate"]["isoString"].as_str().and_then(release_date),
                explicit: entity["isExplicit"] == true,
                cover: cover.clone(),
                link: Some(format!("https://open.spotify.com/track/{id}")),
                ..TrackMeta::default()
            };
            on_found(Found::Listing(Listing { cover, total: Some(1), ..Listing::default() }));
            on_found(Found::Tracks(vec![meta]));
            return Ok(());
        }
        let album = (kind == Kind::Album).then(|| text(&entity["name"])).flatten();
        let tracks: Vec<_> = entity["trackList"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|t| {
                Some(TrackMeta {
                    title: text(&t["title"])?,
                    // Names are separated by a comma and a non-breaking space.
                    artists: text(&t["subtitle"])?
                        .split(",\u{a0}")
                        .map(|a| a.trim().to_owned())
                        .filter(|a| !a.is_empty())
                        .collect(),
                    album: album.clone(),
                    duration: millis(&t["duration"]),
                    explicit: t["isExplicit"] == true,
                    link: text(&t["uri"])
                        .and_then(|u| u.strip_prefix("spotify:track:").map(str::to_owned))
                        .map(|id| format!("https://open.spotify.com/track/{id}")),
                    ..TrackMeta::default()
                })
            })
            .collect();
        // The page stops at a fixed number of tracks without saying so.
        let cut_off = kind == Kind::Playlist && tracks.len() >= 50 && tracks.len() % 50 == 0;
        let note = cut_off.then(|| {
            let reason = match why {
                Some(err) => format!("Spotify's API did not hand out this playlist ({err})"),
                None => "You are not signed in to Spotify (see Accounts)".into(),
            };
            format!("{reason}, so Crate can only see the first {} tracks.", tracks.len())
        });
        on_found(Found::Listing(Listing {
            title: text(&entity["name"]).or_else(|| text(&entity["title"])),
            owner: text(&entity["subtitle"]),
            cover,
            total: Some(tracks.len()),
            is_list: true,
            partial: cut_off,
            note,
        }));
        on_found(Found::Tracks(tracks));
        Ok(())
    }

    pub async fn search(&self, query: &str, credentials: Option<&Credentials>) -> Result<Vec<Entry>> {
        let access = self
            .access(credentials)
            .ok_or_else(|| Error::invalid("Searching Spotify needs an account. Sign in under Accounts → Spotify."))?;
        let query = [
            ("q", query.chars().take(200).collect::<String>()),
            ("type", "track,album,playlist".to_owned()),
            ("limit", "10".to_owned()),
        ];
        let answer = self.get(access, "/search", &query).await?;
        let kinds = [("tracks", "track"), ("albums", "album"), ("playlists", "playlist")];
        let found = |(key, kind): (&str, &'static str)| list(&answer[key]).filter_map(|i| entry(i, kind)).collect();
        Ok(kinds.into_iter().flat_map::<Vec<_>, _>(found).collect())
    }

    /// One page of the user's own playlists or albums.
    pub async fn shelf(&self, shelf: Shelf, cursor: Option<&str>) -> Result<LibraryPage> {
        let offset: usize = cursor.map_or(Ok(0), str::parse).map_err(|_| Error::NotFound("This page"))?;
        let (path, kind) = match shelf {
            Shelf::Playlists | Shelf::Own => ("/me/playlists", "playlist"),
            Shelf::Albums => ("/me/albums", "album"),
        };
        let query = [("limit", PAGE.to_string()), ("offset", offset.to_string())];
        let page = self.get(Access::Account, path, &query);
        let (page, me) = if shelf == Shelf::Albums {
            (page.await?, None)
        } else {
            let (page, me) = tokio::try_join!(page, self.get(Access::Account, "/me", &[]))?;
            (page, text(&me["id"]))
        };
        let count = page["items"].as_array().map_or(0, Vec::len);
        let theirs = |i: &Value| i["collaborative"] == true || (me.is_some() && text(&i["owner"]["id"]) == me);
        // Saved albums come with the date they were saved around them.
        let entries = list(&page).filter_map(|i| {
            let found = entry(if i["album"].is_object() { &i["album"] } else { i }, kind)?;
            Some(Entry { own: theirs(i), ..found })
        });
        Ok(LibraryPage {
            entries: entries.filter(|e| shelf != Shelf::Own || e.own).collect(),
            next: (count > 0 && !page["next"].is_null()).then(|| (offset + count).to_string()),
        })
    }

    // ---- The user's playlists ----------------------------------------------------------

    /// The same recording on Spotify, or what comes closest.
    pub async fn find(&self, want: &TrackMeta) -> Result<Option<Candidate>> {
        if let Some(isrc) = want.isrc.as_deref().filter(|i| is_isrc(i)) {
            let found = self.look_for(&format!("isrc:{isrc}")).await?;
            let hit = matcher::best(want, found, true).filter(|c| c.score >= CERTAIN);
            if hit.is_some() {
                return Ok(hit);
            }
        }
        let mut search = matcher::Search::new(want);
        while let Some(query) = search.next_query() {
            search.add(self.look_for(&query).await?);
        }
        Ok(search.best)
    }

    async fn look_for(&self, query: &str) -> Result<Vec<(String, TrackMeta)>> {
        let query = [("q", query.to_owned()), ("type", "track".to_owned()), ("limit", "10".to_owned())];
        let answer = self.get(Access::Account, "/search", &query).await?;
        Ok(list(&answer["tracks"]).filter_map(|t| Some((text(&t["id"])?, api_track(t, None)?))).collect())
    }

    /// Make a new playlist that only the user can see. Returns its id.
    pub async fn create_playlist(&self, title: &str, description: &str) -> Result<String> {
        let body = serde_json::json!({ "name": title, "description": description, "public": false });
        let made = self.change("/me/playlists", &body).await?;
        text(&made["id"]).ok_or(Error::Http { service: SERVICE, status: None, message: "made no playlist".into() })
    }

    /// At most 100 tracks at a time.
    pub async fn add_to_playlist(&self, playlist: &str, tracks: &[String]) -> Result<()> {
        let uris: Vec<_> = tracks.iter().map(|id| format!("spotify:track:{id}")).collect();
        let body = serde_json::json!({ "uris": uris });
        match self.change(&format!("/playlists/{playlist}/items"), &body).await {
            // Older API modes only have the old name.
            Err(Error::Http { status: Some(403 | 404), .. }) => {
                self.change(&format!("/playlists/{playlist}/tracks"), &body).await.map(drop)
            }
            other => other.map(drop),
        }
    }

    async fn change(&self, path: &str, body: &Value) -> Result<Value> {
        self.account.require(WRITE_SCOPE, "change your playlists").await?;
        let request = |token: &str| self.http.post(format!("{}{path}", self.api)).bearer_auth(token).json(body);
        let token = self.account.access(None).await?;
        match change(SERVICE, || request(&token)).await {
            Err(Error::Http { status: Some(401), .. }) => {
                let token = self.account.access(Some(&token)).await?;
                change(SERVICE, || request(&token)).await
            }
            other => other,
        }
    }
}

/// The registered port if it is free, and otherwise any other.
async fn free_port() -> Result<u16> {
    let local = std::net::Ipv4Addr::LOCALHOST;
    if tokio::net::TcpListener::bind((local, REDIRECT_PORT)).await.is_ok() {
        return Ok(REDIRECT_PORT);
    }
    let spare = tokio::net::TcpListener::bind((local, 0)).await.and_then(|l| l.local_addr());
    spare.map(|address| address.port()).map_err(Error::io("no free port for the sign-in"))
}

fn list(page: &Value) -> impl Iterator<Item = &Value> {
    page["items"].as_array().into_iter().flatten().filter(|i| i.is_object())
}

fn entry(item: &Value, kind: &'static str) -> Option<Entry> {
    let images = if kind == "track" { &item["album"]["images"] } else { &item["images"] };
    let artists: Vec<_> = item["artists"].as_array().into_iter().flatten().filter_map(|a| text(&a["name"])).collect();
    let total = [&item["total_tracks"], &item["tracks"]["total"], &item["items"]["total"]];
    Some(Entry {
        kind,
        title: text(&item["name"])?,
        subtitle: if artists.is_empty() { text(&item["owner"]["display_name"]) } else { Some(artists.join(", ")) },
        duration: millis(&item["duration_ms"]),
        url: format!("https://open.spotify.com/{kind}/{}", text(&item["id"])?),
        // The last one is the smallest, which is plenty for a list.
        thumbnail: images.as_array().and_then(|i| i.last()).and_then(|i| text(&i["url"])),
        tracks: total.into_iter().find_map(Value::as_u64).and_then(|n| u32::try_from(n).ok()),
        explicit: item["explicit"] == true,
        mark: text(&item["snapshot_id"]),
        ..Entry::default()
    })
}

fn text(value: &Value) -> Option<String> {
    value.as_str().map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned)
}

fn millis(value: &Value) -> Option<f64> {
    value.as_f64().filter(|ms| *ms > 0.0).map(|ms| ms / 1000.0)
}

fn largest_image(images: &Value) -> Option<String> {
    let size = |i: &Value| i["maxHeight"].as_u64().or_else(|| i["height"].as_u64()).unwrap_or(0);
    images.as_array()?.iter().max_by_key(|i| size(i)).and_then(|i| text(&i["url"]))
}

fn api_track(track: &Value, album: Option<&Value>) -> Option<TrackMeta> {
    // Local files and podcast episodes in playlists cannot be looked up.
    if track["is_local"] == true || track["type"] == "episode" {
        return None;
    }
    let album = album.unwrap_or(&track["album"]);
    let names = |v: &Value| v.as_array().into_iter().flatten().filter_map(|a| text(&a["name"])).collect::<Vec<_>>();
    Some(TrackMeta {
        title: text(&track["name"])?,
        artists: names(&track["artists"]),
        album: text(&album["name"]),
        album_artist: Some(names(&album["artists"]).join(", ")).filter(|a| !a.is_empty()),
        isrc: text(&track["external_ids"]["isrc"]).map(|i| i.to_uppercase()),
        duration: millis(&track["duration_ms"]),
        number: track["track_number"].as_u64().and_then(|n| u32::try_from(n).ok()),
        date: album["release_date"].as_str().and_then(release_date),
        label: text(&album["label"]),
        genre: text(&album["genres"][0]),
        explicit: track["explicit"] == true,
        cover: text(&album["images"][0]["url"]),
        link: text(&track["id"]).map(|id| format!("https://open.spotify.com/track/{id}")),
        ..TrackMeta::default()
    })
}

/// The data behind the embed page, which sits in it as JSON.
fn embedded_entity(page: &str) -> Option<Value> {
    let start = page.find("id=\"__NEXT_DATA__\"")?;
    let json = &page[start..];
    let json = &json[json.find('>')? + 1..];
    let json = &json[..json.find("</script>")?];
    let mut data: Value = serde_json::from_str(json).ok()?;
    let entity = data.pointer_mut("/props/pageProps/state/data/entity")?.take();
    entity.is_object().then_some(entity)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{Reply, serve};
    use crate::vault::in_memory;

    const ID: &str = "37i9dQZF1DXcBWIGoYBM5M";

    #[test]
    fn links_are_recognised() {
        let ok = |l: &str| parse_link(l).unwrap();
        assert_eq!(ok("https://open.spotify.com/collection/tracks").0, Kind::Liked);
        assert_eq!(ok(&format!("https://open.spotify.com/intl-nl/track/{ID}?si=x")), (Kind::Track, ID.into()));
        assert_eq!(ok(&format!("spotify:playlist:{ID}")), (Kind::Playlist, ID.into()));
        assert_eq!(ok(&format!("https://open.spotify.com/user/me/playlist/{ID}")).0, Kind::Playlist);
        for bad in
            ["https://open.spotify.com/", "spotify:track:", "https://open.spotify.com/track/../../x", "spotify:track:a"]
        {
            assert!(parse_link(bad).is_err(), "{bad}");
        }
    }

    fn spotify(base: &str) -> (Spotify, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        (Spotify::at(Client::new(), in_memory(dir.path()), base, base, base), dir)
    }

    fn credentials() -> Credentials {
        Credentials { id: "id".into(), secret: Zeroizing::new("secret".into()) }
    }

    async fn collect(
        spotify: &Spotify,
        link: &str,
        credentials: Option<&Credentials>,
    ) -> Result<(Vec<Listing>, Vec<TrackMeta>)> {
        let (mut listings, mut tracks) = (Vec::new(), Vec::new());
        spotify
            .resolve(link, credentials, &mut |found| match found {
                Found::Listing(l) => listings.push(l),
                Found::Tracks(t) => tracks.extend(t),
            })
            .await?;
        Ok((listings, tracks))
    }

    fn track(n: usize) -> String {
        format!(
            r#"{{"id":"t{n}","name":"Track {n}","artists":[{{"name":"A"}},{{"name":"B"}}],"duration_ms":180500,
                "external_ids":{{"isrc":"usabc1200001"}},"track_number":{n},"explicit":true,
                "album":{{"name":"Al","release_date":"2020-05-01","images":[{{"url":"https://i.scdn.co/x"}}],
                "artists":[{{"name":"A"}}]}}}}"#
        )
    }

    #[tokio::test]
    async fn a_playlist_is_read_in_pages_with_one_sign_in() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static SIGN_INS: AtomicUsize = AtomicUsize::new(0);
        let base = serve(|r| {
            if r.path == "/api/token" {
                SIGN_INS.fetch_add(1, Ordering::SeqCst);
                assert_eq!(r.header("authorization"), Some("Basic aWQ6c2VjcmV0"));
                return Reply::json(r#"{"access_token":"tok","expires_in":3600}"#);
            }
            assert_eq!(r.header("authorization"), Some("Bearer tok"));
            if r.path.contains("/items") {
                let (items, next) = if r.path.contains("offset=0") {
                    let items: Vec<_> = (1..=50).map(|n| format!(r#"{{"item":{}}}"#, track(n))).collect();
                    (items.join(","), r#""more""#)
                } else {
                    // One local file, one episode, one deleted track and one in the old format.
                    let odd =
                        r#"{"item":{"name":"L","is_local":true}},{"item":{"name":"E","type":"episode"}},{"item":null}"#;
                    (format!(r#"{odd},{{"track":{}}}"#, track(51)), "null")
                };
                Reply::json(&format!(r#"{{"total":54,"next":{next},"items":[{items}]}}"#))
            } else {
                Reply::json(r#"{"name":"Mix","owner":{"display_name":"Me"},"images":[{"url":"https://i.scdn.co/c"}]}"#)
            }
        })
        .await;
        let (spotify, _dir) = spotify(&base);
        let link = format!("spotify:playlist:{ID}");
        let (listings, tracks) = collect(&spotify, &link, Some(&credentials())).await.unwrap();
        assert_eq!((listings[0].title.as_deref(), listings[0].total), (Some("Mix"), Some(54)));
        assert_eq!(tracks.len(), 51);
        assert_eq!(tracks[0].isrc.as_deref(), Some("USABC1200001"));
        assert_eq!((tracks[0].duration, tracks[0].date.as_deref()), (Some(180.5), Some("2020-05-01")));
        collect(&spotify, &link, Some(&credentials())).await.unwrap();
        assert_eq!(SIGN_INS.load(Ordering::SeqCst), 1);
    }

    fn embed(entity: &str) -> Reply {
        Reply::bytes(
            format!(
                r#"<html><script id="__NEXT_DATA__" type="application/json">{{"props":{{"pageProps":{{"state":{{"data":{{"entity":{entity}}}}}}}}}}}</script></html>"#
            )
            .into_bytes(),
        )
    }

    #[tokio::test]
    async fn the_public_page_is_the_fallback() {
        let base = serve(|r| match r.path.as_str() {
            "/api/token" => Reply::json(r#"{"access_token":"tok","expires_in":3600}"#),
            p if p.starts_with("/embed/track") => embed(
                r#"{"name":"Song","artists":[{"name":"One"},{"name":"Two"}],"duration":200000,
                    "releaseDate":{"isoString":"2019-01-01T00:00:00Z"}}"#,
            ),
            p if p.starts_with("/embed/playlist") => {
                let t = r#"{"title":"S","subtitle":"One,\u00a0Two","duration":1000,"uri":"spotify:track:abc"}"#;
                embed(&format!(r#"{{"name":"P","trackList":[{}]}}"#, vec![t; 50].join(",")))
            }
            _ => Reply::status(404),
        })
        .await;
        let (spotify, _dir) = spotify(&base);
        let (_, tracks) = collect(&spotify, &format!("spotify:track:{ID}"), None).await.unwrap();
        assert_eq!(tracks[0].artists, ["One", "Two"]);
        assert_eq!(tracks[0].date.as_deref(), Some("2019-01-01"));
        let (listings, tracks) =
            collect(&spotify, &format!("spotify:playlist:{ID}"), Some(&credentials())).await.unwrap();
        assert_eq!((tracks.len(), tracks[0].artists.len()), (50, 2));
        assert!(listings[0].note.as_ref().unwrap().contains("first 50"));
        assert!(collect(&spotify, &format!("spotify:album:{ID}"), None).await.is_err());
    }

    #[tokio::test]
    async fn wrong_credentials_are_called_that() {
        let base = serve(|r| match r.path.as_str() {
            "/api/token" => Reply::json(r#"{"error":"invalid_client"}"#).with_status(400),
            _ => Reply::status(404),
        })
        .await;
        let (spotify, _dir) = spotify(&base);
        let err = spotify.verify(&credentials()).await.unwrap_err().to_string();
        assert!(err.contains("not correct"), "{err}");
        let err = collect(&spotify, &format!("spotify:album:{ID}"), Some(&credentials())).await.unwrap_err();
        assert!(err.to_string().contains("not correct"), "{err}");
    }

    #[tokio::test]
    async fn signed_in_with_one_click() {
        let base = serve(|r| {
            if r.path == "/api/token" {
                // No client secret is involved.
                assert!(r.header("authorization").is_none() && r.body.contains("code_verifier="), "{}", r.body);
                let scope = SCOPES.split_whitespace().collect::<Vec<_>>().join(" ");
                return Reply::json(&format!(
                    r#"{{"access_token":"mine","refresh_token":"r","expires_in":3600,"scope":"{scope}"}}"#
                ));
            }
            assert_eq!(r.header("authorization"), Some("Bearer mine"));
            match r.path.as_str() {
                "/me" => Reply::json(r#"{"display_name":"DJ","id":"dj1"}"#),
                "/me/playlists?limit=50&offset=0" => Reply::json(&format!(
                    r#"{{"next":"more","items":[null,{{"id":"{ID}","name":"Mine","owner":{{"display_name":"DJ"}},"items":{{"total":7}},"snapshot_id":"v1"}}]}}"#
                )),
                "/me/playlists?limit=50&offset=2" => Reply::json(r#"{"next":null,"items":[]}"#),
                "/me/tracks?limit=50&offset=0" => {
                    Reply::json(&format!(r#"{{"total":1,"next":null,"items":[{{"track":{}}}]}}"#, track(1)))
                }
                "/me/playlists" => {
                    assert_eq!((r.method.as_str(), r.body.contains(r#""public":false"#)), ("POST", true));
                    Reply::json(r#"{"id":"made"}"#).with_status(201)
                }
                // Only the old name works for this one.
                "/playlists/made/items" => Reply::json(r#"{"error":{"message":"Forbidden"}}"#).with_status(403),
                "/playlists/made/tracks" => {
                    assert_eq!(r.body, r#"{"uris":["spotify:track:t1","spotify:track:t2"]}"#);
                    Reply::json(r#"{"snapshot_id":"x"}"#).with_status(201)
                }
                path if path.starts_with("/search?q=isrc%3AUSABC1200001&") => {
                    Reply::json(&format!(r#"{{"tracks":{{"items":[{}]}}}}"#, track(1)))
                }
                path if path.starts_with("/search?q=A+Track+5&") => {
                    Reply::json(&format!(r#"{{"tracks":{{"items":[{},{}]}}}}"#, track(4), track(5)))
                }
                path if path.starts_with("/search?") => Reply::json(r#"{"tracks":{"items":[]}}"#),
                path => panic!("unexpected request: {path}"),
            }
        })
        .await;
        let (spotify, _dir) = spotify(&base);
        let liked = "https://open.spotify.com/collection/tracks";
        assert!(collect(&spotify, liked, None).await.unwrap_err().to_string().contains("sign in"));
        spotify
            .login("client", |url| {
                let url = Url::parse(url).unwrap();
                let query: std::collections::HashMap<_, _> = url.query_pairs().into_owned().collect();
                assert!(query["redirect_uri"].starts_with("http://127.0.0.1:") && query["redirect_uri"].ends_with('/'));
                let back = format!("{}?code=x&state={}", query["redirect_uri"], query["state"]);
                tokio::spawn(async move { reqwest::get(back).await });
                Ok(())
            })
            .await
            .unwrap();
        assert_eq!(spotify.account.known_profile().await.unwrap().username.as_deref(), Some("DJ"));
        assert!(spotify.account.require("playlist-modify-private", "create playlists").await.is_ok());
        let page = spotify.shelf(Shelf::Playlists, None).await.unwrap();
        assert_eq!((page.entries.len(), page.entries[0].tracks, page.next.as_deref()), (1, Some(7), Some("2")));
        assert_eq!((page.entries[0].mark.as_deref(), page.entries[0].own), (Some("v1"), false));
        assert!(spotify.shelf(Shelf::Playlists, page.next.as_deref()).await.unwrap().next.is_none());
        let (listings, tracks) = collect(&spotify, liked, None).await.unwrap();
        assert_eq!((listings[0].title.as_deref(), tracks.len()), (Some("Liked songs"), 1));

        // Another one's playlist cannot be added to.
        assert!(spotify.shelf(Shelf::Own, None).await.unwrap().entries.is_empty());
        let made = spotify.create_playlist("Friday", "").await.unwrap();
        spotify.add_to_playlist(&made, &["t1".into(), "t2".into()]).await.unwrap();
        // By code, by name, and not at all.
        assert_eq!(spotify.find(&tracks[0]).await.unwrap().unwrap().id, "t1");
        let named = TrackMeta { duration: Some(180.0), ..TrackMeta::new("A", "Track 5") };
        assert_eq!(spotify.find(&named).await.unwrap().unwrap().id, "t5");
        assert!(spotify.find(&TrackMeta::new("A", "Something else")).await.unwrap().is_none());
    }
}
