//! Keeping many playlists the same in one go. Crate finds out which playlists there are, which
//! of them belong together and which have changed, and only works on those.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;

use super::memory::{Marks, Pair, Plan};
use super::service::{Listed, Place, Service};
use super::{Copier, CopyStatus, Copying, PairId, RowState, State, Trouble, side_by_side};
use crate::error::{Error, Result};
use crate::util::now_ms;

/// For showing what would happen, this is recent enough.
const LATELY: Duration = Duration::from_secs(60);

type Route = (Service, Service);

/// What the user has at one service, to be at others as well.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Everything {
    pub from: Service,
    pub to: BTreeSet<Service>,
    #[serde(default)]
    pub both_ways: bool,
    /// Addresses of the playlists that stay out of it.
    #[serde(default)]
    pub left_out: BTreeSet<String>,
    /// Also the playlists the user makes from now on.
    #[serde(default)]
    pub new_ones: bool,
}

impl Everything {
    fn plans(&self) -> Result<Vec<Plan>> {
        if self.to.is_empty() || self.to.contains(&self.from) {
            return Err(Error::invalid("Choose another service to copy your playlists to."));
        }
        let plan = |to: &Service| Plan {
            from: self.from,
            to: *to,
            both_ways: self.both_ways,
            left_out: self.left_out.clone(),
        };
        Ok(self.to.iter().map(plan).collect())
    }
}

/// A playlist, and what will happen to it.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Forecast {
    pub place: Place,
    pub tracks: Option<u32>,
    pub targets: Vec<Target>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Target {
    pub service: Service,
    pub kind: TargetKind,
    /// What the playlist is called there.
    pub title: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TargetKind {
    /// They were copied before.
    Paired,
    /// There is one with the same name, which gets what it does not have yet.
    SameName,
    /// Crate will make it.
    New,
}

/// How it is going, or how it went.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct RoundView {
    pub running: bool,
    /// By the user, before it was done.
    pub stopped: bool,
    /// Playlists that have to be compared. More can be added along the way.
    pub total: usize,
    pub done: usize,
    /// Playlists that are still the same as the last time.
    pub unchanged: usize,
    /// Tracks that were added, and playlists that were made for it.
    pub added: usize,
    pub made: usize,
    pub problems: Vec<String>,
    pub started_at: i64,
    pub finished_at: Option<i64>,
}

impl RoundView {
    fn tell(&mut self, problems: impl IntoIterator<Item = String>) {
        for problem in problems {
            if !self.problems.contains(&problem) {
                self.problems.push(problem);
            }
        }
    }
}

/// What the window has to show from now on, if anything.
#[derive(Debug, Serialize)]
pub struct RoundChange {
    pub round: Option<RoundView>,
}

pub(super) struct Round {
    pub view: RoundView,
    pub cancel: CancellationToken,
}

impl State {
    /// One round at a time.
    fn check_free(&self) -> Result<()> {
        if self.round.as_ref().is_some_and(|round| round.view.running) {
            return Err(Error::invalid("Crate is still syncing your playlists."));
        }
        Ok(())
    }
}

/// What to look at.
#[derive(Default)]
struct Scope {
    plans: Vec<Plan>,
    /// Pairs that go this way, or all there are.
    routes: Option<Vec<Route>>,
    /// The user has just chosen these two, so they go for what was copied before as well.
    left_out: BTreeSet<String>,
    both_ways: bool,
    /// Only what goes out from these playlists, by address.
    only: Option<HashSet<String>>,
}

/// Two playlists to be compared.
struct Planned {
    from: Place,
    service: Service,
    to: Option<Place>,
    both_ways: bool,
    /// The second one is the one it is about.
    turned: bool,
}

impl Planned {
    /// The same for everything that comes down to the same.
    fn key(&self) -> (String, String) {
        let to = self.to.as_ref().map_or(self.service.key(), |to| &to.url);
        let (one, other) = (self.from.url.as_str(), to);
        (one.min(other).to_owned(), one.max(other).to_owned())
    }
}

