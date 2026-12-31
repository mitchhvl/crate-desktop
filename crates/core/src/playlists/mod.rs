//! Copying playlists from one service to another, and keeping them the same.
//!
//! First both lists are read and compared. What is missing is looked up at the other
//! service, the user checks the outcome, and only then is anything added. Crate never takes
//! a track out of a playlist.

mod answers;
mod collection;
mod memory;
mod round;
mod service;
#[cfg(test)]
mod tests;

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use tokio::sync::{Notify, Semaphore, SemaphorePermit};
use tokio::task::{JoinHandle, JoinSet};
use tokio_util::sync::CancellationToken;

use crate::core::Core;
use crate::error::{Blame, Error, Result};
use crate::matcher::{self, CERTAIN, Index, is_isrc};
use crate::model::TrackMeta;
use crate::tidal;
use crate::util::now_ms;

use answers::{Answer, Answers};
pub use collection::{Collection, Hits, Progress};
use memory::{Links, Marks, Memory, Pair};
pub use memory::{PairId, PairView, Plan};
use round::Round;
pub use round::{Everything, Forecast, RoundChange, RoundView};
use service::{Contents, Track};
pub use service::{Offer, Place, Service};

pub type CopyId = u32;

/// What was read longer ago than this may have changed since.
const FRESH: Duration = Duration::from_secs(30);
/// Services take a moment before a playlist shows what was just added.
const SECOND_LOOK: Duration = Duration::from_secs(2);
/// After this many failures in a row, a service is out of order.
const HOPELESS: u32 = 5;
/// How often to cut a refused batch in two, to find the track that is the problem.
const MOST_CUTS: usize = 20;
const LONGEST_TITLE: usize = 100;
const NO_SEARCH: &str = "Crate may not search TIDAL, so it only finds songs of which it knows the code. Switch on \
                         “search.read” for your app in the TIDAL dashboard and choose “Ask TIDAL again” under \
                         Accounts → TIDAL to find the others.";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum CopyStatus {
    Queued,
    Reading,
    /// Looking up tracks at the other service.
    Matching,
    /// It is up to the user now.
    Review,
    Writing,
    Completed,
    Failed,
    Cancelled,
}

impl CopyStatus {
    fn is_running(self) -> bool {
        matches!(self, Self::Queued | Self::Reading | Self::Matching | Self::Writing)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum RowState {
    /// Not looked up yet.
    Waiting,
    /// In the other playlist already.
    Present,
    Found,
    /// The other service has something that looks like it.
    Doubtful,
    Missing,
    /// Left out by the user, or taken out of the other playlist after it had been copied.
    Skipped,
    /// The service gave no answer, or did not take it.
    Failed,
    Added,
}

/// What the user wants to have copied.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Order {
    /// Link to the playlist.
    pub from: String,
    pub to: Service,
    /// Link to the playlist it goes to. Without one, Crate makes a new one.
    #[serde(default)]
    pub playlist: Option<String>,
    #[serde(default)]
    pub both_ways: bool,
}

/// How many tracks there are in each state.
pub type Counts = BTreeMap<RowState, usize>;

#[derive(Debug, Clone, Serialize)]
pub struct CopyView {
    pub id: CopyId,
    pub from: Place,
    pub service: Service,
    /// `None` until the new playlist has been made.
    pub to: Option<Place>,
    pub both_ways: bool,
    /// One of many that are done in one go.
    pub round: bool,
    pub status: CopyStatus,
    /// 0–100, for the step it is at.
    pub progress: f64,
    /// Tracks read so far.
    pub read: usize,
    pub counts: Counts,
    /// The same for tracks that go from the second playlist to the first.
    pub back: Counts,
    pub note: Option<String>,
    pub error: Option<String>,
    pub created_at: i64,
    pub finished_at: Option<i64>,
}

#[derive(Debug, Clone, Serialize)]
pub struct RowView {
    pub index: usize,
    /// Goes from the second playlist to the first.
    pub back: bool,
    pub title: String,
    pub artist: Option<String>,
    pub duration: Option<f64>,
    pub url: Option<String>,
    pub state: RowState,
    /// What it is at the other service.
    pub offer: Option<Offer>,
    pub error: Option<String>,
}

/// Rows that changed.
#[derive(Debug, Serialize)]
pub struct RowChanges {
    pub copy: CopyId,
    /// These are all rows there are, in place of the ones before.
    pub all: bool,
    pub rows: Vec<RowView>,
}

#[derive(Debug, Default)]
pub struct Changes {
    pub copies: Vec<CopyView>,
    pub removed: Vec<CopyId>,
    pub rows: Vec<RowChanges>,
}

struct Row {
    back: bool,
    id: Option<String>,
    meta: TrackMeta,
    state: RowState,
    offer: Option<Offer>,
    error: Option<String>,
}

impl Row {
    fn new(track: &Track, back: bool) -> Self {
        Self {
            back,
            id: track.id.clone(),
            meta: track.meta.clone(),
            state: RowState::Waiting,
            offer: None,
            error: None,
        }
    }

    fn can_be_added(&self) -> bool {
        use RowState::*;
        self.offer.is_some() && matches!(self.state, Found | Doubtful | Skipped | Failed)
    }

    /// What it is called in the first list, and in the second.
    fn link(&self) -> Option<(String, String)> {
        let (own, other) = (self.id.clone()?, self.offer.as_ref()?.id.clone());
        Some(if self.back { (other, own) } else { (own, other) })
    }

    /// The track itself under another id, for when that is all that is known about it there.
    fn known_as(&self, id: &str, page: Option<String>) -> Offer {
        Offer {
            id: id.to_owned(),
            title: self.meta.title.clone(),
            artist: self.meta.artist(),
            duration: self.meta.duration,
            url: page,
            score: 1.0,
        }
    }

