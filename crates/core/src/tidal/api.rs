//! The TIDAL API (<https://openapi.tidal.com/v2>, JSON:API format).

use std::collections::HashMap;
use std::sync::atomic::Ordering;

use serde::Deserialize;
use serde_json::{Value, json};
use url::Url;

use super::{SERVICE, Tidal};
use crate::error::{Error, Result};
use crate::http::{bytes, json};
use crate::key::Key;
use crate::matcher::{self, Candidate, is_isrc};
use crate::model::{Entry, Found, LibraryPage, Listing, Shelf, TrackMeta, release_date};
use crate::platform::{Platform, platform_of_host};
use crate::util::new_id;

const FORMAT: &str = "application/vnd.api+json";
/// Needed to make playlists and to add to them.
pub const WRITE_SCOPE: &str = "playlists.write";
/// Needed to search.
pub const SEARCH_SCOPE: &str = "search.read";
const MAX_TRACKS: usize = 10_000;
/// How many tracks can be asked for by code in one go.
pub const CODES: usize = 20;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Kind {
    Track(String),
    Album(String),
    Playlist(String),
    Artist(String),
    /// The tracks the user has liked.
    Favorites,
}

pub fn parse_link(link: &str) -> Result<Kind> {
    let bad = || Error::invalid("That is not a link to a TIDAL track, album or playlist.");
    let url = Url::parse(link).map_err(|_| bad())?;
    if platform_of_host(url.host_str().unwrap_or_default()) != Platform::Tidal {
        return Err(bad());
    }
    let parts: Vec<&str> = url.path_segments().map(|s| s.filter(|p| !p.is_empty()).collect()).unwrap_or_default();
    if parts.contains(&"my-collection") {
        return if parts.last() == Some(&"tracks") { Ok(Kind::Favorites) } else { Err(bad()) };
    }
    // The last pair counts: ".../album/1/track/2" is a link to the track.
    for pair in parts.windows(2).rev() {
        let id = pair[1];
        let number = !id.is_empty() && id.len() <= 20 && id.bytes().all(|b| b.is_ascii_digit());
        let word = (8..=64).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-');
        match pair[0] {
            "track" if number => return Ok(Kind::Track(id.into())),
            "album" if number => return Ok(Kind::Album(id.into())),
            "artist" if number => return Ok(Kind::Artist(id.into())),
            // Mixes are playlists with an odd id as far as the API is concerned.
            "playlist" | "mix" if word => return Ok(Kind::Playlist(id.into())),
            "video" => return Err(Error::invalid("TIDAL videos are not supported.")),
            _ => {}
        }
    }
    Err(bad())
}

#[derive(Deserialize)]
struct Document {
    #[serde(default)]
    data: Value,
    #[serde(default)]
    included: Vec<Value>,
    #[serde(default)]
    links: Value,
}

impl Document {
    fn items(&self) -> &[Value] {
        self.data.as_array().map_or(&[], Vec::as_slice)
    }

    /// Only the cursor is taken from the answer, never a complete address: the access
    /// token must not go anywhere but to the API itself.
    fn next(&self) -> Option<String> {
        if let Some(cursor) = text(&self.links["meta"]["nextCursor"]) {
            return Some(cursor);
        }
        let next = self.links["next"].as_str()?;
        let query = next.split_once('?')?.1;
        url::form_urlencoded::parse(query.as_bytes())
            .find(|(k, _)| k == "page[cursor]")
            .map(|(_, v)| v.into_owned())
            .filter(|c| !c.is_empty())
    }

    fn lookup(&self) -> HashMap<(&str, &str), &Value> {
        self.included.iter().filter_map(|r| Some(((r["type"].as_str()?, r["id"].as_str()?), r))).collect()
    }
}

type Lookup<'a> = HashMap<(&'a str, &'a str), &'a Value>;

fn text(value: &Value) -> Option<String> {
    value.as_str().map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned)
}

/// ISO 8601 durations as TIDAL uses them: "PT1H2M58S", "PT2M58.5S".
fn seconds(value: &Value) -> Option<f64> {
    let mut rest = value.as_str()?.strip_prefix("PT")?;
    let mut total = 0.0;
    while let Some(end) = rest.find(|c: char| c.is_ascii_alphabetic()) {
        let number: f64 = rest[..end].parse().ok()?;
        total += number
            * match rest.as_bytes()[end] {
                b'H' => 3600.0,
                b'M' => 60.0,
                b'S' => 1.0,
                _ => return None,
            };
        rest = &rest[end + 1..];
    }
    (rest.is_empty() && total > 0.0).then_some(total)
}

fn related<'a>(resource: &'a Value, relation: &str) -> impl Iterator<Item = (&'a str, &'a str)> {
    let data = &resource["relationships"][relation]["data"];
    let list = data.as_array().map_or(std::slice::from_ref(data), Vec::as_slice);
    list.iter().filter_map(|r| Some((r["type"].as_str()?, r["id"].as_str()?)))
}