#[derive(Default)]
struct Work {
    planned: Vec<Planned>,
    unchanged: Vec<PairId>,
    problems: Vec<String>,
    /// How many services take part.
    services: usize,
}

/// Which playlist at the one service belongs to which at the other?
struct Match<'a> {
    list: &'a Listed,
    /// This one is at the second service.
    turned: bool,
    kind: TargetKind,
    other: Option<Place>,
    /// So far, the other one was only copied to this one.
    reverse: bool,
}

/// Two playlists that belong together, and whether that works both ways.
type Together = (Place, Place, bool);

/// The playlist at `service` that this one belongs to, and whether it is only copied from there.
fn partner(pairs: &[Together], place: &Place, service: Service) -> Option<(Place, bool)> {
    let mut back = None;
    for (from, to, both_ways) in pairs {
        if from.is(place) && to.service == service {
            return Some((to.clone(), false));
        }
        if to.is(place) && from.service == service {
            if *both_ways {
                return Some((from.clone(), false));
            }
            back.get_or_insert_with(|| (from.clone(), true));
        }
    }
    back
}

/// Names are the same if people would say so.
fn name(list: &Listed) -> String {
    list.title().to_lowercase().split_whitespace().collect::<Vec<_>>().join(" ")
}

fn match_up<'a>(plan: &Plan, ours: &'a [Listed], theirs: &'a [Listed], pairs: &[Together]) -> Vec<Match<'a>> {
    let free = |list: &Listed, service: Service| list.own && partner(pairs, &list.place, service).is_none();
    // Playlists that go by their name must not have it in common with others.
    let mut names: HashMap<String, [Vec<&Listed>; 2]> = HashMap::new();
    for (side, lists, service) in [(0, ours, plan.to), (1, theirs, plan.from)] {
        for list in lists.iter().filter(|list| free(list, service)) {
            names.entry(name(list)).or_default()[side].push(list);
        }
    }
    let namesake = |list: &Listed, side: usize| {
        let both = &names[&name(list)];
        both.iter().all(|lists| lists.len() == 1).then(|| both[1 - side][0])
    };
    let left_out = |list: &Listed| plan.left_out.contains(&list.place.url);
    // On SoundCloud, Crate cannot add to all of them.
    let writable = |list: &&Listed| list.place.id.is_some();
    let mut out = Vec::new();
    for list in ours.iter().filter(|list| list.own && !left_out(list)) {
        let (kind, other, reverse) = match partner(pairs, &list.place, plan.to) {
            Some((other, reverse)) => {
                let known = theirs.iter().find(|list| list.place.is(&other)).filter(|list| list.own);
                (TargetKind::Paired, Some(other), reverse && known.as_ref().is_some_and(writable))
            }
            None => match namesake(list, 0).filter(writable) {
                Some(other) => (TargetKind::SameName, Some(other.place.clone()), false),
                None => (TargetKind::New, None, false),
            },
        };
        out.push(Match { list, turned: false, kind, other, reverse });
    }
    if plan.both_ways {
        for list in theirs.iter().filter(|list| free(list, plan.from) && !left_out(list)) {
            let (kind, other) = match namesake(list, 1) {
                Some(other) if left_out(other) || (writable(&other) && writable(&list)) => continue,
                Some(other) if writable(&other) => (TargetKind::SameName, Some(other.place.clone())),
                _ => (TargetKind::New, None),
            };
            out.push(Match { list, turned: true, kind, other, reverse: false });
        }
    }
    out
}

impl Copier {
    // ---- What the user can do ----------------------------------------------------------

