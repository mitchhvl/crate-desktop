//! Finds the audio of a track that is only known by name, as is the case for Spotify,
//! TIDAL, Deezer and recognised DJ sets.
//!
//! A wrong track is worse than a missing one, so every candidate gets a score built
//! from title, artist and length, and anything doubtful is refused or flagged.

use std::collections::{BTreeSet, HashMap};

use serde::Serialize;
use tokio_util::sync::CancellationToken;
use unicode_normalization::UnicodeNormalization;
use unicode_normalization::char::is_combining_mark;

use crate::error::{Error, Result};
use crate::innertube::{Hit, InnerTube};
use crate::model::TrackMeta;
use crate::naming::{Upload, split_video_title, strip_video_noise, version_by};
use crate::source::AudioSource;
use crate::ytdlp::YtDlp;

/// Below this, it is probably another song.
pub const ACCEPT: f64 = 0.62;
/// Above this, there is no reason for doubt.
pub const CERTAIN: f64 = 0.80;

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Match {
    /// What the site itself calls it.
    pub id: String,
    pub url: String,
    pub title: String,
    pub artist: String,
    pub duration: Option<f64>,
    /// Album art, square and in a size of our choice.
    pub cover: Option<String>,
    pub score: f64,
    /// Good enough to download, but worth a listen.
    pub uncertain: bool,
}

/// A track in the catalogue of another service that may be the one we want.
#[derive(Debug, Clone, PartialEq)]
pub struct Candidate {
    pub id: String,
    pub meta: TrackMeta,
    pub score: f64,
}

/// The best of what a service came up with. `by_code` when it was asked for the
/// recording's own code.
pub fn best(
    want: &TrackMeta,
    found: impl IntoIterator<Item = (String, TrackMeta)>,
    by_code: bool,
) -> Option<Candidate> {
    let mut best: Option<Candidate> = None;
    for (id, meta) in found {
        let (title, artists) = match &meta.upload {
            Some(upload) => (upload.title.clone(), upload.by.iter().cloned().collect()),
            None => (meta.title.clone(), meta.artists.clone()),
        };
        let hit = Hit {
            title,
            artists,
            album: meta.album.clone(),
            duration: meta.duration,
            explicit: meta.explicit,
            is_song: meta.upload.is_none(),
            ..Hit::default()
        };
        let same_code = want.isrc.is_some() && want.isrc == meta.isrc;
        let score = score(want, &hit, by_code || same_code);
        if best.as_ref().is_none_or(|b| score > b.score + 1e-9) {
            best = Some(Candidate { id, meta, score });
        }
    }
    best
}

/// A list of tracks to look others up in, such as a playlist, without comparing each
/// one with all of them.
pub struct Index {
    tracks: Vec<(String, TrackMeta)>,
    by_code: HashMap<String, Vec<usize>>,
    by_word: HashMap<String, Vec<usize>>,
}

impl Index {
    pub fn new(tracks: Vec<(String, TrackMeta)>) -> Self {
        let (mut by_code, mut by_word) = (HashMap::<_, Vec<_>>::new(), HashMap::<_, Vec<_>>::new());
        for (at, (_, meta)) in tracks.iter().enumerate() {
            if let Some(isrc) = &meta.isrc {
                by_code.entry(isrc.clone()).or_default().push(at);
            }
            for word in title_words(meta) {
                by_word.entry(word).or_default().push(at);
            }
        }
        Self { tracks, by_code, by_word }
    }

    /// The same recording, if it is in there without a doubt.
    pub fn find(&self, want: &TrackMeta) -> Option<Candidate> {
        const ENOUGH: usize = 24;
        let mut near: Vec<usize> =
            want.isrc.as_ref().and_then(|isrc| self.by_code.get(isrc)).cloned().unwrap_or_default();
        // The rarest word of the title says the most.
        let mut lists: Vec<_> = title_words(want).iter().filter_map(|word| self.by_word.get(word)).collect();
        lists.sort_by_key(|list| list.len());
        for list in lists {
            near.extend(list);
            if near.len() >= ENOUGH {
                break;
            }
        }
        near.sort_unstable();
        near.dedup();
        best(want, near.into_iter().map(|at| self.tracks[at].clone()), false).filter(|found| found.score >= CERTAIN)
    }
}

