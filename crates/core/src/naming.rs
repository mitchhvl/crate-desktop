//! File names and the "do I already have this track?" key.

use unicode_normalization::UnicodeNormalization;
use unicode_normalization::char::is_combining_mark;

use crate::util::truncate_bytes;

/// Common file systems allow 255 bytes per name; leave room for " (2)" and the extension.
const MAX_STEM_BYTES: usize = 230;

/// Make a string safe to use as one path component on macOS, Windows and Linux.
pub fn sanitize(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    for c in name.nfc() {
        match c {
            '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*' => out.push('_'),
            // Invisible direction overrides can make "gpj.exe" read as "exe.jpg".
            '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}' | '\u{feff}' => {}
            c if c.is_control() => {}
            c if c.is_whitespace() => out.push(' '),
            c => out.push(c),
        }
    }
    let collapsed = out.split(' ').filter(|p| !p.is_empty()).collect::<Vec<_>>().join(" ");
    let cut = truncate_bytes(&collapsed, MAX_STEM_BYTES);
    let trimmed = cut.trim_end_matches(['.', ' ']).trim_start();
    if trimmed.is_empty() {
        return "Unknown".into();
    }
    let visible = match trimmed.strip_prefix('.') {
        Some(rest) => format!("_{rest}"),
        None => trimmed.to_owned(),
    };
    let base = visible.split('.').next().unwrap_or_default().trim_end().to_ascii_uppercase();
    let reserved = matches!(base.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || (base.len() == 4
            && (base.starts_with("COM") || base.starts_with("LPT"))
            && base.ends_with(|c: char| c.is_ascii_digit() && c != '0'));
    if reserved { format!("_{visible}") } else { visible }
}

/// The same for a folder, which has more ways to be mistaken for something else.
pub fn folder_name(name: &str) -> String {
    let name = sanitize(name);
    if is_package(&name) {
        let (head, ending) = name.rsplit_once('.').unwrap_or((&name, ""));
        return format!("{head}_{ending}");
    }
    // Windows opens a system page when a folder is called "Something.{identifier}".
    name.replace(".{", "_{")
}

/// Does macOS treat a folder with this name as a program or a document? "Mix.app" would
/// be started instead of opened.
pub fn is_package(name: &str) -> bool {
    const ENDINGS: [&str; 24] = [
        "app",
        "action",
        "appex",
        "band",
        "bundle",
        "component",
        "download",
        "driver",
        "framework",
        "kext",
        "logicx",
        "mpkg",
        "musiclibrary",
        "photoslibrary",
        "pkg",
        "plugin",
        "prefpane",
        "rtfd",
        "saver",
        "scptd",
        "vst",
        "vst3",
        "workflow",
        "xpc",
    ];
    name.rsplit_once('.').is_some_and(|(_, ending)| ENDINGS.iter().any(|e| ending.eq_ignore_ascii_case(e)))
}

/// `Artist - Title`, the scheme Crate has always used.
pub fn track_stem(artist: Option<&str>, title: &str) -> String {
    match artist.map(str::trim).filter(|a| !a.is_empty()) {
        Some(artist) => sanitize(&format!("{artist} - {title}")),
        None => sanitize(title),
    }
}

/// Reduce text to what identifies a song: letters and digits, without accents,
/// case or punctuation. Works for every script: the old ASCII-only version turned
/// "Кино - Группа крови" into nothing and "米津玄師 - Lemon" into just "lemon".
pub fn song_key(text: &str) -> String {
    text.nfkd()
        .filter(|c| !is_combining_mark(*c))
        .flat_map(char::to_lowercase)
        .filter(|c| c.is_alphanumeric())
        .collect()
}

/// Keys under which an existing file should be found: its name as is, and without a
/// leading track number ("01 - Artist - Title").
pub fn file_keys(stem: &str) -> impl Iterator<Item = String> {
    let whole = song_key(stem);
    let bare = strip_track_number(stem).map(song_key).filter(|k| *k != whole);
    std::iter::once(whole).chain(bare).filter(|k| !k.is_empty())
}

fn strip_track_number(stem: &str) -> Option<&str> {
    let s = stem.trim_start();
    let digits = s.bytes().take_while(u8::is_ascii_digit).count();
    if !(1..=4).contains(&digits) {
        return None;
    }
    let rest = &s[digits..];
    let after = rest.trim_start_matches([' ', '-', '.', '_', ')', ']']);
    (after.len() < rest.len() && !after.is_empty()).then_some(after)
}

/// Work out artist and title for something that has no proper music metadata, such
/// as an ordinary YouTube upload called "Artist - Title (Official Video)".
pub fn split_video_title(title: &str, uploader: Option<&str>) -> (Option<String>, String) {
    let clean = strip_video_noise(title);
    for separator in [" - ", " – ", " — "] {
        if let Some((artist, rest)) = clean.split_once(separator) {
            let (artist, rest) = (artist.trim(), rest.trim());
            if !artist.is_empty() && !rest.is_empty() {
                return (Some(artist.to_owned()), rest.to_owned());
            }
        }
    }
    let uploader = uploader
        .map(|u| u.trim().trim_end_matches(" - Topic").trim_end_matches("VEVO").trim())
        .filter(|u| !u.is_empty())
        .map(str::to_owned);
    // "Artist: Title", but a colon can be part of a title too. It is only the artist if
    // that is also who uploaded it.
    if let (Some((artist, rest)), Some(by)) = (clean.split_once(": "), &uploader) {
        let (key, rest) = (song_key(artist), rest.trim());
        if !key.is_empty() && !rest.is_empty() && song_key(by).starts_with(&key) {
            return (Some(artist.trim().to_owned()), rest.to_owned());
        }
    }
    (uploader, clean)
}

/// The name of an upload. Artist and title can be in there in any order and among other
/// things: "PREMIERE: Artist - Title [Label]", "Title (Artist) | Free Download".
#[derive(Debug, Clone, PartialEq)]
pub struct Upload {
    pub title: String,
    /// Who uploaded it.
    pub by: Option<String>,
}

impl Upload {
    /// What is between the dashes, brackets, colons, symbols and so on.
    pub fn pieces(&self) -> Vec<String> {
        const MOST: usize = 12;
        let dash = |word: &str| matches!(word, "-" | "–" | "—" | "/" | "//" | "\\" | "\\\\");
        let splits = |c: char| {
            matches!(c, '(' | ')' | '[' | ']' | '{' | '}' | '|' | '~' | '"')
                // Emoji, bullets, quotes. Accents and dashes within words are something else.
                || !(c.is_alphanumeric() || c.is_whitespace() || c.is_ascii_punctuation() || is_combining_mark(c)
                    || matches!(c, '‘' | '’' | '´' | '‐' | '‑' | '–' | '—'))
        };
        let mut out = Vec::new();
        let mut piece = Vec::new();
        let mut finish = |piece: &mut Vec<&str>| {
            if piece.iter().any(|word| word.contains(char::is_alphanumeric)) && out.len() < MOST {
                out.push(piece.join(" "));
            }
            piece.clear();
        };
        for part in self.title.split(splits) {
            for word in part.split_whitespace() {
                if dash(word) {
                    finish(&mut piece);
                } else if let Some(word) = word.strip_suffix(':') {
                    piece.push(word);
                    finish(&mut piece);
                } else {
                    piece.push(word);
                }
            }
            finish(&mut piece);
        }
        out
    }

    /// The pieces, and what they could stand for: "Title by Artist", "A1. Artist".
    pub fn readings(&self) -> Vec<String> {
        let mut out = self.pieces();
        let more: Vec<_> = out
            .iter()
            .flat_map(|piece| {
                let by = piece.split_once(" by ").map(|(title, artist)| [title, artist]);
                let numbered = piece.split_once(' ').filter(|(code, _)| is_position(code)).map(|(_, rest)| rest);
                by.into_iter().flatten().chain(numbered).map(|text| text.trim().to_owned())
            })
            .filter(|text| !text.is_empty())
            .collect();
        out.extend(more);
        out
    }

    /// What is worth searching for, so not "Free Download".
    pub fn query(&self) -> String {
        const EMPTY: [&str; 29] = [
            "premiere",
            "exclusive",
            "official",
            "music",
            "video",
            "audio",
            "lyric",
            "lyrics",
            "visualizer",
            "visualiser",
            "free",
            "download",
            "dl",
            "no",
            "copyright",
            "royalty",
            "background",
            "ncs",
            "release",
            "out",
            "now",
            "hd",
            "hq",
            "4k",
            "full",
            "original",
            "mix",
            "track",
            "new",
        ];
        let says_something = |piece: &String| {
            let mut words = piece.split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty());
            words.any(|word| !EMPTY.contains(&word.to_lowercase().as_str()))
        };
        self.pieces().into_iter().filter(says_something).collect::<Vec<_>>().join(" ")
    }
}