    /// What would happen to which playlist.
    pub async fn forecast(&self, order: &Everything) -> Result<Vec<Forecast>> {
        let plans = Everything { left_out: BTreeSet::new(), ..order.clone() }.plans()?;
        let shelves = self.all_shelves(plans.iter().flat_map(|p| [p.from, p.to]).collect()).await?;
        let pairs = self.known_pairs();
        let mut out: Vec<Forecast> = Vec::new();
        for plan in &plans {
            for found in match_up(plan, &shelves[&plan.from], &shelves[&plan.to], &pairs) {
                let service = if found.turned { plan.from } else { plan.to };
                let target = Target { service, kind: found.kind, title: found.other.and_then(|other| other.title) };
                match out.iter_mut().find(|known| known.place.is(&found.list.place)) {
                    Some(known) => known.targets.push(target),
                    None => out.push(Forecast {
                        place: found.list.place.clone(),
                        tracks: found.list.tracks,
                        targets: vec![target],
                    }),
                }
            }
        }
        Ok(out)
    }

    /// Bring all these playlists to the other services, and remember that they belong together.
    pub fn sync_everything(&self, order: &Everything) -> Result<()> {
        let plans = order.plans()?;
        self.check_free()?;
        if order.new_ones {
            self.memory.save_plans(plans.clone())?;
        } else {
            plans.iter().try_for_each(|plan| self.memory.remove_plans(plan.route()))?;
        }
        let mut routes: Vec<_> = plans.iter().map(Plan::route).collect();
        if order.both_ways {
            routes.extend(plans.iter().map(|plan| (plan.to, plan.from)));
        }
        let (left_out, both_ways) = (order.left_out.clone(), order.both_ways);
        self.start_round(Scope { plans, routes: Some(routes), left_out, both_ways, only: None })
    }

    /// Bring everything up to date that was copied before, along with new playlists.
    pub fn sync_all(&self) -> Result<()> {
        self.start_round(Scope { plans: self.memory.plans(), ..Scope::default() })
    }

    /// The same between two services.
    pub fn sync_route(&self, (a, b): Route) -> Result<()> {
        let routes = vec![(a, b), (b, a)];
        let plans = self.memory.plans().into_iter().filter(|plan| routes.contains(&plan.route())).collect();
        self.start_round(Scope { plans, routes: Some(routes), ..Scope::default() })
    }

    /// Should playlists the user makes from now on come along?
    pub async fn follow(&self, route: Route, on: bool) -> Result<()> {
        if !on {
            self.memory.remove_plans(route)?;
            self.core.changed.notify_one();
            return Ok(());
        }
        let both_ways = !self.memory.look(|p| (p.is_on(route) && p.both_ways).then_some(())).is_empty();
        let plan = Plan { from: route.0, to: route.1, both_ways, left_out: BTreeSet::new() };
        let shelves = self.all_shelves([route.0, route.1].into()).await?;
        // What is there now and was not copied, is not new.
        let now = match_up(&plan, &shelves[&route.0], &shelves[&route.1], &self.known_pairs());
        let left_out = now.iter().filter(|m| m.kind != TargetKind::Paired).map(|m| m.list.place.url.clone()).collect();
        self.memory.save_plans(vec![Plan { left_out, ..plan }])?;
        self.core.changed.notify_one();
        Ok(())
    }

    /// Forget that playlists at these services belong together. The playlists stay as they are.
    pub fn remove_route(&self, route: Route) -> Result<()> {
        self.memory.remove_all(route)?;
        self.tidy_up();
        self.core.changed.notify_one();
        Ok(())
    }

    pub fn cancel_round(&self) {
        let running: Vec<_> = {
            let state = self.lock();
            let Some(round) = &state.round else { return };
            round.cancel.cancel();
            let ours = state.copies.iter().filter(|(_, c)| c.round.is_some() && c.status.is_running());
            ours.map(|(id, _)| *id).collect()
        };
        for id in running {
            let _ = self.cancel(id);
        }
    }