/// The words in the title, or in all that could be the title.
fn title_words(meta: &TrackMeta) -> BTreeSet<String> {
    let mut found: BTreeSet<_> = Title::parse(&meta.title).base.split_whitespace().map(str::to_owned).collect();
    if let Some(upload) = &meta.upload {
        found.extend(upload.pieces().iter().flat_map(|piece| words(piece)));
    }
    found
}

/// What to ask a service for to get this track, most promising first.
pub fn queries(want: &TrackMeta) -> Vec<String> {
    let artist = want.artists.first().map(String::as_str).unwrap_or_default();
    // Without what a catalogue may not know: "(From the Vault)", "[Label]".
    let (base, extras) = apart(&want.title);
    let telling = |extra: &&String| {
        let title = Title::of("", std::slice::from_ref(*extra));
        !title.versions.is_empty() || words(extra).iter().any(|w| matches!(w.as_str(), "mix" | "edit" | "version"))
    };
    let extras: Vec<_> = extras.iter().filter(telling).map(String::as_str).collect();
    let bare = format!("{artist} {base} {}", extras.join(" "));
    let mut out = match &want.upload {
        Some(upload) => vec![bare, upload.query()],
        None => vec![format!("{artist} {}", want.title), bare],
    };
    for query in &mut out {
        let clean: String = query.chars().map(|c| if c.is_control() { ' ' } else { c }).collect();
        *query = clean.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(200).collect();
    }
    out.retain(|query| !query.is_empty());
    out.dedup();
    out
}

/// Looking a track up by its name in a catalogue, in more than one way if need be.
pub struct Search<'a> {
    want: &'a TrackMeta,
    queries: std::vec::IntoIter<String>,
    pub best: Option<Candidate>,
}

impl<'a> Search<'a> {
    pub fn new(want: &'a TrackMeta) -> Self {
        Self { want, queries: queries(want).into_iter(), best: None }
    }

    /// What to ask next, unless there is no doubt any more.
    pub fn next_query(&mut self) -> Option<String> {
        if self.best.as_ref().is_some_and(|found| found.score >= CERTAIN) {
            return None;
        }
        self.queries.next()
    }

    pub fn add(&mut self, found: impl IntoIterator<Item = (String, TrackMeta)>) {
        let next = best(self.want, found, false);
        if next.as_ref().is_some_and(|n| self.best.as_ref().is_none_or(|b| n.score > b.score)) {
            self.best = next;
        }
    }
}

/// Where to search.
#[derive(Clone, Copy)]
pub struct Finder<'a> {
    pub tube: &'a InnerTube,
    pub soundcloud: Option<(&'a YtDlp, &'a CancellationToken)>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Place {
    /// By the recording's own code, which finds the exact version if it is known there.
    Code,
    Songs,
    Videos,
    Soundcloud,
}

impl Finder<'_> {
    async fn ask(&self, place: Place, query: &str) -> Result<Vec<Hit>> {
        match place {
            Place::Code | Place::Songs => self.tube.songs(query).await,
            Place::Videos => self.tube.videos(query).await,
            Place::Soundcloud => match self.soundcloud {
                Some((ytdlp, cancel)) => ytdlp.soundcloud(query, cancel).await,
                None => Ok(Vec::new()),
            },
        }
    }
}