    fn view(&self, index: usize) -> RowView {
        RowView {
            index,
            back: self.back,
            title: self.meta.title.clone(),
            artist: self.meta.artist(),
            duration: self.meta.duration,
            url: self.meta.link.clone(),
            state: self.state,
            offer: self.offer.clone(),
            error: self.error.clone(),
        }
    }
}

/// What a playlist had in it when it was last read.
#[derive(Default)]
struct List {
    ids: HashSet<String>,
    total: usize,
    read_at: Option<Instant>,
}

impl List {
    fn of(contents: &Contents) -> Self {
        Self {
            ids: contents.tracks.iter().filter_map(|t| t.id.clone()).collect(),
            total: contents.about.total.unwrap_or(contents.tracks.len()),
            read_at: Some(Instant::now()),
        }
    }
}

struct Copying {
    from: Place,
    service: Service,
    to: Option<Place>,
    both_ways: bool,
    /// Add what is certain without asking.
    automatic: bool,
    /// When the round began that this is a part of.
    round: Option<i64>,
    /// The user sees it as a copy from the second to the first.
    turned: bool,
    status: CopyStatus,
    progress: f64,
    read: usize,
    rows: Vec<Row>,
    /// Rows the window has not heard about; everything if they are all new.
    changed: BTreeSet<usize>,
    all_new: bool,
    /// The first playlist and the second.
    lists: [List; 2],
    /// How the services marked them just before they were read.
    marks: Marks,
    /// Was anything added to them since?
    grew: [bool; 2],
    links: Links,
    declined: Links,
    /// How many tracks there were to look up, and how many of them are done.
    lookups: (usize, usize),
    note: Option<String>,
    error: Option<String>,
    /// Will others run into the same error?
    blame: Blame,
    /// Counts how often this was started, so that what is left of an earlier attempt cannot
    /// get in the way.
    run: u32,
    cancel: CancellationToken,
    created_at: i64,
    finished_at: Option<i64>,
}

impl Copying {
    fn new(from: Place, service: Service, to: Option<Place>, both_ways: bool) -> Self {
        Self {
            from,
            service,
            to,
            both_ways,
            automatic: false,
            round: None,
            turned: false,
            status: CopyStatus::Queued,
            progress: 0.0,
            read: 0,
            rows: Vec::new(),
            changed: BTreeSet::new(),
            all_new: false,
            lists: Default::default(),
            marks: Marks::default(),
            grew: [false; 2],
            links: Links::new(),
            declined: Links::new(),
            lookups: (0, 0),
            note: None,
            error: None,
            blame: Blame::One,
            run: 0,
            cancel: CancellationToken::new(),
            created_at: now_ms(),
            finished_at: None,
        }
    }

    fn is_between(&self, from: &Place, to: &Place) -> bool {
        let ours = self.to.as_ref();
        (self.from.is(from) && ours.is_some_and(|o| o.is(to))) || (self.from.is(to) && ours.is_some_and(|o| o.is(from)))
    }

    /// Does the other one do the same? If both would make a new playlist, there would be two.
    fn is_like(&self, other: &Self) -> bool {
        match &other.to {
            Some(to) => self.is_between(&other.from, to),
            None => self.to.is_none() && self.service == other.service && self.from.is(&other.from),
        }
    }

    /// Where tracks in this direction go.
    fn target(&mut self, back: bool) -> &mut List {
        &mut self.lists[usize::from(!back)]
    }

    /// Get hold of a row to change it.
    fn row(&mut self, index: usize) -> &mut Row {
        self.changed.insert(index);
        &mut self.rows[index]
    }

    fn any(&self, states: &[RowState]) -> bool {
        self.rows.iter().any(|r| states.contains(&r.state))
    }

    /// Take in what the other service had to say about a track.
    fn settle(&mut self, index: usize, result: Result<Option<Offer>>) {
        use RowState::*;
        let row = &mut self.rows[index];
        (row.offer, row.error) = (None, None);
        row.state = match result {
            Err(err) => {
                row.error = Some(err.to_string());
                Failed
            }
            Ok(None) => Missing,
            Ok(Some(offer)) => {
                let there = self.lists[usize::from(!row.back)].ids.contains(&offer.id);
                let certain = offer.score >= CERTAIN;
                row.offer = Some(offer);
                if there && certain {
                    Present
                } else if there {
                    // What comes closest is there on its own account: another version.
                    row.offer = None;
                    Missing
                } else if row.link().is_some_and(|link| self.declined.contains(&link)) {
                    Skipped
                } else if certain {
                    Found
                } else {
                    Doubtful
                }
            }
        };
        self.changed.insert(index);
        self.lookups.1 += 1;
        self.progress = 100.0 * self.lookups.1 as f64 / self.lookups.0.max(1) as f64;
    }

    /// What to remember about the track in this row, for other playlists it is in.
    fn answer(&self, index: usize, offer: Option<Offer>) -> Option<Answer> {
        let row = self.rows.get(index)?;
        let (own, other) = (self.from.service, self.service);
        let (own, other) = if row.back { (other, own) } else { (own, other) };
        Some(Answer::new(own, row.id.as_deref()?, other, offer))
    }

    /// The chosen tracks that go in this direction, each of them once.
    fn additions(&mut self, back: bool, chosen: &BTreeSet<usize>) -> Vec<(usize, String)> {
        let mut seen = self.target(back).ids.clone();
        let mut out = Vec::new();
        for &index in chosen {
            let Some(row) = self.rows.get(index).filter(|r| r.back == back && r.can_be_added()) else { continue };
            let Some(id) = row.offer.as_ref().map(|o| o.id.clone()) else { continue };
            if seen.insert(id.clone()) {
                out.push((index, id));
            } else {
                self.row(index).state = RowState::Present;
            }
        }
        out
    }

    /// What to remember about these two playlists.
    fn pair(&self) -> Option<Pair> {
        use RowState::*;
        let same = self.rows.iter().filter(|r| matches!(r.state, Present | Added));
        // The marks say that there is nothing left to do here. That is not true with open ends,
        // and the mark of a playlist that was added to has changed by now.
        let done = !self.any(&[Waiting, Found, Doubtful, Failed]);
        let mark = |side: usize| self.marks[side].clone().filter(|_| done && !self.grew[side]);
        let pair = Pair {
            id: 0,
            from: self.from.clone(),
            to: self.to.clone()?,
            both_ways: self.both_ways,
            links: self.links.iter().cloned().chain(same.filter_map(Row::link)).collect(),
            declined: self.declined.clone(),
            marks: [mark(0), mark(1)],
            synced_at: now_ms(),
        };
        Some(if self.turned { pair.turned() } else { pair })
    }

    fn view(&self, id: CopyId) -> CopyView {
        let count = |back: bool| {
            let mut counts = Counts::new();
            for row in self.rows.iter().filter(|r| r.back == back) {
                *counts.entry(row.state).or_default() += 1;
            }
            counts
        };
        CopyView {
            id,
            from: self.from.clone(),
            service: self.service,
            to: self.to.clone(),
            both_ways: self.both_ways,
            round: self.round.is_some(),
            status: self.status,
            progress: self.progress,
            read: self.read,
            counts: count(false),
            back: count(true),
            note: self.note.clone(),
            error: self.error.clone(),
            created_at: self.created_at,
            finished_at: self.finished_at,
        }
    }

