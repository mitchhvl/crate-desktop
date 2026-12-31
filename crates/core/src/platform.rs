//! Which service a link belongs to, decided on the exact host name. The Python
//! version used substring checks, so `spotify.com.evil.example` counted as Spotify.

use serde::{Deserialize, Serialize};
use url::{Host, Url};

use crate::error::{Error, Result};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Platform {
    Youtube,
    YoutubeMusic,
    Spotify,
    Tidal,
    Deezer,
    Soundcloud,
    Bandcamp,
    Unknown,
}

impl Platform {
    /// Services where Crate reads the track list and finds the audio elsewhere.
    pub fn is_matched(self) -> bool {
        matches!(self, Self::Spotify | Self::Tidal | Self::Deezer)
    }

    pub fn is_youtube(self) -> bool {
        matches!(self, Self::Youtube | Self::YoutubeMusic)
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Youtube => "YouTube",
            Self::YoutubeMusic => "YouTube Music",
            Self::Spotify => "Spotify",
            Self::Tidal => "TIDAL",
            Self::Deezer => "Deezer",
            Self::Soundcloud => "SoundCloud",
            Self::Bandcamp => "Bandcamp",
            Self::Unknown => "this site",
        }
    }
}

const MAX_URL_LEN: usize = 4096;

/// Is this the domain itself or something below it?
pub fn host_is(host: &str, domain: &str) -> bool {
    host == domain || host.strip_suffix(domain).is_some_and(|rest| rest.ends_with('.'))
}

pub fn platform_of_host(host: &str) -> Platform {
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    if host == "music.youtube.com" {
        Platform::YoutubeMusic
    } else if host_is(&host, "youtube.com") || host == "youtu.be" || host_is(&host, "youtube-nocookie.com") {
        Platform::Youtube
    } else if host_is(&host, "spotify.com") {
        Platform::Spotify
    } else if host_is(&host, "tidal.com") {
        Platform::Tidal
    } else if host_is(&host, "deezer.com") || host == "deezer.page.link" {
        Platform::Deezer
    } else if host_is(&host, "soundcloud.com") {
        Platform::Soundcloud
    } else if host_is(&host, "bandcamp.com") {
        Platform::Bandcamp
    } else {
        Platform::Unknown
    }
}

/// A link that has been checked and is safe to hand to a downloader.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Link {
    pub url: String,
    pub platform: Platform,
}

impl Link {
    pub fn parse(raw: &str) -> Result<Self> {
        let raw = raw.trim();
        if raw.is_empty() {
            return Err(Error::invalid("Paste a link first."));
        }
        if raw.len() > MAX_URL_LEN {
            return Err(Error::invalid("That link is too long."));
        }
        if raw.chars().any(|c| c.is_control() || c.is_whitespace()) {
            return Err(Error::invalid("That link contains spaces or invisible characters."));
        }
        if let Some(rest) = raw.strip_prefix("spotify:") {
            let safe = rest.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, ':' | '_' | '-'));
            return if safe && !rest.is_empty() {
                Ok(Self { url: raw.to_owned(), platform: Platform::Spotify })
            } else {
                Err(Error::invalid("That is not a valid Spotify link."))
            };
        }
        // Accept what people actually copy: "youtube.com/watch?v=…" without a scheme.
        let parsed = match Url::parse(raw) {
            Ok(url) => url,
            Err(url::ParseError::RelativeUrlWithoutBase) if raw.contains('.') && !raw.starts_with(['/', '.', '-']) => {
                Url::parse(&format!("https://{raw}")).map_err(|_| Error::invalid("That does not look like a link."))?
            }
            Err(_) => return Err(Error::invalid("That does not look like a link.")),
        };
        if !matches!(parsed.scheme(), "http" | "https") {
            return Err(Error::invalid("Only http(s) and spotify: links are supported."));
        }
        if !parsed.username().is_empty() || parsed.password().is_some() {
            return Err(Error::invalid("Links with a user name or password in them are not supported."));
        }
        let platform = match parsed.host() {
            Some(Host::Domain(host)) => platform_of_host(host),
            Some(_) => Platform::Unknown,
            None => return Err(Error::invalid("That does not look like a link.")),
        };
        Ok(Self { url: parsed.into(), platform })
    }

    fn parsed(&self) -> Option<Url> {
        Url::parse(&self.url).ok()
    }

    /// Whether this link points at one track, at a list, or cannot be told apart
    /// without asking the site. Knowing up front saves a full round trip.
    pub fn shape(&self) -> Shape {
        let Some(url) = self.parsed() else { return Shape::Unclear };
        let path: Vec<&str> = url.path_segments().map(|s| s.filter(|p| !p.is_empty()).collect()).unwrap_or_default();
        let param = |key: &str| url.query_pairs().find(|(k, _)| k == key).map(|(_, v)| v.into_owned());
        match self.platform {
            Platform::Youtube | Platform::YoutubeMusic => {
                let single = match path.first().copied() {
                    Some("shorts" | "live" | "embed" | "v") => path.len() > 1,
                    Some("watch") => param("v").is_some(),
                    Some(_) => url.host_str() == Some("youtu.be"),
                    None => false,
                };
                match param("list") {
                    // "RD…" is an endless mix YouTube tacks on to a link; nobody who
                    // copies a song from the address bar means to download all of it.
                    Some(list) if single && list.starts_with("RD") => Shape::Single,
                    Some(_) => Shape::Collection,
                    None if single => Shape::Single,
                    None => Shape::Collection,
                }
            }
            Platform::Soundcloud => match path.as_slice() {
                [_, "sets", ..] => Shape::Collection,
                [_, "tracks" | "likes" | "reposts" | "albums" | "popular-tracks"] | [_] => Shape::Collection,
                [_, _] | [_, _, _] => Shape::Single,
                _ => Shape::Unclear,
            },
            Platform::Bandcamp => match path.first().copied() {
                Some("track") => Shape::Single,
                Some("album" | "music") | None => Shape::Collection,
                _ => Shape::Unclear,
            },
            Platform::Spotify | Platform::Tidal | Platform::Deezer => Shape::Collection,
            Platform::Unknown => Shape::Unclear,
        }
    }

    /// The link to actually fetch: a single video without the playlist it came from.
    pub fn canonical(&self) -> String {
        if !self.platform.is_youtube() || self.shape() != Shape::Single {
            return self.url.clone();
        }
        let Some(url) = self.parsed() else { return self.url.clone() };
        let id = url
            .query_pairs()
            .find(|(k, _)| k == "v")
            .map(|(_, v)| v.into_owned())
            .or_else(|| url.path_segments().and_then(|mut s| s.rfind(|p| !p.is_empty()).map(str::to_owned)));
        // Songs keep their YouTube Music address: only there does a Premium account get
        // the better sound.
        let site = if self.platform == Platform::YoutubeMusic { "music" } else { "www" };
        match id {
            Some(id) if is_video_id(&id) => format!("https://{site}.youtube.com/watch?v={id}"),
            _ => self.url.clone(),
        }
    }
}