fn artists(resource: &Value, lookup: &Lookup<'_>) -> Vec<String> {
    related(resource, "artists").filter_map(|key| text(&lookup.get(&key)?["attributes"]["name"])).collect()
}

/// "Song" + version "Extended Mix" → "Song (Extended Mix)".
fn full_title(attributes: &Value) -> Option<String> {
    let title = text(&attributes["title"])?;
    Some(match text(&attributes["version"]) {
        Some(version) if !title.to_lowercase().contains(&version.to_lowercase()) => format!("{title} ({version})"),
        _ => title,
    })
}

fn released(album: &Value) -> Option<String> {
    album["releaseDate"].as_str().and_then(release_date)
}

/// TIDAL knows more scales than DJs use; every one of them is closest to major or minor.
fn key(attributes: &Value) -> Option<Key> {
    let minor = match attributes["keyScale"].as_str()? {
        "MAJOR" | "LYDIAN" | "MIXOLYDIAN" | "PENTATONIC_MAJOR" => false,
        "UNKNOWN" => return None,
        _ => true,
    };
    Some(Key::new(Key::tonic_of(attributes["key"].as_str()?)?, minor))
}

fn track(resource: &Value, lookup: &Lookup<'_>) -> Option<TrackMeta> {
    let attributes = &resource["attributes"];
    let album = related(resource, "albums").find_map(|key| lookup.get(&key));
    Some(TrackMeta {
        title: full_title(attributes)?,
        artists: artists(resource, lookup),
        album: album.and_then(|a| text(&a["attributes"]["title"])),
        date: album.and_then(|a| released(&a["attributes"])),
        isrc: text(&attributes["isrc"]).map(|i| i.to_uppercase()),
        duration: seconds(&attributes["duration"]),
        bpm: attributes["bpm"].as_f64().filter(|bpm| (40.0..=250.0).contains(bpm)),
        key: key(attributes),
        genre: related(resource, "genres").find_map(|key| text(&lookup.get(&key)?["attributes"]["genreName"])),
        explicit: attributes["explicit"] == true,
        link: resource["id"].as_str().map(|id| format!("https://tidal.com/browse/track/{id}")),
        ..TrackMeta::default()
    })
}

impl Tidal {
    async fn get(&self, path: &str, query: &[(&str, &str)]) -> Result<Document> {
        self.fetch(path, query).await.map_err(|err| explain(err, path))
    }

    async fn fetch(&self, path: &str, query: &[(&str, &str)]) -> Result<Document> {
        let token = self.account.access(None).await?;
        match self.get_with(&token, path, query).await {
            // Revoked or expired earlier than announced: renew once.
            Err(Error::Http { status: Some(401), .. }) => {
                let token = self.account.access(Some(&token)).await?;
                self.get_with(&token, path, query).await
            }
            other => other,
        }
    }

    /// Send something that changes a playlist. TIDAL recognises a repeated request by its
    /// key, so trying again after a hiccup does not do it twice.
    async fn change(&self, path: &str, body: &Value) -> Result<Value> {
        self.account.require(WRITE_SCOPE, "change your playlists").await?;
        let key = new_id();
        let request = |token: &str| {
            self.http
                .post(format!("{}{path}", self.api))
                .bearer_auth(token)
                .header("Accept", FORMAT)
                .header("Content-Type", FORMAT)
                .header("Idempotency-Key", &key)
                .json(body)
        };
        let token = self.account.access(None).await?;
        let answer = match bytes(SERVICE, || request(&token)).await {
            Err(Error::Http { status: Some(401), .. }) => {
                let token = self.account.access(Some(&token)).await?;
                bytes(SERVICE, || request(&token)).await
            }
            other => other,
        };
        Ok(serde_json::from_slice(&answer.map_err(|err| explain(err, path))?).unwrap_or_default())
    }

    async fn get_with(&self, token: &str, path: &str, query: &[(&str, &str)]) -> Result<Document> {
        json(SERVICE, || {
            self.http.get(format!("{}{path}", self.api)).bearer_auth(token).header("Accept", FORMAT).query(query)
        })
        .await
    }

    /// Fetch complete tracks by id, in the given order.
    async fn hydrate(&self, ids: &[&str]) -> Result<Vec<(String, TrackMeta)>> {
        let mut out = Vec::new();
        for chunk in ids.chunks(20) {
            let mut query = vec![("include", "artists,albums,genres")];
            query.extend(chunk.iter().map(|id| ("filter[id]", *id)));
            let page = self.get("/tracks", &query).await?;
            let lookup = page.lookup();
            let found: HashMap<_, _> =
                page.items().iter().filter_map(|t| Some((t["id"].as_str()?, track(t, &lookup)?))).collect();
            out.extend(chunk.iter().filter_map(|id| Some(((*id).to_owned(), found.get(id)?.clone()))));
        }
        Ok(out)
    }