    fn all_rows(&self) -> Vec<RowView> {
        self.rows.iter().enumerate().map(|(i, r)| r.view(i)).collect()
    }
}

/// One attempt at a copy.
#[derive(Clone, Copy)]
struct Run {
    copy: CopyId,
    nr: u32,
}

enum Step {
    /// Read and compare both lists, and look up what is missing.
    Compare,
    /// Only look up what is still waiting.
    LookUp,
    Add(BTreeSet<usize>),
}

#[derive(Default)]
struct State {
    copies: BTreeMap<CopyId, Copying>,
    last_id: CopyId,
    dirty: BTreeSet<CopyId>,
    removed: Vec<CopyId>,
    /// Copies whose rows are on screen.
    watched: HashSet<CopyId>,
    /// Many playlists in one go, now or the last time.
    round: Option<Round>,
    round_changed: bool,
}

impl State {
    fn take_off(&mut self, id: CopyId) {
        if self.copies.remove(&id).is_some() {
            self.dirty.remove(&id);
            self.watched.remove(&id);
            self.removed.push(id);
        }
    }

    /// Take off what is left of a round. What the user still has to decide can stay.
    fn clear_round(&mut self, open_too: bool) {
        let over = |c: &Copying| !c.status.is_running() && (open_too || c.status != CopyStatus::Review);
        let old: Vec<_> = self.copies.iter().filter(|(_, c)| c.round.is_some() && over(c)).map(|(id, _)| *id).collect();
        old.into_iter().for_each(|id| self.take_off(id));
    }
}

pub struct Copier {
    core: Arc<Core>,
    memory: Memory,
    /// What is in the user's playlists.
    pub collection: Arc<Collection>,
    answers: Answers,
    state: Mutex<State>,
    /// At every service, one playlist at a time is filled. Until that has happened, there is no
    /// telling what others would have to add to it.
    turns: HashMap<Service, Semaphore>,
    /// The same for the adding itself, so that what the user confirmed does not have to wait
    /// for that.
    writers: HashMap<Service, Semaphore>,
    second_look: Duration,
    this: Weak<Copier>,
}

fn busy() -> Error {
    Error::invalid("Crate is still working on this playlist.")
}

impl Copier {
    pub fn new(core: Arc<Core>) -> Arc<Self> {
        Self::with_pause(core, SECOND_LOOK)
    }

