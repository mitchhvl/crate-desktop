//! The services whose playlists Crate can read and add to, behind one door.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;
use url::Url;

use crate::cookies::Jar;
use crate::core::Core;
use crate::error::{Error, Result};
use crate::matcher::{self, Candidate, Finder};
use crate::model::{Entry, Found, LibraryPage, Listing, Shelf, TrackMeta};
use crate::platform::{Link, Platform, Shape, is_video_id};
use crate::source::AudioSource;
use crate::ytdlp::{Item, YtDlp};
use crate::{deezer, soundcloud, spotify, tidal, ytmusic};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Service {
    Spotify,
    Tidal,
    Deezer,
    YoutubeMusic,
    Soundcloud,
}

/// A list of tracks at one of them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Place {
    pub service: Service,
    /// The same list has the same address here, however its link was written.
    pub url: String,
    pub title: Option<String>,
    /// What the service calls it, if tracks can be added to it.
    pub id: Option<String>,
}

/// One of the playlists of the user.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Listed {
    pub place: Place,
    /// Did they make it themselves, or do they only follow it?
    pub own: bool,
    pub tracks: Option<u32>,
    pub thumbnail: Option<String>,
    /// This is different as soon as the playlist is, at services that have such a thing.
    pub mark: Option<String>,
}

impl Listed {
    fn of(entry: Entry) -> Option<Self> {
        let place = Place { title: Some(entry.title), ..Place::parse(&entry.url).ok()? };
        Some(Self { place, own: entry.own, tracks: entry.tracks, thumbnail: entry.thumbnail, mark: entry.mark })
    }

    pub fn title(&self) -> &str {
        self.place.title.as_deref().unwrap_or("Playlist")
    }
}

/// A track in such a list.
#[derive(Debug, Clone, PartialEq)]
pub struct Track {
    /// What the service calls it. The user's own files do not have a name there.
    pub id: Option<String>,
    pub meta: TrackMeta,
}

#[derive(Debug, Default)]
pub struct Contents {
    pub about: Listing,
    pub tracks: Vec<Track>,
}

impl Contents {
    /// For a list that is to be added to: Crate would add what it does not get to see.
    pub fn complete(self, service: Service) -> Result<Self> {
        if self.about.partial {
            return Err(Error::invalid(format!(
                "{} did not show all of the playlist, so Crate cannot tell what is missing in it.",
                service.name()
            )));
        }
        Ok(self)
    }
}

/// What a track would be at another service.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Offer {
    pub id: String,
    pub title: String,
    pub artist: Option<String>,
    pub duration: Option<f64>,
    pub url: Option<String>,
    pub score: f64,
}

impl Service {
    pub const ALL: [Self; 5] = [Self::Spotify, Self::Tidal, Self::Deezer, Self::YoutubeMusic, Self::Soundcloud];

    pub fn of(platform: Platform) -> Option<Self> {
        let site = if platform == Platform::Youtube { Platform::YoutubeMusic } else { platform };
        Self::ALL.into_iter().find(|service| service.platform() == site)
    }

    pub fn platform(self) -> Platform {
        match self {
            Self::Spotify => Platform::Spotify,
            Self::Tidal => Platform::Tidal,
            Self::Deezer => Platform::Deezer,
            Self::YoutubeMusic => Platform::YoutubeMusic,
            Self::Soundcloud => Platform::Soundcloud,
        }
    }