/// The place of a track on a record or in a list: "A1", "B2.", "03)".
fn is_position(code: &str) -> bool {
    let code = code.trim_end_matches(['.', ')']);
    let digits = code.strip_prefix(|c: char| ('A'..='H').contains(&c)).unwrap_or(code);
    (1..=2).contains(&digits.len()) && digits.bytes().all(|b| b.is_ascii_digit())
}

/// Who made this version: "Song (Purple Disco Machine Remix)" → "Purple Disco Machine".
pub fn remixer(title: &str) -> Option<String> {
    let inner = title.split(['(', '[']).skip(1).filter_map(|part| part.split([')', ']']).next());
    let tail = title.rsplit_once(" - ").map(|(_, tail)| tail);
    inner.chain(tail).find_map(version_by)
}

/// The same for what comes after the name of the song: "Purple Disco Machine Remix".
pub fn version_by(part: &str) -> Option<String> {
    const KINDS: [&str; 10] =
        [" remix", " rework", " bootleg", " edit", " flip", " refix", " re-edit", " remake", " vip mix", " dub mix"];
    // Not a name, but a length or a purpose: "Extended Remix", "Radio Edit".
    const GENERAL: [&str; 18] = [
        "extended",
        "radio",
        "original",
        "club",
        "short",
        "long",
        "album",
        "single",
        "vocal",
        "instrumental",
        "official",
        "clean",
        "dirty",
        "explicit",
        "video",
        "dance",
        "vip",
        "dub",
    ];
    let part = part.trim();
    let lower = part.to_lowercase();
    // Lower case can take up more room than what it was made from.
    let name = KINDS.iter().find_map(|kind| lower.strip_suffix(kind)).and_then(|name| part.get(..name.len()))?;
    let mut name = name.trim();
    for word in [" Extended", " Radio", " Club", " Official"] {
        name = name.strip_suffix(word).unwrap_or(name);
    }
    let general = name
        .split_whitespace()
        .all(|word| GENERAL.contains(&word.to_lowercase().as_str()) || word.bytes().all(|b| b.is_ascii_digit()));
    (!general).then(|| name.to_owned())
}

