//! Which playlists belong together. This stays on the user's own computer.

use std::collections::{BTreeSet, HashMap};
use std::path::PathBuf;
use std::sync::{Mutex, MutexGuard};

use serde::{Deserialize, Serialize};

use super::service::{Place, Service};
use crate::error::{Error, Result};
use crate::fsx::write_private;
use crate::util::now_ms;

pub type PairId = u32;
/// Ids of tracks: what it is called in the first list, and in the second.
pub type Links = BTreeSet<(String, String)>;

const VERSION: u32 = 1;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Pair {
    pub id: PairId,
    pub from: Place,
    pub to: Place,
    pub both_ways: bool,
    /// Tracks that are the same.
    pub links: Links,
    /// Tracks the user did not want to have added.
    pub declined: Links,
    /// What the services had as a mark when these two were the same. As long as those do not
    /// change, there is nothing to do.
    #[serde(default)]
    pub marks: Marks,
    pub synced_at: i64,
}

/// Of the first playlist, and of the second.
pub type Marks = [Option<String>; 2];

impl Pair {
    /// The same, seen from the other side.
    pub fn turned(self) -> Self {
        let turn = |links: Links| links.into_iter().map(|(a, b)| (b, a)).collect();
        let [first, second] = self.marks;
        Self {
            from: self.to,
            to: self.from,
            links: turn(self.links),
            declined: turn(self.declined),
            marks: [second, first],
            ..self
        }
    }

    /// With the marks as they are now, is there anything to do?
    pub fn is_settled(&self, now: &Marks) -> bool {
        let same = |side: usize| now[side].is_some() && now[side] == self.marks[side];
        // In the other direction nothing is copied, so there it does not matter.
        same(0) && (!self.both_ways || same(1))
    }

    fn is_between(&self, (a, b): (Service, Service)) -> bool {
        let services = (self.from.service, self.to.service);
        services == (a, b) || services == (b, a)
    }

    /// Does it go from the first service to the second?
    pub fn is_on(&self, route: (Service, Service)) -> bool {
        let (from, to) = (self.from.service, self.to.service);
        (from, to) == route || (self.both_ways && (to, from) == route)
    }
}

/// Everything the user has at one service has to be at another too, also the playlists they
/// have yet to make.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Plan {
    pub from: Service,
    pub to: Service,
    pub both_ways: bool,
    /// Addresses of the playlists that stay out of it.
    pub left_out: BTreeSet<String>,
}

impl Plan {
    pub fn route(&self) -> (Service, Service) {
        (self.from, self.to)
    }

    fn turned_route(&self) -> (Service, Service) {
        (self.to, self.from)
    }