    /// The tracks on one page of a relationship, in order, each with its own item from
    /// the list. Tracks that came without artist names are looked up separately.
    async fn tracks_of<'a>(&self, page: &'a Document) -> Result<Vec<(&'a Value, TrackMeta)>> {
        let lookup = page.lookup();
        let items: Vec<_> = page
            .items()
            .iter()
            .filter(|i| i["type"] == "tracks")
            .filter_map(|i| Some((i, i["id"].as_str()?)))
            .collect();
        let ids: Vec<&str> = items.iter().map(|(_, id)| *id).collect();
        let mut known: HashMap<String, TrackMeta> = ids
            .iter()
            .filter_map(|id| Some(((*id).to_owned(), track(lookup.get(&("tracks", *id))?, &lookup)?)))
            .filter(|(_, t)| !t.artists.is_empty())
            .collect();
        let missing: Vec<&str> = ids.iter().copied().filter(|id| !known.contains_key(*id)).collect();
        if !missing.is_empty() {
            known.extend(self.hydrate(&missing).await?);
        }
        Ok(items.into_iter().filter_map(|(item, id)| Some((item, known.get(id)?.clone()))).collect())
    }

    /// Look up a link and report its tracks page by page.
    pub async fn resolve(&self, link: &str, on_found: &mut (dyn FnMut(Found) + Send)) -> Result<()> {
        let (path, mut listing, album) = match parse_link(link)? {
            Kind::Track(id) => {
                let (_, meta) = self
                    .hydrate(&[&id])
                    .await?
                    .pop()
                    .ok_or_else(|| Error::NoMatch("TIDAL does not know this track.".into()))?;
                on_found(Found::Listing(Listing { total: Some(1), ..Listing::default() }));
                on_found(Found::Tracks(vec![meta]));
                return Ok(());
            }
            Kind::Album(id) => {
                let about = self.get(&format!("/albums/{id}"), &[("include", "artists")]).await?;
                let attributes = &about.data["attributes"];
                let album = Album {
                    title: full_title(attributes),
                    artist: Some(artists(&about.data, &about.lookup()).join(", ")).filter(|a| !a.is_empty()),
                    date: released(attributes),
                };
                let listing = Listing {
                    title: album.title.clone(),
                    owner: album.artist.clone(),
                    total: count(&attributes["numberOfTrackItems"]),
                    ..Listing::default()
                };
                (format!("/albums/{id}/relationships/items"), listing, Some(album))
            }
            Kind::Playlist(id) => {
                let about = self.get(&format!("/playlists/{id}"), &[]).await?;
                let attributes = &about.data["attributes"];
                let listing = Listing {
                    title: text(&attributes["name"]),
                    total: count(&attributes["numberOfTrackItems"]).or_else(|| count(&attributes["numberOfItems"])),
                    ..Listing::default()
                };
                (format!("/playlists/{id}/relationships/items"), listing, None)
            }
            Kind::Artist(id) => {
                let about = self.get(&format!("/artists/{id}"), &[]).await?;
                let name = text(&about.data["attributes"]["name"]);
                let listing = Listing { title: name, ..Listing::default() };
                (format!("/artists/{id}/relationships/tracks"), listing, None)
            }
            Kind::Favorites => {
                let listing = Listing { title: Some("Liked tracks".into()), ..Listing::default() };
                ("/userCollectionTracks/me/relationships/items".into(), listing, None)
            }
        };
        listing.is_list = true;
        on_found(Found::Listing(listing));

        let is_artist = path.starts_with("/artists/");
        // Asking for the artists along with the tracks saves a request per page.
        let mut include = match (&album, is_artist) {
            (_, true) => "tracks.artists,tracks.albums,tracks.genres",
            (Some(_), _) => "items.tracks:artists,items.tracks:genres",
            // Liked tracks are always tracks, so there is no type to pick.
            _ if path.starts_with("/user") => "items.artists,items.albums,items.genres",
            _ => "items.tracks:artists,items.tracks:albums,items.tracks:genres",
        };
        let simple = if is_artist { "tracks" } else { "items" };
        let mut cursor: Option<String> = None;
        let mut total = 0;
        loop {
            let mut query = vec![("include", include)];
            if is_artist {
                query.push(("collapseBy", "FINGERPRINT"));
            }
            if let Some(cursor) = &cursor {
                query.push(("page[cursor]", cursor));
            }
            let page = match self.get(&path, &query).await {
                Err(Error::Http { status: Some(400), message, .. }) if include != simple => {
                    tracing::debug!("TIDAL refused a combined request ({message}); asking in two steps");
                    include = simple;
                    continue;
                }
                other => other?,
            };
            let mut tracks = self.tracks_of(&page).await?;
            if let Some(album) = &album {
                for (item, track) in &mut tracks {
                    track.album = album.title.clone();
                    track.album_artist = album.artist.clone();
                    track.date = album.date.clone();
                    track.number = count(&item["meta"]["trackNumber"]).and_then(|n| u32::try_from(n).ok());
                }
            }
            total += tracks.len();
            let next = page.next();
            on_found(Found::Tracks(tracks.into_iter().map(|(_, track)| track).collect()));
            if next.is_none() || next == cursor || total >= MAX_TRACKS {
                return Ok(());
            }
            cursor = next;
        }
    }

    /// TIDAL only lets an app search if the user switched that on.
    pub async fn can_search(&self) -> Result<bool> {
        self.account.allows(SEARCH_SCOPE).await
    }

    pub async fn search(&self, query: &str) -> Result<Vec<Entry>> {
        let query: String = query.chars().filter(|c| !c.is_control()).take(200).collect();
        if query.trim().is_empty() {
            return Err(Error::invalid("Type something to search for."));
        }
        if !self.can_search().await? {
            return Err(no_search("to search TIDAL"));
        }
        let page = self
            .get(
                "/searchResults",
                &[("filter[query]", query.trim()), ("include", "tracks.artists,albums.artists,playlists")],
            )
            .await?;
        let lookup = page.lookup();
        // One result object that points to everything it found.
        let result = page.items().first().unwrap_or(&page.data);
        let mut out = Vec::new();
        for (relation, limit) in [("tracks", 20), ("albums", 10), ("playlists", 10)] {
            out.extend(related(result, relation).filter_map(|key| entry(lookup.get(&key)?, &lookup)).take(limit));
        }
        Ok(out)
    }

    /// One page of the user's own playlists or albums.
    pub async fn shelf(&self, shelf: Shelf, cursor: Option<&str>) -> Result<LibraryPage> {
        // The user's own playlists are the best there is without access to their collection.
        let shelf = match shelf {
            Shelf::Playlists if !self.account.allows("collection.read").await? => Shelf::Own,
            shelf => shelf,
        };
        let (path, mut query) = match shelf {
            Shelf::Own => ("/playlists", vec![("filter[owners.id]", "me")]),
            Shelf::Playlists => (
                "/userCollectionPlaylists/me/relationships/items",
                vec![("include", "items"), ("collectionView", "FLAT")],
            ),
            Shelf::Albums => ("/userCollectionAlbums/me/relationships/items", vec![("include", "items.artists")]),
        };
        if let Some(cursor) = cursor {
            query.push(("page[cursor]", cursor));
        }
        let page = self.get(path, &query).await?;
        let lookup = page.lookup();
        let entries = page
            .items()
            .iter()
            .filter_map(|item| {
                // What was asked for directly is not among the extras.
                let extra = lookup.get(&(item["type"].as_str()?, item["id"].as_str()?)).copied();
                Some(Entry { own: shelf == Shelf::Own, ..entry(extra.unwrap_or(item), &lookup)? })
            })
            .collect();
        Ok(LibraryPage { entries, next: page.next() })
    }

    // ---- The user's playlists ----------------------------------------------------------

    /// Tracks by the code of the recording, at most [`CODES`] at a time. TIDAL does not have
    /// to allow this. That only is an error if this session cannot search either.
    pub async fn by_codes(&self, codes: &[&str]) -> Result<Vec<(String, TrackMeta)>> {
        let mut query = vec![("include", "artists,albums")];
        query.extend(codes.iter().filter(|code| is_isrc(code)).map(|code| ("filter[isrc]", *code)));
        if query.len() > 1 && !self.no_codes.load(Ordering::Relaxed) {
            match self.fetch("/tracks", &query).await {
                Err(Error::Http { status: Some(401 | 403), message, .. }) => {
                    tracing::info!("TIDAL does not look up codes for this app: {message}");
                    self.no_codes.store(true, Ordering::Relaxed);
                }
                Err(Error::Http { status: Some(400 | 404), .. }) => return Ok(Vec::new()),
                page => {
                    let page = page?;
                    let lookup = page.lookup();
                    let found = page.items().iter();
                    return Ok(found
                        .filter_map(|t| Some((t["id"].as_str()?.to_owned(), track(t, &lookup)?)))
                        .collect());
                }
            }
        }
        if self.no_codes.load(Ordering::Relaxed) && !self.can_search().await? {
            return Err(no_search("to find your songs there"));
        }
        Ok(Vec::new())
    }

    /// The same recording on TIDAL, or what comes closest.
    pub async fn find_by_name(&self, want: &TrackMeta) -> Result<Option<Candidate>> {
        let mut search = matcher::Search::new(want);
        while let Some(query) = search.next_query() {
            let query = [("filter[query]", query.as_str()), ("include", "tracks.artists,tracks.albums")];
            let page = self.get("/searchResults", &query).await?;
            let lookup = page.lookup();
            let result = page.items().first().unwrap_or(&page.data);
            let found = related(result, "tracks");
            search.add(found.filter_map(|key| Some((key.1.to_owned(), track(lookup.get(&key)?, &lookup)?))));
        }
        Ok(search.best)
    }

    /// Make a new playlist, which only people with the link can see. Returns its id.
    pub async fn create_playlist(&self, title: &str, description: &str) -> Result<String> {
        let title: String = title.chars().take(250).collect();
        let attributes = json!({ "name": title, "description": description, "accessType": "UNLISTED" });
        let made =
            self.change("/playlists", &json!({ "data": { "type": "playlists", "attributes": attributes } })).await?;
        text(&made["data"]["id"]).ok_or(Error::Http {
            service: SERVICE,
            status: None,
            message: "made no playlist".into(),
        })
    }

    /// At most 50 tracks at a time. What is in there already is left out.
    pub async fn add_to_playlist(&self, playlist: &str, tracks: &[String]) -> Result<()> {
        let data: Vec<_> = tracks.iter().map(|id| json!({ "id": id, "type": "tracks" })).collect();
        let body = json!({ "data": data, "meta": { "onDuplicates": "SKIP" } });
        self.change(&format!("/playlists/{playlist}/relationships/items"), &body).await.map(drop)
    }
}