    pub fn name(self) -> &'static str {
        self.platform().name()
    }

    /// For use in names of files.
    pub fn key(self) -> &'static str {
        match self {
            Self::Spotify => "spotify",
            Self::Tidal => "tidal",
            Self::Deezer => "deezer",
            Self::YoutubeMusic => "youtube_music",
            Self::Soundcloud => "soundcloud",
        }
    }

    /// How many tracks can be added in one go.
    pub fn batch(self) -> usize {
        match self {
            Self::Spotify | Self::Deezer => 100,
            Self::Tidal | Self::YoutubeMusic => 50,
            Self::Soundcloud => soundcloud::MOST_TRACKS,
        }
    }

    /// How many tracks fit in a playlist, as far as they say so.
    pub fn room(self) -> usize {
        if self == Self::Soundcloud { soundcloud::MOST_TRACKS } else { usize::MAX }
    }

    /// How many tracks to look for at the same time.
    pub fn workers(self) -> usize {
        // YouTube's search has a pace of its own, and more would only be waiting for it.
        if self == Self::YoutubeMusic { 2 } else { 4 }
    }

    /// Does it say when a playlist has changed, without having to read all of it?
    pub fn tells_changes(self) -> bool {
        matches!(self, Self::Spotify | Self::Tidal | Self::Deezer)
    }

    /// How many playlists to read at the same time. For SoundCloud, one keeps enough programs
    /// at work.
    pub fn readers(self) -> usize {
        if self == Self::Soundcloud { 1 } else { 3 }
    }

    /// The page of a track.
    pub fn track_page(self, id: &str) -> Option<String> {
        Some(match self {
            Self::Spotify => format!("https://open.spotify.com/track/{id}"),
            Self::Tidal => format!("https://tidal.com/track/{id}"),
            Self::Deezer => format!("https://www.deezer.com/track/{id}"),
            Self::YoutubeMusic => format!("https://music.youtube.com/watch?v={id}"),
            // There it is a name, not a number.
            Self::Soundcloud => return None,
        })
    }

    /// The other way around.
    fn track_id(self, page: &str) -> Option<String> {
        match self {
            Self::Spotify => match spotify::parse_link(page) {
                Ok((spotify::Kind::Track, id)) => Some(id),
                _ => None,
            },
            Self::Tidal => match tidal::parse_link(page) {
                Ok(tidal::Kind::Track(id)) => Some(id),
                _ => None,
            },
            Self::Deezer => match deezer::parse_link(page) {
                Ok(deezer::Kind::Track(id)) => Some(id),
                _ => None,
            },
            Self::YoutubeMusic => page.rsplit_once("v=").map(|(_, id)| id.to_owned()).filter(|id| is_video_id(id)),
            Self::Soundcloud => None,
        }
    }

    /// The user's own playlist with this id.
    fn playlist(self, id: &str, title: Option<String>) -> Place {
        let url = match self {
            Self::Spotify => format!("https://open.spotify.com/playlist/{id}"),
            Self::Tidal => format!("https://tidal.com/playlist/{id}"),
            Self::Deezer => format!("https://www.deezer.com/playlist/{id}"),
            Self::YoutubeMusic => ytmusic::playlist_link(id),
            // Its address has nothing to do with its number.
            Self::Soundcloud => String::new(),
        };
        Place { service: self, url, title, id: Some(id.to_owned()) }
    }

    async fn jar(self, core: &Core) -> Result<Jar> {
        let site = if self == Self::YoutubeMusic { Platform::Youtube } else { self.platform() };
        core.jar(site).await?.ok_or_else(|| {
            if core.cookies.is_signed_out(site) {
                return Error::SignedOut(site.name());
            }
            Error::Auth { service: self.name(), message: format!("sign in first, under Accounts → {}.", site.name()) }
        })
    }

    pub fn is_signed_in(self, core: &Core) -> bool {
        match self {
            Self::Spotify => core.spotify.account.is_linked(),
            Self::Tidal => core.tidal.account.is_linked(),
            Self::YoutubeMusic => core.cookies.is_signed_in(Platform::Youtube),
            Self::Deezer | Self::Soundcloud => core.cookies.is_signed_in(self.platform()),
        }
    }

    /// Make sure that Crate may change playlists here, before any work is done for it.
    pub async fn may_change(self, core: &Core) -> Result<()> {
        const PURPOSE: &str = "change your playlists";
        match self {
            Self::Spotify => core.spotify.account.require(spotify::WRITE_SCOPE, PURPOSE).await,
            Self::Tidal => core.tidal.account.require(tidal::WRITE_SCOPE, PURPOSE).await,
            _ => self.jar(core).await.map(drop),
        }
    }

    /// One page of what the user has here.
    pub async fn shelf(self, core: &Core, shelf: Shelf, cursor: Option<&str>) -> Result<LibraryPage> {
        let page = match self {
            Self::Spotify => core.spotify.shelf(shelf, cursor).await,
            Self::Tidal => core.tidal.shelf(shelf, cursor).await,
            Self::Deezer => core.deezer.shelf(&self.jar(core).await?, shelf, cursor).await,
            Self::YoutubeMusic if shelf != Shelf::Albums => {
                core.tube.playlists(&self.jar(core).await?, shelf == Shelf::Own, cursor).await
            }
            Self::Soundcloud if shelf == Shelf::Playlists => soundcloud_playlists(core).await,
            _ => Err(Error::NotFound("This library")),
        };
        core.heard(self.platform(), page)
    }

    /// All playlists the user has here.
    pub async fn playlists(self, core: &Core) -> Result<Vec<Listed>> {
        /// There is an end to it, also if a service keeps sending us on.
        const MOST_PAGES: usize = 60;
        let liked = |url: &str| Listed {
            place: Place { service: self, url: url.into(), title: Some("Liked songs".into()), id: None },
            own: false,
            tracks: None,
            thumbnail: None,
            mark: None,
        };
        let mut shelves = vec![Shelf::Playlists];
        let mut out: Vec<Listed> = Vec::new();
        match self {
            Self::Spotify => out.push(liked("https://open.spotify.com/collection/tracks")),
            // What the user made and what they saved are two things there.
            Self::Tidal if core.tidal.account.allows("collection.read").await? => {
                out.push(liked("https://tidal.com/my-collection/tracks"));
                shelves.insert(0, Shelf::Own);
            }
            Self::Tidal => shelves = vec![Shelf::Own],
            _ => {}
        }
        for shelf in shelves {
            let mut cursor: Option<String> = None;
            for _ in 0..MOST_PAGES {
                let page = self.shelf(core, shelf, cursor.as_deref()).await?;
                for listed in page.entries.into_iter().filter_map(Listed::of) {
                    if !out.iter().any(|known| known.place.is(&listed.place)) {
                        out.push(listed);
                    }
                }
                cursor = page.next;
                if cursor.is_none() {
                    break;
                }
            }
        }
        Ok(out)
    }

    /// The same track at this service, or what comes closest.
    pub async fn find(self, core: &Core, want: &TrackMeta, cancel: &CancellationToken) -> Result<Option<Offer>> {
        let found = match self {
            Self::Spotify => core.spotify.find(want).await?,
            Self::Tidal => find_on_tidal(core, want).await?,
            Self::Deezer => core.deezer.find(want).await?,
            Self::YoutubeMusic => {
                return search(Finder { tube: &core.tube, soundcloud: None }, AudioSource::Auto, want).await;
            }
            Self::Soundcloud => {
                let ytdlp = YtDlp::new(core.tools.ready().await, core.paths.ytdlp_cache());
                let finder = Finder { tube: &core.tube, soundcloud: Some((&ytdlp, cancel)) };
                return search(finder, AudioSource::Soundcloud, want).await;
            }
        };
        Ok(found.filter(|c| c.score >= matcher::ACCEPT).map(|c| self.offer(c)))
    }

    pub fn offer(self, found: Candidate) -> Offer {
        let Candidate { id, meta, score } = found;
        Offer {
            artist: meta.artist(),
            url: meta.link.or_else(|| self.track_page(&id)),
            title: meta.title,
            duration: meta.duration,
            id,
            score,
        }
    }

    /// Make a new playlist that nobody else sees. SoundCloud wants to have the tracks right
    /// away, so this also says how many of them are in it already.
    pub async fn create(self, core: &Core, title: &str, about: &str, tracks: &[String]) -> Result<(Place, usize)> {
        let made = match self {
            Self::Spotify => core.spotify.create_playlist(title, about).await,
            Self::Tidal => core.tidal.create_playlist(title, about).await,
            Self::Deezer => core.deezer.create_playlist(&self.jar(core).await?, title, about).await,
            Self::YoutubeMusic => core.tube.create_playlist(&self.jar(core).await?, title, about).await,
            Self::Soundcloud => {
                let made = core.soundcloud.create_playlist(&self.jar(core).await?, title, about, tracks).await;
                let made = core.heard(self.platform(), made)?;
                let place = Place { service: self, url: made.url, title: Some(title.into()), id: Some(made.id) };
                return Ok((place, tracks.len()));
            }
        };
        Ok((self.playlist(&core.heard(self.platform(), made)?, Some(title.into())), 0))
    }
}