    fn with_pause(core: Arc<Core>, second_look: Duration) -> Arc<Self> {
        Arc::new_cyclic(|this| Self {
            memory: Memory::open(core.paths.playlists()),
            collection: Arc::new(Collection::at(core.paths.collection())),
            answers: Answers::at(core.paths.matches()),
            core,
            state: Mutex::default(),
            turns: Service::ALL.map(|service| (service, Semaphore::new(1))).into(),
            writers: Service::ALL.map(|service| (service, Semaphore::new(1))).into(),
            second_look,
            this: this.clone(),
        })
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    // ---- What the user can do ----------------------------------------------------------

    /// Compare two playlists. Nothing changes until the user confirms what comes out of it.
    pub async fn start(&self, order: &Order) -> Result<CopyId> {
        let from = self.memory.recognise(Place::parse(&order.from)?);
        let to = match &order.playlist {
            Some(link) => {
                let to = self.memory.recognise(Place::parse(link)?);
                if to.service != order.to || to.id.is_none() {
                    return Err(to.read_only());
                }
                if to.is(&from) {
                    return Err(Error::invalid("That is the same playlist twice."));
                }
                Some(to)
            }
            None => None,
        };
        // Better to hear this now than after a minute of comparing.
        order.to.may_change(&self.core).await?;
        if order.both_ways {
            if from.id.is_none() {
                return Err(from.read_only());
            }
            from.service.may_change(&self.core).await?;
        }
        self.begin(Copying::new(from, order.to, to, order.both_ways)).map(|(id, _)| id)
    }

    /// Bring two playlists that belong together up to date, whether they have changed or not.
    pub fn sync(&self, pair: PairId) -> Result<CopyId> {
        let Pair { from, to, both_ways, .. } = self.memory.get(pair)?;
        let copying = Copying::new(from, to.service, Some(to), both_ways);
        self.begin(Copying { automatic: true, ..copying }).map(|(id, _)| id)
    }

    /// Returns the task that does it, unless one was at it already.
    fn begin(&self, copying: Copying) -> Result<(CopyId, Option<JoinHandle<()>>)> {
        let id = {
            let mut state = self.lock();
            let known = state.copies.iter().find(|(_, known)| known.is_like(&copying));
            if let Some((id, status)) = known.map(|(id, known)| (*id, known.status)) {
                if status.is_running() {
                    return Ok((id, None));
                }
                // This one takes its place.
                state.take_off(id);
            }
            state.last_id += 1;
            let id = state.last_id;
            state.copies.insert(id, copying);
            id
        };
        Ok((id, Some(self.run(id, Step::Compare)?)))
    }

    /// Add these tracks. The rest is left out, also the next time.
    pub fn confirm(&self, id: CopyId, chosen: &[usize]) -> Result<()> {
        let chosen: BTreeSet<_> = chosen.iter().copied().collect();
        let mut denied = Vec::new();
        {
            let mut state = self.lock();
            let copying = state.copies.get_mut(&id).ok_or(Error::NotFound("This playlist"))?;
            if copying.status.is_running() {
                return Err(busy());
            }
            let some = chosen.iter().any(|i| copying.rows.get(*i).is_some_and(Row::can_be_added));
            // Among many playlists, "none of these" is an answer too.
            if !some && copying.to.is_none() && copying.round.is_none() {
                return Err(Error::invalid("Choose at least one track."));
            }
            for index in 0..copying.rows.len() {
                let row = &copying.rows[index];
                if !row.can_be_added() {
                    continue;
                }
                let link = row.link();
                if row.state == RowState::Doubtful && !chosen.contains(&index) {
                    denied.extend(copying.answer(index, row.offer.clone()).map(Answer::deny));
                }
                if chosen.contains(&index) {
                    copying.row(index).state = RowState::Found;
                    link.map(|link| copying.declined.remove(&link));
                } else if copying.rows[index].state != RowState::Failed {
                    copying.row(index).state = RowState::Skipped;
                    link.map(|link| copying.declined.insert(link));
                }
            }
        }
        self.answers.add(denied);
        self.run(id, Step::Add(chosen)).map(drop)
    }

    /// Start over, or look up once more what a service gave no answer about.
    pub fn retry(&self, id: CopyId) -> Result<()> {
        let step = {
            let mut state = self.lock();
            let copying = state.copies.get_mut(&id).ok_or(Error::NotFound("This playlist"))?;
            // What was read back then may be old by now.
            copying.round = copying.round.map(|_| now_ms());
            match copying.status {
                status if status.is_running() => return Err(busy()),
                CopyStatus::Failed | CopyStatus::Cancelled => Step::Compare,
                _ => {
                    for index in 0..copying.rows.len() {
                        if copying.rows[index].state == RowState::Failed {
                            copying.row(index).state = RowState::Waiting;
                        }
                    }
                    Step::LookUp
                }
            }
        };
        self.run(id, step).map(drop)
    }

    pub fn cancel(&self, id: CopyId) -> Result<()> {
        let mut state = self.lock();
        let copying = state.copies.get_mut(&id).ok_or(Error::NotFound("This playlist"))?;
        copying.cancel.cancel();
        // What has been sent to a service has to be accounted for first.
        if copying.status.is_running() && copying.status != CopyStatus::Writing {
            copying.status = CopyStatus::Cancelled;
            copying.finished_at = Some(now_ms());
            state.dirty.insert(id);
        }
        drop(state);
        self.core.changed.notify_one();
        Ok(())
    }

    /// Take a copy off the list.
    pub fn remove(&self, id: CopyId) -> Result<()> {
        let mut state = self.lock();
        if state.copies.get(&id).is_some_and(|c| c.status == CopyStatus::Writing) {
            return Err(busy());
        }
        if let Some(copying) = state.copies.get(&id) {
            copying.cancel.cancel();
        }
        state.take_off(id);
        drop(state);
        self.core.changed.notify_one();
        Ok(())
    }

    /// Playlists that belong together, and services that are to have all of them.
    pub fn pairs(&self) -> (Vec<PairView>, Vec<Plan>) {
        (self.memory.list(), self.memory.plans())
    }

    /// The same, if anything changed since the last call.
    pub fn take_pairs(&self) -> Option<(Vec<PairView>, Vec<Plan>)> {
        self.memory.has_changed().then(|| self.pairs())
    }

    pub fn set_both_ways(&self, pair: PairId, both_ways: bool) -> Result<()> {
        self.memory.set_both_ways(pair, both_ways)?;
        self.core.changed.notify_one();
        Ok(())
    }

    /// Forget that two playlists belong together. The playlists themselves stay as they are.
    pub fn remove_pair(&self, pair: PairId) -> Result<()> {
        self.memory.remove(pair)?;
        self.tidy_up();
        self.core.changed.notify_one();
        Ok(())
    }

    /// Without playlists to keep the same, there is no need to know what tracks are called
    /// elsewhere.
    fn tidy_up(&self) {
        if self.memory.is_empty() {
            self.answers.forget();
        }
    }

    /// The playlists Crate made at a service.
    pub fn made_at(&self, service: Service) -> Vec<Place> {
        let mut out: Vec<Place> = Vec::new();
        for place in self.memory.list().into_iter().flat_map(|p| [p.from, p.to]) {
            if place.service == service && place.id.is_some() && !out.iter().any(|known| known.is(&place)) {
                out.push(place);
            }
        }
        out
    }

    // ---- Keeping the window up to date -------------------------------------------------

    pub fn list(&self) -> Vec<CopyView> {
        self.lock().copies.iter().map(|(id, c)| c.view(*id)).collect()
    }

    /// All rows of a copy. Changes to them are reported from now on.
    pub fn watch(&self, id: CopyId) -> Result<Vec<RowView>> {
        let mut state = self.lock();
        let copying = state.copies.get_mut(&id).ok_or(Error::NotFound("This playlist"))?;
        (copying.all_new, copying.changed) = (false, BTreeSet::new());
        let rows = copying.all_rows();
        state.watched.insert(id);
        Ok(rows)
    }

    pub fn unwatch(&self, id: CopyId) {
        self.lock().watched.remove(&id);
    }

    pub fn take_changes(&self) -> Option<Changes> {
        let mut state = self.lock();
        let State { copies, dirty, removed, watched, .. } = &mut *state;
        if dirty.is_empty() && removed.is_empty() {
            return None;
        }
        let mut changes = Changes { removed: std::mem::take(removed), ..Changes::default() };
        for id in std::mem::take(dirty) {
            let Some(copying) = copies.get_mut(&id) else { continue };
            changes.copies.push(copying.view(id));
            let (all, changed) = (std::mem::take(&mut copying.all_new), std::mem::take(&mut copying.changed));
            if watched.contains(&id) && (all || !changed.is_empty()) {
                let some = || changed.iter().filter_map(|i| Some(copying.rows.get(*i)?.view(*i))).collect();
                changes.rows.push(RowChanges { copy: id, all, rows: if all { copying.all_rows() } else { some() } });
            }
        }
        Some(changes)
    }

    pub fn active(&self) -> usize {
        let state = self.lock();
        let round = state.round.as_ref().is_some_and(|round| round.view.running);
        state.copies.values().filter(|c| c.status.is_running()).count().max(usize::from(round))
    }

    pub fn shutdown(&self) {
        self.collection.shutdown();
        let state = self.lock();
        state.copies.values().for_each(|copying| copying.cancel.cancel());
        if let Some(round) = &state.round {
            round.cancel.cancel();
        }
    }

    // ---- The work itself ---------------------------------------------------------------

    /// Change a copy, unless it was taken off the list or started again in the meantime.
    fn with<T>(&self, run: Run, change: impl FnOnce(&mut Copying) -> T) -> Option<T> {
        let mut state = self.lock();
        let copying = state.copies.get_mut(&run.copy).filter(|c| c.run == run.nr)?;
        let result = change(copying);
        state.dirty.insert(run.copy);
        drop(state);
        self.core.changed.notify_one();
        Some(result)
    }

    /// Take the next step in the background, and note how it went.
    fn run(&self, id: CopyId, step: Step) -> Result<JoinHandle<()>> {
        let this = self.this.upgrade().ok_or(Error::Cancelled)?;
        let cancel = CancellationToken::new();
        let nr = {
            let mut state = self.lock();
            let copying = state.copies.get_mut(&id).ok_or(Error::NotFound("This playlist"))?;
            copying.run += 1;
            copying.cancel = cancel.clone();
            copying.status = if matches!(step, Step::Add(_)) { CopyStatus::Writing } else { CopyStatus::Queued };
            (copying.progress, copying.error, copying.finished_at) = (0.0, None, None);
            let nr = copying.run;
            state.dirty.insert(id);
            nr
        };
        self.core.changed.notify_one();
        Ok(tokio::spawn(async move {
            let run = Run { copy: id, nr };
            let result = this.work(run, step, &cancel).await;
            this.with(run, |copying| {
                copying.finished_at = Some(now_ms());
                match result {
                    Ok(status) => copying.status = status,
                    Err(Error::Cancelled) => copying.status = CopyStatus::Cancelled,
                    Err(err) => {
                        tracing::warn!("copying a playlist to {}: {err}", copying.service.name());
                        // What was found is still good for another attempt.
                        let nothing = copying.rows.is_empty();
                        copying.status = if nothing { CopyStatus::Failed } else { CopyStatus::Review };
                        copying.blame = err.blame();
                        copying.error = Some(err.to_string());
                    }
                }
            });
        }))
    }

    async fn work(&self, run: Run, step: Step, cancel: &CancellationToken) -> Result<CopyStatus> {
        use RowState::*;
        let first = match step {
            Step::Add(chosen) => {
                self.write(run, &chosen, cancel).await?;
                return Ok(CopyStatus::Completed);
            }
            Step::Compare => true,
            Step::LookUp => false,
        };
        // Others wait until this one has been written too: they may be about the same list.
        let _turns = tokio::select! {
            () = cancel.cancelled() => return Err(Error::Cancelled),
            turns = self.prepare(run, first, cancel) => turns?,
        };
        let certain = self.with(run, |copying| {
            let found = copying.rows.iter().enumerate().filter(|(_, r)| r.state == Found).map(|(i, _)| i);
            copying.automatic.then(|| found.collect::<BTreeSet<_>>())
        });
        if let Some(certain) = certain.ok_or(Error::Cancelled)?.filter(|c| !c.is_empty()) {
            self.with(run, |copying| (copying.status, copying.progress) = (CopyStatus::Writing, 0.0));
            self.write(run, &certain, cancel).await?;
        }
        let open = self.with(run, |copying| copying.any(&[Found, Doubtful, Failed])).ok_or(Error::Cancelled)?;
        if open {
            return Ok(CopyStatus::Review);
        }
        self.remember(run);
        Ok(CopyStatus::Completed)
    }

    async fn prepare(&self, run: Run, first: bool, cancel: &CancellationToken) -> Result<Vec<SemaphorePermit<'_>>> {
        // Always in the same order, or two of them could be waiting for each other.
        let services = self.with(run, |copying| {
            let back = copying.both_ways.then_some(copying.from.service);
            back.into_iter().chain([copying.service]).collect::<BTreeSet<_>>()
        });
        let mut turns = Vec::new();
        for service in services.ok_or(Error::Cancelled)? {
            turns.push(self.turns[&service].acquire().await.map_err(|_| Error::Cancelled)?);
        }
        if first {
            self.compare(run, cancel).await?;
        }
        self.with(run, |copying| {
            let waiting = copying.rows.iter().filter(|r| r.state == RowState::Waiting).count();
            (copying.status, copying.progress, copying.lookups) = (CopyStatus::Matching, 0.0, (waiting, 0));
        });
        tokio::join!(self.look_up(run, false, cancel), self.look_up(run, true, cancel));
        Ok(turns)
    }