pub async fn find(finder: Finder<'_>, source: AudioSource, want: &TrackMeta) -> Result<Match> {
    let isrc = want.isrc.as_deref().filter(|i| is_isrc(i));
    let named = match (&want.upload, want.artists.first()) {
        (Some(_), _) => queries(want),
        (None, Some(_)) => vec![format!("{} {}", want.artist().unwrap_or_default(), want.title)],
        (None, None) => vec![want.title.clone()],
    };
    let places: &[Place] = match source {
        AudioSource::YoutubeMusic => &[Place::Code, Place::Songs],
        AudioSource::Youtube => &[Place::Videos],
        AudioSource::Soundcloud => &[Place::Soundcloud],
        // Remixes, bootlegs and live recordings are often not in the music catalogue.
        AudioSource::Auto | AudioSource::Ask => &[Place::Code, Place::Songs, Place::Videos, Place::Soundcloud],
    };
    let searches = places.iter().flat_map(|place| match (place, isrc) {
        (Place::Code, code) => code.iter().map(|code| (place, *code)).collect::<Vec<_>>(),
        _ => named.iter().map(|name| (place, name.as_str())).collect(),
    });
    let mut best: Option<(f64, Hit)> = None;
    let mut failure = None;
    for (place, query) in searches {
        let reached = best.as_ref().map_or(0.0, |(score, _)| *score);
        // SoundCloud takes longer and is full of copies, so it is only the last resort.
        let enough = if *place == Place::Soundcloud { ACCEPT } else { CERTAIN };
        if reached >= enough {
            break;
        }
        match finder.ask(*place, query).await {
            Ok(hits) => {
                for hit in hits {
                    let score = score(want, &hit, *place == Place::Code);
                    // On a tie, the first one wins: search results are sorted by relevance.
                    if best.as_ref().is_none_or(|(s, _)| score > s + 1e-9) {
                        best = Some((score, hit));
                    }
                }
            }
            Err(Error::Cancelled) => return Err(Error::Cancelled),
            Err(err) => failure = Some(err),
        }
    }
    match (best, failure) {
        (Some((score, hit)), _) if score >= ACCEPT => Ok(Match {
            id: hit.id.clone(),
            url: hit.url(),
            artist: hit.artists.join(", "),
            duration: hit.duration,
            cover: hit.thumbnail.clone().filter(|_| hit.is_song),
            uncertain: score < CERTAIN,
            title: hit.title,
            score,
        }),
        // "Not found" would be a lie if a search did not get through.
        (_, Some(err)) => Err(err),
        _ => Err(Error::NoMatch(format!(
            "No reliable match on {} for “{}{}”",
            source.name(),
            want.artist().map(|a| format!("{a} - ")).unwrap_or_default(),
            want.title
        ))),
    }
}

pub fn is_isrc(code: &str) -> bool {
    code.len() == 12 && code.bytes().all(|b| b.is_ascii_alphanumeric())
}

/// Name a track the way a catalogue does, if its own name comes from an upload. The two
/// have to be the same recording.
pub fn adopt_name(track: &mut TrackMeta, known: &TrackMeta) {
    const SMALL: [&str; 7] = ["feat", "ft", "featuring", "with", "by", "and", "x"];
    if track.upload.is_none() || known.artists.is_empty() {
        return;
    }
    let texts = known.artists.iter().chain([&known.title]).chain(&known.label);
    let theirs: BTreeSet<String> = texts.flat_map(|text| words(text)).collect();
    // "(Club Mix)" is not always in a catalogue, and worth keeping.
    if words(&track.title).iter().all(|word| theirs.contains(word) || SMALL.contains(&word.as_str())) {
        track.title = known.title.clone();
    }
    track.artists = known.artists.clone();
}

/// A title taken apart into the song itself and what sets this version apart.
struct Title {
    base: String,
    versions: BTreeSet<&'static str>,
    /// Two remixes of one song are two tracks.
    remixer: Option<String>,
    /// What tells one piece from another: "Untitled 3", "Part 2".
    numbers: BTreeSet<String>,
}

/// Words that mean it is a different recording. Aliases share a name.
const VERSIONS: [(&str, &str); 25] = [
    ("live", "live"),
    ("remix", "remix"),
    ("rmx", "remix"),
    ("bootleg", "remix"),
    ("mashup", "mashup"),
    ("flip", "remix"),
    ("vip", "vip"),
    ("dub", "dub"),
    ("acoustic", "acoustic"),
    ("instrumental", "instrumental"),
    ("karaoke", "karaoke"),
    ("acapella", "acapella"),
    ("a cappella", "acapella"),
    ("cover", "cover"),
    ("nightcore", "speed"),
    ("sped up", "speed"),
    ("speed up", "speed"),
    ("slowed", "speed"),
    ("reverb", "speed"),
    ("bass boosted", "boosted"),
    ("8d", "8d"),
    ("demo", "demo"),
    ("extended", "extended"),
    ("radio edit", "radio"),
    ("reprise", "reprise"),
];

fn is_number(word: &str) -> bool {
    word.contains(|c: char| c.is_ascii_digit()) || matches!(word, "ii" | "iii" | "iv" | "vi" | "vii" | "viii" | "ix")
}

/// The words in a text, without capitals, accents and punctuation.
pub fn words(text: &str) -> Vec<String> {
    text.nfkd()
        .filter(|c| !is_combining_mark(*c) && !matches!(c, '\'' | '’'))
        .flat_map(char::to_lowercase)
        .map(|c| if c.is_alphanumeric() { c } else { ' ' })
        .collect::<String>()
        .split_whitespace()
        .map(str::to_owned)
        .collect()
}