/// Not every TIDAL app may search. The code of a recording does as well, and Deezer knows
/// that for most tracks.
async fn find_on_tidal(core: &Core, want: &TrackMeta) -> Result<Option<Candidate>> {
    if core.tidal.can_search().await? {
        return core.tidal.find_by_name(want).await;
    }
    let Some(code) = core.deezer.about(want).await?.and_then(|known| known.isrc) else { return Ok(None) };
    if want.isrc.as_ref() == Some(&code) {
        // TIDAL was asked for that one already.
        return Ok(None);
    }
    Ok(matcher::best(want, core.tidal.by_codes(&[&code]).await?, true).filter(|c| c.score >= matcher::CERTAIN))
}

async fn search(finder: Finder<'_>, source: AudioSource, want: &TrackMeta) -> Result<Option<Offer>> {
    match matcher::find(finder, source, want).await {
        Ok(hit) => Ok(Some(Offer {
            id: hit.id,
            title: hit.title,
            artist: Some(hit.artist).filter(|a| !a.is_empty()),
            duration: hit.duration,
            url: Some(hit.url),
            score: hit.score,
        })),
        Err(Error::NoMatch(_)) => Ok(None),
        Err(err) => Err(err),
    }
}

impl Place {
    /// Take a link to a list of tracks.
    pub fn parse(link: &str) -> Result<Self> {
        let one = || Error::invalid("That is a link to one track. Use the link of a playlist.");
        let link = Link::parse(link)?;
        // Albums and favourites can be copied, but not added to.
        let only = |service, url: &str| Self { service, url: url.to_owned(), title: None, id: None };
        Ok(match link.platform {
            Platform::Spotify => match spotify::parse_link(&link.url)? {
                (spotify::Kind::Track, _) => return Err(one()),
                (spotify::Kind::Playlist, id) => Service::Spotify.playlist(&id, None),
                (spotify::Kind::Liked, _) => only(Service::Spotify, "https://open.spotify.com/collection/tracks"),
                _ => only(Service::Spotify, &link.url),
            },
            Platform::Tidal => match tidal::parse_link(&link.url)? {
                tidal::Kind::Track(_) => return Err(one()),
                tidal::Kind::Playlist(id) => Service::Tidal.playlist(&id, None),
                tidal::Kind::Favorites => only(Service::Tidal, "https://tidal.com/my-collection/tracks"),
                _ => only(Service::Tidal, &link.url),
            },
            Platform::Deezer => match deezer::parse_link(&link.url)? {
                deezer::Kind::Track(_) => return Err(one()),
                deezer::Kind::Playlist(id) => Service::Deezer.playlist(&id, None),
                _ => only(Service::Deezer, &link.url),
            },
            Platform::Youtube | Platform::YoutubeMusic => {
                let id = ytmusic::playlist_id(&link.url).ok_or_else(one)?;
                let mut place = Service::YoutubeMusic.playlist(&id, None);
                if id == ytmusic::LIKED || id.starts_with("OLAK") {
                    place.id = None;
                }
                place
            }
            Platform::Soundcloud => {
                if link.shape() == Shape::Single {
                    return Err(one());
                }
                let page = Url::parse(&link.url).map_err(|_| Error::NotFound("This page"))?;
                let host = page.host_str().unwrap_or_default();
                let host = host.strip_prefix("www.").or_else(|| host.strip_prefix("m.")).unwrap_or(host);
                only(Service::Soundcloud, &format!("https://{host}{}", page.path().trim_end_matches('/')))
            }
            Platform::Bandcamp => return Err(Error::invalid("Bandcamp has no playlists to copy.")),
            Platform::Unknown => return Err(Error::invalid("That is not a playlist Crate can read.")),
        })
    }