/// Remove "(Official Music Video)", "[HD]", "PREMIERE:" and friends. Anything that tells
/// versions apart, like "(Extended Mix)" or "(Live)", stays.
pub fn strip_video_noise(title: &str) -> String {
    const NOISE: [&str; 36] = [
        "official video",
        "official music video",
        "official audio",
        "official lyric video",
        "official lyrics video",
        "official visualizer",
        "official visualiser",
        "official hd video",
        "official 4k video",
        "official",
        "music video",
        "lyric video",
        "lyrics",
        "with lyrics",
        "visualizer",
        "visualiser",
        "audio",
        "hd",
        "hq",
        "4k",
        "official video hd",
        "official music video hd",
        "official music video 4k",
        "official hd music video",
        "official stream",
        "full hd",
        "premiere",
        "free download",
        "free dl",
        "out now",
        "no copyright",
        "no copyright music",
        "copyright free music",
        "royalty free",
        "royalty free music",
        "ncs release",
    ];
    let mut out = String::with_capacity(title.len());
    let mut rest = title;
    while let Some(open) = rest.find(['(', '[']) {
        let close = if rest.as_bytes()[open] == b'(' { ')' } else { ']' };
        let Some(len) = rest[open..].find(close) else { break };
        let inner = rest[open + 1..open + len].trim().to_lowercase();
        out.push_str(&rest[..open]);
        if !NOISE.contains(&inner.as_str()) {
            out.push_str(&rest[open..=open + len]);
        }
        rest = &rest[open + len + 1..];
    }
    out.push_str(rest);
    let joined = out.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut left = joined.as_str();
    // "PREMIERE: Artist - Title", as blogs and labels do.
    for word in ["exclusive premiere", "premiere", "exclusive"] {
        let Some(rest) = left.get(..word.len()).filter(|head| head.eq_ignore_ascii_case(word)) else { continue };
        let rest = left[rest.len()..].trim_start();
        let name = rest.trim_start_matches([':', '|', '/', '-', '–', '—', '~', '•', ' ']);
        if name.len() < rest.len() && !name.is_empty() {
            left = name;
            break;
        }
    }
    // "Artist - Title | Free Download". A single word can be the title: "LSD - Audio".
    for separator in [" | ", " // ", " - ", " – ", " — "] {
        if let Some((name, tail)) = left.rsplit_once(separator)
            && (tail.contains(' ') || separator == " | ")
            && NOISE.contains(&tail.trim().to_lowercase().as_str())
        {
            left = name.trim_end();
        }
    }
    if left.is_empty() { title.trim().to_owned() } else { left.to_owned() }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_safe_everywhere() {
        assert_eq!(sanitize("AC/DC: \"Back\" <in> Black?"), "AC_DC_ _Back_ _in_ Black_");
        assert_eq!(sanitize("../../etc/passwd"), "_._.._etc_passwd");
        assert_eq!(sanitize(".."), "Unknown");
        assert_eq!(sanitize("   "), "Unknown");
        assert_eq!(sanitize("track.. "), "track");
        assert_eq!(sanitize("con"), "_con");
        assert_eq!(sanitize("COM1.mix"), "_COM1.mix");
        assert_eq!(sanitize("Concert"), "Concert");
        assert_eq!(sanitize("evil\u{202e}3pm.exe"), "evil3pm.exe");
        assert_eq!(sanitize(".hidden"), "_hidden");
        for nasty in ["../../etc/passwd", "a/b\\c", "..\\..\\x", "\0\n\t", "C:\\x"] {
            let s = sanitize(nasty);
            assert!(!s.contains(['/', '\\', '\0', ':']) && s != ".." && !s.is_empty(), "{s:?}");
        }
    }

    #[test]
    fn folders_stay_folders() {
        assert_eq!(folder_name("Best of 2026.app"), "Best of 2026_app");
        assert_eq!(folder_name("Mix.v2.PKG"), "Mix.v2_PKG");
        assert_eq!(
            folder_name("Mix.{ED7BA470-8E54-465E-825C-99712043E01C}"),
            "Mix_{ED7BA470-8E54-465E-825C-99712043E01C}"
        );
        for fine in ["Vol. 2", "Vol.2", "1001tracklists.com", "app", "R.E.M"] {
            assert_eq!(folder_name(fine), fine);
        }
    }

    #[test]
    fn long_names_fit_in_bytes_not_characters() {
        let s = sanitize(&"音".repeat(200));
        assert!(s.len() <= MAX_STEM_BYTES);
        assert!(s.chars().all(|c| c == '音'));
    }

    #[test]
    fn keys_ignore_case_accents_and_punctuation() {
        assert_eq!(song_key("Beyoncé - Déjà Vu!"), song_key("beyonce_deja vu"));
        assert_ne!(song_key("米津玄師 - Lemon"), song_key("Someone Else - Lemon"));
        assert!(!song_key("Кино - Группа крови").is_empty());
    }

    #[test]
    fn numbered_files_are_found_too() {
        let keys: Vec<_> = file_keys("01 - Daft Punk - Around the World").collect();
        assert!(keys.contains(&song_key("Daft Punk - Around the World")));
        // A title that merely starts with a number still matches as a whole.
        let keys: Vec<_> = file_keys("50 Cent - In Da Club").collect();
        assert!(keys.contains(&song_key("50 Cent - In Da Club")));
        assert_eq!(file_keys("2Pac - Changes").count(), 1);
    }

    #[test]
    fn remixers_are_recognised() {
        let who = |t: &str| remixer(t);
        assert_eq!(who("Song (Purple Disco Machine Remix)").as_deref(), Some("Purple Disco Machine"));
        assert_eq!(who("Song (feat. X) [Kölsch Extended Remix]").as_deref(), Some("Kölsch"));
        assert_eq!(who("Song - Chris Lake Edit").as_deref(), Some("Chris Lake"));
        for plain in
            ["Song", "Song (Extended Mix)", "Song (Radio Edit)", "Song (Extended Remix)", "Song - 2011 Remix", "Remix"]
        {
            assert_eq!(who(plain), None, "{plain}");
        }
    }

    #[test]
    fn video_titles_become_artist_and_title() {
        let split = |t, u| split_video_title(t, u);
        assert_eq!(
            split("Daft Punk - Around The World (Official Music Video)", Some("Some Label")),
            (Some("Daft Punk".into()), "Around The World".into())
        );
        assert_eq!(
            split("Strobe (Extended Mix) [HD]", Some("deadmau5 - Topic")),
            (Some("deadmau5".into()), "Strobe (Extended Mix)".into())
        );
        assert_eq!(split("Hyph-en only", None), (None, "Hyph-en only".into()));
        assert_eq!(split("(Official Video)", None), (None, "(Official Video)".into()));
        assert_eq!(split("Unclosed (bracket", None), (None, "Unclosed (bracket".into()));
        let both = (Some("Artist".to_owned()), "Title".to_owned());
        for title in [
            "PREMIERE: Artist - Title",
            "Premiere | Artist - Title (Free DL)",
            "[PREMIERE] Artist - Title",
            "Artist - Title | FREE DOWNLOAD",
            "Artist - Title - Official Video",
        ] {
            assert_eq!(split(title, Some("Some Blog")), both, "{title}");
        }
        assert_eq!(split("LSD - Audio", None), (Some("LSD".into()), "Audio".into()));
        assert_eq!(split("Artist: Title", Some("Artist Archive")), both);
        assert_eq!(split("Act 1: Title", Some("Artist")), (Some("Artist".into()), "Act 1: Title".into()));
        assert_eq!(split("Premiere", Some("Band")), (Some("Band".into()), "Premiere".into()));
    }

    #[test]
    fn uploads_come_apart_in_any_shape() {
        let upload = |title: &str| Upload { title: title.into(), by: None };
        for (title, pieces) in [
            ("Kevin MacLeod: Investigations", &["Kevin MacLeod", "Investigations"][..]),
            (
                "Sneaky Snitch (Kevin MacLeod) - Background Music",
                &["Sneaky Snitch", "Kevin MacLeod", "Background Music"],
            ),
            (
                "🎵 Happy Theme - Kevin MacLeod 🎧 No Copyright Music",
                &["Happy Theme", "Kevin MacLeod", "No Copyright Music"],
            ),
            ("“Ice Flow” Jay‐Z's Re-Edit", &["Ice Flow", "Jay‐Z's Re-Edit"]),
            ("--- (?)", &[]),
        ] {
            assert_eq!(upload(title).pieces(), pieces, "{title}");
        }
        let readings = upload("A1. Funkorama by Kevin MacLeod").readings();
        for reading in ["Funkorama by Kevin MacLeod", "Kevin MacLeod", "A1. Funkorama by Kevin MacLeod"] {
            assert!(readings.iter().any(|r| r == reading), "{readings:?}");
        }
        assert_eq!(upload("PREMIERE: Artist - Title [Label] (Free Download)").query(), "Artist Title Label");
        assert!(upload(&"a - ".repeat(500)).pieces().len() <= 12);
    }
}