    /// Read both lists and see which tracks are in only one of them.
    async fn compare(&self, run: Run, cancel: &CancellationToken) -> Result<()> {
        let start = self.with(run, |copying| {
            copying.status = CopyStatus::Reading;
            (copying.read, copying.rows, copying.all_new) = (0, Vec::new(), true);
            (copying.from.clone(), copying.service, copying.to.clone(), copying.both_ways, copying.round)
        });
        let (from, service, to, both_ways, round) = start.ok_or(Error::Cancelled)?;
        service.may_change(&self.core).await?;
        if both_ways {
            from.service.may_change(&self.core).await?;
        }
        let counts = Mutex::new([0, 0]);
        let tell = |side: usize| {
            let counts = &counts;
            move |contents: &Contents| {
                let mut counts = counts.lock().unwrap_or_else(|e| e.into_inner());
                counts[side] = contents.tracks.len();
                self.with(run, |copying| copying.read = counts.iter().sum());
            }
        };
        // Among many playlists, those that did not change are not read again. When the user asks
        // for this one, they get a thorough look.
        let read = async |place: &Place, side: usize| match round {
            Some(since) => self.collection.read(&self.core, place, since, cancel, tell(side)).await,
            None => place.read(&self.core, cancel, tell(side)).await.map(|contents| (contents, None)),
        };
        let theirs = async {
            let Some(to) = &to else { return Ok(Default::default()) };
            let (contents, mark) = read(to, 1).await?;
            Ok((contents.complete(to.service)?, mark))
        };
        let ((mut ours, our_mark), (theirs, their_mark)) = tokio::try_join!(read(&from, 0), theirs)?;
        if both_ways {
            ours = ours.complete(from.service)?;
        }
        if ours.tracks.is_empty() && theirs.tracks.is_empty() && round.is_none() {
            return Err(Error::invalid("There is nothing in this playlist."));
        }
        let known = to.as_ref().and_then(|to| self.memory.between(&from, to));
        let (mut links, declined) = known.map(|k| (k.links, k.declined)).unwrap_or_default();
        // For thousands of tracks this takes a moment.
        let this = self.this.upgrade().ok_or(Error::Cancelled)?;
        let work = move || {
            let (own, other) = (from.service, service);
            let mut rows = missing(&ours.tracks, &theirs.tracks, false, &links, other);
            let doubles = ours.tracks.len() - rows.len();
            links.extend(rows.iter().filter(|r| r.state == RowState::Present).filter_map(Row::link));
            if both_ways {
                rows.extend(missing(&theirs.tracks, &ours.tracks, true, &links, own));
            }
            // What was not there the last time may be by now, if the user wants to know.
            let patience = if round.is_some() { answers::ASK_AGAIN } else { answers::A_WHILE };
            let mut known = this.recall(&rows, false, own, other, patience);
            known.extend(this.recall(&rows, true, other, own, patience));
            (ours, theirs, links, rows, doubles, known)
        };
        let done = tokio::task::spawn_blocking(work).await;
        let done = done.map_err(|_| Error::invalid("Could not compare the playlists."))?;
        let (mut ours, mut theirs, links, rows, doubles, known) = done;
        let doubles = (doubles > 0).then(|| format!("Tracks that are in there twice are copied once ({doubles})."));
        let notes: Vec<_> = [ours.about.note.take(), theirs.about.note.take(), doubles].into_iter().flatten().collect();
        self.with(run, |copying| {
            copying.lists = [List::of(&ours), List::of(&theirs)];
            copying.from.title = ours.about.title.or(copying.from.title.take());
            if let Some(to) = &mut copying.to {
                to.title = theirs.about.title.or(to.title.take());
            }
            copying.note = Some(notes.join(" ")).filter(|n| !n.is_empty());
            (copying.marks, copying.grew) = ([our_mark, their_mark], [false; 2]);
            (copying.links, copying.declined) = (links, declined);
            (copying.rows, copying.all_new) = (rows, true);
            for (index, offer, denied) in known {
                copying.settle(index, Ok(offer));
                if denied && copying.rows[index].state == RowState::Doubtful {
                    copying.row(index).state = RowState::Skipped;
                    copying.declined.extend(copying.rows[index].link());
                }
            }
        });
        Ok(())
    }

