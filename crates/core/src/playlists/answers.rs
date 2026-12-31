//! What services said when Crate asked them for a track of another service, so that nobody is
//! asked the same thing twice. One song is often in many playlists, and a playlist that gets
//! one new song still has all the others in it.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Mutex, MutexGuard};

use serde::{Deserialize, Serialize};

use super::service::{Offer, Service};
use crate::journal::Journal;
use crate::matcher::CERTAIN;
use crate::util::now_ms;

const DAY: i64 = 24 * 60 * 60 * 1000;
/// What was found without a doubt hardly ever moves.
const KEEP: i64 = 180 * DAY;
/// What was not there, or not quite, may be by then. Catalogues grow.
pub const ASK_AGAIN: i64 = 14 * DAY;
/// The same for a user who wants to know now.
pub const A_WHILE: i64 = 60 * 60 * 1000;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Answer {
    from: Service,
    id: String,
    to: Service,
    /// When, in milliseconds.
    at: i64,
    /// Nothing, if it was not there.
    pub offer: Option<Offer>,
    /// The user said that this is another song.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub denied: bool,
}

impl Answer {
    /// The track that is called `id` at `from`, is this one at `to`.
    pub fn new(from: Service, id: &str, to: Service, offer: Option<Offer>) -> Self {
        Self { from, id: id.to_owned(), to, at: now_ms(), offer, denied: false }
    }

    pub fn deny(self) -> Self {
        Self { denied: true, ..self }
    }

    /// `patience` is how long to go by an answer that leaves something to be desired.
    fn is_good(&self, now: i64, patience: i64) -> bool {
        let certain = self.denied || self.offer.as_ref().is_some_and(|offer| offer.score >= CERTAIN);
        now - self.at < if certain { KEEP } else { patience }
    }
}

type Index = HashMap<(Service, Service), HashMap<String, Answer>>;

pub struct Answers {
    journal: Journal,
    /// Read when it is needed for the first time.
    index: Mutex<Option<Index>>,
}

impl Answers {
    pub fn at(path: PathBuf) -> Self {
        Self { journal: Journal::at(path), index: Mutex::default() }
    }

    fn lock(&self) -> MutexGuard<'_, Option<Index>> {
        let mut index = self.index.lock().unwrap_or_else(|e| e.into_inner());
        if index.is_none() {
            *index = Some(self.read());
        }
        index
    }

    fn read(&self) -> Index {
        let (all, damaged) = self.journal.read::<Answer>();
        let (lines, now) = (all.len(), now_ms());
        let mut index = Index::new();
        for answer in all {
            // The last word counts.
            index.entry((answer.from, answer.to)).or_default().insert(answer.id.clone(), answer);
        }
        index.values_mut().for_each(|answers| answers.retain(|_, answer| answer.is_good(now, ASK_AGAIN)));
        let good: Vec<_> = index.values().flat_map(HashMap::values).collect();
        if damaged || lines > good.len() * 2 + 200 {
            self.journal.replace(&good);
        }
        index
    }

    pub fn get(&self, from: Service, id: &str, to: Service, patience: i64) -> Option<Answer> {
        let index = self.lock();
        index.as_ref()?.get(&(from, to))?.get(id).filter(|answer| answer.is_good(now_ms(), patience)).cloned()
    }

    /// There is nothing left that these are for.
    pub fn forget(&self) {
        let mut index = self.lock();
        if let Err(err) = self.journal.remove() {
            tracing::warn!("{err}");
        }
        *index = Some(Index::new());
    }

    pub fn add(&self, answers: Vec<Answer>) {
        let mut index = self.lock();
        self.journal.add(&answers);
        if let Some(index) = index.as_mut() {
            for answer in answers {
                index.entry((answer.from, answer.to)).or_default().insert(answer.id.clone(), answer);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn answers_are_kept_as_long_as_they_are_good_for() {
        use Service::{Spotify, Tidal};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("matches.jsonl");
        let offer = |id: &str, score| {
            Some(Offer { id: id.into(), title: "T".into(), artist: None, duration: None, url: None, score })
        };
        let get = |answers: &Answers, id| answers.get(Spotify, id, Tidal, ASK_AGAIN).map(|answer| answer.offer);
        let answers = Answers::at(path.clone());
        assert_eq!(get(&answers, "a"), None);
        answers.add(vec![
            Answer::new(Spotify, "a", Tidal, offer("1", 0.95)),
            Answer::new(Spotify, "b", Tidal, offer("2", 0.7)),
            Answer::new(Spotify, "c", Tidal, None),
        ]);
        // A second look had something better.
        answers.add(vec![Answer::new(Spotify, "b", Tidal, offer("3", 0.9))]);
        assert!(answers.get(Tidal, "a", Spotify, ASK_AGAIN).is_none(), "this is about the other direction");
        answers.add(vec![Answer::new(Spotify, "d", Tidal, offer("4", 0.7)).deny()]);

        // After a restart, and a month later.
        let month = |mut answer: Answer| {
            answer.at -= 30 * DAY;
            answer
        };
        let (old, damaged) = Journal::at(path.clone()).read::<Answer>();
        assert!(!damaged);
        Journal::at(path.clone()).replace(&old.into_iter().map(month).collect::<Vec<_>>());
        let answers = Answers::at(path.clone());
        assert_eq!(get(&answers, "a"), Some(offer("1", 0.95)));
        assert_eq!(get(&answers, "b"), Some(offer("3", 0.9)));
        assert_eq!(get(&answers, "c"), None, "this may have come in by now");
        answers.add(vec![Answer::new(Spotify, "c", Tidal, None)]);
        assert_eq!(get(&answers, "c"), Some(None));
        assert!(answers.get(Spotify, "c", Tidal, 0).is_none(), "someone does not want to wait");
        assert!(answers.get(Spotify, "d", Tidal, 0).unwrap().denied, "but this is what they said themselves");
        answers.forget();
        assert_eq!((get(&answers, "a"), path.exists()), (None, false));
    }
}