    /// Take it off the screen. What the user did not decide comes back in the next round.
    pub fn close_round(&self) -> Result<()> {
        let mut state = self.lock();
        state.check_free()?;
        state.round = None;
        state.round_changed = true;
        state.clear_round(true);
        drop(state);
        self.core.changed.notify_one();
        Ok(())
    }

    pub fn round(&self) -> Option<RoundView> {
        self.lock().round.as_ref().map(|round| round.view.clone())
    }

    /// If there is something new to show.
    pub fn take_round(&self) -> Option<RoundChange> {
        let changed = std::mem::take(&mut self.lock().round_changed);
        changed.then(|| RoundChange { round: self.round() })
    }

    // ---- Finding out what there is to do -----------------------------------------------

    fn check_free(&self) -> Result<()> {
        self.lock().check_free()
    }

    fn known_pairs(&self) -> Vec<(Place, Place, bool)> {
        self.memory.look(|pair| Some((pair.from.clone(), pair.to.clone(), pair.both_ways)))
    }

    async fn all_shelves(&self, services: BTreeSet<Service>) -> Result<HashMap<Service, Vec<Listed>>> {
        let (shelves, problems) = self.shelves(services, LATELY).await;
        problems.into_values().next().map_or(Ok(shelves), Err)
    }

    /// What the user has at these services, and what went wrong.
    async fn shelves(
        &self,
        services: BTreeSet<Service>,
        age: Duration,
    ) -> (HashMap<Service, Vec<Listed>>, BTreeMap<Service, Error>) {
        let ask = {
            let (core, collection) = (self.core.clone(), self.collection.clone());
            move |service: Service| {
                let (core, collection) = (core.clone(), collection.clone());
                async move { (service, collection.lists(&core, service, age).await) }
            }
        };
        let (mut shelves, mut problems) = (HashMap::new(), BTreeMap::new());
        side_by_side(services, Service::ALL.len(), ask, |(service, lists)| {
            match lists {
                Ok(mut lists) => {
                    for list in &mut lists {
                        // On SoundCloud, Crate may add to the ones it made itself.
                        if list.place.id.is_none() {
                            list.place.id = self.memory.recognise(list.place.clone()).id;
                        }
                    }
                    shelves.insert(service, lists);
                }
                Err(err) => {
                    tracing::info!("could not list the playlists at {}: {err}", service.name());
                    problems.insert(service, err);
                }
            }
            true
        })
        .await;
        (shelves, problems)
    }

