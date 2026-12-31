//! File operations that must not go wrong halfway: private files, atomic writes
//! and moving finished audio into a library that may live on a network volume.

use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use tempfile::{PathPersistError, TempPath};

use crate::error::{Error, Result};

pub fn ensure_private_dir(dir: &Path) -> Result<()> {
    fs::create_dir_all(dir).map_err(Error::io(format!("could not create {}", dir.display())))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700))
            .map_err(Error::io(format!("could not protect {}", dir.display())))?;
    }
    Ok(())
}

/// Write a file only the current user can read, atomically: readers see either the
/// old content or the new content, never a half-written file.
pub fn write_private(path: &Path, content: &[u8]) -> Result<()> {
    let context = || format!("could not write {}", path.display());
    let dir = path.parent().ok_or_else(|| Error::invalid("path has no parent folder"))?;
    // `tempfile` creates the file with mode 0600 and removes it again on failure.
    let mut tmp =
        tempfile::Builder::new().prefix(".crate-").suffix(".tmp").tempfile_in(dir).map_err(Error::io(context()))?;
    tmp.write_all(content).map_err(Error::io(context()))?;
    tmp.as_file().sync_all().map_err(Error::io(context()))?;
    tmp.persist(path).map_err(|e| Error::Io { context: context(), source: e.error })?;
    Ok(())
}

/// Explain why a download folder cannot be used, in words that point at the fix.
pub fn check_download_dir(dir: &Path) -> Result<()> {
    if !dir.is_absolute() {
        return Err(Error::invalid(format!("the download folder must be a full path, got “{}”", dir.display())));
    }
    if let Some(volume) = missing_volume(dir) {
        return Err(Error::invalid(format!(
            "The drive “{volume}” is not connected, so {} cannot be used. Connect it or choose another folder.",
            dir.display()
        )));
    }
    fs::create_dir_all(dir).map_err(Error::io(format!("The download folder {} is not usable", dir.display())))?;
    // Creating a file is the only reliable writability test on network shares.
    tempfile::Builder::new()
        .prefix(".crate-write-test-")
        .tempfile_in(dir)
        .map_err(Error::io(format!("Crate may not write to {}", dir.display())))?;
    Ok(())
}

/// On macOS a disconnected drive simply disappears from `/Volumes`. Creating the
/// folder there would silently fill the system disk, or fail with a bare
/// "permission denied".
fn missing_volume(dir: &Path) -> Option<String> {
    if !cfg!(target_os = "macos") {
        return None;
    }
    let mut parts = dir.strip_prefix("/Volumes").ok()?.components();
    let name = parts.next()?.as_os_str().to_string_lossy().into_owned();
    (!Path::new("/Volumes").join(&name).exists()).then_some(name)
}

/// Move a finished file into the library under `stem.ext`, never overwriting
/// anything: a clash gets a " (2)" suffix.
///
/// It appears under that name in one go. DJ software that watches the folder reads a new
/// file once, right away, and remembers what it saw. Across volumes the data is therefore
/// first copied to a hidden temporary name next to its destination and synced; an unplugged
/// drive or a crash cannot leave behind something that looks like a finished track either.
pub fn move_into_library(src: &Path, dir: &Path, stem: &str, ext: &str) -> Result<PathBuf> {
    fs::create_dir_all(dir).map_err(Error::io(format!("could not create {}", dir.display())))?;

    let copy = if same_volume(src, dir) {
        None
    } else {
        let mut part = tempfile::Builder::new()
            .prefix(".crate-")
            .suffix(".part")
            .tempfile_in(dir)
            .map_err(Error::io(format!("could not write to {}", dir.display())))?;
        let context = || format!("could not copy the finished track to {}", dir.display());
        let mut input = fs::File::open(src).map_err(Error::io(context()))?;
        io::copy(&mut input, part.as_file_mut()).map_err(Error::io(context()))?;
        part.as_file().sync_all().map_err(Error::io(context()))?;
        Some(part.into_temp_path())
    };
    let target = take_free_name(copy.as_deref().unwrap_or(src), dir, stem, ext)?;
    if copy.is_some() {
        let _ = fs::remove_file(src);
    }
    Ok(target)
}

/// Replace a file that other programs read. They see either the old or the new content.
pub fn write_public(path: &Path, content: &[u8]) -> Result<()> {
    write_private(path, content)?;
    make_public(path);
    Ok(())
}

/// Write a file for other programs to read, next to what is there already.
pub fn write_new(dir: &Path, stem: &str, ext: &str, content: &[u8]) -> Result<PathBuf> {
    let context = || format!("could not write to {}", dir.display());
    fs::create_dir_all(dir).map_err(Error::io(context()))?;
    let mut tmp =
        tempfile::Builder::new().prefix(".crate-").suffix(".tmp").tempfile_in(dir).map_err(Error::io(context()))?;
    tmp.write_all(content).map_err(Error::io(context()))?;
    take_free_name(&tmp.into_temp_path(), dir, stem, ext)
}

/// Move a file to the first name nothing has yet. Two parallel downloads can never end up
/// with the same one.
fn take_free_name(from: &Path, dir: &Path, stem: &str, ext: &str) -> Result<PathBuf> {
    make_public(from);
    for n in 1..1000 {
        let name = if n == 1 { format!("{stem}.{ext}") } else { format!("{stem} ({n}).{ext}") };
        let target = dir.join(name);
        match rename_new(from, &target) {
            Ok(()) => return Ok(target),
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
            Err(source) => return Err(Error::Io { context: format!("could not save {}", target.display()), source }),
        }
    }
    Err(Error::invalid(format!("too many files named “{stem}”")))
}

