//! Playlists on YouTube Music, through the interface of its own web page. Public ones can
//! be read by anyone; the rest is done as the user, with their sign-in.

use serde_json::{Value, json};
use url::Url;

use crate::cookies::Jar;
use crate::cover::thumbnail;
use crate::error::{Error, Result};
use crate::innertube::{ACCOUNT, Ask, Hit, InnerTube, Site, find_all, is_signed_in, song, text};
use crate::model::{Entry, Found, LibraryPage, Listing, TrackMeta};
use crate::naming::strip_video_noise;

const SERVICE: &str = "YouTube Music";
const MAX_TRACKS: usize = 10_000;
/// The songs the user gave a thumbs up.
pub const LIKED: &str = "LM";
/// "Episodes for later", which has no music in it.
const EPISODES: &str = "SE";

pub fn playlist_link(id: &str) -> String {
    format!("https://music.youtube.com/playlist?list={id}")
}

/// The playlist a link to YouTube or YouTube Music is about.
pub fn playlist_id(link: &str) -> Option<String> {
    let url = Url::parse(link).ok()?;
    let list = url.query_pairs().find(|(k, _)| k == "list").map(|(_, v)| v.into_owned());
    let id = list.or_else(|| url.path().strip_prefix("/browse/")?.strip_prefix("VL").map(str::to_owned))?;
    is_playlist_id(&id).then_some(id)
}