    async fn find_work(&self, scope: &Scope, age: Duration) -> Work {
        let on_route = |pair: &Pair| scope.routes.as_ref().is_none_or(|all| all.iter().any(|route| pair.is_on(*route)));
        let in_scope = |place: &Place| scope.only.as_ref().is_none_or(|only| only.contains(&place.url));
        // For new playlists, Crate has to know what there is.
        let needed: BTreeSet<Service> = scope.plans.iter().flat_map(|plan| [plan.from, plan.to]).collect();
        let (mut services, mut asked) = (needed.clone(), needed.clone());
        for service in self.memory.look(|pair| on_route(pair).then_some([pair.from.service, pair.to.service])).concat()
        {
            services.insert(service);
            // For the others it saves work: most services say which playlists have changed.
            if service.tells_changes() && service.is_signed_in(&self.core) {
                asked.insert(service);
            }
        }
        let mut work = Work { services: services.len(), ..Work::default() };
        let (shelves, problems) = self.shelves(asked, age).await;
        let problems = problems.into_iter().filter(|(service, _)| needed.contains(service));
        let mut broken = HashSet::new();
        for (service, err) in problems {
            broken.insert(service);
            work.problems.push(err.to_string());
        }

        let listed = |place: &Place| shelves.get(&place.service)?.iter().find(|list| list.place.is(place));
        let mark = |place: &Place| listed(place).and_then(|list| list.mark.clone());
        let left_out = |pair: &Pair| [&pair.from, &pair.to].iter().any(|place| scope.left_out.contains(&place.url));
        let mut unchanged = Vec::new();
        work.planned = self.memory.look(|pair| {
            let mine = || pair.from.id.is_some() && listed(&pair.from).is_some_and(|list| list.own);
            let both_ways = pair.both_ways || (scope.both_ways && mine());
            // In a second look, it is about what goes out from these playlists.
            let meant = in_scope(&pair.from) || (both_ways && in_scope(&pair.to));
            if !meant || !on_route(pair) || left_out(pair) {
                return None;
            }
            let now: Marks = [mark(&pair.from), mark(&pair.to)];
            if both_ways == pair.both_ways && pair.is_settled(&now) {
                unchanged.push(pair.id);
                return None;
            }
            let (from, to) = (pair.from.clone(), pair.to.clone());
            Some(Planned { from, service: to.service, to: Some(to), both_ways, turned: false })
        });
        work.unchanged = unchanged;
        let pairs = self.known_pairs();
        for plan in &scope.plans {
            let (Some(ours), Some(theirs)) = (shelves.get(&plan.from), shelves.get(&plan.to)) else { continue };
            for found in match_up(plan, ours, theirs, &pairs) {
                let place = &found.list.place;
                let empty = found.list.tracks == Some(0) && !(plan.both_ways && found.other.is_some());
                if (found.kind == TargetKind::Paired && !found.reverse) || empty || !in_scope(place) {
                    continue;
                }
                // What was copied from the other one so far, still is.
                let both_ways = (plan.both_ways || found.reverse) && place.id.is_some();
                work.planned.push(Planned {
                    from: place.clone(),
                    service: if found.turned { plan.from } else { plan.to },
                    to: found.other,
                    both_ways,
                    turned: found.turned && both_ways,
                });
            }
        }
        // Two plans can come down to the same.
        let mut seen = HashSet::new();
        work.planned.retain(|planned| seen.insert(planned.key()));

        // Better to hear this once than from every playlist.
        let (mut asked, mut closed) = (HashSet::new(), HashSet::new());
        for planned in &work.planned {
            for service in [Some(planned.service), planned.both_ways.then_some(planned.from.service)] {
                let Some(service) = service.filter(|s| !broken.contains(s) && asked.insert(*s)) else { continue };
                if let Err(err) = service.may_change(&self.core).await {
                    work.problems.push(err.to_string());
                    closed.insert(service);
                }
            }
        }
        work.planned.retain(|p| {
            let readable = !broken.contains(&p.service) && !broken.contains(&p.from.service);
            readable && !closed.contains(&p.service) && !(p.both_ways && closed.contains(&p.from.service))
        });
        work
    }

    // ---- Doing it ----------------------------------------------------------------------

    fn start_round(&self, scope: Scope) -> Result<()> {
        let this = self.this.upgrade().ok_or(Error::Cancelled)?;
        let (cancel, started_at) = (CancellationToken::new(), now_ms());
        {
            let mut state = self.lock();
            state.check_free()?;
            state.clear_round(false);
            let view = RoundView { running: true, started_at, ..RoundView::default() };
            state.round = Some(Round { view, cancel: cancel.clone() });
            state.round_changed = true;
        }
        self.core.changed.notify_one();
        tokio::spawn(async move {
            this.go_round(scope, started_at, &cancel).await;
            this.with_round(|view| {
                (view.running, view.stopped, view.finished_at) = (false, cancel.is_cancelled(), Some(now_ms()));
            });
            for service in Service::ALL {
                this.collection.save(service).await;
            }
        });
        Ok(())
    }

    pub(super) fn with_round(&self, change: impl FnOnce(&mut RoundView)) {
        let mut state = self.lock();
        if let Some(round) = &mut state.round {
            change(&mut round.view);
            state.round_changed = true;
        }
        drop(state);
        self.core.changed.notify_one();
    }