/// The song itself and the extras, which brackets and dashes hold: "(feat. X)", "(Live)",
/// "- Remastered 2011".
fn apart(text: &str) -> (String, Vec<String>) {
    let text = strip_video_noise(text);
    let mut base = String::new();
    let mut extras = Vec::new();
    let mut rest = text.as_str();
    while let Some(open) = rest.find(['(', '[']) {
        base.push_str(&rest[..open]);
        let close = rest[open..].find([')', ']']).map_or(rest.len(), |c| open + c);
        extras.push(rest[open + 1..close].to_owned());
        rest = rest.get(close + 1..).unwrap_or_default();
        base.push(' ');
    }
    base.push_str(rest);
    if let Some((head, tail)) = base.clone().split_once(" - ")
        && !head.trim().is_empty()
    {
        base = head.to_owned();
        extras.push(tail.to_owned());
    }
    (base, extras)
}

impl Title {
    fn parse(text: &str) -> Self {
        let (base, extras) = apart(text);
        Self::of(&base, &extras)
    }

    fn of(base: &str, extras: &[String]) -> Self {
        let mut base = base.to_owned();
        let lower = base.to_lowercase();
        for marker in [" feat. ", " feat ", " ft. ", " ft ", " featuring "] {
            if let Some(at) = lower.find(marker)
                && base.is_char_boundary(at)
            {
                base.truncate(at);
                break;
            }
        }
        let extra_words = words(&extras.join(" "));
        let base_words = words(&base);
        // In brackets a number is usually a year, unless it says what it counts.
        let counted = extra_words
            .windows(2)
            .filter(|w| matches!(w[0].as_str(), "part" | "pt" | "vol" | "volume" | "no" | "chapter" | "take"))
            .map(|w| &w[1]);
        let numbers = base_words.iter().chain(counted).filter(|w| is_number(w)).cloned().collect();
        let extra = format!(" {} ", extra_words.join(" "));
        let mut versions: BTreeSet<&'static str> = BTreeSet::new();
        for (word, name) in VERSIONS {
            // In the title proper only the unmistakable ones count: "Live Forever" is
            // a song, "Song Remix" is a version.
            let in_base = matches!(name, "remix" | "karaoke" | "speed" | "instrumental")
                && base_words.len() > 1
                && format!(" {} ", base_words.join(" ")).contains(&format!(" {word} "));
            if extra.contains(&format!(" {word} ")) || in_base {
                versions.insert(name);
            }
        }
        let remixer = extras.iter().find_map(|extra| version_by(extra)).map(|name| words(&name).join(" "));
        if remixer.is_some() {
            // Also if it is called an edit or a rework.
            versions.insert("remix");
        }
        Self { base: base_words.join(" "), versions, remixer, numbers }
    }

    /// What is left of the score if this is another version of the song.
    fn version_factor(&self, other: &Self, length: f64) -> f64 {
        let mut factor = 1.0;
        for version in self.versions.symmetric_difference(&other.versions) {
            factor *= match *version {
                // Often just missing from one of the two titles; the length tells.
                "extended" | "radio" if length >= 0.9 => 0.97,
                _ => 0.72,
            };
        }
        if let (Some(ours), Some(theirs)) = (&self.remixer, &other.remixer)
            && similarity(ours, theirs) < 0.6
        {
            factor *= 0.5;
        }
        factor
    }
}

/// 0–1. Forgiving about word order and extra words, strict about different ones.
fn similarity(a: &str, b: &str) -> f64 {
    if a == b {
        return if a.is_empty() { 0.0 } else { 1.0 };
    }
    let edits = strsim::normalized_levenshtein(a, b);
    let (x, y): (BTreeSet<_>, BTreeSet<_>) = (a.split(' ').collect(), b.split(' ').collect());
    let shared = x.intersection(&y).count() as f64;
    let overlap = 2.0 * shared / (x.len() + y.len()) as f64;
    edits.max(overlap)
}

/// "A & B feat. C" → every name on its own, plus the whole thing ("Simon & Garfunkel").
fn names(artists: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    for artist in artists {
        let mut text = format!(" {} ", artist.to_lowercase());
        for separator in
            [" feat. ", " feat ", " ft. ", " ft ", " featuring ", " & ", " x ", " vs. ", " vs ", " and ", " with "]
        {
            text = text.replace(separator, ",");
        }
        out.extend(text.split([',', ';', '/']).map(|n| words(n).join(" ")));
        out.push(words(artist).join(" "));
    }
    out.retain(|n| !n.is_empty());
    out.dedup();
    out
}