    /// What is known already about the tracks that go in this direction: from other playlists
    /// they are in, or from an earlier search. Also says what the user did not agree with.
    fn recall(
        &self,
        rows: &[Row],
        back: bool,
        own: Service,
        other: Service,
        patience: i64,
    ) -> Vec<(usize, Option<Offer>, bool)> {
        let mut same = None;
        let waiting = rows.iter().enumerate().filter(|(_, r)| r.back == back && r.state == RowState::Waiting);
        let known = |(index, row): (usize, &Row)| {
            let id = row.id.as_deref()?;
            let confirmed = same.get_or_insert_with(|| self.memory.same_tracks(own, other)).get(id);
            let answer = self.answers.get(own, id, other, patience);
            let Some(ids) = confirmed else { return answer.map(|answer| (index, answer.offer, answer.denied)) };
            // The user had no doubts about it.
            let same = answer.and_then(|answer| answer.offer).filter(|offer| ids.contains(&offer.id));
            let offer = same.map(|offer| Offer { score: 1.0, ..offer });
            Some((index, offer.or_else(|| Some(row.known_as(ids.last()?, other.track_page(ids.last()?)))), false))
        };
        waiting.filter_map(known).collect()
    }

    /// Look for the tracks that go in this direction. Problems end up with the tracks they
    /// are about, so that what was found is not lost.
    async fn look_up(&self, run: Run, back: bool, cancel: &CancellationToken) {
        let waiting = |copying: &Copying| -> Vec<(usize, TrackMeta)> {
            let rows = copying.rows.iter().enumerate();
            rows.filter(|(_, r)| r.back == back && r.state == RowState::Waiting)
                .map(|(i, r)| (i, r.meta.clone()))
                .collect()
        };
        let start = self.with(run, |copying| {
            let (own, other) = (copying.from.service, copying.service);
            let (own, other) = if back { (other, own) } else { (own, other) };
            let rows = waiting(copying);
            if own != other {
                return Some((other, rows));
            }
            // At the same service it can be taken as it is.
            for (index, _) in rows {
                let row = &copying.rows[index];
                let itself = row.id.as_deref().map(|id| row.known_as(id, row.meta.link.clone()));
                copying.settle(index, Ok(itself));
            }
            None
        });
        let Some((service, mut rows)) = start.flatten().filter(|(_, rows)| !rows.is_empty()) else { return };
        // Without searching, "not found" does not mean much.
        let thorough = service != Service::Tidal || self.core.tidal.can_search().await.unwrap_or(true);
        let take_in = |found: Vec<(usize, Result<Option<Offer>>)>| {
            let answers = self.with(run, |copying| {
                let known = |(index, result): &(usize, Result<Option<Offer>>)| {
                    let offer = result.as_ref().ok().filter(|offer| thorough || offer.is_some())?;
                    copying.answer(*index, offer.clone())
                };
                let answers: Vec<_> = found.iter().filter_map(known).collect();
                found.into_iter().for_each(|(index, result)| copying.settle(index, result));
                answers
            });
            self.answers.add(answers.unwrap_or_default());
        };

        let mut trouble = Trouble::default();
        if service == Service::Tidal {
            // TIDAL can look for twenty codes at once, which finds most tracks in no time.
            let coded: Vec<_> =
                rows.iter().filter(|(_, want)| want.isrc.as_deref().is_some_and(is_isrc)).cloned().collect();
            let core = self.core.clone();
            let ask = move |batch: Vec<(usize, TrackMeta)>| {
                let core = core.clone();
                async move {
                    let codes: Vec<_> = batch.iter().filter_map(|(_, want)| want.isrc.as_deref()).collect();
                    let found = core.tidal.by_codes(&codes).await;
                    (batch, found)
                }
            };
            let batches = coded.chunks(tidal::CODES).map(<[_]>::to_vec);
            side_by_side(batches, service.workers(), ask, |(batch, found)| {
                let go_on = trouble.go_on_with_tracks(&found);
                let hit = |(index, want): (usize, TrackMeta)| {
                    let same = found.as_ref().ok()?.iter().filter(|(_, meta)| meta.isrc == want.isrc).cloned();
                    let hit = matcher::best(&want, same, true).filter(|c| c.score >= CERTAIN)?;
                    Some((index, Ok(Some(service.offer(hit)))))
                };
                take_in(batch.into_iter().filter_map(hit).collect());
                go_on
            })
            .await;
            rows = self.with(run, |copying| waiting(copying)).unwrap_or_default();
        }

        if trouble.fatal.is_none() {
            let (core, cancel) = (self.core.clone(), cancel.clone());
            let ask = move |(index, want): (usize, TrackMeta)| {
                let (core, cancel) = (core.clone(), cancel.clone());
                async move { (index, service.find(&core, &want, &cancel).await) }
            };
            side_by_side(rows, service.workers(), ask, |(index, result)| {
                let go_on = trouble.go_on_with_tracks(&result);
                take_in(vec![(index, result)]);
                go_on
            })
            .await;
        }
        self.with(run, |copying| {
            let rest = waiting(copying);
            for (index, _) in &rest {
                let row = copying.row(*index);
                row.state = RowState::Failed;
                row.error = Some("Not looked up yet.".into());
            }
            if let Some(message) = trouble.fatal {
                (copying.error, copying.blame) = (Some(message), Blame::All);
            }
            if !thorough && copying.rows.iter().any(|r| r.back == back && r.state == RowState::Missing) {
                copying.note = Some(NO_SEARCH.to_owned());
            }
        });
    }

