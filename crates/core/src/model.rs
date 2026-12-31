//! The vocabulary shared by all parts of the engine and the UI.

use serde::{Deserialize, Serialize};

use crate::key::Key;
use crate::naming::{Upload, split_video_title};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Format {
    #[default]
    Mp3,
    Flac,
    M4a,
    Opus,
    Wav,
    Aiff,
}

impl Format {
    pub fn ext(self) -> &'static str {
        match self {
            Self::Mp3 => "mp3",
            Self::Flac => "flac",
            Self::M4a => "m4a",
            Self::Opus => "opus",
            Self::Wav => "wav",
            Self::Aiff => "aiff",
        }
    }

    /// Does nothing get lost in this format? (What the site already threw away does not
    /// come back.)
    pub fn is_lossless(self) -> bool {
        matches!(self, Self::Flac | Self::Wav | Self::Aiff)
    }
}

/// Status of a track or a job, with the wording the UI has always used.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum Status {
    #[serde(rename = "queued")]
    Queued,
    #[serde(rename = "fetching metadata")]
    Fetching,
    #[serde(rename = "downloading")]
    Downloading,
    #[serde(rename = "converting")]
    Converting,
    #[serde(rename = "completed")]
    Completed,
    /// Already in the library.
    #[serde(rename = "skipped")]
    Skipped,
    #[serde(rename = "failed")]
    Failed,
    #[serde(rename = "cancelled")]
    Cancelled,
}

impl Status {
    pub fn is_final(self) -> bool {
        matches!(self, Self::Completed | Self::Skipped | Self::Failed | Self::Cancelled)
    }
    pub fn is_running(self) -> bool {
        matches!(self, Self::Fetching | Self::Downloading | Self::Converting)
    }
}

/// What is known about a piece of music, whichever service it came from.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct TrackMeta {
    pub title: String,
    pub artists: Vec<String>,
    pub album: Option<String>,
    pub album_artist: Option<String>,
    pub isrc: Option<String>,
    /// Seconds.
    pub duration: Option<f64>,
    pub number: Option<u32>,
    /// When it came out: "2021-03-04", or only the year.
    pub date: Option<String>,
    pub genre: Option<String>,
    pub label: Option<String>,
    pub bpm: Option<f64>,
    pub key: Option<Key>,
    pub explicit: bool,
    /// Cover art address.
    pub cover: Option<String>,
    /// Page of this track on the service it came from.
    pub link: Option<String>,
    /// What artist and title had to be worked out from, if there was nothing better.
    #[serde(skip)]
    pub upload: Option<Upload>,
}

impl TrackMeta {
    pub fn new(artist: &str, title: &str) -> Self {
        Self { title: title.to_owned(), artists: vec![artist.to_owned()], ..Self::default() }
    }

    /// For something that has a name but no proper music metadata.
    pub fn from_upload(title: &str, by: Option<&str>) -> Self {
        let (artist, name) = split_video_title(title, by);
        let upload = Upload { title: title.to_owned(), by: by.map(str::to_owned) };
        Self { title: name, artists: artist.into_iter().collect(), upload: Some(upload), ..Self::default() }
    }

    pub fn artist(&self) -> Option<String> {
        let joined = self.artists.iter().map(|a| a.trim()).filter(|a| !a.is_empty()).collect::<Vec<_>>().join(", ");
        (!joined.is_empty()).then_some(joined)
    }

    /// Fill in what is not known yet with what another source says.
    pub fn complete_with(&mut self, other: Self) {
        // The same song is on many albums; only one of them has it as number 4.
        let same = |a: &str, b: &str| a.trim().to_lowercase() == b.trim().to_lowercase();
        if self.album.as_deref().is_none_or(|ours| other.album.as_deref().is_none_or(|b| same(ours, b))) {
            self.album = self.album.take().or(other.album);
            self.album_artist = self.album_artist.take().or(other.album_artist);
            self.number = self.number.or(other.number);
        }
        self.isrc = self.isrc.take().or(other.isrc);
        // A full date beats a year, as long as they agree.
        self.date = match (self.date.take(), other.date) {
            (Some(ours), Some(theirs)) if theirs.starts_with(&ours) => Some(theirs),
            (ours, theirs) => ours.or(theirs),
        };
        self.genre = self.genre.take().or(other.genre);
        self.label = self.label.take().or(other.label);
        self.bpm = self.bpm.or(other.bpm);
        self.key = self.key.or(other.key);
        self.cover = self.cover.take().or(other.cover);
    }
}