    pub fn is(&self, other: &Self) -> bool {
        self.service == other.service && self.url == other.url
    }

    /// Everything that is in it, in order. `on_more` gets to see what there is so far.
    pub async fn read(
        &self,
        core: &Core,
        cancel: &CancellationToken,
        on_more: impl FnMut(&Contents) + Send,
    ) -> Result<Contents> {
        self.read_again(core, HashMap::new(), cancel, on_more).await
    }

    /// The same, when it is known what tracks in it are called: SoundCloud takes a long time to
    /// say that.
    pub async fn read_again(
        &self,
        core: &Core,
        names: HashMap<String, TrackMeta>,
        cancel: &CancellationToken,
        mut on_more: impl FnMut(&Contents) + Send,
    ) -> Result<Contents> {
        let mut contents = Contents::default();
        let mut on_found =
            |found| {
                match found {
                    Found::Listing(about) => contents.about = about,
                    Found::Tracks(tracks) => contents.tracks.extend(tracks.into_iter().map(|meta| Track {
                        id: meta.link.as_deref().and_then(|page| self.service.track_id(page)),
                        meta,
                    })),
                }
                on_more(&contents);
            };
        let answer = match self.service {
            Service::Deezer if self.id.is_some() && core.cookies.is_signed_in(Platform::Deezer) => {
                // What others get to see can be some minutes old.
                let (jar, id) = (self.service.jar(core).await?, self.id.as_deref().unwrap_or_default());
                core.deezer.own_playlist(&jar, id, &mut on_found).await
            }
            Service::Spotify | Service::Tidal | Service::Deezer => {
                core.resolve(self.service.platform(), &self.url, &mut on_found).await
            }
            Service::YoutubeMusic => {
                let id = ytmusic::playlist_id(&self.url).ok_or(Error::NotFound("This playlist"))?;
                let jar = core.jar(Platform::Youtube).await?;
                core.tube.playlist(&id, jar.as_ref(), &mut on_found).await
            }
            Service::Soundcloud => return read_soundcloud(core, &self.url, names, cancel, on_more).await,
        };
        core.heard(self.service.platform(), answer).map(|()| contents)
    }

