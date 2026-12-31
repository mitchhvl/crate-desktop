//! The copier against services that only exist for these tests. They keep their playlists
//! in memory and speak the language of the real ones.

use std::sync::MutexGuard;

use serde_json::{Value, json};
use url::Url;

use super::round::TargetKind;
use super::*;
use crate::core::Services;
use crate::deezer::Deezer;
use crate::logs::LogBuffer;
use crate::paths::AppPaths;
use crate::platform::Platform;
use crate::spotify::Spotify;
use crate::testing::{Reply, Request, serve};
use crate::tidal::Tidal;
use crate::tools::{Tools, Toolset};
use crate::vault::in_memory;

const CODE: &str = "USABC120000";
const FRIDAY: &str = "https://open.spotify.com/playlist/friday0000000000000000";

#[derive(Default)]
struct Shop {
    songs: Vec<Song>,
    /// Name and tracks.
    lists: BTreeMap<String, (String, Vec<String>)>,
    /// Lists that someone else made, and ones that apps do not get to see.
    strangers: Vec<String>,
    locked: Vec<String>,
    /// Which lists were read, and how often someone looked for a song.
    reads: Vec<String>,
    searches: usize,
    /// How many tracks arrived with every request.
    batches: Vec<usize>,
    /// Will not have this one …
    refuses: Option<String>,
    /// … and says yes to this one, but leaves it out.
    loses: Option<String>,
    /// Answers this many questions about songs, and then wants to be left alone.
    patience: Option<usize>,
    /// What else happens when something is added.
    on_add: Option<Box<dyn Fn() + Send>>,
}

struct Song {
    id: String,
    artist: String,
    title: String,
    seconds: u32,
    code: String,
}

impl Shop {
    fn song(&self, id: &str) -> &Song {
        self.songs.iter().find(|s| s.id == id).unwrap_or_else(|| panic!("no song {id}"))
    }

    fn sell(&mut self, id: &str, name: &str, seconds: u32, code: u32) -> &mut Self {
        let (artist, title) = name.split_once(" - ").unwrap();
        let code = if code == 0 { String::new() } else { format!("{CODE}{code}") };
        self.songs.push(Song { id: id.into(), artist: artist.into(), title: title.into(), seconds, code });
        self
    }

    fn list(&mut self, id: &str, title: &str, tracks: &[&str]) {
        self.lists.insert(id.into(), (title.into(), tracks.iter().map(|t| (*t).to_owned()).collect()));
    }

    /// A new and empty one.
    fn make(&mut self, title: &str, id: impl Fn(usize) -> String) -> String {
        let id = (0..).map(id).find(|id| !self.lists.contains_key(id)).unwrap();
        self.list(&id, title, &[]);
        id
    }

    fn tracks(&self, id: &str) -> Vec<&str> {
        self.lists[id].1.iter().map(String::as_str).collect()
    }

    /// Something that is different as soon as the list is.
    fn version(&self, id: &str) -> String {
        format!("v {}", self.tracks(id).join(" "))
    }

    /// Everything about a list that is asked for its songs.
    fn read(&mut self, id: &str) -> Vec<&Song> {
        self.reads.push(id.to_owned());
        self.tracks(id).into_iter().map(|track| self.song(track)).collect()
    }

    fn forget_questions(&mut self) {
        (self.reads, self.searches) = (Vec::new(), 0);
    }

    fn is_fed_up(&mut self) -> bool {
        self.searches += 1;
        match &mut self.patience {
            Some(0) => true,
            Some(left) => {
                *left -= 1;
                false
            }
            None => false,
        }
    }