    /// Add tracks. A request that is on its way cannot be called back, so a wish to stop only
    /// counts in between.
    async fn write(&self, run: Run, chosen: &BTreeSet<usize>, cancel: &CancellationToken) -> Result<()> {
        let so_far = |copying: &mut Copying| {
            let added = copying.rows.iter().filter(|row| row.state == RowState::Added).count();
            (added, usize::from(copying.to.is_some()), copying.round.is_some())
        };
        let before = self.with(run, so_far);
        let there = self.fill(run, false, chosen, cancel).await;
        let back =
            if matches!(there, Err(Error::Cancelled)) { Ok(()) } else { self.fill(run, true, chosen, cancel).await };
        self.remember(run);
        if let (Some((had, was_there, true)), Some((has, is_there, _))) = (before, self.with(run, so_far)) {
            self.with_round(|view| {
                view.added += has.saturating_sub(had);
                view.made += is_there - was_there;
            });
        }
        there.and(back)
    }

    async fn fill(&self, run: Run, back: bool, chosen: &BTreeSet<usize>, cancel: &CancellationToken) -> Result<()> {
        let start = self.with(run, |copying| {
            let old = copying.target(back).read_at.is_none_or(|at| at.elapsed() > FRESH);
            let some = !copying.additions(back, chosen).is_empty();
            let (service, place) = if back {
                (copying.from.service, Some(copying.from.clone()))
            } else {
                (copying.service, copying.to.clone())
            };
            some.then(|| (service, place, copying.from.clone(), old))
        });
        let Some((service, place, source, old)) = start.flatten() else { return Ok(()) };
        let _writer = tokio::select! {
            () = cancel.cancelled() => return Err(Error::Cancelled),
            permit = self.writers[&service].acquire() => permit.map_err(|_| Error::Cancelled)?,
        };
        if let Some(place) = place.as_ref().filter(|_| old) {
            // The user took their time. In the meantime something may have been added.
            let now = place.read(&self.core, cancel, |_| ()).await?.complete(service)?;
            self.with(run, |copying| *copying.target(back) = List::of(&now));
        }
        let start = self.with(run, |copying| (copying.additions(back, chosen), copying.target(back).total));
        let (mut tracks, before) = start.ok_or(Error::Cancelled)?;
        let room = service.room().saturating_sub(before);
        if tracks.len() > room {
            tracks.truncate(room);
            let note = format!("There is room for {} tracks in a playlist on {}.", service.room(), service.name());
            self.with(run, |copying| copying.note = Some(note));
        }
        if tracks.is_empty() {
            return Ok(());
        }
        // From here on it is not what it was, however this ends.
        self.with(run, |copying| copying.grew[usize::from(!back)] = true);

        let mut added = 0;
        let place = match place {
            Some(place) => place,
            None => {
                let name = source.title.unwrap_or_else(|| format!("From {}", source.service.name()));
                let name: String = name.chars().take(LONGEST_TITLE).collect();
                let about = format!("Copied from {} with Crate", source.service.name());
                let ids: Vec<_> = tracks.iter().take(service.batch()).map(|(_, id)| id.clone()).collect();
                let (place, there) = service.create(&self.core, &name, &about, &ids).await?;
                added = there;
                self.with(run, |copying| {
                    copying.to = Some(place.clone());
                    copying.target(back).read_at = Some(Instant::now());
                    for (index, _) in &tracks[..there] {
                        copying.row(*index).state = RowState::Added;
                    }
                });
                // Whatever happens next, this playlist exists now.
                self.remember(run);
                place
            }
        };
        self.collection.touched(&place);

        let mut parts: VecDeque<_> = tracks[added..].chunks(service.batch()).collect();
        let mut cuts = 0;
        while let Some(part) = parts.pop_front() {
            if cancel.is_cancelled() {
                return Err(Error::Cancelled);
            }
            let ids: Vec<_> = part.iter().map(|(_, id)| id.clone()).collect();
            let result = place.add(&self.core, &ids).await;
            let error = match result {
                Ok(()) => None,
                // One track they do not want spoils the whole lot. Find out which it is.
                Err(err) if is_about_tracks(&err) && cuts < MOST_CUTS => {
                    cuts += 1;
                    if part.len() > 1 {
                        let (one, other) = part.split_at(part.len() / 2);
                        parts.push_front(other);
                        parts.push_front(one);
                        continue;
                    }
                    Some(err.to_string())
                }
                Err(err) => return Err(err),
            };
            if error.is_some() {
                self.not_there(run, part.iter().map(|(index, _)| *index));
            }
            self.with(run, |copying| {
                for (index, id) in part {
                    let row = copying.row(*index);
                    row.state = if error.is_none() { RowState::Added } else { RowState::Failed };
                    row.error.clone_from(&error);
                    if error.is_none() {
                        copying.target(back).ids.insert(id.clone());
                    }
                }
                let done = tracks.len() - parts.iter().map(|p| p.len()).sum::<usize>();
                copying.progress = 100.0 * done as f64 / tracks.len() as f64;
            });
        }
        let sent = tracks.iter().map(|(index, _)| *index).collect();
        self.check(run, &sent, back, &place, before, cancel).await;
        // Someone may have read it in the meantime.
        self.collection.touched(&place);
        Ok(())
    }

    /// These tracks may have been at the service once. The next time, Crate looks for others.
    fn not_there(&self, run: Run, rows: impl Iterator<Item = usize>) {
        let answers = self.with(run, |copying| rows.filter_map(|index| copying.answer(index, None)).collect());
        self.answers.add(answers.unwrap_or_default());
    }

