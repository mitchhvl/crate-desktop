//! A playlist file for every list that is downloaded. rekordbox, Traktor, VirtualDJ and other
//! DJ software can import those, which brings in all tracks at once and in the right order.

use std::fmt::Write;
use std::path::{Component, Path, PathBuf};

use sha2::{Digest, Sha256};

use crate::error::Result;
use crate::fsx::{write_new, write_public};
use crate::history::{History, Record};
use crate::naming::sanitize;

/// In the download folder.
const FOLDER: &str = "Playlists";
const EXT: &str = "m3u8";

pub struct Entry {
    pub file: PathBuf,
    pub artist: Option<String>,
    pub title: String,
    pub seconds: Option<f64>,
}

/// Write the list, over what Crate itself wrote for it before. A file that somebody else made
/// or changed is left alone; the list then gets a name of its own.
pub fn save(root: &Path, title: &str, source: &str, entries: &[Entry], history: &History) -> Result<PathBuf> {
    let dir = root.join(FOLDER);
    let stem = sanitize(title);
    let content = text(entries, &dir);
    let sum = checksum(content.as_bytes());
    let key = vec![format!("list:{source}")];
    let earlier = history.find(&key, root).filter(|r| is_named(&r.file, &stem));
    let path = match earlier.and_then(|r| Some((r.file.clone(), r.sum.clone()?, std::fs::read(&r.file).ok()?))) {
        Some((path, _, now)) if checksum(&now) == sum => path,
        Some((path, ours, now)) if checksum(&now) == ours => {
            write_public(&path, content.as_bytes())?;
            path
        }
        _ => write_new(&dir, &stem, EXT, content.as_bytes())?,
    };
    history.add(vec![Record::new(key, path.clone()).with_sum(sum)]);
    Ok(path)
}

fn text(entries: &[Entry], dir: &Path) -> String {
    let line = |text: &str| text.replace(|c: char| c.is_control(), " ");
    let mut out = String::from("#EXTM3U\n");
    for Entry { file, artist, title, seconds } in entries {
        let seconds = seconds.map_or(-1, |s| s.round() as i64);
        let name = artist.iter().map(String::as_str).chain([title.as_str()]).collect::<Vec<_>>().join(" - ");
        let path = relative(file, dir);
        let _ = write!(out, "#EXTINF:{seconds},{}\n{}\n", line(&name), path.display());
    }
    out
}

/// The way from a folder to a file, so the list keeps working if both move together.
fn relative(file: &Path, dir: &Path) -> PathBuf {
    let common = file.components().zip(dir.components()).take_while(|(a, b)| a == b).count();
    // With only "/" or "C:\" in common, they are not in the same place at all.
    if !file.components().take(common).any(|part| matches!(part, Component::Normal(_))) {
        return file.to_owned();
    }
    let up = dir.components().skip(common).map(|_| Component::ParentDir);
    up.chain(file.components().skip(common)).collect()
}

/// Is this "stem.m3u8" or "stem (2).m3u8"?
fn is_named(file: &Path, stem: &str) -> bool {
    let name = file.file_stem().unwrap_or_default().to_string_lossy();
    name.strip_prefix(stem).is_some_and(|rest| rest.is_empty() || rest.starts_with(" (") && rest.ends_with(')'))
}

fn checksum(content: &[u8]) -> String {
    Sha256::digest(content).iter().map(|b| format!("{b:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(file: PathBuf, title: &str) -> Entry {
        Entry { file, artist: Some("Artist".into()), title: title.into(), seconds: Some(61.6) }
    }

    /// The way this system writes a path.
    fn native(path: &str) -> String {
        path.replace('/', std::path::MAIN_SEPARATOR_STR)
    }

    #[test]
    fn a_list_is_written_with_relative_paths() {
        let root = Path::new("/music/crate");
        let entries = [
            entry(root.join("Artist - One.aiff"), "One"),
            entry(root.join("House").join("Åre 音.mp3"), "Two\nlines"),
            Entry { artist: None, seconds: None, ..entry(native("/Volumes/usb/3.mp3").into(), "Three") },
        ];
        assert_eq!(
            text(&entries, &root.join(FOLDER)),
            native(
                "#EXTM3U\n#EXTINF:62,Artist - One\n../Artist - One.aiff\n\
                 #EXTINF:62,Artist - Two lines\n../House/Åre 音.mp3\n\
                 #EXTINF:-1,Three\n/Volumes/usb/3.mp3\n"
            )
        );
    }

    #[cfg(windows)]
    #[test]
    fn a_drive_is_not_a_place() {
        let from = |file: &str| relative(Path::new(file), Path::new(r"C:\Music\Playlists"));
        assert_eq!(from(r"C:\Music\House\1.mp3"), Path::new(r"..\House\1.mp3"));
        for elsewhere in [r"C:\Users\sam\2.mp3", r"D:\Music\3.mp3", r"\\nas\music\4.mp3"] {
            assert_eq!(from(elsewhere), Path::new(elsewhere));
        }
    }

    #[test]
    fn only_its_own_files_are_written_again() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("music");
        let history = History::at(dir.path().join("history.jsonl"));
        let save = |title: &str, source: &str, songs: &[&str]| {
            let entries: Vec<_> = songs.iter().map(|s| entry(root.join(format!("{s}.mp3")), s)).collect();
            super::save(&root, title, source, &entries, &history).unwrap()
        };
        let read = |path: &Path| std::fs::read_to_string(path).unwrap();
        std::fs::create_dir_all(root.join(FOLDER)).unwrap();
        std::fs::write(root.join("Playlists/Warm: up.m3u8".replace(':', "_")), "mine").unwrap();

        // Somebody else has a list by that name.
        let first = save("Warm: up", "a", &["1"]);
        assert!(first.ends_with("Playlists/Warm_ up (2).m3u8"));
        assert_eq!(save("Warm: up", "a", &["1", "2"]), first, "the same list again");
        assert!(read(&first).contains(&native("../2.mp3")));
        let other = save("Warm: up", "b", &["9"]);
        assert!(other.ends_with("Warm_ up (3).m3u8"), "another list with the same name");

        // It was changed by hand, so it is not ours any more.
        std::fs::write(&first, read(&first) + "# my own remark\n").unwrap();
        let next = save("Warm: up", "a", &["1", "2", "3"]);
        assert!(next != first && read(&first).contains("my own remark"));
        assert_eq!(save("Warm: up", "a", &["1"]), next);
        // Thrown away: then it comes back under its own name.
        std::fs::remove_file(&next).unwrap();
        assert_eq!(save("Warm: up", "a", &["1"]), next);
        // The list got another name.
        assert!(save("Peak time", "a", &["1"]).ends_with("Playlists/Peak time.m3u8"));
        assert!(next.exists());
        assert_eq!(read(&root.join("Playlists/Warm_ up.m3u8")), "mine");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            for path in [&next, &other] {
                assert_eq!(std::fs::metadata(path).unwrap().permissions().mode() & 0o777, 0o644);
            }
        }
    }
}