fn artist_score(want: &[String], got: &[String]) -> f64 {
    let (want, got) = (names(want), names(got));
    let best = |name: &String| got.iter().map(|g| similarity(name, g)).fold(0.0, f64::max);
    let Some(main) = want.first() else { return 0.7 };
    let any = want.iter().map(best).fold(0.0, f64::max);
    // The first name is the main artist; a guest matching is a weaker sign.
    best(main).max(any * 0.9)
}

fn length_score(want: Option<f64>, got: Option<f64>) -> f64 {
    match (want, got) {
        (Some(want), Some(got)) => match (want - got).abs() {
            d if d <= 2.5 => 1.0,
            d if d <= 6.0 => 0.9,
            d if d <= 12.0 => 0.6,
            d if d <= 25.0 => 0.25,
            _ => 0.0,
        },
        _ => 0.7,
    }
}

fn score(want: &TrackMeta, hit: &Hit, by_code: bool) -> f64 {
    let score = score_names(want, hit, by_code);
    let length = length_score(want.duration, hit.duration);
    match (&want.upload, hit.is_song) {
        (Some(upload), true) => score.max(score_upload(&hit.title, &hit.artists, upload, length)),
        (None, false) => {
            let upload = Upload { title: hit.title.clone(), by: hit.artists.first().cloned() };
            score.max(score_upload(&want.title, &want.artists, &upload, length))
        }
        _ => score,
    }
}

/// Compare a track that is known by name with an upload that has artist and title in it
/// somewhere. That leaves more to chance, so the length has to fit.
fn score_upload(title: &str, artists: &[String], upload: &Upload, length: f64) -> f64 {
    const SAME: f64 = 0.85;
    if length < 0.6 {
        return 0.0;
    }
    let known = Title::parse(title);
    let readings = upload.readings();
    let by = |name: &String| artist_score(artists, std::slice::from_ref(name));
    let mut best = 0.0f64;
    for (at, piece) in readings.iter().enumerate() {
        let same = similarity(&known.base, &Title::of(piece, &[]).base);
        if same < SAME {
            continue;
        }
        let others = || readings.iter().enumerate().filter(move |(n, _)| *n != at);
        let uploader = upload.by.iter().map(|name| (usize::MAX, by(name)));
        let artist = uploader.chain(others().map(|(n, name)| (n, by(name)))).max_by(|a, b| a.1.total_cmp(&b.1));
        let Some((who, artist)) = artist.filter(|(_, score)| *score >= SAME) else { continue };
        let extras: Vec<_> = others().filter(|(n, _)| *n != who).map(|(_, text)| text.clone()).collect();
        let found = Title::of(piece, &extras);
        if known.numbers == found.numbers {
            let score = same * 0.45 + artist * 0.30 + length * 0.25;
            best = best.max(score * known.version_factor(&found, length) * 0.95);
        }
    }
    best
}