/// A release date in the form files use, or nothing if it is not one. Services also send
/// "2021-03-04T00:00:00Z", "0000-00-00" and the like.
pub fn release_date(text: &str) -> Option<String> {
    let digits = |s: &str, n: usize| s.len() == n && s.bytes().all(|b| b.is_ascii_digit());
    let year = text.get(..4).filter(|y| digits(y, 4) && ("1900".."2100").contains(y))?;
    let rest = text.get(5..10).filter(|_| text.as_bytes()[4] == b'-');
    let full = rest
        .and_then(|r| r.split_once('-'))
        .filter(|(m, d)| digits(m, 2) && digits(d, 2) && ("01"..="12").contains(m) && ("01"..="31").contains(d));
    Some(match full {
        Some((month, day)) => format!("{year}-{month}-{day}"),
        None => year.to_owned(),
    })
}

/// Where the audio of a track comes from.
#[derive(Debug, Clone, PartialEq)]
pub enum Audio {
    /// A page yt-dlp can download directly.
    Page(String),
    /// Known by name only (Spotify, TIDAL, a recognised DJ set): find it on YouTube Music.
    Match,
}

/// Quality of the audio as the site delivered it. Shown instead of the output bitrate:
/// a 320 kbps MP3 made from a 128 kbps stream is still 128 kbps worth of music.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct Quality {
    pub codec: Option<String>,
    pub kbps: Option<u32>,
    pub sample_rate: Option<u32>,
    /// The audio was copied without re-encoding.
    pub original: bool,
}

/// A playlist, album or single track as described by its service.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Listing {
    pub title: Option<String>,
    pub owner: Option<String>,
    pub cover: Option<String>,
    pub total: Option<usize>,
    pub is_list: bool,
    /// There is more in it than Crate gets to see.
    pub partial: bool,
    /// Something the user should know.
    pub note: Option<String>,
}

/// Results of looking up a link, reported as they come in.
#[derive(Debug)]
pub enum Found {
    Listing(Listing),
    Tracks(Vec<TrackMeta>),
}

/// One line in the search results or the user's own library, whichever service it is from.
#[derive(Debug, Clone, Default, Serialize)]
pub struct Entry {
    /// "track", "album" or "playlist".
    pub kind: &'static str,
    pub title: String,
    pub subtitle: Option<String>,
    pub duration: Option<f64>,
    pub url: String,
    pub thumbnail: Option<String>,
    pub views: Option<u64>,
    pub tracks: Option<u32>,
    pub explicit: bool,
    /// The user's own playlists that have it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub within: Option<String>,
    /// Did the user make it themselves?
    #[serde(skip)]
    pub own: bool,
    /// For a playlist: something that is different as soon as the playlist is, at services
    /// that have it.
    #[serde(skip)]
    pub mark: Option<String>,
}

/// Part of the user's own library at a service.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Shelf {
    /// Everything they made or saved.
    Playlists,
    /// The playlists they made, which they can add to.
    Own,
    Albums,
}

#[derive(Debug, Default, Serialize)]
pub struct LibraryPage {
    pub entries: Vec<Entry>,
    /// Pass this back to get the next page.
    pub next: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn release_dates_are_checked() {
        let date = |s: &str| release_date(s);
        assert_eq!(date("2021-03-04T00:00:00Z").as_deref(), Some("2021-03-04"));
        assert_eq!(date("2021-03-04").as_deref(), Some("2021-03-04"));
        assert_eq!(date("2021").as_deref(), Some("2021"));
        assert_eq!(date("2021-03").as_deref(), Some("2021"));
        assert_eq!(date("2021-00-00").as_deref(), Some("2021"));
        for bad in ["0000-00-00", "", "20", "yesterday", "21-03-04", "２０２１"] {
            assert_eq!(date(bad), None, "{bad}");
        }
    }

    #[test]
    fn sources_complete_each_other() {
        let mut ours =
            TrackMeta { date: Some("2021".into()), genre: Some("Techno".into()), ..TrackMeta::new("A", "T") };
        ours.complete_with(TrackMeta {
            date: Some("2021-03-04".into()),
            genre: Some("Dance".into()),
            label: Some("Label".into()),
            title: "Something else".into(),
            ..TrackMeta::default()
        });
        assert_eq!(
            (ours.title.as_str(), ours.genre.as_deref(), ours.label.as_deref()),
            ("T", Some("Techno"), Some("Label"))
        );
        assert_eq!(ours.date.as_deref(), Some("2021-03-04"));
        ours.complete_with(TrackMeta { date: Some("1999-01-01".into()), ..TrackMeta::default() });
        assert_eq!(ours.date.as_deref(), Some("2021-03-04"));

        // A number belongs to an album.
        ours.album = Some("First".into());
        let on = |album: &str| TrackMeta { album: Some(album.into()), number: Some(4), ..TrackMeta::default() };
        ours.complete_with(on("Best of"));
        assert_eq!(ours.number, None);
        ours.complete_with(on("first "));
        assert_eq!((ours.album.as_deref(), ours.number), (Some("First"), Some(4)));
    }
}