/// The user can do something about this, so tell them what.
fn no_search(purpose: &str) -> Error {
    Error::Auth {
        service: SERVICE,
        message: format!(
            "Crate needs “{SEARCH_SCOPE}” {purpose}. Switch that on for your app in the TIDAL dashboard, and then \
             choose “Ask TIDAL again” under Accounts → TIDAL."
        ),
    }
}

/// Say what TIDAL's refusal means for the user.
fn explain(err: Error, path: &str) -> Error {
    match err {
        Error::Http { status: Some(404), .. } if path.starts_with("/userCollection") => Error::NoMatch(
            "TIDAL cannot find this part of your collection at the moment. You can still paste links.".into(),
        ),
        Error::Http { status: Some(404), .. } => {
            Error::NoMatch("TIDAL does not know this link, or it is not available in your country.".into())
        }
        Error::Http { status: Some(403), message, .. } => Error::Auth {
            service: SERVICE,
            message: format!(
                "no access to this ({message}). Check in the TIDAL dashboard which scopes are on for your app, \
                 then sign in again under Accounts → TIDAL."
            ),
        },
        other => other,
    }
}

struct Album {
    title: Option<String>,
    artist: Option<String>,
    date: Option<String>,
}

fn count(value: &Value) -> Option<usize> {
    value.as_u64().and_then(|n| usize::try_from(n).ok())
}