    fn add(&mut self, list: &str, tracks: Vec<String>) -> Reply {
        if tracks.iter().any(|t| Some(t) == self.refuses.as_ref()) {
            return Reply::json(r#"{"error":{"message":"Invalid track"}}"#).with_status(400);
        }
        self.batches.push(tracks.len());
        if let Some(happen) = &self.on_add {
            happen();
        }
        let kept = tracks.into_iter().filter(|t| Some(t) != self.loses.as_ref());
        self.lists.get_mut(list).unwrap().1.extend(kept);
        Reply::json("{}").with_status(201)
    }
}

/// Spotify's way of putting it.
fn spotify(shop: &mut Shop, r: &Request, path: &[&str], ask: &dyn Fn(&str) -> Vec<String>) -> Reply {
    let track = |song: &Song| {
        json!({"type": "track", "id": song.id, "name": song.title, "duration_ms": song.seconds * 1000,
            "artists": [{"name": song.artist}], "external_ids": {"isrc": song.code}})
    };
    let body: Value = serde_json::from_str(&r.body).unwrap_or_default();
    match (r.method.as_str(), path) {
        ("GET", ["me"]) => Reply::json(r#"{"id":"me"}"#),
        ("GET", ["me", "tracks"]) => Reply::json(r#"{"total":0,"items":[]}"#),
        ("GET", ["me", "playlists"]) => {
            let owner = |id: &String| if shop.strangers.contains(id) { "someone" } else { "me" };
            let list = |(id, (name, tracks)): (&String, &(String, Vec<String>))| {
                json!({"id": id, "name": name, "owner": {"id": owner(id)}, "items": {"total": tracks.len()},
                    "snapshot_id": shop.version(id)})
            };
            Reply::json(&json!({ "items": shop.lists.iter().map(list).collect::<Vec<_>>() }).to_string())
        }
        ("GET", ["playlists", id, ..]) if !shop.lists.contains_key(*id) => Reply::status(404),
        ("GET", ["playlists", id, ..]) if shop.locked.iter().any(|locked| locked == id) => Reply::status(404),
        ("GET", ["playlists", id]) => Reply::json(&json!({ "name": shop.lists[*id].0 }).to_string()),
        ("GET", ["playlists", id, "items"]) => {
            let (start, all) = (ask("offset")[0].parse::<usize>().unwrap(), shop.read(id));
            let page: Vec<_> = all.iter().skip(start).take(50).map(|song| json!({ "item": track(song) })).collect();
            let next = (start + 50 < all.len()).then_some("more");
            Reply::json(&json!({ "total": all.len(), "next": next, "items": page }).to_string())
        }
        ("GET", ["search"]) => {
            if shop.is_fed_up() {
                return Reply::status(429).header("retry-after", "3600");
            }
            let query = ask("q").remove(0);
            let wanted = |s: &&Song| query.strip_prefix("isrc:").is_none_or(|code| code == s.code);
            let found: Vec<_> = shop.songs.iter().filter(wanted).map(track).collect();
            Reply::json(&json!({ "tracks": { "items": found } }).to_string())
        }
        ("POST", ["me", "playlists"]) => {
            assert_eq!(body["public"], false);
            let id = shop.make(body["name"].as_str().unwrap(), |n| format!("made{n:016}"));
            Reply::json(&json!({ "id": id }).to_string()).with_status(201)
        }
        ("POST", ["playlists", id, "items"]) => {
            let uris = body["uris"].as_array().unwrap().iter();
            shop.add(id, uris.map(|u| u.as_str().unwrap().replace("spotify:track:", "")).collect())
        }
        other => panic!("Spotify does not know {other:?}"),
    }
}

/// TIDAL's.
fn tidal(shop: &mut Shop, r: &Request, path: &[&str], ask: &dyn Fn(&str) -> Vec<String>) -> Reply {
    let artist = |song: &Song| json!({"id": song.artist, "type": "artists", "attributes": {"name": song.artist}});
    let track = |song: &Song| {
        json!({"id": song.id, "type": "tracks",
            "attributes": {"title": song.title, "isrc": song.code, "duration": format!("PT{}S", song.seconds)},
            "relationships": {"artists": {"data": [{"id": song.artist, "type": "artists"}]}}})
    };
    let list = |shop: &Shop, id: &str| {
        let (name, tracks) = &shop.lists[id];
        let about = json!({"name": name, "numberOfItems": tracks.len(), "numberOfTrackItems": tracks.len(),
            "lastModifiedAt": shop.version(id)});
        json!({"id": id, "type": "playlists", "attributes": about})
    };
    let body: Value = serde_json::from_str(&r.body).unwrap_or_default();
    match (r.method.as_str(), path) {
        ("GET", ["userCollectionPlaylists" | "userCollectionTracks", ..]) => Reply::json(r#"{"data":[]}"#),
        ("GET", ["playlists"]) => {
            assert_eq!(ask("filter[owners.id]"), ["me"]);
            let lists: Vec<_> = shop.lists.keys().map(|id| list(shop, id)).collect();
            Reply::json(&json!({ "data": lists }).to_string())
        }
        ("GET", ["playlists", id, ..]) if !shop.lists.contains_key(*id) => Reply::status(404),
        ("GET", ["playlists", id]) => Reply::json(&json!({ "data": list(shop, id) }).to_string()),
        ("GET", ["playlists", id, "relationships", "items"]) => {
            let songs = shop.read(id);
            let data: Vec<_> = songs.iter().map(|s| json!({"id": s.id, "type": "tracks"})).collect();
            let extra: Vec<_> = songs.iter().flat_map(|s| [track(s), artist(s)]).collect();
            Reply::json(&json!({ "data": data, "included": extra }).to_string())
        }
        ("GET", ["tracks"]) => {
            let codes = ask("filter[isrc]");
            assert!(codes.len() <= 20);
            let found: Vec<_> = shop.songs.iter().filter(|s| codes.contains(&s.code)).collect();
            let data: Vec<_> = found.iter().map(|s| track(s)).collect();
            let extra: Vec<_> = found.iter().map(|s| artist(s)).collect();
            Reply::json(&json!({ "data": data, "included": extra }).to_string())
        }
        ("GET", ["searchResults"]) => {
            if shop.is_fed_up() {
                return Reply::status(429).header("retry-after", "3600");
            }
            let data: Vec<_> = shop.songs.iter().map(|s| json!({"id": s.id, "type": "tracks"})).collect();
            let extra: Vec<_> = shop.songs.iter().flat_map(|s| [track(s), artist(s)]).collect();
            let result = json!({"id": "q", "type": "searchResults", "relationships": {"tracks": {"data": data}}});
            Reply::json(&json!({ "data": result, "included": extra }).to_string())
        }
        ("POST", ["playlists"]) => {
            let id = |n| if n == 0 { "made-list".to_owned() } else { format!("made-list-{n}") };
            let id = shop.make(body["data"]["attributes"]["name"].as_str().unwrap(), id);
            Reply::json(&json!({"data": {"id": id, "type": "playlists"}}).to_string()).with_status(201)
        }
        ("POST", ["playlists", id, "relationships", "items"]) => {
            let items = body["data"].as_array().unwrap().iter();
            shop.add(id, items.map(|i| i["id"].as_str().unwrap().to_owned()).collect())
        }
        other => panic!("TIDAL does not know {other:?}"),
    }
}

/// Deezer's: an open one for songs, and the one of its web page for the user's own lists.
fn deezer(shop: &mut Shop, r: &Request, path: &[&str], ask: &dyn Fn(&str) -> Vec<String>) -> Reply {
    let track = |s: &Song| json!({"id": s.id, "title": s.title, "isrc": s.code, "duration": s.seconds, "artist": {"name": s.artist}});
    match path {
        ["track", code] => {
            let code = code.strip_prefix("isrc:").unwrap();
            let found = shop.songs.iter().find(|s| s.code == code).map(track);
            let nothing = || json!({"error": {"type": "DataException", "message": "no data", "code": 800}});
            return Reply::json(&found.unwrap_or_else(nothing).to_string());
        }
        ["search", "track"] => {
            shop.searches += 1;
            return Reply::json(&json!({ "data": shop.songs.iter().map(track).collect::<Vec<_>>() }).to_string());
        }
        _ => {}
    }
    let body: Value = serde_json::from_str(&r.body).unwrap_or_default();
    let list = body["playlist_id"].as_str().unwrap_or_default();
    let results = match ask("method")[0].as_str() {
        "deezer.getUserData" => json!({"USER": {"USER_ID": 42, "LOVEDTRACKS_ID": "77"}, "checkForm": "csrf"}),
        "deezer.pageProfile" => {
            let list = |(id, (name, tracks)): (&String, &(String, Vec<String>))| {
                json!({"PLAYLIST_ID": id, "TITLE": name, "NB_SONG": tracks.len(), "PARENT_USER_ID": "42",
                    "DATE_MOD": shop.version(id)})
            };
            json!({"TAB": {"playlists": {"data": shop.lists.iter().map(list).collect::<Vec<_>>()}}})
        }
        "deezer.pagePlaylist" => json!({"DATA": {"TITLE": shop.lists[list].0, "NB_SONG": shop.tracks(list).len()}}),
        "playlist.getSongs" => {
            let song = |s: &&Song| {
                json!({"SNG_ID": s.id, "SNG_TITLE": s.title, "ISRC": s.code, "ARTISTS": [{"ART_NAME": s.artist}],
                    "DURATION": s.seconds.to_string()})
            };
            let songs: Vec<_> = shop.read(list).iter().map(song).collect();
            json!({"total": songs.len(), "data": songs})
        }
        "playlist.create" => json!(shop.make(body["title"].as_str().unwrap(), |n| (900 + n).to_string())),
        "playlist.addSongs" => {
            let songs = body["songs"].as_array().unwrap().iter();
            shop.add(list, songs.map(|song| song[0].as_str().unwrap().to_owned()).collect());
            json!(true)
        }
        other => panic!("Deezer does not know {other}"),
    };
    Reply::json(&json!({ "error": [], "results": results }).to_string())
}

struct World {
    copier: Arc<Copier>,
    /// Spotify, TIDAL and Deezer.
    shops: Arc<Mutex<[Shop; 3]>>,
    /// Is thrown away when the test is over. Only a test for Mac and Linux looks inside.
    #[cfg_attr(not(unix), allow(dead_code))]
    dir: tempfile::TempDir,
}

impl World {
    /// The user is signed in to Spotify and TIDAL.
    async fn new(fill: impl FnOnce(&mut Shop, &mut Shop)) -> Self {
        let shops = Arc::new(Mutex::new(<[Shop; 3]>::default()));
        {
            let mut shops = shops.lock().unwrap();
            let [ours, theirs, _] = &mut *shops;
            fill(ours, theirs);
        }
        let known = shops.clone();
        let base = serve(move |r| {
            let url = Url::parse(&format!("http://x{}", r.path)).unwrap();
            let path: Vec<_> = url.path_segments().unwrap().collect();
            let ask = |key: &str| {
                url.query_pairs().filter(|(k, _)| k == key).map(|(_, v)| v.into_owned()).collect::<Vec<_>>()
            };
            let mut shops = known.lock().unwrap();
            let [ours, theirs, others] = &mut *shops;
            match path[0] {
                "spotify" => spotify(ours, &r, &path[1..], &ask),
                "deezer" => deezer(others, &r, &path[1..], &ask),
                // What Spotify shows to everyone.
                "embed" => Reply::status(404),
                _ => tidal(theirs, &r, &path[1..], &ask),
            }
        })
        .await;
        let dir = tempfile::tempdir().unwrap();
        let (http, vault) = (reqwest::Client::new(), in_memory(dir.path()));
        let session = json!({"client_id": "c", "access": "token", "refresh": null, "expires_at": i64::MAX}).to_string();
        for name in ["spotify-account", "tidal"] {
            vault.put(name, session.clone()).await.unwrap();
        }
        let services = Services {
            spotify: Spotify::at(http.clone(), vault.clone(), &base, &format!("{base}/spotify"), &base),
            tidal: Tidal::at(http.clone(), vault.clone(), &base, &base, &format!("{base}/tidal")),
            deezer: Deezer::at(http.clone(), &format!("{base}/deezer"), &format!("{base}/deezer")),
            ..Services::new(&http, &vault)
        };
        let paths = AppPaths::at(&dir.path().join("app")).unwrap();
        let tools = Tools::fixed(dir.path().to_owned(), Toolset { ytdlp: None, ffmpeg: None, js: None });
        let (core, _) = Core::assemble(paths, LogBuffer::default(), vault, http, tools, services);
        Self { copier: Copier::with_pause(core, Duration::from_millis(50)), shops, dir }
    }

    /// And to Deezer.
    async fn join_deezer(&self) {
        let cookie = ".deezer.com\tTRUE\t/\tTRUE\t4000000000\tarl\tright\n";
        self.copier.core.cookies.add(Some(Platform::Deezer), "", cookie).await.unwrap();
    }

    /// Spotify, TIDAL and Deezer as they are now.
    fn shops(&self) -> MutexGuard<'_, [Shop; 3]> {
        self.shops.lock().unwrap()
    }

    /// Wait until all playlists have been looked at.
    async fn round(&self) -> RoundView {
        for _ in 0..1000 {
            let view = self.copier.round().unwrap();
            if !view.running {
                return view;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("this takes too long");
    }

    /// Bring everything up to date, and count the questions that takes.
    async fn sync_all(&self) -> RoundView {
        self.shops().iter_mut().for_each(Shop::forget_questions);
        self.copier.sync_all().unwrap();
        self.round().await
    }

    /// The copy of a playlist with this name.
    fn copy(&self, title: &str) -> CopyView {
        let named = |copy: &CopyView| copy.from.title.as_deref() == Some(title);
        self.copier.list().into_iter().find(named).unwrap_or_else(|| panic!("no {title}"))
    }

    async fn start(&self, from: &str, to: Service, playlist: Option<&str>, both_ways: bool) -> CopyId {
        let order = Order { from: from.into(), to, playlist: playlist.map(str::to_owned), both_ways };
        self.copier.start(&order).await.unwrap()
    }

    /// Wait until it stands still.
    async fn rest(&self, id: CopyId) -> CopyView {
        for _ in 0..1000 {
            let view = self.copier.list().into_iter().find(|c| c.id == id).unwrap();
            if !view.status.is_running() {
                return view;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("this takes too long");
    }

    fn states(&self, id: CopyId) -> Vec<RowState> {
        self.copier.watch(id).unwrap().iter().map(|r| r.state).collect()
    }
}

fn sp(n: u32) -> String {
    format!("song{n:018}")
}

/// Five songs on Spotify, of which TIDAL knows three and has something like a fourth.
fn friday(ours: &mut Shop, theirs: &mut Shop) {
    ours.sell(&sp(1), "Kevin MacLeod - Carefree", 205, 1)
        .sell(&sp(2), "Kevin MacLeod - Cipher", 230, 2)
        .sell(&sp(3), "Kevin MacLeod - Hyperfun", 230, 0)
        .sell(&sp(4), "Nobody - Not Anywhere Else", 200, 4);
    let ids = [sp(1), sp(2), sp(3), sp(4), sp(1)];
    ours.list("friday0000000000000000", "Friday", &ids.each_ref().map(String::as_str));
    theirs
        .sell("101", "Kevin MacLeod - Carefree", 205, 1)
        .sell("102", "Kevin MacLeod - Cipher", 231, 0)
        // Half a minute longer is another version, probably.
        .sell("103", "Kevin MacLeod - Hyperfun", 262, 0)
        .sell("104", "Someone Else - Other Song", 200, 0);
}

#[tokio::test]
async fn a_playlist_is_copied_and_kept_up_to_date() {
    use RowState::*;
    let world = World::new(friday).await;
    let id = world.start(FRIDAY, Service::Tidal, None, false).await;
    let view = world.rest(id).await;
    assert_eq!((view.status, view.error.as_deref()), (CopyStatus::Review, None));
    assert_eq!(world.states(id), [Found, Found, Doubtful, Missing]);
    assert_eq!(view.from.title.as_deref(), Some("Friday"));
    assert_eq!(view.note.as_deref(), Some("Tracks that are in there twice are copied once (1)."));
    // Nothing has happened yet, and nothing is remembered.
    assert!(world.shops()[1].lists.is_empty() && world.copier.pairs().0.is_empty());
    assert!(world.copier.confirm(id, &[]).is_err());

    world.copier.confirm(id, &[0, 1, 2]).unwrap();
    let view = world.rest(id).await;
    assert_eq!((view.status, view.error), (CopyStatus::Completed, None));
    assert_eq!(world.states(id), [Added, Added, Added, Missing]);
    assert_eq!(view.to.unwrap().url, "https://tidal.com/playlist/made-list");
    {
        let shops = world.shops();
        assert_eq!(shops[1].lists["made-list"].0, "Friday");
        assert_eq!((shops[1].tracks("made-list"), &shops[1].batches), (vec!["101", "102", "103"], &vec![3]));
    }

    // One comes along, and one is taken out at the other end.
    {
        let mut shops = world.shops();
        shops[0].sell(&sp(5), "Someone Else - Other Song", 200, 0);
        shops[0].lists.get_mut("friday0000000000000000").unwrap().1.insert(0, sp(5));
        shops[1].lists.get_mut("made-list").unwrap().1.retain(|t| t != "101");
    }
    let (pairs, _) = world.copier.pairs();
    assert_eq!((pairs.len(), pairs[0].tracks), (1, 3));
    assert_eq!(world.sync_all().await.total, 1);
    let id = world.copier.list().last().unwrap().id;
    let view = world.rest(id).await;
    assert_eq!((view.status, view.error), (CopyStatus::Completed, None));
    assert_eq!(world.states(id), [Added, Skipped, Present, Present, Missing]);
    assert_eq!(world.shops()[1].tracks("made-list"), ["102", "103", "104"]);
    // The first card made way for this one.
    assert_eq!(world.copier.list().len(), 1);

    // It can still be put back by hand.
    world.copier.confirm(id, &[1]).unwrap();
    assert_eq!(world.rest(id).await.status, CopyStatus::Completed);
    assert_eq!(world.shops()[1].tracks("made-list"), ["102", "103", "104", "101"]);
}

#[tokio::test]
async fn both_ways() {
    use RowState::*;
    let world = World::new(|ours, theirs| {
        friday(ours, theirs);
        ours.sell(&sp(8), "Someone Else - Other Song", 200, 0);
        theirs.list("their-list", "Vrijdag", &["104", "101"]);
    })
    .await;
    let to = Some("https://tidal.com/browse/playlist/their-list");
    let id = world.start(FRIDAY, Service::Tidal, to, true).await;
    let view = world.rest(id).await;
    assert_eq!(world.states(id), [Present, Found, Doubtful, Missing, Found, Present]);
    assert_eq!((view.counts[&Found], view.back[&Found]), (1, 1));
    // The doubtful one is not wanted.
    world.copier.confirm(id, &[1, 4]).unwrap();
    let view = world.rest(id).await;
    assert_eq!((view.status, view.error), (CopyStatus::Completed, None));
    {
        let shops = world.shops();
        assert_eq!(shops[1].tracks("their-list"), ["104", "101", "102"]);
        assert_eq!(shops[0].tracks("friday0000000000000000").last().unwrap(), &sp(8));
    }
    // From here on there is nothing to do, and no questions either.
    let pair = world.copier.pairs().0[0].id;
    let id = world.copier.sync(pair).unwrap();
    let view = world.rest(id).await;
    assert_eq!(view.status, CopyStatus::Completed);
    assert!(!view.counts.contains_key(&Added) && !view.back.contains_key(&Added), "{view:?}");
    assert_eq!(world.states(id)[2], Skipped);
    let shops = world.shops();
    assert_eq!((shops[0].batches.len(), shops[1].batches.len()), (1, 1));
}

/// A list that takes three requests to fill.
fn long_list(ours: &mut Shop, theirs: &mut Shop) {
    let ids: Vec<_> = (1..=120).map(sp).collect();
    for n in 1..=120 {
        ours.sell(&sp(n), &format!("Artist - Tune{n}"), 200, 0);
        theirs.sell(&n.to_string(), &format!("Artist - Tune{n}"), 200, 0);
    }
    ours.list("friday0000000000000000", "Friday", &ids.iter().map(String::as_str).collect::<Vec<_>>());
}

#[tokio::test]
async fn stopping_halfway_keeps_the_books_right() {
    use RowState::*;
    let world = World::new(long_list).await;
    let id = world.start(FRIDAY, Service::Tidal, None, false).await;
    world.rest(id).await;
    let copier = world.copier.clone();
    world.shops()[1].on_add = Some(Box::new(move || copier.cancel(id).unwrap()));
    world.copier.confirm(id, &(0..120).collect::<Vec<_>>()).unwrap();
    let view = world.rest(id).await;
    assert_eq!((view.status, view.counts[&Added], view.counts[&Found]), (CopyStatus::Cancelled, 50, 70));
    assert_eq!((world.shops()[1].tracks("made-list").len(), world.copier.pairs().0[0].tracks), (50, 50));
    world.shops()[1].on_add = None;
    // Starting over picks up where it was.
    world.copier.retry(id).unwrap();
    let view = world.rest(id).await;
    assert_eq!((view.status, view.counts[&Present], view.counts[&Found]), (CopyStatus::Review, 50, 70));
    world.copier.confirm(id, &(0..120).collect::<Vec<_>>()).unwrap();
    assert_eq!(world.rest(id).await.counts[&Added], 70);
    let expected: Vec<_> = (1..=120).map(|n| n.to_string()).collect();
    assert_eq!(world.shops()[1].tracks("made-list"), expected);
}

#[tokio::test]
async fn one_bad_track_does_not_spoil_the_rest() {
    use RowState::*;
    let world = World::new(|ours, theirs| {
        long_list(ours, theirs);
        (theirs.refuses, theirs.loses) = (Some("60".into()), Some("7".into()));
    })
    .await;
    let id = world.start(FRIDAY, Service::Tidal, None, false).await;
    assert_eq!(world.rest(id).await.counts[&Found], 120);
    world.copier.confirm(id, &(0..120).collect::<Vec<_>>()).unwrap();
    let view = world.rest(id).await;
    assert_eq!((view.status, view.counts[&Added], view.counts[&Failed]), (CopyStatus::Completed, 118, 2));
    let rows = world.copier.watch(id).unwrap();
    assert!(rows[59].error.as_ref().unwrap().contains("Invalid track"), "{:?}", rows[59]);
    assert!(rows[6].error.as_ref().unwrap().contains("did not keep"), "{:?}", rows[6]);
    let shops = world.shops();
    let there = shops[1].tracks("made-list");
    let expected: Vec<_> = (1..=120).filter(|n| ![7, 60].contains(n)).map(|n| n.to_string()).collect();
    assert_eq!(there, expected, "in the order of the original");
}

#[tokio::test]
async fn what_was_found_survives_an_outage() {
    use RowState::*;
    let world = World::new(|ours, theirs| {
        friday(ours, theirs);
        theirs.patience = Some(0);
    })
    .await;
    let id = world.start(FRIDAY, Service::Tidal, None, false).await;
    let view = world.rest(id).await;
    // Looking for a code still worked.
    assert_eq!(world.states(id), [Found, Failed, Failed, Failed]);
    assert_eq!(view.status, CopyStatus::Review);
    assert!(view.error.unwrap().contains("too many requests"));
    world.shops()[1].patience = None;
    world.copier.retry(id).unwrap();
    let view = world.rest(id).await;
    assert_eq!((view.status, view.error), (CopyStatus::Review, None));
    assert_eq!(world.states(id), [Found, Found, Doubtful, Missing]);
}

#[tokio::test]
async fn a_long_break_before_confirming() {
    use RowState::*;
    let world = World::new(|ours, theirs| {
        friday(ours, theirs);
        theirs.list("their-list", "Vrijdag", &["104"]);
    })
    .await;
    let id = world.start(FRIDAY, Service::Tidal, Some("https://tidal.com/playlist/their-list"), false).await;
    world.rest(id).await;
    // In the meantime the user added one of them with their phone.
    world.shops()[1].lists.get_mut("their-list").unwrap().1.push("101".into());
    world.copier.lock().copies.get_mut(&id).unwrap().lists[1].read_at = None;
    world.copier.confirm(id, &[0, 1]).unwrap();
    world.rest(id).await;
    assert_eq!(world.states(id), [Present, Added, Skipped, Missing]);
    assert_eq!(world.shops()[1].tracks("their-list"), ["104", "101", "102"]);
    // And then they want the one they were not sure about as well.
    world.copier.confirm(id, &[2]).unwrap();
    assert_eq!(world.rest(id).await.status, CopyStatus::Completed);
    assert_eq!(world.states(id), [Present, Added, Added, Missing]);
    assert_eq!(world.shops()[1].tracks("their-list").len(), 4);
    assert_eq!(world.copier.lock().copies[&id].lists[1].total, 4);
}

#[tokio::test]
async fn stopping_and_starting_over() {
    let world = World::new(friday).await;
    // Hold the turn, so that it has to wait.
    let turn = world.copier.turns[&Service::Tidal].acquire().await.unwrap();
    let id = world.start(FRIDAY, Service::Tidal, None, false).await;
    assert_eq!(world.copier.active(), 1);
    assert!(world.copier.retry(id).is_err() && world.copier.confirm(id, &[0]).is_err());
    world.copier.cancel(id).unwrap();
    assert_eq!(world.rest(id).await.status, CopyStatus::Cancelled);
    drop(turn);
    world.copier.retry(id).unwrap();
    assert_eq!(world.rest(id).await.status, CopyStatus::Review);

    // Stopping while it adds: what was sent counts, and the list is remembered.
    let writer = world.copier.writers[&Service::Tidal].acquire().await.unwrap();
    world.copier.confirm(id, &[0]).unwrap();
    assert!(world.copier.remove(id).is_err());
    world.copier.cancel(id).unwrap();
    assert_eq!(world.rest(id).await.status, CopyStatus::Cancelled);
    drop(writer);
    assert!(world.shops()[1].lists.is_empty());

    let changes = world.copier.take_changes().unwrap();
    assert_eq!(changes.copies.len(), 1);
    world.copier.remove(id).unwrap();
    assert_eq!(world.copier.take_changes().unwrap().removed, [id]);
    assert!(world.copier.take_changes().is_none());
}

#[tokio::test]
async fn orders_that_make_no_sense() {
    let world = World::new(friday).await;
    let order = |from: &str, to, playlist: Option<&str>, both_ways| Order {
        from: from.into(),
        to,
        playlist: playlist.map(str::to_owned),
        both_ways,
    };
    let refused = async |order: Order| world.copier.start(&order).await.unwrap_err().to_string();
    let same = refused(order(FRIDAY, Service::Spotify, Some(FRIDAY), false)).await;
    assert!(same.contains("twice"), "{same}");
    let album = refused(order(FRIDAY, Service::Tidal, Some("https://tidal.com/album/1"), false)).await;
    assert!(album.contains("only add tracks to a playlist"), "{album}");
    let liked = refused(order("https://tidal.com/my-collection/tracks", Service::Spotify, None, true)).await;
    assert!(liked.contains("something else on TIDAL"), "{liked}");
    let stranger = refused(order(FRIDAY, Service::Deezer, None, false)).await;
    assert!(stranger.contains("sign in first, under Accounts → Deezer"), "{stranger}");
    let theirs = "https://soundcloud.com/me/sets/x";
    let own = refused(order(FRIDAY, Service::Soundcloud, Some(theirs), false)).await;
    assert!(own.contains("that it made itself"), "{own}");
    let one = refused(order("https://tidal.com/track/1", Service::Spotify, None, false)).await;
    assert!(one.contains("one track"), "{one}");
    assert!(world.copier.list().is_empty());
}

// ---- All playlists at once -------------------------------------------------------------

const HOUSE: &str = "house0000000000000000";

/// Three playlists of the user, one that they follow, and one at TIDAL with a familiar name.
fn several(ours: &mut Shop, theirs: &mut Shop) {
    friday(ours, theirs);
    ours.sell(&sp(8), "Someone Else - Other Song", 200, 0);
    ours.list(HOUSE, "House  Classics", &[&sp(1), &sp(2)]);
    ours.list("later0000000000000000", "Later", &[]);
    ours.list("weekly000000000000000", "Discover Weekly", &[&sp(4)]);
    ours.strangers.push("weekly000000000000000".into());
    theirs.list("their-house", "house classics", &["102"]);
}

fn everything(to: &[Service], both_ways: bool, left_out: &[&str]) -> Everything {
    Everything {
        from: Service::Spotify,
        to: to.iter().copied().collect(),
        both_ways,
        left_out: left_out.iter().map(|url| (*url).to_owned()).collect(),
        new_ones: true,
    }
}

#[tokio::test]
async fn all_playlists_are_copied_and_then_only_what_changed() {
    let world = World::new(several).await;
    let order = everything(&[Service::Tidal], false, &[]);
    let forecast = world.copier.forecast(&order).await.unwrap();
    let seen: Vec<_> =
        forecast.iter().map(|f| (f.place.title.as_deref().unwrap(), f.tracks, f.targets[0].kind)).collect();
    let expected = [
        ("Friday", Some(5), TargetKind::New),
        ("House  Classics", Some(2), TargetKind::SameName),
        ("Later", Some(0), TargetKind::New),
    ];
    assert_eq!(seen, expected, "and not the one of someone else");
    assert_eq!(forecast[1].targets[0].title.as_deref(), Some("house classics"));

    world.copier.sync_everything(&order).unwrap();
    assert!(world.copier.sync_all().is_err() && world.copier.close_round().is_err(), "it is not done yet");
    assert_eq!(world.copier.active(), 1);
    let round = world.round().await;
    assert_eq!((round.total, round.done, round.unchanged), (2, 2, 0));
    assert_eq!((round.added, round.made, round.problems.len()), (3, 1, 0));
    {
        let shops = world.shops();
        assert_eq!(
            (shops[1].tracks("made-list"), shops[1].tracks("their-house")),
            (vec!["101", "102"], vec!["102", "101"])
        );
        // Both playlists have the same songs in them, but one question was enough.
        assert_eq!(shops[1].searches, 2 + 1, "one search each for the ones without a code, and one more for a version");
    }
    let friday = world.copy("Friday");
    assert_eq!((friday.status, friday.round), (CopyStatus::Review, true));
    assert_eq!(world.copy("House  Classics").status, CopyStatus::Completed);

    // Nothing has changed, so Spotify does not have to be read again. There still is a question
    // for the user, so Crate has another look at that one.
    let round = world.sync_all().await;
    assert_eq!((round.total, round.unchanged, round.added), (1, 1, 0));
    {
        let shops = world.shops();
        assert_eq!((shops[0].reads.len(), &shops[1].reads, shops[1].searches), (0, &vec!["made-list".to_owned()], 0));
    }
    let id = world.copy("Friday").id;
    assert_eq!(world.states(id), [RowState::Present, RowState::Present, RowState::Doubtful, RowState::Missing]);
    world.copier.confirm(id, &[]).unwrap();
    assert_eq!(world.rest(id).await.status, CopyStatus::Completed);
    let round = world.sync_all().await;
    assert_eq!((round.total, round.unchanged), (0, 2));
    assert!(world.shops().iter().all(|shop| shop.reads.is_empty()));
    assert!(world.copier.list().is_empty(), "nobody has to look at this");

    // One gets a song, and there is a new one.
    {
        let mut shops = world.shops();
        shops[0].lists.get_mut(HOUSE).unwrap().1.push(sp(8));
        shops[0].list("newone000000000000000", "New", &[&sp(2), &sp(3)]);
    }
    let round = world.sync_all().await;
    assert_eq!((round.total, round.unchanged, round.added, round.made), (2, 1, 2, 1));
    let shops = world.shops();
    assert_eq!(shops[0].reads, [HOUSE, "newone000000000000000"]);
    assert_eq!(shops[1].tracks("their-house"), ["102", "101", "104"]);
    // The user said before that the other one is not the same song.
    assert_eq!(shops[1].tracks("made-list-1"), ["102"]);
    drop(shops);
    assert_eq!(world.copy("New").status, CopyStatus::Completed);
    world.copier.close_round().unwrap();
    assert!(world.copier.round().is_none() && world.copier.list().is_empty());
}

#[tokio::test]
async fn questions_that_are_left_after_a_round() {
    let world = World::new(several).await;
    world.copier.sync_everything(&everything(&[Service::Tidal], false, &[])).unwrap();
    assert!(!world.round().await.stopped);
    // They can wait until the next time.
    world.copier.close_round().unwrap();
    assert!(world.copier.list().is_empty());
    assert_eq!(world.sync_all().await.total, 1);
    // What the user chooses counts as well.
    let friday = world.copy("Friday");
    world.copier.confirm(friday.id, &[2]).unwrap();
    let friday = world.rest(friday.id).await;
    assert_eq!((friday.status, friday.counts[&RowState::Added]), (CopyStatus::Completed, 1));
    assert_eq!(world.copier.round().unwrap().added, 1);
    assert_eq!(world.shops()[1].tracks("made-list").len(), 3);
}

#[tokio::test]
async fn everything_in_both_directions() {
    let world = World::new(|ours, theirs| {
        several(ours, theirs);
        theirs.list("only-there", "Elders", &["104"]);
        theirs.list("stays-there", "Blijft hier", &["104"]);
    })
    .await;
    let order = everything(&[Service::Tidal], true, &["https://tidal.com/playlist/stays-there", FRIDAY]);
    let forecast = world.copier.forecast(&order).await.unwrap();
    let back: Vec<_> = forecast.iter().filter(|f| f.targets[0].service == Service::Spotify).collect();
    assert_eq!(back.iter().map(|f| f.place.title.as_deref().unwrap()).collect::<Vec<_>>(), ["Elders", "Blijft hier"]);

    world.copier.sync_everything(&order).unwrap();
    let round = world.round().await;
    assert_eq!((round.total, round.added, round.made, round.problems.len()), (2, 2, 1, 0));
    {
        let shops = world.shops();
        assert_eq!(shops[1].tracks("their-house"), ["102", "101"]);
        assert_eq!(shops[0].lists["made0000000000000000"], ("Elders".to_owned(), vec![sp(8)]));
        assert_eq!((shops[0].lists.len(), shops[1].lists.len()), (5, 3));
    }
    let (pairs, plans) = world.copier.pairs();
    let ways: Vec<_> = pairs.iter().map(|p| (p.from.service, p.to.service, p.both_ways)).collect();
    assert_eq!(ways, [(Service::Spotify, Service::Tidal, true); 2]);
    assert_eq!(plans.len(), 1);

    // From now on it works from both sides, and what was left out stays out.
    assert_eq!(world.sync_all().await.unchanged, 0, "both were added to, so there is a last look");
    assert_eq!(world.sync_all().await.unchanged, 2);
    world.shops()[1].lists.get_mut("only-there").unwrap().1.push("101".into());
    let round = world.sync_all().await;
    assert_eq!((round.total, round.added), (1, 1));
    assert_eq!(world.shops()[0].tracks("made0000000000000000"), [sp(8), sp(1)]);

    // Two playlists the user does not want to keep the same are not joined again.
    let elders = pairs.iter().find(|p| p.to.url.ends_with("only-there")).unwrap().id;
    world.copier.remove_pair(elders).unwrap();
    let round = world.sync_all().await;
    assert_eq!((round.total, round.unchanged, world.shops()[0].lists.len()), (0, 1, 5));
    world.copier.remove_route((Service::Tidal, Service::Spotify)).unwrap();
    assert!(world.copier.memory.is_empty());
}

#[tokio::test]
async fn a_service_that_wants_to_be_left_alone() {
    let world = World::new(|ours, theirs| {
        several(ours, theirs);
        // The order is the one of Spotify, and this one needs no search.
        ours.list("zebra0000000000000000", "Zebra", &[&sp(1)]);
        theirs.patience = Some(0);
    })
    .await;
    world.copier.sync_everything(&everything(&[Service::Tidal], false, &[])).unwrap();
    let round = world.round().await;
    assert_eq!((round.total, round.done, round.problems.len()), (3, 1, 1));
    assert!(round.problems[0].contains("too many requests"), "{:?}", round.problems);
    assert!(round.problems[0].ends_with("2 playlists are left for the next time."), "{:?}", round.problems);
    // The next time picks up where it was.
    world.shops()[1].patience = None;
    let round = world.sync_all().await;
    assert_eq!((round.total, round.done, round.problems.len()), (3, 3, 0));
    let shops = world.shops();
    let titles: Vec<_> = shops[1].lists.values().map(|(title, tracks)| (title.as_str(), tracks.len())).collect();
    assert_eq!(titles, [("Friday", 2), ("Zebra", 1), ("house classics", 2)]);
}

#[tokio::test]
async fn one_lost_playlist_does_not_stop_the_others() {
    let world = World::new(|ours, theirs| {
        friday(ours, theirs);
        for n in 0..8 {
            ours.list(&format!("many{n:016}"), &format!("Many {n}"), &[&sp(1)]);
        }
    })
    .await;
    world.copier.sync_everything(&everything(&[Service::Tidal], false, &[FRIDAY])).unwrap();
    assert_eq!(world.round().await.made, 8);
    {
        // The user threw most of them away, and all of them have changed.
        let mut shops = world.shops();
        shops[1].lists.retain(|_, (title, _)| title == "Many 7");
        for n in 0..8 {
            shops[0].lists.get_mut(&format!("many{n:016}")).unwrap().1.push(sp(2));
        }
    }
    let round = world.sync_all().await;
    assert_eq!((round.total, round.done, round.added, round.problems.len()), (8, 8, 1, 0));
    assert_eq!(world.copier.list().iter().filter(|c| c.error.is_some()).count(), 7);
}

#[tokio::test]
async fn what_one_service_has_gets_to_all_others() {
    let world = World::new(|ours, theirs| {
        friday(ours, theirs);
        ours.sell(&sp(8), "Someone Else - Other Song", 200, 0);
        ours.list(HOUSE, "House", &[&sp(1)]);
        theirs.list("their-house", "House", &["104"]);
        theirs.list("only-there", "Elders", &["101"]);
    })
    .await;
    world.shops()[2]
        .sell("301", "Kevin MacLeod - Carefree", 205, 1)
        .sell("302", "Kevin MacLeod - Cipher", 230, 2)
        .sell("304", "Someone Else - Other Song", 200, 0);
    let order = everything(&[Service::Tidal, Service::Deezer], true, &[FRIDAY]);
    let err = world.copier.forecast(&order).await.unwrap_err();
    assert!(err.to_string().contains("sign in first, under Accounts → Deezer"), "{err}");
    world.join_deezer().await;
    let forecast = world.copier.forecast(&order).await.unwrap();
    let house = forecast.iter().find(|f| f.place.title.as_deref() == Some("House")).unwrap();
    assert_eq!(house.targets.iter().map(|t| t.kind).collect::<Vec<_>>(), [TargetKind::SameName, TargetKind::New]);

    world.copier.sync_everything(&order).unwrap();
    let round = world.round().await;
    assert_eq!(round.problems, [""; 0]);
    {
        let shops = world.shops();
        let sorted = |shop: &Shop| {
            let lists = shop.lists.values().filter(|(title, _)| title != "Friday");
            let mut out: Vec<_> = lists
                .map(|(title, tracks)| {
                    let mut tracks: Vec<_> = tracks.iter().map(|t| shop.song(t).title.clone()).collect();
                    tracks.sort();
                    (title.clone(), tracks)
                })
                .collect();
            out.sort();
            out
        };
        let there = [("Elders", vec!["Carefree"]), ("House", vec!["Carefree", "Other Song"])];
        let there = there.map(|(title, tracks)| (title.to_owned(), tracks.into_iter().map(str::to_owned).collect()));
        for shop in shops.iter() {
            assert_eq!(sorted(shop), there);
        }
    }
    // A last look at what was added to, and then there is nothing left to do.
    world.sync_all().await;
    let round = world.sync_all().await;
    assert_eq!((round.total, round.unchanged), (0, 4));
    assert!(world.shops().iter().all(|shop| shop.reads.is_empty() && shop.searches == 0));
}

#[tokio::test]
async fn stopping_a_round() {
    let world = World::new(several).await;
    let copier = world.copier.clone();
    world.shops()[1].on_add = Some(Box::new(move || copier.cancel_round()));
    world.copier.sync_everything(&everything(&[Service::Tidal], false, &[])).unwrap();
    let round = world.round().await;
    assert_eq!((round.total, round.done, round.problems.len()), (2, 1, 0));
    assert_eq!(world.copy("Friday").status, CopyStatus::Review, "what was on its way is finished");
    assert!(world.copier.round().unwrap().stopped);
    world.shops()[1].on_add = None;
    let round = world.sync_all().await;
    assert_eq!((round.total, round.done), (2, 2));
    assert_eq!(world.shops()[1].lists.len(), 2, "it goes on with the one it made before");
}

#[tokio::test]
async fn new_playlists_come_along_if_the_user_wants_that() {
    let world = World::new(several).await;
    let route = (Service::Spotify, Service::Tidal);
    world.start("https://open.spotify.com/playlist/house0000000000000000", Service::Tidal, None, false).await;
    let id = world.copier.list()[0].id;
    world.rest(id).await;
    world.copier.confirm(id, &[0, 1]).unwrap();
    world.rest(id).await;
    // Only new ones: Friday was there already and stays where it is.
    world.copier.follow(route, true).await.unwrap();
    world.shops()[0].list("newone000000000000000", "New", &[&sp(2)]);
    // After copying by hand, there is a first look at the other one as well.
    let round = world.sync_all().await;
    assert_eq!((round.total, round.unchanged, round.made), (2, 0, 1), "{round:?}");
    world.copier.follow(route, false).await.unwrap();
    world.shops()[0].list("newtwo000000000000000", "Newer", &[&sp(2)]);
    let round = world.sync_all().await;
    assert_eq!((round.total, round.unchanged), (0, 2));
}

// ---- Searching in one's own playlists --------------------------------------------------

impl World {
    /// Have a look at what the user has at a service, until everything has been read.
    async fn look_around(&self, service: Service) -> Progress {
        self.copier.collection.look_again(service);
        self.look(service, true).await
    }

    async fn look(&self, service: Service, inside: bool) -> Progress {
        self.shops().iter_mut().for_each(Shop::forget_questions);
        let collection = &self.copier.collection;
        collection.refresh(&self.copier.core, service, inside);
        for _ in 0..1000 {
            let progress = collection.search(service, "x").await.progress;
            if progress.reading.is_none() {
                return progress;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("this takes too long");
    }
}

/// The names of the playlists that were found, and of the tracks with the playlists they are in.
async fn search(collection: &Collection, service: Service, query: &str) -> (Vec<String>, Vec<(String, String)>) {
    let hits = collection.search(service, query).await;
    let tracks = hits.tracks.into_iter().map(|track| (track.title, track.within.unwrap()));
    (hits.playlists.into_iter().map(|list| list.title).collect(), tracks.collect())
}

#[tokio::test]
async fn searching_in_the_users_own_playlists() {
    let world = World::new(|ours, theirs| {
        several(ours, theirs);
        // Spotify keeps the ones it makes itself from apps. There can be many of those.
        for n in 0..8 {
            let id = format!("daily{n:016}");
            ours.list(&id, &format!("Daily Mix {n}"), &[&sp(4)]);
            ours.locked.push(id);
        }
    })
    .await;
    let collection = &world.copier.collection;
    let pair = |title: &str, within: &str| (title.to_owned(), within.to_owned());
    assert_eq!(search(collection, Service::Spotify, "carefree").await, (vec![], vec![]), "nothing is known yet");
    // What they are called is known sooner than what is in them.
    assert_eq!(world.look(Service::Spotify, false).await, Progress::default());
    assert!(world.shops()[0].reads.is_empty());
    let (lists, tracks) = search(collection, Service::Spotify, "friday").await;
    assert_eq!((lists.len(), tracks.len()), (1, 0));
    assert_eq!(world.look(Service::Spotify, true).await, Progress::default());
    assert!(!world.shops()[0].reads.is_empty());
    let news = collection.take_news();
    assert_eq!(news, [(Service::Spotify, Progress::default())]);

    let (lists, tracks) = search(collection, Service::Spotify, "MacLeod care").await;
    assert_eq!((lists.len(), tracks), (0, vec![pair("Carefree", "Friday, House  Classics")]));
    let (lists, tracks) = search(collection, Service::Spotify, "class").await;
    assert_eq!((lists, tracks.len()), (vec!["House  Classics".to_owned()], 0));
    assert_eq!(search(collection, Service::Spotify, "daily mix 3").await.0, ["Daily Mix 3"]);
    // Where a word starts like this comes first.
    let (_, tracks) = search(collection, Service::Spotify, "ere").await;
    assert_eq!(tracks, [pair("Not Anywhere Else", "Friday, Discover Weekly")]);
    let (_, tracks) = search(collection, Service::Spotify, "c").await;
    assert_eq!(tracks.iter().map(|t| t.0.as_str()).collect::<Vec<_>>(), ["Carefree", "Cipher", "Hyperfun"]);
    assert_eq!(search(collection, Service::Spotify, " - ").await, (vec![], vec![]));

    // The next time, only what has changed is read.
    world.shops()[0].lists.get_mut(HOUSE).unwrap().1.push(sp(8));
    world.look_around(Service::Spotify).await;
    assert_eq!(world.shops()[0].reads, [HOUSE]);
    let found = vec![pair("Other Song", "House  Classics")];
    assert_eq!(search(collection, Service::Spotify, "other song").await.1, found);

    // It is still there after a restart, for this user only, until they sign out.
    let dir = world.copier.core.paths.collection();
    for _ in 0..100 {
        let reborn = Collection::at(dir.clone());
        if search(&reborn, Service::Spotify, "other song").await.1 == found {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let reborn = Collection::at(dir.clone());
    assert_eq!(search(&reborn, Service::Spotify, "other song").await.1, found);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(dir.join("spotify.json")).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }
    collection.forget(Service::Spotify);
    assert_eq!(search(collection, Service::Spotify, "other song").await, (vec![], vec![]));
    assert!(!dir.join("spotify.json").exists());
}

#[tokio::test]
async fn searching_without_an_account() {
    let world = World::new(friday).await;
    let progress = world.look_around(Service::Deezer).await;
    assert!(progress.error.unwrap().contains("sign in first, under Accounts → Deezer"));
    world.join_deezer().await;
    world.shops()[2].sell("301", "Kevin MacLeod - Carefree", 205, 1).list("5", "Mine", &["301"]);
    assert_eq!(world.look_around(Service::Deezer).await, Progress::default());
    let hits = world.copier.collection.search(Service::Deezer, "carefree").await;
    assert_eq!((hits.tracks[0].url.as_str(), hits.more), ("https://www.deezer.com/track/301", 0));
}

/// SoundCloud says which tracks are in a list, but not what they are called.
#[cfg(unix)]
#[tokio::test]
async fn a_soundcloud_playlist_is_looked_up_in_parts() {
    use std::os::unix::fs::PermissionsExt;

    use crate::tools::{Tool, ToolKind};
    const YTDLP: &str = r#"#!/bin/sh
case " $* " in *" --flat-playlist "*)
  for n in $(seq 1 30); do
    echo "CRATE_ITEM {\"id\":\"$n\",\"url\":\"https://soundcloud.com/x/$n\",\"playlist_title\":\"Mix\"}"
  done; exit 0;;
esac
echo run >> "$LOG"
while [ "$1" != "--" ]; do shift; done; shift
for page; do
  n=${page##*/}
  [ $n = 13 ] && continue
  echo "CRATE_INFO {\"id\":\"$n\",\"title\":\"Kevin MacLeod - Tune $n\",\"uploader\":\"Label\",\"duration\":200,\"webpage_url\":\"$page\"}"
done
"#;
    let world = World::new(friday).await;
    let (path, log) = (world.dir.path().join("yt-dlp"), world.dir.path().join("log"));
    std::fs::write(&path, YTDLP.replace("$LOG", log.to_str().unwrap())).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    let tool = Tool { kind: ToolKind::Ytdlp, program: "x".into(), path, version: "2099.01.01".into(), managed: false };
    let set = Toolset { ytdlp: Some(tool), ffmpeg: None, js: None };
    let (http, vault) = (reqwest::Client::new(), in_memory(world.dir.path()));
    let services = Services::new(&http, &vault);
    let paths = AppPaths::at(&world.dir.path().join("other")).unwrap();
    let tools = Tools::fixed(world.dir.path().to_owned(), set);
    let (core, _) = Core::assemble(paths, LogBuffer::default(), vault, http, tools, services);
    let place = Place::parse("https://soundcloud.com/x/sets/mix").unwrap();
    let found = place.read(&core, &CancellationToken::new(), |_| ()).await.unwrap();
    assert_eq!((found.about.title.as_deref(), found.tracks.len()), (Some("Mix"), 29));
    assert!(found.about.note.unwrap().starts_with("1 tracks"));
    let first = &found.tracks[0];
    assert_eq!(
        (first.id.as_deref(), first.meta.artist().as_deref(), first.meta.title.as_str()),
        (Some("1"), Some("Kevin MacLeod"), "Tune 1")
    );
    assert_eq!(found.tracks[12].id.as_deref(), Some("14"), "in the order of the list");
    assert_eq!(std::fs::read_to_string(log).unwrap().lines().count(), 4);
}