    async fn go_round(&self, mut scope: Scope, since: i64, cancel: &CancellationToken) {
        // The user may have changed something a second ago.
        let mut age = Duration::ZERO;
        for look in 1.. {
            let work = tokio::select! {
                () = cancel.cancelled() => return,
                work = self.find_work(&scope, age) => work,
            };
            if let Err(err) = self.memory.checked(&work.unchanged) {
                tracing::warn!("{err}");
            }
            self.with_round(|view| {
                view.total += work.planned.len();
                view.unchanged += if look == 1 { work.unchanged.len() } else { 0 };
                view.tell(work.problems);
            });
            let grown = self.work_through(work.planned, since, cancel).await;
            // What one service had to add, the others do not have yet. After one look per
            // service, it has been everywhere.
            if grown.is_empty() || look + 1 >= work.services || cancel.is_cancelled() {
                return;
            }
            scope.only = Some(grown);
            age = Duration::MAX;
        }
    }

    /// Every service has its own line, so that a slow one does not keep the others waiting.
    /// Returns the playlists that something was added to.
    async fn work_through(&self, work: Vec<Planned>, since: i64, cancel: &CancellationToken) -> HashSet<String> {
        let Some(this) = self.this.upgrade() else { return HashSet::new() };
        let mut lines: BTreeMap<Service, Vec<Planned>> = BTreeMap::new();
        for planned in work {
            lines.entry(planned.service).or_default().push(planned);
        }
        let go = |line: Vec<Planned>| {
            let (this, cancel) = (this.clone(), cancel.clone());
            async move { this.work_off(line, since, &cancel).await }
        };
        let mut grown = HashSet::new();
        side_by_side(lines.into_values(), Service::ALL.len(), go, |more| {
            grown.extend(more);
            true
        })
        .await;
        grown
    }

    async fn work_off(&self, line: Vec<Planned>, since: i64, cancel: &CancellationToken) -> Vec<String> {
        let (all, mut grown, mut trouble) = (line.len(), Vec::new(), Trouble::default());
        for (n, planned) in line.into_iter().enumerate() {
            if cancel.is_cancelled() {
                break;
            }
            // Something else may have made one in the meantime.
            let known = || partner(&self.known_pairs(), &planned.from, planned.service);
            let to = planned.to.or_else(|| known().filter(|(_, back)| !back).map(|(other, _)| other));
            let begun = self.begin(Copying {
                automatic: true,
                round: Some(since),
                turned: planned.turned,
                ..Copying::new(planned.from, planned.service, to, planned.both_ways)
            });
            let Ok((id, task)) = begun else { break };
            if cancel.is_cancelled() {
                // This was too late to be stopped with the others.
                let _ = self.cancel(id);
            }
            if let Some(task) = task {
                let _ = task.await;
            }
            let mut state = self.lock();
            // The user can have taken it off the list.
            let Some(copying) = state.copies.get(&id) else { continue };
            let sides = [Some(&copying.from), copying.to.as_ref()];
            grown.extend(
                sides
                    .iter()
                    .zip(copying.grew)
                    .filter(|(_, grew)| *grew)
                    .filter_map(|(p, _)| Some(p.as_ref()?.url.clone())),
            );
            trouble.count(copying.error.as_ref().filter(|_| copying.status != CopyStatus::Cancelled), copying.blame);
            // Nobody has to look at what stayed the same.
            let news = copying.error.is_some() || copying.any(&[RowState::Added, RowState::Missing]);
            if copying.status == CopyStatus::Completed && !news {
                state.take_off(id);
            }
            drop(state);
            let left = all - n - 1;
            let problem = trouble.fatal.as_ref().map(|problem| match left {
                0 => problem.clone(),
                1 => format!("{problem} One playlist is left for the next time."),
                n => format!("{problem} {n} playlists are left for the next time."),
            });
            let stop = problem.is_some();
            self.with_round(|view| {
                view.done += 1;
                view.tell(problem);
            });
            if stop {
                break;
            }
        }
        grown
    }
}