fn entry(resource: &Value, lookup: &Lookup<'_>) -> Option<Entry> {
    let attributes = &resource["attributes"];
    let id = resource["id"].as_str()?;
    let names = Some(artists(resource, lookup).join(", ")).filter(|n| !n.is_empty());
    let (kind, title, subtitle) = match resource["type"].as_str()? {
        "tracks" => ("track", full_title(attributes)?, names),
        "albums" => ("album", full_title(attributes)?, names),
        "playlists" => ("playlist", text(&attributes["name"])?, None),
        _ => return None,
    };
    // A date alone would do, if every change were sure to move it.
    let total = &attributes["numberOfItems"];
    Some(Entry {
        kind,
        title,
        subtitle,
        duration: seconds(&attributes["duration"]),
        url: format!("https://tidal.com/browse/{kind}/{id}"),
        tracks: count(&attributes["numberOfTrackItems"]).or(count(total)).and_then(|n| u32::try_from(n).ok()),
        explicit: attributes["explicit"] == true,
        mark: text(&attributes["lastModifiedAt"]).map(|date| format!("{date} {total}")),
        ..Entry::default()
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{Reply, Request, serve};
    use crate::vault::in_memory;

    #[test]
    fn links_are_recognised() {
        let ok = |l: &str| parse_link(l).unwrap();
        assert_eq!(ok("https://tidal.com/browse/track/77646169?u"), Kind::Track("77646169".into()));
        assert_eq!(ok("https://tidal.com/album/77646168/track/77646169/u"), Kind::Track("77646169".into()));
        assert_eq!(ok("https://listen.tidal.com/album/77646168"), Kind::Album("77646168".into()));
        let uuid = "1b418bb8-90a7-4f87-901d-707993838346";
        assert_eq!(ok(&format!("https://tidal.com/browse/playlist/{uuid}")), Kind::Playlist(uuid.into()));
        assert_eq!(ok("https://tidal.com/my-collection/tracks"), Kind::Favorites);
        for bad in [
            "https://tidal.com/",
            "https://tidal.com/browse/track/abc",
            "https://tidal.com/browse/playlist/..%2F..%2Fusers",
            "https://tidal.com/browse/video/123",
            "https://eviltidal.com/browse/track/1",
            "https://tidal.com/my-collection/playlists",
        ] {
            assert!(parse_link(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn durations_and_titles() {
        assert_eq!(seconds(&json!("PT2M58S")), Some(178.0));
        assert_eq!(seconds(&json!("PT1H0M3.5S")), Some(3603.5));
        assert_eq!(seconds(&json!("P1D")), None);
        assert_eq!(seconds(&json!("PT5")), None);
        assert_eq!(full_title(&json!({"title": "Song", "version": "Extended Mix"})).unwrap(), "Song (Extended Mix)");
        assert_eq!(full_title(&json!({"title": "Song (Live)", "version": "Live"})).unwrap(), "Song (Live)");
    }

    fn track_resource(id: &str, with_artists: bool) -> Value {
        let mut t = json!({"id": id, "type": "tracks", "attributes": {
            "title": format!("Song {id}"), "isrc": "usabc1200001", "duration": "PT3M", "explicit": false}});
        if with_artists {
            t["relationships"] = json!({"artists": {"data": [{"id": "a1", "type": "artists"}]},
                "albums": {"data": [{"id": "l1", "type": "albums"}]}});
        }
        t
    }

    fn people() -> Vec<Value> {
        vec![
            json!({"id": "a1", "type": "artists", "attributes": {"name": "The Artist"}}),
            json!({"id": "l1", "type": "albums", "attributes": {"title": "The Album", "releaseDate": "2021-03-04"}}),
        ]
    }

    /// Sign in through the vault instead of the browser.
    async fn linked(handler: impl Fn(Request) -> Reply + Send + Sync + 'static) -> (Tidal, tempfile::TempDir) {
        linked_for(None, handler).await
    }

    async fn linked_for(
        scopes: Option<&str>,
        handler: impl Fn(Request) -> Reply + Send + Sync + 'static,
    ) -> (Tidal, tempfile::TempDir) {
        let base = serve(move |r| {
            assert_eq!(r.header("authorization"), Some("Bearer token"));
            handler(r)
        })
        .await;
        let dir = tempfile::tempdir().unwrap();
        let vault = in_memory(dir.path());
        let session =
            json!({"client_id": "c", "access": "token", "refresh": null, "expires_at": i64::MAX, "scopes": scopes});
        vault.put("tidal", session.to_string()).await.unwrap();
        (Tidal::at(reqwest::Client::new(), vault, &base, &base, &base), dir)
    }

    #[tokio::test]
    async fn an_app_that_may_do_less() {
        use std::sync::Arc;
        use std::sync::atomic::AtomicUsize;
        let asked = Arc::new(AtomicUsize::new(0));
        let count = asked.clone();
        let handler = move |r: Request| match r.path.split('?').next().unwrap() {
            "/tracks" => {
                count.fetch_add(1, Ordering::SeqCst);
                Reply::json(r#"{"errors":[{"detail":"Required scopes: r_usr"}]}"#).with_status(403)
            }
            // Only the user's own ones, without access to the rest.
            "/playlists" => Reply::json(r#"{"data":[]}"#),
            path => panic!("{path}"),
        };
        // Nobody knows what this session may do, so a refusal is no reason to give up.
        let (tidal, _dir) = linked(handler.clone()).await;
        for _ in 0..3 {
            assert!(tidal.by_codes(&["USABC1200001"]).await.unwrap().is_empty());
        }
        assert_eq!(asked.load(Ordering::SeqCst), 1, "one refusal is enough");
        // This one is known not to be allowed to search either.
        let (tidal, _dir) = linked_for(Some("playlists.read playlists.write"), handler).await;
        assert!(tidal.shelf(Shelf::Playlists, None).await.unwrap().entries.is_empty());
        for err in [tidal.by_codes(&["USABC1200001"]).await.err(), tidal.search("x").await.err()] {
            let err = err.unwrap().to_string();
            assert!(err.contains("search.read") && err.contains("dashboard"), "{err}");
        }
    }

    async fn collect(tidal: &Tidal, link: &str) -> Result<(Listing, Vec<TrackMeta>)> {
        let (mut listing, mut tracks) = (Listing::default(), Vec::new());
        tidal
            .resolve(link, &mut |found| match found {
                Found::Listing(l) => listing = l,
                Found::Tracks(t) => tracks.extend(t),
            })
            .await?;
        Ok((listing, tracks))
    }

    #[tokio::test]
    async fn a_playlist_is_read_page_by_page() {
        let (tidal, _dir) = linked(|r| {
            let path = r.path.split('?').next().unwrap().to_owned();
            if path == "/playlists/12345678-aaaa" {
                return Reply::json(r#"{"data":{"attributes":{"name":"Set","numberOfTrackItems":3}}}"#);
            }
            assert_eq!(path, "/playlists/12345678-aaaa/relationships/items");
            let second = r.path.contains("cursor%5D=page2");
            let mut included = people();
            let (data, links) = if second {
                included.push(track_resource("3", true));
                (json!([{"id": "3", "type": "tracks"}]), json!({"self": "/x"}))
            } else {
                included.extend([track_resource("1", true), track_resource("2", true)]);
                (
                    json!([{"id": "2", "type": "tracks"}, {"id": "9", "type": "videos"}, {"id": "1", "type": "tracks"}]),
                    // An address on another host must not be followed.
                    json!({"next": "https://evil.example/steal?page%5Bcursor%5D=page2"}),
                )
            };
            Reply::json(&json!({"data": data, "included": included, "links": links}).to_string())
        })
        .await;
        let (listing, tracks) = collect(&tidal, "https://tidal.com/playlist/12345678-aaaa").await.unwrap();
        assert_eq!((listing.title.as_deref(), listing.total, listing.is_list), (Some("Set"), Some(3), true));
        let titles: Vec<_> = tracks.iter().map(|t| t.title.as_str()).collect();
        assert_eq!(titles, ["Song 2", "Song 1", "Song 3"], "in playlist order, without the video");
        assert_eq!(tracks[0].artists, ["The Artist"]);
        assert_eq!((tracks[0].album.as_deref(), tracks[0].date.as_deref()), (Some("The Album"), Some("2021-03-04")));
        assert_eq!(tracks[0].isrc.as_deref(), Some("USABC1200001"));
        assert!(tracks[0].cover.is_none(), "TIDAL artwork is not used");
    }

    #[tokio::test]
    async fn falls_back_to_two_steps() {
        let (tidal, _dir) = linked(|r| {
            let path = r.path.split('?').next().unwrap().to_owned();
            match path.as_str() {
                "/albums/55" => Reply::json(
                    &json!({"data": {"id": "55", "type": "albums",
                        "attributes": {"title": "LP", "releaseDate": "1999-01-01", "numberOfTrackItems": 1},
                        "relationships": {"artists": {"data": [{"id": "a1", "type": "artists"}]}}},
                        "included": people()})
                    .to_string(),
                ),
                "/albums/55/relationships/items" if r.path.contains("tracks") => {
                    Reply::json(r#"{"errors":[{"detail":"include not supported"}]}"#).with_status(400)
                }
                // Track 6 is on the album, but TIDAL has nothing to say about it.
                "/albums/55/relationships/items" => Reply::json(
                    &json!({"data": [{"id": "6", "type": "tracks", "meta": {"trackNumber": 6}},
                            {"id": "1", "type": "tracks", "meta": {"trackNumber": 7}}],
                        "included": [track_resource("1", false)]})
                    .to_string(),
                ),
                "/tracks" => {
                    assert!(r.path.contains("filter%5Bid%5D=6&filter%5Bid%5D=1"), "{}", r.path);
                    let mut included = people();
                    included.reverse();
                    Reply::json(&json!({"data": [track_resource("1", true)], "included": included}).to_string())
                }
                _ => Reply::status(404),
            }
        })
        .await;
        let (_, tracks) = collect(&tidal, "https://tidal.com/album/55").await.unwrap();
        assert_eq!(tracks.len(), 1);
        assert_eq!((tracks[0].album.as_deref(), tracks[0].number), (Some("LP"), Some(7)));
        assert_eq!(
            (tracks[0].date.as_deref(), tracks[0].album_artist.as_deref()),
            (Some("1999-01-01"), Some("The Artist"))
        );
        assert_eq!(tracks[0].artists, ["The Artist"]);
        let missing = collect(&tidal, "https://tidal.com/album/404").await.unwrap_err();
        assert!(missing.to_string().contains("does not know"), "{missing}");
    }

    #[tokio::test]
    async fn search_and_shelves() {
        let (tidal, _dir) = linked(|r| {
            let mut included = people();
            included.push(track_resource("1", true));
            included.push(json!({"id": "p1", "type": "playlists",
                "attributes": {"name": "Mine", "numberOfTrackItems": 12, "duration": "PT1H"}}));
            if r.path.starts_with("/searchResults") {
                assert!(r.path.contains("filter%5Bquery%5D=some+thing"), "{}", r.path);
                let data = json!([{"id": "q", "type": "searchResults", "relationships": {
                    "tracks": {"data": [{"id": "1", "type": "tracks"}, {"id": "gone", "type": "tracks"}]},
                    "playlists": {"data": [{"id": "p1", "type": "playlists"}]}}}]);
                Reply::json(&json!({"data": data, "included": included}).to_string())
            } else if r.path.starts_with("/userCollectionAlbums/me/") {
                Reply::status(404)
            } else if r.path.starts_with("/userCollectionTracks/me/") {
                Reply::json(r#"{"errors":[{"detail":"missing scopes"}]}"#).with_status(403)
            } else {
                assert!(r.path.starts_with("/userCollectionPlaylists/me/"));
                Reply::json(
                    &json!({"data": [{"id": "p1", "type": "playlists"}], "included": included,
                        "links": {"meta": {"nextCursor": "more"}}})
                    .to_string(),
                )
            }
        })
        .await;
        let hits = tidal.search(" some thing ").await.unwrap();
        assert_eq!(hits.len(), 2);
        assert_eq!((hits[0].kind, hits[0].subtitle.as_deref()), ("track", Some("The Artist")));
        assert_eq!(hits[0].url, "https://tidal.com/browse/track/1");
        let page = tidal.shelf(Shelf::Playlists, None).await.unwrap();
        assert_eq!((page.entries[0].title.as_str(), page.entries[0].tracks), ("Mine", Some(12)));
        assert_eq!(page.next.as_deref(), Some("more"));
        let albums = tidal.shelf(Shelf::Albums, None).await.unwrap_err();
        assert!(albums.to_string().contains("your collection"), "not about a link: {albums}");
        let liked = collect(&tidal, "https://tidal.com/my-collection/tracks").await.unwrap_err();
        assert!(liked.to_string().contains("missing scopes") && liked.to_string().contains("dashboard"), "{liked}");
        assert!(tidal.search("  ").await.is_err());
    }

    #[tokio::test]
    async fn making_and_filling_a_playlist() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static TRIES: AtomicUsize = AtomicUsize::new(0);
        let (tidal, _dir) = linked(|r| {
            let body: Value = serde_json::from_str(&r.body).unwrap_or_default();
            let path = r.path.split('?').next().unwrap();
            match (r.method.as_str(), path) {
                ("GET", "/playlists") => {
                    assert!(r.path.contains("filter%5Bowners.id%5D=me"), "{}", r.path);
                    let about = json!({"name": "Mine", "numberOfItems": 2, "lastModifiedAt": "2026-12-01T10:00:00Z"});
                    let list = json!({"id": "p1", "type": "playlists", "attributes": about});
                    Reply::json(&json!({"data": [list]}).to_string())
                }
                ("GET", "/tracks") => {
                    let known = r.path.contains("filter%5Bisrc%5D=USABC1200001");
                    let data = if known { json!([track_resource("1", true)]) } else { json!([]) };
                    Reply::json(&json!({"data": data, "included": people()}).to_string())
                }
                ("GET", "/searchResults") => {
                    let mut included = people();
                    included.push(track_resource("2", true));
                    let result = json!({"id": "q", "type": "searchResults", "relationships": {
                        "tracks": {"data": [{"id": "2", "type": "tracks"}]}}});
                    Reply::json(&json!({"data": result, "included": included}).to_string())
                }
                ("POST", "/playlists") => {
                    assert_eq!(r.header("content-type"), Some(FORMAT));
                    assert_eq!(body["data"]["attributes"]["accessType"], "UNLISTED");
                    Reply::json(r#"{"data":{"id":"new-list","type":"playlists"}}"#).with_status(201)
                }
                ("POST", "/playlists/new-list/relationships/items") => {
                    assert_eq!(r.header("idempotency-key").map(str::len), Some(32));
                    assert_eq!(body["data"], json!([{"id": "1", "type": "tracks"}, {"id": "2", "type": "tracks"}]));
                    // The answer to the first one gets lost.
                    let first = TRIES.fetch_add(1, Ordering::SeqCst) == 0;
                    if first { Reply::status(502) } else { Reply::bytes(Vec::new()) }
                }
                (method, path) => panic!("unexpected: {method} {path}"),
            }
        })
        .await;
        let own = tidal.shelf(Shelf::Own, None).await.unwrap();
        assert_eq!((own.entries[0].title.as_str(), own.entries[0].tracks), ("Mine", Some(2)));
        assert_eq!((own.entries[0].mark.as_deref(), own.entries[0].own), (Some("2026-12-01T10:00:00Z 2"), true));
        assert_eq!(tidal.by_codes(&["USABC1200001", "not a code"]).await.unwrap()[0].0, "1");
        assert!(tidal.by_codes(&["USABC1200002"]).await.unwrap().is_empty());
        let named = TrackMeta { duration: Some(180.0), ..TrackMeta::new("The Artist", "Song 2") };
        assert_eq!(tidal.find_by_name(&named).await.unwrap().unwrap().id, "2");
        let made = tidal.create_playlist("Friday", "").await.unwrap();
        tidal.add_to_playlist(&made, &["1".into(), "2".into()]).await.unwrap();
        assert_eq!(TRIES.load(Ordering::SeqCst), 2);
    }
}