    fn is_between(&self, (a, b): (Service, Service)) -> bool {
        self.route() == (a, b) || self.route() == (b, a)
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct PairView {
    pub id: PairId,
    pub from: Place,
    pub to: Place,
    pub both_ways: bool,
    /// How many tracks they have in common.
    pub tracks: usize,
    pub synced_at: i64,
}

#[derive(Serialize, Deserialize)]
struct File {
    version: u32,
    pairs: Vec<Pair>,
    #[serde(default)]
    plans: Vec<Plan>,
}

#[derive(Default)]
struct State {
    pairs: Vec<Pair>,
    plans: Vec<Plan>,
    last_id: PairId,
    changed: bool,
}

pub struct Memory {
    path: PathBuf,
    state: Mutex<State>,
}

impl Memory {
    /// A file that cannot be read is set aside, not overwritten.
    pub fn open(path: PathBuf) -> Self {
        let (pairs, plans) = match std::fs::read(&path) {
            Ok(raw) => match serde_json::from_slice::<File>(&raw) {
                Ok(file) => (file.pairs, file.plans),
                Err(err) => {
                    let aside = path.with_extension("json.invalid");
                    tracing::warn!("playlists.json is not valid ({err}); kept as {}", aside.display());
                    let _ = std::fs::rename(&path, &aside);
                    Default::default()
                }
            },
            Err(err) => {
                if err.kind() != std::io::ErrorKind::NotFound {
                    tracing::warn!("could not read playlists.json: {err}");
                }
                Default::default()
            }
        };
        let last_id = pairs.iter().map(|p| p.id).max().unwrap_or(0);
        Self { path, state: Mutex::new(State { pairs, plans, last_id, changed: false }) }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Make a change and save it.
    fn change<T>(&self, change: impl FnOnce(&mut State) -> Result<T>) -> Result<T> {
        let mut state = self.lock();
        let result = change(&mut state)?;
        state.changed = true;
        let (pairs, plans) = (std::mem::take(&mut state.pairs), std::mem::take(&mut state.plans));
        let file = File { version: VERSION, pairs, plans };
        let json = serde_json::to_vec(&file);
        (state.pairs, state.plans) = (file.pairs, file.plans);
        write_private(&self.path, &json.map_err(|_| Error::invalid("could not save the playlists"))?)?;
        Ok(result)
    }

    pub fn list(&self) -> Vec<PairView> {
        let view = |pair: &Pair| PairView {
            id: pair.id,
            from: pair.from.clone(),
            to: pair.to.clone(),
            both_ways: pair.both_ways,
            tracks: pair.links.len(),
            synced_at: pair.synced_at,
        };
        self.lock().pairs.iter().map(view).collect()
    }

    pub fn plans(&self) -> Vec<Plan> {
        self.lock().plans.clone()
    }

    /// Did anything change since the last call?
    pub fn has_changed(&self) -> bool {
        std::mem::take(&mut self.lock().changed)
    }

    /// Have a look at all pairs.
    pub fn look<T>(&self, look: impl FnMut(&Pair) -> Option<T>) -> Vec<T> {
        self.lock().pairs.iter().filter_map(look).collect()
    }

    /// What tracks of one service are called at another, according to all playlists there are.
    /// The user has confirmed some of these.
    pub fn same_tracks(&self, own: Service, other: Service) -> HashMap<String, BTreeSet<String>> {
        let mut out: HashMap<String, BTreeSet<String>> = HashMap::new();
        for pair in &self.lock().pairs {
            let route = (pair.from.service, pair.to.service);
            for (first, second) in &pair.links {
                if route == (own, other) {
                    out.entry(first.clone()).or_default().insert(second.clone());
                }
                if route == (other, own) {
                    out.entry(second.clone()).or_default().insert(first.clone());
                }
            }
        }
        out
    }

    pub fn get(&self, id: PairId) -> Result<Pair> {
        self.lock().pairs.iter().find(|p| p.id == id).cloned().ok_or(Error::NotFound("This playlist"))
    }

    /// What is known about these two, seen from the first.
    pub fn between(&self, from: &Place, to: &Place) -> Option<Pair> {
        self.lock().pairs.iter().find_map(|pair| {
            if pair.from.is(from) && pair.to.is(to) {
                Some(pair.clone())
            } else {
                (pair.from.is(to) && pair.to.is(from)).then(|| pair.clone().turned())
            }
        })
    }

    /// Fill in what is known about a playlist: its name and, on SoundCloud, that Crate
    /// made it.
    pub fn recognise(&self, place: Place) -> Place {
        let state = self.lock();
        let known = state.pairs.iter().flat_map(|p| [&p.from, &p.to]).filter(|known| known.is(&place));
        known.max_by_key(|known| known.id.is_some()).cloned().unwrap_or(place)
    }

    /// Keep a pair, in place of what was known about these two.
    pub fn save(&self, mut pair: Pair) -> Result<PairId> {
        self.change(|state| {
            let same = |known: &Pair| {
                (known.from.is(&pair.from) && known.to.is(&pair.to))
                    || (known.from.is(&pair.to) && known.to.is(&pair.from))
            };
            if let Some(known) = state.pairs.iter_mut().find(|known| same(known)) {
                pair.id = known.id;
                *known = pair;
                return Ok(known.id);
            }
            state.last_id += 1;
            pair.id = state.last_id;
            state.pairs.push(pair);
            Ok(state.last_id)
        })
    }

    /// There was nothing to do for these.
    pub fn checked(&self, pairs: &[PairId]) -> Result<()> {
        if pairs.is_empty() {
            return Ok(());
        }
        self.change(|state| {
            for pair in state.pairs.iter_mut().filter(|pair| pairs.contains(&pair.id)) {
                pair.synced_at = now_ms();
            }
            Ok(())
        })
    }

    pub fn set_both_ways(&self, id: PairId, both_ways: bool) -> Result<()> {
        self.change(|state| {
            let pair = state.pairs.iter_mut().find(|p| p.id == id).ok_or(Error::NotFound("This playlist"))?;
            if both_ways && pair.from.id.is_none() {
                return Err(pair.from.read_only());
            }
            pair.both_ways = both_ways;
            Ok(())
        })
    }

    /// Forget that two playlists belong together. A plan does not bring them back together.
    pub fn remove(&self, id: PairId) -> Result<()> {
        self.change(|state| {
            for pair in state.pairs.extract_if(.., |pair| pair.id == id) {
                let route = (pair.from.service, pair.to.service);
                for plan in state.plans.iter_mut().filter(|plan| plan.is_between(route)) {
                    plan.left_out.extend([pair.from.url.clone(), pair.to.url.clone()]);
                }
            }
            Ok(())
        })
    }

    /// Keep these plans, in place of the ones that did the same.
    pub fn save_plans(&self, plans: Vec<Plan>) -> Result<()> {
        self.change(|state| {
            let covers = |new: &Plan, old: &Plan| {
                new.route() == old.route() || (new.both_ways && new.turned_route() == old.route())
            };
            state.plans.retain(|old| !plans.iter().any(|new| covers(new, old)));
            state.plans.extend(plans);
            Ok(())
        })
    }

    /// Playlists the user makes from now on stay where they are.
    pub fn remove_plans(&self, services: (Service, Service)) -> Result<()> {
        self.change(|state| {
            state.plans.retain(|plan| !plan.is_between(services));
            Ok(())
        })
    }

    /// Forget everything between these two services.
    pub fn remove_all(&self, services: (Service, Service)) -> Result<()> {
        self.change(|state| {
            state.plans.retain(|plan| !plan.is_between(services));
            state.pairs.retain(|pair| !pair.is_between(services));
            Ok(())
        })
    }

    pub fn is_empty(&self) -> bool {
        let state = self.lock();
        state.pairs.is_empty() && state.plans.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pair(from: &str, to: &str) -> Pair {
        Pair {
            id: 0,
            from: Place::parse(from).unwrap(),
            to: Place::parse(to).unwrap(),
            both_ways: false,
            links: [("s1".to_owned(), "9".to_owned())].into(),
            declined: Links::new(),
            marks: [Some("v1".into()), None],
            synced_at: 5,
        }
    }

    #[test]
    fn a_pair_is_known_from_both_sides() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("playlists.json");
        let (a, b) =
            ("https://open.spotify.com/playlist/37i9dQZF1DX0XUsuxWHRQd", "https://tidal.com/playlist/0b7f7d5a-1");
        let memory = Memory::open(path.clone());
        assert!(!memory.has_changed());
        let id = memory.save(pair(a, b)).unwrap();
        assert!(memory.has_changed() && memory.list().len() == 1);
        assert!(!memory.has_changed());

        // After a restart it is still there.
        let memory = Memory::open(path.clone());
        let turned = memory.between(&Place::parse(b).unwrap(), &Place::parse(a).unwrap()).unwrap();
        assert_eq!(turned.links.first().unwrap(), &("9".to_owned(), "s1".to_owned()));
        assert_eq!(turned.marks, [None, Some("v1".into())]);
        for (own, other, id) in [(Service::Spotify, Service::Tidal, "s1"), (Service::Tidal, Service::Spotify, "9")] {
            assert_eq!(memory.same_tracks(own, other).into_keys().collect::<Vec<_>>(), [id]);
        }
        // Copying the other way does not make it another pair.
        assert_eq!(memory.save(turned).unwrap(), id);
        assert_eq!((memory.list().len(), memory.list()[0].tracks), (1, 1));
        memory.set_both_ways(id, true).unwrap();
        assert!(memory.get(id).unwrap().both_ways);
        assert_ne!(memory.save(pair(a, "https://www.deezer.com/playlist/5")).unwrap(), id);
        memory.remove(id).unwrap();
        assert_eq!(Memory::open(path.clone()).list().len(), 1);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        }
        std::fs::write(&path, "{broken").unwrap();
        assert!(Memory::open(path.clone()).list().is_empty());
        assert!(path.with_extension("json.invalid").exists());
    }

    #[test]
    fn a_pair_is_settled_until_a_mark_changes() {
        let mark = |mark: &str| Some(mark.to_owned());
        let mut pair = pair("https://www.deezer.com/playlist/5", "https://tidal.com/playlist/0b7f7d5a-1");
        assert!(pair.is_settled(&[mark("v1"), None]) && !pair.is_settled(&[mark("v2"), None]));
        assert!(!pair.is_settled(&[None, None]), "there is no telling");
        pair.both_ways = true;
        assert!(!pair.is_settled(&[mark("v1"), None]));
        pair.marks[1] = mark("w1");
        assert!(pair.is_settled(&[mark("v1"), mark("w1")]) && !pair.is_settled(&[mark("v1"), mark("w2")]));
        // A pair that works both ways belongs to both routes.
        assert!(pair.is_on((Service::Deezer, Service::Tidal)) && pair.is_on((Service::Tidal, Service::Deezer)));
        pair.both_ways = false;
        assert!(!pair.is_on((Service::Tidal, Service::Deezer)));
    }

    #[test]
    fn plans_are_kept_per_route() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("playlists.json");
        // Files from before there were plans or marks still work.
        let old = r#"{"version":1,"pairs":[{"id":3,"from":{"service":"deezer","url":"https://www.deezer.com/playlist/5",
            "title":"A","id":"5"},"to":{"service":"tidal","url":"https://tidal.com/playlist/1","title":"A","id":"1"},
            "both_ways":false,"links":[["1","2"]],"declined":[],"synced_at":1}]}"#;
        std::fs::write(&path, old).unwrap();
        let memory = Memory::open(path.clone());
        assert_eq!((memory.list().len(), memory.get(3).unwrap().marks), (1, [None, None]));
        let plan = |to, left_out: &[&str]| Plan {
            from: Service::Deezer,
            to,
            both_ways: false,
            left_out: left_out.iter().map(|url| (*url).to_owned()).collect(),
        };
        memory.save_plans(vec![plan(Service::Tidal, &[]), plan(Service::Spotify, &["x"])]).unwrap();
        memory.save_plans(vec![plan(Service::Tidal, &["y"])]).unwrap();
        let memory = Memory::open(path);
        assert_eq!(memory.plans(), [plan(Service::Spotify, &["x"]), plan(Service::Tidal, &["y"])]);
        memory.remove_plans((Service::Spotify, Service::Deezer)).unwrap();
        assert_eq!((memory.plans().len(), memory.list().len()), (1, 1));
        // What works both ways covers the other direction.
        let back = Plan { from: Service::Tidal, to: Service::Deezer, both_ways: true, ..plan(Service::Tidal, &[]) };
        memory.save_plans(vec![back.clone()]).unwrap();
        assert_eq!(memory.plans(), [back]);
        // A pair the user does not want any more is not made again.
        memory.remove(3).unwrap();
        assert!(memory.list().is_empty() && memory.plans()[0].left_out.contains("https://tidal.com/playlist/1"));
        memory.remove_all((Service::Deezer, Service::Tidal)).unwrap();
        assert!(memory.is_empty());
    }

    #[test]
    fn soundcloud_lists_are_only_writable_if_crate_made_them() {
        let dir = tempfile::tempdir().unwrap();
        let memory = Memory::open(dir.path().join("playlists.json"));
        let url = "https://soundcloud.com/me/sets/new/s-abc";
        assert_eq!(memory.recognise(Place::parse(url).unwrap()).id, None);
        let mut made = pair("https://www.deezer.com/album/5", url);
        made.to.id = Some("77".into());
        let id = memory.save(made).unwrap();
        assert_eq!(memory.recognise(Place::parse(url).unwrap()).id.as_deref(), Some("77"));
        assert!(memory.set_both_ways(id, true).is_err(), "an album cannot be added to");
    }
}