fn is_playlist_id(id: &str) -> bool {
    (2..=64).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

impl InnerTube {
    /// One page of the playlists in the user's library, or only those they made themselves.
    pub async fn playlists(&self, jar: &Jar, own: bool, cursor: Option<&str>) -> Result<LibraryPage> {
        // The library still has the old way of turning pages; playlists have a new one.
        let (path, body) = match cursor.and_then(|c| c.split_once(' ')) {
            Some(("new", token)) => ("browse".to_owned(), json!({ "continuation": token })),
            Some((_, token)) => {
                let query = url::form_urlencoded::Serializer::new(String::new())
                    .append_pair("ctoken", token)
                    .append_pair("continuation", token)
                    .finish();
                (format!("browse?{query}"), json!({ "browseId": "FEmusic_liked_playlists" }))
            }
            None => ("browse".to_owned(), json!({ "browseId": "FEmusic_liked_playlists" })),
        };
        let page = self.ask(Site::Music, &path, body, Some(jar), Ask::Read).await?;
        let grid = ["gridContinuation", "gridRenderer"].iter().find_map(|key| find_all(&page, key).into_iter().next());
        if grid.is_none() && cursor.is_none() && is_signed_in(&page) != Some(true) {
            // Everyone has a library, if only with "Liked music" in it.
            return Err(Error::SignedOut(ACCOUNT));
        }
        let entries = find_all(&page, "musicTwoRowItemRenderer").into_iter().filter_map(|item| playlist(item, own));
        let old = grid.and_then(|g| g["continuations"][0]["nextContinuationData"]["continuation"].as_str());
        let next = old.map(|token| format!("old {token}")).or_else(|| next_page(&page).map(|t| format!("new {t}")));
        Ok(LibraryPage { entries: entries.collect(), next: next.filter(|n| Some(n.as_str()) != cursor) })
    }

    /// What is in a playlist, reported page by page. A `jar` opens the user's private ones.
    pub async fn playlist(&self, id: &str, jar: Option<&Jar>, on_found: &mut (dyn FnMut(Found) + Send)) -> Result<()> {
        if id.starts_with("RD") {
            return Err(Error::invalid("This is a mix, which YouTube makes up as it goes. Use a playlist."));
        }
        let first = json!({ "browseId": format!("VL{id}") });
        let page = self.ask(Site::Music, "browse", first, jar, Ask::Read).await?;
        let header = find_all(&page, "musicResponsiveHeaderRenderer").into_iter().next();
        let shelf = find_all(&page, "musicPlaylistShelfRenderer").into_iter().next();
        if header.is_none() && shelf.is_none() {
            return Err(Error::Auth {
                service: SERVICE,
                message: "this playlist is private or does not exist. If it is yours, sign in under \
                          Accounts → YouTube."
                    .into(),
            });
        }
        let header = header.unwrap_or(&Value::Null);
        on_found(Found::Listing(Listing {
            title: text(&header["title"]),
            total: text(&header["secondSubtitle"]).and_then(|facts| track_count(&facts)),
            is_list: true,
            ..Listing::default()
        }));
        let nothing = Value::Null;
        let mut rows = shelf.map_or(&nothing, |s| &s["contents"]);
        let mut seen = 0;
        let mut page;
        loop {
            let tracks: Vec<_> =
                find_all(rows, "musicResponsiveListItemRenderer").into_iter().filter_map(track).collect();
            seen += tracks.len();
            let next = next_page(rows).map(str::to_owned);
            on_found(Found::Tracks(tracks));
            let Some(token) = next.filter(|_| seen < MAX_TRACKS) else { return Ok(()) };
            page = self.ask(Site::Music, "browse", json!({ "continuation": token }), jar, Ask::Read).await?;
            rows = &page["onResponseReceivedActions"];
            if find_all(rows, "musicResponsiveListItemRenderer").is_empty() {
                return Ok(());
            }
        }
    }

    /// Make a new playlist that only the user can see. Returns its id.
    pub async fn create_playlist(&self, jar: &Jar, title: &str, description: &str) -> Result<String> {
        // YouTube refuses titles with these in them.
        let title = title.replace(['<', '>'], " ");
        let body = json!({ "title": title, "description": description, "privacyStatus": "PRIVATE" });
        let made = self.ask(Site::Music, "playlist/create", body, Some(jar), Ask::Change).await?;
        made["playlistId"].as_str().filter(|id| is_playlist_id(id)).map(str::to_owned).ok_or_else(|| {
            tracing::debug!("no playlist was made: {made}");
            refused("did not make the playlist")
        })
    }

    pub async fn add_to_playlist(&self, jar: &Jar, playlist: &str, videos: &[String]) -> Result<()> {
        let actions: Vec<_> =
            videos.iter().map(|id| json!({ "action": "ACTION_ADD_VIDEO", "addedVideoId": id })).collect();
        let body = json!({ "playlistId": playlist, "actions": actions });
        let answer = self.ask(Site::Music, "browse/edit_playlist", body, Some(jar), Ask::Change).await?;
        if answer["status"].as_str().is_some_and(|s| s.contains("SUCCEEDED")) {
            Ok(())
        } else {
            Err(refused("did not take these songs, for example because one of them is in the playlist already"))
        }
    }
}

fn refused(message: &str) -> Error {
    Error::Http { service: SERVICE, status: Some(400), message: message.into() }
}

/// The 13 in "404K views • 13 tracks • 38 minutes".
fn track_count(facts: &str) -> Option<usize> {
    const TRACKS: [&str; 6] = ["song", "songs", "track", "tracks", "video", "videos"];
    let counted = facts.split(" • ").filter_map(|fact| fact.trim().split_once(' '));
    let mut numbers = counted.filter(|(_, what)| TRACKS.contains(what)).map(|(number, _)| number);
    numbers.next()?.replace([',', '.'], "").parse().ok()
}

/// The new way to turn a page: the last row says how to get the next ones.
fn next_page(rows: &Value) -> Option<&str> {
    find_all(rows, "continuationItemRenderer")
        .into_iter()
        .flat_map(|item| find_all(item, "continuationCommand"))
        .find_map(|command| command["token"].as_str())
}

/// A tile in the user's library.
fn playlist(item: &Value, own: bool) -> Option<Entry> {
    let title = &item["title"]["runs"][0];
    let id = title["navigationEndpoint"]["browseEndpoint"]["browseId"].as_str()?.strip_prefix("VL")?;
    if id == EPISODES || !is_playlist_id(id) {
        return None;
    }
    // Only their own playlists come with a way to edit them.
    let editors = find_all(&item["menu"], "playlistEditorEndpoint");
    let theirs = editors.iter().any(|editor| editor["playlistId"] == id);
    if own && !theirs {
        return None;
    }
    let facts = text(&item["subtitle"]).unwrap_or_default();
    Some(Entry {
        kind: "playlist",
        title: title["text"].as_str().map(str::trim).filter(|t| !t.is_empty())?.to_owned(),
        subtitle: facts.split(" • ").next().map(str::to_owned).filter(|s| !s.is_empty()),
        url: playlist_link(id),
        thumbnail: find_all(&item["thumbnailRenderer"], "thumbnails")
            .first()
            .and_then(|t| t.as_array()?.last()?["url"].as_str().map(thumbnail)),
        // "Sam • 23 songs"; other people's playlists have the number of views there.
        tracks: track_count(&facts).and_then(|n| u32::try_from(n).ok()),
        own: theirs,
        ..Entry::default()
    })
}

/// A row of a playlist. That can be a song from the catalogue, but also any video.
fn track(item: &Value) -> Option<TrackMeta> {
    let hit: Hit = song(item)?;
    let kind = find_all(&item["flexColumns"][0], "musicVideoType").into_iter().find_map(Value::as_str);
    let link = Some(hit.url());
    let official = hit.album.is_some()
        || kind.is_some_and(|k| k.ends_with("_ATV") || k.ends_with("_OMV") || k.ends_with("_OFFICIAL_SOURCE_MUSIC"));
    let name = if official && !hit.artists.is_empty() {
        // Videos often repeat the artist in the title: "Artist - Title".
        let title = match hit.title.split_once(" - ") {
            Some((first, rest)) if hit.artists.iter().any(|a| a.eq_ignore_ascii_case(first.trim())) => rest,
            _ => &hit.title,
        };
        TrackMeta { title: strip_video_noise(title), artists: hit.artists, ..TrackMeta::default() }
    } else {
        // Then the "artist" is whoever uploaded it, or nobody at all.
        TrackMeta::from_upload(&hit.title, hit.artists.first().map(String::as_str))
    };
    Some(TrackMeta {
        album: hit.album,
        duration: hit.duration,
        explicit: hit.explicit,
        cover: hit.thumbnail,
        link,
        ..name
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform::Platform;
    use crate::testing::{Reply, Request, serve};
    use reqwest::Client;

    async fn jar() -> Jar {
        let cookies = [("LOGIN_INFO", "x"), ("SAPISID", "abc/def"), ("__Secure-3PAPISID", "abc/def")];
        crate::testing::jar(Platform::Youtube, &cookies).await
    }

    fn link(text: &str, id: &str) -> Value {
        json!({"text": text, "navigationEndpoint": {"browseEndpoint": {"browseId": id}}})
    }

    /// Shape taken from real answers, reduced to what the parser looks at.
    fn row(id: &str, title: &str, by: &str, album: Option<&str>, kind: &str) -> Value {
        let column = |runs: Value| json!({"musicResponsiveListItemFlexColumnRenderer": {"text": {"runs": runs}}});
        let album = album.map_or(json!([]), |a| json!([link(a, "MPREb_x")]));
        json!({"musicResponsiveListItemRenderer": {
            "flexColumns": [
                column(json!([{"text": title, "navigationEndpoint": {"watchEndpoint": {"videoId": id,
                    "watchEndpointMusicSupportedConfigs": {"watchEndpointMusicConfig": {"musicVideoType": kind}}}}}])),
                column(json!([link(by, "UCxyz")])),
                column(album),
            ],
            "fixedColumns": [{"musicResponsiveListItemFixedColumnRenderer": {"text": {"runs": [{"text": "3:20"}]}}}],
            "playlistItemData": {"videoId": id, "playlistSetVideoId": "A1"},
        }})
    }

    fn more(token: &str) -> Value {
        json!({"continuationItemRenderer": {"continuationEndpoint": {"continuationCommand": {"token": token}}}})
    }

    fn sent(r: &Request) -> Value {
        serde_json::from_str(&r.body).unwrap()
    }

    #[tokio::test]
    async fn a_playlist_is_read_page_by_page() {
        let base = serve(|r| {
            let body = sent(&r);
            let mut nameless = row("aaaaaaaaaa5", "Glee Club Polka", "", None, "MUSIC_VIDEO_TYPE_OMV");
            nameless["musicResponsiveListItemRenderer"]["flexColumns"][1] =
                json!({"musicResponsiveListItemFlexColumnRenderer": {"text": {}}});
            assert!(r.header("cookie").is_none(), "nobody is signed in");
            Reply::json(&match (body["browseId"].as_str(), body["continuation"].as_str()) {
                (Some("VLPL123"), _) => json!({"contents": {"tabs": [
                    {"musicResponsiveHeaderRenderer": {"title": {"runs": [{"text": "Friday"}]},
                        "secondSubtitle": {"runs": [{"text": "404K views"}, {"text": " • "}, {"text": "1,003 songs"},
                            {"text": " • "}, {"text": "50+ hours"}]}}},
                    {"musicPlaylistShelfRenderer": {"contents": [
                        row("aaaaaaaaaa1", "Carefree", "Kevin MacLeod", Some("Mystery"), "MUSIC_VIDEO_TYPE_ATV"),
                        row("aaaaaaaaaa2", "Kevin MacLeod - Hyperfun (Official Video)", "Kevin MacLeod", None, "MUSIC_VIDEO_TYPE_OMV"),
                        row("aaaaaaaaaa3", "Someone - Rare Tune [HD]", "Uploader", None, "MUSIC_VIDEO_TYPE_UGC"),
                        nameless,
                        more("page2"),
                    ]}}]},
                    // Suggestions are not part of the playlist.
                    "other": row("aaaaaaaaaa9", "Suggested", "X", None, "MUSIC_VIDEO_TYPE_ATV")}),
                (None, Some("page2")) => json!({"onResponseReceivedActions": [{"appendContinuationItemsAction":
                    {"continuationItems": [row("aaaaaaaaaa4", "Cipher", "Kevin MacLeod", None, "MUSIC_VIDEO_TYPE_ATV")]}}]}),
                _ => json!({"contents": {"messageRenderer": {}}}),
            }
            .to_string())
        })
        .await;
        let tube = InnerTube::at(Client::new(), &base, &base);
        let (mut listing, mut tracks) = (Listing::default(), Vec::new());
        tube.playlist("PL123", None, &mut |found| match found {
            Found::Listing(l) => listing = l,
            Found::Tracks(t) => tracks.extend(t),
        })
        .await
        .unwrap();
        assert_eq!((listing.title.as_deref(), listing.total), (Some("Friday"), Some(1003)));
        let names: Vec<_> = tracks.iter().map(|t| (t.artist().unwrap_or_default(), t.title.as_str())).collect();
        assert_eq!(
            names,
            [
                ("Kevin MacLeod".to_owned(), "Carefree"),
                ("Kevin MacLeod".to_owned(), "Hyperfun"),
                ("Someone".to_owned(), "Rare Tune"),
                // Nobody says who made it, but it is there.
                (String::new(), "Glee Club Polka"),
                ("Kevin MacLeod".to_owned(), "Cipher")
            ]
        );
        assert_eq!((tracks[0].duration, tracks[0].album.as_deref()), (Some(200.0), Some("Mystery")));
        assert_eq!(tracks[0].link.as_deref(), Some("https://music.youtube.com/watch?v=aaaaaaaaaa1"));
        let gone = tube.playlist("PLgone", None, &mut |_| {}).await.unwrap_err();
        assert!(gone.to_string().contains("private or does not exist"), "{gone}");
        assert!(tube.playlist("RDAMVMabc", None, &mut |_| {}).await.is_err());
    }

    #[test]
    fn views_are_not_tracks() {
        for (facts, tracks) in [
            ("404K views • 13 tracks • 38 minutes", Some(13)),
            ("58 songs • 3 hours, 12 minutes", Some(58)),
            ("Me • 1 song", Some(1)),
            ("1.003 videos", Some(1003)),
            ("Someone • 1.2M views", None),
            ("404 views", None),
            ("7 songs for summer • 12 songs", Some(12)),
            ("Auto playlist", None),
            ("", None),
        ] {
            assert_eq!(track_count(facts), tracks, "{facts}");
        }
    }

    fn tile(id: &str, title: &str, facts: &str, own: bool) -> Value {
        let editor = if own {
            json!([{"menuNavigationItemRenderer": {"navigationEndpoint":
            {"playlistEditorEndpoint": {"playlistId": id}}}}])
        } else {
            json!([])
        };
        json!({"musicTwoRowItemRenderer": {
            "title": {"runs": [{"text": title, "navigationEndpoint": {"browseEndpoint": {"browseId": format!("VL{id}")}}}]},
            "subtitle": {"runs": facts.split_inclusive(" • ").map(|f| json!({"text": f})).collect::<Vec<_>>()},
            "menu": {"menuRenderer": {"items": editor}},
        }})
    }

    #[tokio::test]
    async fn the_library() {
        let jar = jar().await;
        let base = serve(|r| {
            assert!(r.header("cookie").unwrap().contains("SAPISID=abc/def"));
            assert!(r.header("authorization").unwrap().starts_with("SAPISIDHASH "));
            let next = json!([{"nextContinuationData": {"continuation": "tok+en="}}]);
            Reply::json(&if r.path.contains("ctoken=tok%2Ben%3D&continuation=tok%2Ben%3D&prettyPrint") {
                json!({"continuationContents": {"gridContinuation": {"items": [tile("PL3", "Last", "Me • 1 song", true)]}}})
            } else {
                assert_eq!(sent(&r)["browseId"], "FEmusic_liked_playlists");
                json!({"contents": {"gridRenderer": {"continuations": next, "items": [
                    {"musicTwoRowItemRenderer": {"title": {"runs": [{"text": "New playlist",
                        "navigationEndpoint": {"createPlaylistEndpoint": {}}}]}}},
                    tile("LM", "Liked Music", "Auto playlist", false),
                    tile("SE", "Episodes for Later", "Auto playlist", false),
                    tile("PL1", "Mine", "Me • 1,234 songs", true),
                    tile("PL2", "Theirs", "Someone • 1.2M views", false),
                ]}}})
            }
            .to_string())
        })
        .await;
        let tube = InnerTube::at(Client::new(), &base, &base);
        let page = tube.playlists(&jar, false, None).await.unwrap();
        let found: Vec<_> = page.entries.iter().map(|e| (e.title.as_str(), e.tracks)).collect();
        assert_eq!(found, [("Liked Music", None), ("Mine", Some(1234)), ("Theirs", None)]);
        assert_eq!(page.entries[1].url, "https://music.youtube.com/playlist?list=PL1");
        let rest = tube.playlists(&jar, true, page.next.as_deref()).await.unwrap();
        assert_eq!((rest.entries[0].title.as_str(), rest.next), ("Last", None));
        let own = tube.playlists(&jar, true, None).await.unwrap();
        assert_eq!(own.entries.iter().map(|e| e.title.as_str()).collect::<Vec<_>>(), ["Mine"]);

        let base =
            serve(|_| Reply::json(r#"{"contents":{"messageRenderer":{"text":"Looking for what you’ve liked?"}}}"#))
                .await;
        let err = InnerTube::at(Client::new(), &base, &base).playlists(&jar, false, None).await.unwrap_err();
        assert!(matches!(err, Error::SignedOut("YouTube")), "{err}");
    }

    #[tokio::test]
    async fn making_and_filling_a_playlist() {
        let jar = jar().await;
        let base = serve(|r| {
            let body = sent(&r);
            if r.path.starts_with("/youtubei/v1/playlist/create") {
                assert_eq!((&body["title"], &body["privacyStatus"]), (&json!("A   B"), &json!("PRIVATE")));
                return Reply::json(r#"{"playlistId":"PLnew"}"#);
            }
            assert!(r.path.starts_with("/youtubei/v1/browse/edit_playlist"), "{}", r.path);
            assert_eq!(body["playlistId"], "PLnew");
            let double = body["actions"].as_array().unwrap().iter().any(|a| a["addedVideoId"] == "double");
            Reply::json(if double { r#"{"status":"STATUS_FAILED"}"# } else { r#"{"status":"STATUS_SUCCEEDED"}"# })
        })
        .await;
        let tube = InnerTube::at(Client::new(), &base, &base);
        let id = tube.create_playlist(&jar, "A > B", "").await.unwrap();
        tube.add_to_playlist(&jar, &id, &["aaaaaaaaaa1".into()]).await.unwrap();
        assert!(tube.add_to_playlist(&jar, &id, &["double".into()]).await.is_err());
    }
}