    pub async fn add(&self, core: &Core, tracks: &[String]) -> Result<()> {
        let id = self.id.as_deref().ok_or_else(|| self.read_only())?;
        let answer = match self.service {
            Service::Spotify => core.spotify.add_to_playlist(id, tracks).await,
            Service::Tidal => core.tidal.add_to_playlist(id, tracks).await,
            Service::Deezer => core.deezer.add_to_playlist(&self.service.jar(core).await?, id, tracks).await,
            Service::YoutubeMusic => core.tube.add_to_playlist(&self.service.jar(core).await?, id, tracks).await,
            Service::Soundcloud => core.soundcloud.add_to_playlist(&self.service.jar(core).await?, id, tracks).await,
        };
        core.heard(self.service.platform(), answer)
    }

    pub fn read_only(&self) -> Error {
        Error::invalid(match self.service {
            // It only takes complete lists, and one mistake would empty the user's own.
            Service::Soundcloud => "On SoundCloud, Crate only adds to playlists that it made itself.".to_owned(),
            service => {
                format!("Crate can only add tracks to a playlist, and this is something else on {}.", service.name())
            }
        })
    }
}

/// What the user has on SoundCloud.
async fn soundcloud_playlists(core: &Core) -> Result<LibraryPage> {
    let page = core.soundcloud.playlists_page(&Service::Soundcloud.jar(core).await?).await;
    let page = core.heard(Platform::Soundcloud, page)?;
    let work = tempfile::tempdir_in(core.paths.work_dir()).map_err(Error::io("no room to work in"))?;
    let (lists, _) = soundcloud_list(core, &page, work.path(), &CancellationToken::new()).await?;
    let likes = page.strip_suffix("sets").map(|user| Entry {
        kind: "playlist",
        title: "Liked tracks".into(),
        url: format!("{user}likes"),
        ..Entry::default()
    });
    let lists = lists.into_iter().filter_map(|list| {
        let url = list.page().map(str::to_owned)?;
        Some(Entry { kind: "playlist", title: list.title?, url, own: true, ..Entry::default() })
    });
    Ok(LibraryPage { entries: likes.into_iter().chain(lists).collect(), next: None })
}