fn score_names(want: &TrackMeta, hit: &Hit, by_code: bool) -> f64 {
    let (hit_artists, hit_title) = if hit.is_song {
        (hit.artists.clone(), hit.title.clone())
    } else {
        // "Artist - Title" uploaded by someone else, or a title on the artist's channel.
        let (artist, title) = split_video_title(&hit.title, hit.artists.first().map(String::as_str));
        (artist.into_iter().chain(hit.artists.iter().cloned()).collect(), title)
    };
    let (wanted, found) = (Title::parse(&want.title), Title::parse(&hit_title));
    let mut title = similarity(&wanted.base, &found.base);
    if wanted.numbers != found.numbers {
        // One letter apart, and another song altogether.
        title *= if wanted.numbers.is_empty() || found.numbers.is_empty() { 0.65 } else { 0.45 };
    }
    let artist = artist_score(&want.artists, &hit_artists);
    let length = length_score(want.duration, hit.duration);

    if by_code && length >= 0.9 && (title >= 0.6 || artist >= 0.6) {
        // Found by the recording's own code: names in another script are fine.
        return 0.95 + 0.05 * title;
    }
    // Many songs share a title. If nobody says who made it, the title has to be the same, and
    // even then there is some doubt.
    let nameless = want.artist().is_none();
    if title < if nameless { 0.9 } else { 0.5 } || artist < 0.45 {
        return 0.4 * title.min(artist);
    }
    let mut score = title * 0.45 + artist * 0.30 + length * 0.25;
    score *= wanted.version_factor(&found, length);
    if !hit.is_song {
        score *= 0.95;
    }
    let same_album = matches!((&want.album, &hit.album), (Some(a), Some(b)) if words(a) == words(b));
    if same_album {
        score += 0.02;
    }
    if want.explicit == hit.explicit {
        score += 0.01;
    }
    score.min(if nameless { CERTAIN - 0.01 } else { 1.0 })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn want(artist: &str, title: &str, seconds: f64) -> TrackMeta {
        TrackMeta { duration: Some(seconds), ..TrackMeta::new(artist, title) }
    }

    fn song(artist: &str, title: &str, seconds: f64) -> Hit {
        Hit {
            title: title.into(),
            artists: vec![artist.into()],
            duration: Some(seconds),
            is_song: true,
            ..Hit::default()
        }
    }

    fn video(channel: &str, title: &str, seconds: f64) -> Hit {
        Hit { is_song: false, ..song(channel, title, seconds) }
    }

    #[test]
    fn uploads_are_named_the_way_the_catalogue_does() {
        let known = TrackMeta {
            artists: vec!["Artist".into(), "Guest".into()],
            label: Some("Big Label".into()),
            ..TrackMeta::new("", "Title")
        };
        let named = |title: &str| {
            let mut track = TrackMeta::from_upload(title, Some("Some Blog"));
            adopt_name(&mut track, &known);
            (track.artist().unwrap(), track.title)
        };
        let right = ("Artist, Guest".to_owned(), "Title".to_owned());
        for title in ["Title", "Title (Artist feat. Guest) [Big Label]", "Artist: Title", "Artist - Title"] {
            assert_eq!(named(title), right, "{title}");
        }
        // What only the upload says about the version is not lost.
        assert_eq!(named("Artist - Title (Club Mix)").1, "Title (Club Mix)");
        // A name from another catalogue is as good as this one.
        let mut track = want("Artist", "Title!", 100.0);
        adopt_name(&mut track, &known);
        assert_eq!((track.artists.len(), track.title.as_str()), (1, "Title!"));
    }

    #[track_caller]
    fn certain(want: &TrackMeta, hit: &Hit) {
        let s = score(want, hit, false);
        assert!(s >= CERTAIN, "{} should be certain: {s:.3}", hit.title);
    }
    #[track_caller]
    fn refused(want: &TrackMeta, hit: &Hit) {
        let s = score(want, hit, false);
        assert!(s < ACCEPT, "{} by {:?} should be refused: {s:.3}", hit.title, hit.artists);
    }

    #[test]
    fn the_same_track_in_different_spellings() {
        let w = want("Daft Punk", "Around the World", 429.0);
        certain(&w, &song("Daft Punk", "Around The World", 430.0));
        certain(&w, &video("SomeUploader", "Daft Punk - Around The World (Official Video)", 431.0));
        certain(&want("Beyoncé", "Déjà Vu (feat. JAY-Z)", 240.0), &song("Beyonce", "Deja Vu", 241.0));
        certain(
            &want("Queen", "Bohemian Rhapsody - Remastered 2011", 354.0),
            &song("Queen", "Bohemian Rhapsody", 355.0),
        );
        certain(&want("Simon & Garfunkel", "The Boxer", 308.0), &song("Simon & Garfunkel", "The Boxer", 309.0));
        certain(&want("Oasis", "Live Forever", 276.0), &song("Oasis", "Live Forever", 277.0));
        certain(&want("Fisher & Chris Lake", "Somebody", 200.0), &song("Chris Lake", "Somebody", 200.0));
    }

    #[test]
    fn other_versions_are_not_taken_for_the_original() {
        let w = want("Daft Punk", "Around the World", 429.0);
        refused(&w, &song("Daft Punk", "Around the World (Live)", 400.0));
        refused(&w, &song("Daft Punk", "Around the World (Someone Remix)", 380.0));
        refused(&w, &song("Karaoke Crew", "Around the World (Karaoke)", 429.0));
        refused(&w, &song("ATC", "Around the World (La La La)", 215.0));
        refused(&w, &song("Daft Punk", "One More Time", 320.0));
        let remix = want("Artist", "Song (Someone Remix)", 380.0);
        certain(&remix, &song("Artist", "Song (Someone Remix)", 381.0));
        let original = score(&remix, &song("Artist", "Song", 200.0), false);
        assert!(original < ACCEPT, "{original}");
    }

    #[test]
    fn two_remixes_are_two_tracks() {
        let w = want("Artist", "Song (Purple Disco Machine Remix)", 380.0);
        certain(&w, &song("Artist", "Song - Purple Disco Machine Extended Remix", 381.0));
        refused(&w, &song("Artist", "Song (Solomun Remix)", 380.0));
        // An edit by someone is not the original either, whatever it is called.
        let edit = want("Artist", "Song (Chris Lake Edit)", 215.0);
        refused(&edit, &song("Artist", "Song", 200.0));
        refused(&want("Artist", "Song", 200.0), &song("Artist", "Song (Chris Lake Edit)", 215.0));
        certain(&edit, &song("Artist", "Song - Chris Lake Edit", 215.0));
        certain(&want("Artist", "Song (Radio Edit)", 200.0), &song("Artist", "Song", 200.0));
    }

    #[test]
    fn names_of_uploads_in_any_order() {
        let known = song("Kevin MacLeod", "Sneaky Snitch", 135.0);
        let upload = |title: &str, by: &str, seconds: f64| TrackMeta {
            duration: Some(seconds),
            ..TrackMeta::from_upload(title, Some(by))
        };
        for (title, by) in [
            ("Kevin MacLeod: Sneaky Snitch", "Some Archive"),
            ("Sneaky Snitch (Kevin MacLeod) - Background Music", "Uploader"),
            ("Sneaky Snitch - Kevin MacLeod (No Copyright Music)", "Uploader"),
            ("Kevin Macleod ~ Sneaky Snitch", "Uploader"),
            ("Royalty Free Music - Sneaky Snitch - Comedy - Kevin MacLeod", "Uploader"),
            ("Sneaky Snitch by Kevin MacLeod", "Recording Studio"),
            ("Sneaky Snitch - Comedy", "Kevin MacLeod"),
            ("PREMIERE: Kevin MacLeod - Sneaky Snitch [Some Label] // Free Download", "Some Blog"),
            ("A1. Kevin MacLeod - Sneaky Snitch", "Some Label"),
        ] {
            let there = upload(title, by, 136.0);
            certain(&there, &known);
            // And the other way around.
            certain(&want("Kevin MacLeod", "Sneaky Snitch", 135.0), &video(by, title, 136.0));
            assert!(queries(&there).iter().any(|q| !q.contains("Free") && q.contains("Sneaky Snitch")), "{title}");
            // The same name, but it cannot be the same recording.
            let other = score(&upload(title, by, 600.0), &known, false);
            assert!(other < CERTAIN, "{title}: {other:.3}");
        }
        refused(&upload("Kevin MacLeod: Sneaky Adventure", "Some Archive", 135.0), &known);
        refused(&upload("Sneaky Snitch - Somebody Else | Kevin Hart", "Uploader", 135.0), &known);
        let live = upload("Live in Paris | Sneaky Snitch | Kevin MacLeod", "Uploader", 135.0);
        assert!(score(&live, &known, false) < CERTAIN);
        // A list with such names in it.
        let index =
            Index::new(vec![("1".into(), upload("Sneaky Snitch (Kevin MacLeod) - Background Music", "Me", 135.0))]);
        assert_eq!(index.find(&want("Kevin MacLeod", "Sneaky Snitch", 135.0)).unwrap().id, "1");
    }

    #[test]
    fn what_to_search_for() {
        let ask = |artist: &str, title: &str| queries(&want(artist, title, 1.0));
        assert_eq!(ask("Artist", "Song"), ["Artist Song"]);
        assert_eq!(ask("Artist", "Song (From the Vault)"), ["Artist Song (From the Vault)", "Artist Song"]);
        assert_eq!(ask("A", "Song (B Remix) [C]"), ["A Song (B Remix) [C]", "A Song B Remix"]);
        assert!(ask("", "\n").is_empty());
        let upload = TrackMeta::from_upload("A: Song [Free DL]", Some("Me"));
        assert_eq!(queries(&upload), ["Me A: Song", "A Song"]);
    }

    #[test]
    fn without_an_artist_there_is_doubt() {
        let nameless = |title: &str| TrackMeta { duration: Some(200.0), ..TrackMeta::from_upload(title, None) };
        let known = song("Kevin MacLeod", "Glee Club Polka", 200.0);
        let doubtful = score(&nameless("Glee Club Polka"), &known, false);
        assert!((ACCEPT..CERTAIN).contains(&doubtful), "{doubtful:.3}");
        refused(&nameless("Glee Club Waltz"), &known);
        // The title may say it after all, and so does the code of the recording.
        certain(&nameless("Kevin MacLeod: Glee Club Polka"), &known);
        assert!(score(&nameless("Glee Club Polka"), &known, true) >= CERTAIN);
        assert_eq!(queries(&nameless("Glee Club Polka")), ["Glee Club Polka"]);
    }

    #[test]
    fn numbers_tell_songs_apart() {
        for (title, other) in [
            ("Untitled 1", "Untitled 2"),
            ("Track A1", "Track B2"),
            ("Energy Flash (Part 1)", "Energy Flash (Part 2)"),
            ("Symphony III", "Symphony II"),
        ] {
            refused(&want("Artist", title, 300.0), &song("Artist", other, 300.0));
            certain(&want("Artist", title, 300.0), &song("Artist", title, 301.0));
        }
        certain(&want("Artist", "Song (2021 Remaster)", 300.0), &song("Artist", "Song", 300.0));
        let year = score(&want("Artist", "Blue Day", 300.0), &song("Artist", "Blue Day 88", 300.0), false);
        assert!(year < CERTAIN, "{year}");
    }

    #[test]
    fn length_decides_between_edits() {
        let w = want("Artist", "Track (Extended Mix)", 400.0);
        let long = score(&w, &song("Artist", "Track (Extended Mix)", 401.0), false);
        let short = score(&w, &song("Artist", "Track", 190.0), false);
        let unlabelled = score(&w, &song("Artist", "Track", 400.0), false);
        assert!(long > unlabelled && unlabelled > short && short < ACCEPT);
    }

    #[test]
    fn a_code_match_survives_another_script() {
        let w = want("Kino", "Gruppa krovi", 285.0);
        let hit = song("Kino", "Группа крови", 285.0);
        assert!(score(&w, &hit, true) >= CERTAIN);
        assert!(score(&w, &hit, false) < ACCEPT);
        // But a search for the code that merely returns *something* does not count.
        assert!(score(&w, &song("Nobody", "Whatever", 100.0), true) < ACCEPT);
    }

    #[test]
    fn a_track_is_found_in_a_long_list() {
        let track = |n: usize| {
            let mut meta = want(&format!("Artist {}", n % 40), &format!("The Song of Number{n} (Extended Mix)"), 300.0);
            meta.isrc = Some(format!("GBABC{n:07}"));
            (n.to_string(), meta)
        };
        let index = Index::new((0..3000).map(track).collect());
        let mut other = track(1234).1;
        assert_eq!(index.find(&other).unwrap().id, "1234");
        // The same recording under another code, as happens when it is released again.
        other.isrc = Some("NLXYZ0000001".into());
        other.title = "the song of number1234 - Extended Mix".into();
        assert_eq!(index.find(&other).unwrap().id, "1234");
        other.title = "The Song of Number1234 (Someone Remix)".into();
        assert!(index.find(&other).is_none(), "another version is not the same track");
        // In another script only the code says that it is the same.
        let cyrillic =
            TrackMeta { isrc: Some("GBABC0000007".into()), ..want("Artist 7", "Группа крови", 300.0) };
        assert_eq!(index.find(&cyrillic).unwrap().id, "7");
        assert!(index.find(&want("Nobody", "", 1.0)).is_none());
    }

    #[tokio::test]
    async fn an_outage_is_not_reported_as_no_match() {
        let base = crate::testing::serve(|_| crate::testing::Reply::status(403)).await;
        let tube = InnerTube::at(reqwest::Client::new(), &base, &base);
        let finder = Finder { tube: &tube, soundcloud: None };
        let wanted = want("A", "B", 100.0);
        assert!(matches!(find(finder, AudioSource::Auto, &wanted).await, Err(Error::Http { .. })));
        let base = crate::testing::serve(|_| crate::testing::Reply::json("{}")).await;
        let tube = InnerTube::at(reqwest::Client::new(), &base, &base);
        let finder = Finder { tube: &tube, soundcloud: None };
        let err = find(finder, AudioSource::YoutubeMusic, &wanted).await.unwrap_err();
        assert!(matches!(&err, Error::NoMatch(m) if m.contains("on YouTube Music for")), "{err}");
    }
}
