//! A file with one line of JSON per record. New ones are only added at the end, so that
//! nothing gets lost and it does not matter how long the file is.

use std::io::{ErrorKind, Write};
use std::path::PathBuf;

use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::error::{Error, Result};
use crate::fsx::write_private;

pub struct Journal {
    path: PathBuf,
}

impl Journal {
    pub fn at(path: PathBuf) -> Self {
        Self { path }
    }

    /// Every record, oldest first, and whether the file could do with a cleaning.
    pub fn read<T: DeserializeOwned>(&self) -> (Vec<T>, bool) {
        let raw = std::fs::read(&self.path).unwrap_or_else(|err| {
            if err.kind() != ErrorKind::NotFound {
                tracing::warn!("could not read {}: {err}", self.path.display());
            }
            Vec::new()
        });
        let lines = raw.split(|byte| *byte == b'\n').filter(|line| !line.is_empty());
        // A line can be cut off if the computer went down halfway.
        let records: Vec<T> = lines.clone().filter_map(|line| serde_json::from_slice(line).ok()).collect();
        let damaged = records.len() < lines.count() || !matches!(raw.last(), None | Some(b'\n'));
        (records, damaged)
    }

    pub fn add<T: Serialize>(&self, records: &[T]) {
        if records.is_empty() {
            return;
        }
        let mut options = std::fs::OpenOptions::new();
        options.append(true).create(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let done = options.open(&self.path).and_then(|mut file| file.write_all(&lines(records)));
        if let Err(err) = done {
            tracing::warn!("could not write to {}: {err}", self.path.display());
        }
    }

    /// Start over with only these.
    pub fn replace<T: Serialize>(&self, records: &[T]) {
        if let Err(err) = write_private(&self.path, &lines(records)) {
            tracing::warn!("{err}");
        }
    }

    pub fn remove(&self) -> Result<()> {
        match std::fs::remove_file(&self.path) {
            Err(err) if err.kind() != ErrorKind::NotFound => {
                Err(Error::Io { context: format!("could not remove {}", self.path.display()), source: err })
            }
            _ => Ok(()),
        }
    }
}

fn lines<T: Serialize>(records: &[T]) -> Vec<u8> {
    let mut out = Vec::new();
    for record in records {
        if let Ok(line) = serde_json::to_vec(record) {
            out.extend(line);
            out.push(b'\n');
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_damaged_line_costs_only_itself() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("x.jsonl");
        let journal = Journal::at(path.clone());
        assert_eq!(journal.read::<u32>(), (vec![], false));
        journal.add(&[1, 2]);
        journal.add(&[3]);
        assert_eq!(journal.read::<u32>(), (vec![1, 2, 3], false));
        std::fs::write(&path, "1\n{bad\n3\n4").unwrap();
        assert_eq!(journal.read::<u32>(), (vec![1, 3, 4], true));
        journal.replace(&[5]);
        assert_eq!(journal.read::<u32>(), (vec![5], false));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        }
        journal.remove().unwrap();
        journal.remove().unwrap();
        assert!(!path.exists());
    }
}