/// What is on a page of SoundCloud, and the file with the user's cookies in `dir`.
async fn soundcloud_list(
    core: &Core,
    url: &str,
    dir: &Path,
    cancel: &CancellationToken,
) -> Result<(Vec<Item>, Option<PathBuf>)> {
    let cookies = core.cookie_file(Platform::Soundcloud, dir).await?.map(|(_, path)| path);
    let ytdlp = YtDlp::new(core.tools.ready().await, core.paths.ytdlp_cache());
    let mut listed = Vec::new();
    let add = |item| {
        listed.push(item);
        true
    };
    ytdlp.list(url, cookies.as_deref(), cancel, add).await?;
    Ok((listed, cookies))
}

/// SoundCloud's lists only say which tracks are in them. What those are called takes a
/// second look, for which a few programs share the work.
async fn read_soundcloud(
    core: &Core,
    url: &str,
    mut named: HashMap<String, TrackMeta>,
    cancel: &CancellationToken,
    mut on_more: impl FnMut(&Contents) + Send,
) -> Result<Contents> {
    const PROCESSES: usize = 4;
    const WORTH_ANOTHER: usize = 8;
    let work = tempfile::tempdir_in(core.paths.work_dir()).map_err(Error::io("no room to work in"))?;
    let (mut listed, cookies) = soundcloud_list(core, url, work.path(), cancel).await?;
    // The likes of a user can have playlists among them.
    listed.retain(|item| !item.page().is_some_and(|page| page.contains("/sets/")));
    let tools = core.tools.ready().await;
    let title = listed.iter().find_map(|i| i.playlist_title.clone());
    let mut contents = Contents {
        about: Listing { title, total: Some(listed.len()), is_list: true, ..Listing::default() },
        tracks: Vec::new(),
    };
    on_more(&contents);

    let is_new = |i: &&Item| i.title.is_none() && !i.id.as_ref().is_some_and(|id| named.contains_key(id));
    let pages: Vec<_> = listed.iter().filter(is_new).filter_map(|i| i.page().map(str::to_owned)).collect();
    let share = pages.len().div_ceil(pages.len().div_ceil(WORTH_ANOTHER).clamp(1, PROCESSES)).max(1);
    let mut running = JoinSet::new();
    for (n, part) in pages.chunks(share).enumerate() {
        // Each writes to its cookies when it is done, so they cannot share a file.
        let own = match &cookies {
            Some(path) => {
                let own = work.path().join(format!("cookies-{n}.txt"));
                std::fs::copy(path, &own).map_err(Error::io("no room to work in"))?;
                Some(own)
            }
            None => None,
        };
        let (part, cancel) = (part.to_vec(), cancel.clone());
        let ytdlp = YtDlp::new(tools.clone(), core.paths.ytdlp_cache());
        running.spawn(async move {
            let mut found = Vec::new();
            ytdlp.details(&part, own.as_deref(), &cancel, |info| found.push(info)).await.map(|()| found)
        });
    }
    while let Some(done) = running.join_next().await {
        let found = done.map_err(|_| Error::NotFound("What these tracks are called"))??;
        named.extend(found.into_iter().filter_map(|info| Some((info.id.clone()?, info.meta()))));
    }
    contents.tracks = listed
        .iter()
        .filter_map(|item| {
            let id = item.id.clone()?;
            let meta = named.remove(&id).or_else(|| item.meta())?;
            Some(Track { id: Some(id), meta })
        })
        .collect();
    let gone = listed.len() - contents.tracks.len();
    if gone > 0 {
        contents.about.note = Some(format!("{gone} tracks are not on SoundCloud any more."));
    }
    on_more(&contents);
    Ok(contents)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_same_list_has_one_address() {
        let same = |links: &[&str], url: &str, id: Option<&str>| {
            for link in links {
                let place = Place::parse(link).unwrap_or_else(|e| panic!("{link}: {e}"));
                assert_eq!((place.url.as_str(), place.id.as_deref()), (url, id), "{link}");
            }
        };
        same(
            &[
                "https://open.spotify.com/playlist/37i9dQZF1DX0XUsuxWHRQd?si=abc",
                "spotify:playlist:37i9dQZF1DX0XUsuxWHRQd",
                "open.spotify.com/intl-nl/playlist/37i9dQZF1DX0XUsuxWHRQd",
            ],
            "https://open.spotify.com/playlist/37i9dQZF1DX0XUsuxWHRQd",
            Some("37i9dQZF1DX0XUsuxWHRQd"),
        );
        same(
            &["https://listen.tidal.com/playlist/0b7f7d5a-1111?u", "https://tidal.com/browse/playlist/0b7f7d5a-1111"],
            "https://tidal.com/playlist/0b7f7d5a-1111",
            Some("0b7f7d5a-1111"),
        );
        same(&["https://www.deezer.com/nl/playlist/5"], "https://www.deezer.com/playlist/5", Some("5"));
        same(
            &[
                "https://www.youtube.com/playlist?list=PL123",
                "https://music.youtube.com/watch?v=dQw4w9WgXcQ&list=PL123",
                "https://music.youtube.com/browse/VLPL123",
            ],
            "https://music.youtube.com/playlist?list=PL123",
            Some("PL123"),
        );
        same(
            &["https://m.soundcloud.com/me/sets/x/?utm_source=clipboard", "https://soundcloud.com/me/sets/x"],
            "https://soundcloud.com/me/sets/x",
            None,
        );
        // To copy from, but not to add to.
        same(&["https://music.youtube.com/playlist?list=LM"], "https://music.youtube.com/playlist?list=LM", None);
        same(&["https://www.deezer.com/album/302127"], "https://www.deezer.com/album/302127", None);
        for bad in [
            "https://open.spotify.com/track/4cOdK2wGLETKBW3PvgPWqT",
            "https://tidal.com/track/1",
            "https://www.deezer.com/track/1",
            "https://www.youtube.com/watch?v=dQw4w9WgXcQ",
            "https://soundcloud.com/me/one-track",
            "https://artist.bandcamp.com/album/x",
            "https://example.com/playlist",
        ] {
            assert!(Place::parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn tracks_and_their_pages() {
        for (service, id) in [
            (Service::Spotify, "4cOdK2wGLETKBW3PvgPWqT"),
            (Service::Tidal, "1234"),
            (Service::Deezer, "3135553"),
            (Service::YoutubeMusic, "dQw4w9WgXcQ"),
        ] {
            assert_eq!(service.track_id(&service.track_page(id).unwrap()).as_deref(), Some(id));
        }
    }
}