    /// See whether everything arrived: not every service says so when it leaves something out.
    async fn check(
        &self,
        run: Run,
        sent: &BTreeSet<usize>,
        back: bool,
        place: &Place,
        before: usize,
        cancel: &CancellationToken,
    ) {
        let added = self.with(run, |copying| {
            let rows = sent.iter().map(|index| (*index, &copying.rows[*index]));
            let added = rows.filter(|(_, row)| row.state == RowState::Added);
            added.filter_map(|(index, row)| Some((index, row.offer.clone()?))).collect::<Vec<_>>()
        });
        let Some(added) = added.filter(|a| !a.is_empty()) else { return };
        let expected = before + added.len();
        let mut lost = Vec::new();
        for pause in [Duration::ZERO, self.second_look] {
            tokio::time::sleep(pause).await;
            let enough = Notify::new();
            let look = place.read(&self.core, cancel, |contents| {
                if contents.about.total.is_some_and(|total| total >= expected) {
                    enough.notify_one();
                }
            });
            let found = tokio::select! {
                () = enough.notified() => {
                    lost.clear();
                    break;
                }
                found = look => found,
            };
            match found {
                Ok(found) => lost = not_in(&added, &found.tracks),
                Err(err) => {
                    tracing::info!("could not read the playlist back: {err}");
                    let note = format!("Could not check whether everything arrived on {}.", place.service.name());
                    self.with(run, |copying| copying.note = Some(note));
                    return;
                }
            }
            if lost.is_empty() {
                break;
            }
        }
        self.with(run, |copying| {
            for index in &lost {
                let row = copying.row(*index);
                row.state = RowState::Failed;
                row.error = Some(format!("{} did not keep this track.", place.service.name()));
            }
            let list = copying.target(back);
            (list.total, list.read_at) = (expected - lost.len(), Some(Instant::now()));
        });
        self.not_there(run, lost.into_iter());
    }

    /// Note that these two belong together, so that they can be synced later on.
    fn remember(&self, run: Run) {
        let Some(pair) = self.with(run, |copying| copying.pair()).flatten() else { return };
        if let Err(err) = self.memory.save(pair) {
            tracing::warn!("could not remember these playlists: {err}");
        }
    }
}

/// How a service is holding up.
#[derive(Default)]
struct Trouble {
    in_a_row: u32,
    /// Why there is no point in going on.
    fatal: Option<String>,
}

impl Trouble {
    /// Is it any use to ask for the next playlist?
    fn go_on<T>(&mut self, result: &Result<T>) -> bool {
        let err = result.as_ref().err();
        self.count(err.map(Error::to_string).as_ref(), err.map_or(Blame::One, Error::blame));
        self.fatal.is_none()
    }

    /// And for the next track?
    fn go_on_with_tracks<T>(&mut self, result: &Result<T>) -> bool {
        let err = result.as_ref().err();
        let blame = match err {
            // What the user may not do with one, they may not do with any.
            Some(Error::Auth { .. }) => Blame::All,
            // There is something wrong if this happens to many of them.
            err => err.map_or(Blame::One, Error::blame).max(Blame::Unclear),
        };
        self.count(err.map(Error::to_string).as_ref(), blame);
        self.fatal.is_none()
    }

    /// One more went well, or did not.
    fn count(&mut self, problem: Option<&String>, blame: Blame) {
        match blame {
            _ if problem.is_none() => self.in_a_row = 0,
            Blame::One => {}
            Blame::Unclear => self.in_a_row += 1,
            Blame::All => self.in_a_row = HOPELESS,
        }
        if self.in_a_row >= HOPELESS {
            self.fatal = problem.cloned();
        }
    }
}

/// Is something wrong with the tracks themselves, instead of with the playlist or the service?
fn is_about_tracks(err: &Error) -> bool {
    matches!(err, Error::Http { status: Some(400 | 404 | 409 | 422), .. } | Error::NoMatch(_))
}

/// Do `work` for all of these, a few at a time. `on_result` says whether to go on.
async fn side_by_side<T, R, W>(
    items: impl IntoIterator<Item = T>,
    most: usize,
    work: impl Fn(T) -> W,
    mut on_result: impl FnMut(R) -> bool,
) where
    R: Send + 'static,
    W: Future<Output = R> + Send + 'static,
{
    let mut items = items.into_iter();
    let mut running = JoinSet::new();
    loop {
        while running.len() < most
            && let Some(item) = items.next()
        {
            running.spawn(work(item));
        }
        let Some(done) = running.join_next().await else { return };
        if let Ok(result) = done
            && !on_result(result)
        {
            return;
        }
    }
}

/// Go through the tracks in `ours` and see which of them are not in `theirs`, which is at
/// `service`. A track that is in the list more than once gets one row.
fn missing(ours: &[Track], theirs: &[Track], back: bool, links: &Links, service: Service) -> Vec<Row> {
    let there: HashSet<&str> = theirs.iter().filter_map(|t| t.id.as_deref()).collect();
    let mut known: HashMap<&str, Vec<&str>> = HashMap::new();
    for (first, second) in links {
        let (own, other) = if back { (second, first) } else { (first, second) };
        known.entry(own).or_default().push(other);
    }
    let index = Index::new(theirs.iter().filter_map(|t| Some((t.id.clone()?, t.meta.clone()))).collect());
    let mut seen = HashSet::new();
    let compare = |track: &Track| {
        let mut row = Row::new(track, back);
        let id = track.id.as_deref();
        if id.is_some_and(|id| !seen.insert(id.to_owned())) {
            return None;
        }
        let copied_as = id.and_then(|id| known.get(id)).map_or(&[][..], Vec::as_slice);
        if let Some(other) = copied_as.iter().find(|other| there.contains(**other)) {
            row.offer = Some(row.known_as(other, service.track_page(other)));
            row.state = RowState::Present;
        } else if let Some(same) = index.find(&track.meta) {
            row.offer = Some(service.offer(same));
            row.state = RowState::Present;
        } else if let Some(gone) = copied_as.last() {
            row.offer = Some(row.known_as(gone, service.track_page(gone)));
            row.state = RowState::Skipped;
        }
        Some(row)
    };
    ours.iter().filter_map(compare).collect()
}

/// Which of the tracks that were added are not in the list?
fn not_in(added: &[(usize, Offer)], list: &[Track]) -> Vec<usize> {
    let ids: HashSet<&str> = list.iter().filter_map(|t| t.id.as_deref()).collect();
    let mut lost: Vec<_> = added.iter().filter(|(_, offer)| !ids.contains(offer.id.as_str())).collect();
    if !lost.is_empty() {
        // Services swap a track for another edition of the same recording now and then.
        let index = Index::new(list.iter().map(|t| (String::new(), t.meta.clone())).collect());
        lost.retain(|(_, offer)| {
            let meta = TrackMeta {
                title: offer.title.clone(),
                artists: offer.artist.clone().into_iter().collect(),
                duration: offer.duration,
                ..TrackMeta::default()
            };
            index.find(&meta).is_none()
        });
    }
    lost.into_iter().map(|(index, _)| *index).collect()
}