pub fn is_video_id(id: &str) -> bool {
    id.len() == 11 && id.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Shape {
    Single,
    Collection,
    Unclear,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn platform(url: &str) -> Platform {
        Link::parse(url).unwrap().platform
    }

    #[test]
    fn hosts_are_matched_exactly() {
        assert_eq!(platform("https://www.youtube.com/watch?v=abc"), Platform::Youtube);
        assert_eq!(platform("https://m.youtube.com/watch?v=abc"), Platform::Youtube);
        assert_eq!(platform("https://youtu.be/abc"), Platform::Youtube);
        assert_eq!(platform("https://music.youtube.com/watch?v=abc"), Platform::YoutubeMusic);
        assert_eq!(platform("https://open.spotify.com/track/abc"), Platform::Spotify);
        assert_eq!(platform("spotify:track:abc"), Platform::Spotify);
        assert_eq!(platform("https://tidal.com/browse/track/1"), Platform::Tidal);
        assert_eq!(platform("https://listen.tidal.com/album/1"), Platform::Tidal);
        assert_eq!(platform("https://www.deezer.com/en/album/1"), Platform::Deezer);
        assert_eq!(platform("https://link.deezer.com/s/x"), Platform::Deezer);
        assert_eq!(platform("https://on.soundcloud.com/x"), Platform::Soundcloud);
        assert_eq!(platform("https://artist.bandcamp.com/track/x"), Platform::Bandcamp);
        for impostor in [
            "https://spotify.com.evil.example/track/1",
            "https://notspotify.com/track/1",
            "https://eviltidal.com/track/1",
            "https://evil.example/music.youtube.com",
        ] {
            assert_eq!(platform(impostor), Platform::Unknown, "{impostor}");
        }
    }

    #[test]
    fn unsafe_links_are_refused() {
        for bad in [
            "",
            "   ",
            "--exec=rm",
            "-o/tmp/x",
            "file:///etc/passwd",
            "javascript:alert(1)",
            "ftp://x.y/z",
            "https://user:pw@example.com/",
            "https://exa mple.com",
            "spotify:track:abc;rm",
            "spotify:",
            "ytsearch1:whatever",
            "hello",
        ] {
            assert!(Link::parse(bad).is_err(), "{bad:?} should be refused");
        }
        assert!(Link::parse(&format!("https://a.b/{}", "x".repeat(5000))).is_err());
        assert_eq!(platform("youtube.com/watch?v=abc"), Platform::Youtube);
    }

    #[test]
    fn single_tracks_and_lists_are_told_apart() {
        let shape = |u: &str| Link::parse(u).unwrap().shape();
        assert_eq!(shape("https://www.youtube.com/watch?v=Pk9vPMurHVo"), Shape::Single);
        assert_eq!(shape("https://youtu.be/Pk9vPMurHVo?si=x"), Shape::Single);
        assert_eq!(shape("https://www.youtube.com/watch?v=Pk9vPMurHVo&list=RDPk9vPMurHVo&index=2"), Shape::Single);
        assert_eq!(shape("https://www.youtube.com/watch?v=Pk9vPMurHVo&list=PL123"), Shape::Collection);
        assert_eq!(shape("https://www.youtube.com/playlist?list=PL123"), Shape::Collection);
        assert_eq!(shape("https://www.youtube.com/@someone"), Shape::Collection);
        assert_eq!(shape("https://soundcloud.com/artist/track"), Shape::Single);
        assert_eq!(shape("https://soundcloud.com/artist/sets/mix"), Shape::Collection);
        assert_eq!(shape("https://a.bandcamp.com/track/x"), Shape::Single);
        assert_eq!(shape("https://a.bandcamp.com/album/x"), Shape::Collection);
        assert_eq!(shape("https://example.com/x"), Shape::Unclear);
    }

    #[test]
    fn a_song_out_of_a_mix_is_just_the_song() {
        let link = Link::parse("https://music.youtube.com/watch?v=Pk9vPMurHVo&list=RDAMVMPk9vPMurHVo").unwrap();
        assert_eq!(link.canonical(), "https://music.youtube.com/watch?v=Pk9vPMurHVo");
        let link = Link::parse("https://youtu.be/Pk9vPMurHVo?t=10").unwrap();
        assert_eq!(link.canonical(), "https://www.youtube.com/watch?v=Pk9vPMurHVo");
        let list = Link::parse("https://www.youtube.com/playlist?list=PL1").unwrap();
        assert_eq!(list.canonical(), list.url);
    }
}