/// Temporary files are private; a music library should follow normal permissions.
fn make_public(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o644));
    }
    #[cfg(not(unix))]
    let _ = path;
}

/// Rename a file, unless the new name is taken.
fn rename_new(from: &Path, to: &Path) -> io::Result<()> {
    let taken = || fs::symlink_metadata(to).is_ok();
    let Err(PathPersistError { error, path }) = TempPath::try_from_path(from)?.persist_noclobber(to) else {
        return Ok(());
    };
    // It is not there to be thrown away; this was only to borrow the way it is moved.
    let from = path.keep()?;
    if error.kind() == io::ErrorKind::AlreadyExists || taken() {
        return Err(io::ErrorKind::AlreadyExists.into());
    }
    // Not every drive can do this in one step: exFAT and many network drives cannot. Then
    // look first, one at a time.
    static TURN: Mutex<()> = Mutex::new(());
    let _turn = TURN.lock().unwrap_or_else(|e| e.into_inner());
    if taken() { Err(io::ErrorKind::AlreadyExists.into()) } else { fs::rename(from, to) }
}

#[cfg(unix)]
fn same_volume(a: &Path, b: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    matches!((fs::metadata(a), fs::metadata(b)), (Ok(x), Ok(y)) if x.dev() == y.dev())
}

#[cfg(not(unix))]
fn same_volume(a: &Path, b: &Path) -> bool {
    let root = |p: &Path| p.canonicalize().ok().and_then(|p| p.components().next().map(|c| c.as_os_str().to_owned()));
    matches!((root(a), root(b)), (Some(x), Some(y)) if x == y)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn private_files_are_private_and_atomic() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("secret.json");
        write_private(&path, b"one").unwrap();
        write_private(&path, b"two").unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"two");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1, "no temp files left behind");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        }
    }

    #[test]
    fn library_moves_never_overwrite() {
        let dir = tempfile::tempdir().unwrap();
        let lib = dir.path().join("lib");
        let mut seen = Vec::new();
        for body in ["a", "b", "c"] {
            let src = dir.path().join("src.mp3");
            fs::write(&src, body).unwrap();
            seen.push(move_into_library(&src, &lib, "Artist - Title", "mp3").unwrap());
            assert!(!src.exists());
        }
        let names: Vec<_> = seen.iter().map(|p| p.file_name().unwrap().to_str().unwrap().to_owned()).collect();
        assert_eq!(names, ["Artist - Title.mp3", "Artist - Title (2).mp3", "Artist - Title (3).mp3"]);
        assert_eq!(fs::read(&seen[0]).unwrap(), b"a");
        assert_eq!(fs::read(&seen[2]).unwrap(), b"c");
        assert_eq!(fs::read_dir(&lib).unwrap().count(), 3, "no .part files left behind");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(fs::metadata(&seen[0]).unwrap().permissions().mode() & 0o777, 0o644);
        }
        // A link that leads nowhere is still somebody's.
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink("nowhere", lib.join("Link.mp3")).unwrap();
            let src = dir.path().join("src.mp3");
            fs::write(&src, "d").unwrap();
            assert!(move_into_library(&src, &lib, "Link", "mp3").unwrap().ends_with("Link (2).mp3"));
        }
    }

    #[test]
    fn a_failed_move_leaves_the_file_where_it_was() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src.mp3");
        fs::write(&src, "x").unwrap();
        let name = "x".repeat(400);
        assert!(move_into_library(&src, &dir.path().join("lib"), &name, "mp3").is_err());
        assert_eq!(fs::read(&src).unwrap(), b"x");
    }

    /// Programs like rekordbox and Tangle look at a file the moment it appears.
    #[test]
    fn a_file_appears_complete() {
        let dir = tempfile::tempdir().unwrap();
        let lib = dir.path().join("lib");
        fs::create_dir(&lib).unwrap();
        let done = std::sync::atomic::AtomicBool::new(false);
        std::thread::scope(|scope| {
            let watcher = scope.spawn(|| {
                let mut looks = 0;
                while !done.load(std::sync::atomic::Ordering::Relaxed) {
                    for entry in fs::read_dir(&lib).unwrap().flatten() {
                        let size = entry.metadata().map_or(4, |m| m.len());
                        assert_eq!(size, 4, "{:?} was there before its content", entry.path());
                    }
                    looks += 1;
                }
                looks
            });
            for n in 0..300 {
                let src = dir.path().join(format!("{n}.tmp"));
                fs::write(&src, "full").unwrap();
                move_into_library(&src, &lib, &format!("Song {}", n % 100), "aiff").unwrap();
            }
            done.store(true, std::sync::atomic::Ordering::Relaxed);
            assert!(watcher.join().unwrap() > 0);
        });
        assert_eq!(fs::read_dir(&lib).unwrap().count(), 300);
    }

    #[test]
    fn relative_download_dirs_are_refused() {
        assert!(check_download_dir(Path::new("music")).is_err());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_disconnected_drive_is_named() {
        let err = check_download_dir(Path::new("/Volumes/crate-test-not-there/library")).unwrap_err();
        assert!(err.to_string().contains("“crate-test-not-there” is not connected"), "{err}");
        assert!(!Path::new("/Volumes/crate-test-not-there").exists());
    }
}
