//! The scheduler: admission, reuse, coalescing and settlement.

use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet};

use crate::model::{
    Class, Error, EvidenceKey, Lock, Millis, Policy, Priority, Request, RequestId, Resources,
    Workstream,
};

/// How a request ended. Only `Passed`, `Reused` and passing `Shared` satisfy a
/// dependent's prerequisite.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Settled {
    /// It ran and its evidence passed.
    Passed,
    /// It ran and its evidence did not pass.
    Failed,
    Cancelled,
    /// Passing evidence with an identical key already existed.
    Reused {
        from: RequestId,
    },
    /// An identical request ran while this one followed it; this is its result.
    Shared {
        leader: RequestId,
        passed: bool,
    },
    /// A prerequisite ended without passing.
    Blocked {
        prerequisite: RequestId,
    },
}

impl Settled {
    pub fn passed(&self) -> bool {
        matches!(
            self,
            Self::Passed | Self::Reused { .. } | Self::Shared { passed: true, .. }
        )
    }
}

/// Where a request stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    Queued,
    /// Waiting on an identical request that is running.
    Following {
        leader: RequestId,
    },
    Running {
        reserved: Resources,
    },
    Settled(Settled),
}

/// What the caller reports when an admitted request's run ends.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Finished {
    /// Evidence was recorded and passed.
    Passed,
    /// Evidence was recorded and did not pass. Followers share it; it is never
    /// reused by later requests.
    Failed,
    /// The run ended without evidence (worker crash, lease expiry, retry). The
    /// request and its followers queue again, keeping their waiting time.
    Aborted,
}

/// The ranking inputs behind a decision: the recorded rationale.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rank {
    /// Place in this pass's ranking, from 0.
    pub position: u32,
    pub priority: Priority,
    /// `priority` plus one step per `aging_step_ms` waited.
    pub effective: u64,
    /// Unsettled requests that directly need this one.
    pub unblocks: u32,
    pub waited_ms: Millis,
    /// Waited at least `starvation_ms`.
    pub starving: bool,
}

/// Why a ready request was not admitted in this pass.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Deferral {
    /// Its demand does not fit the class's free budget.
    Capacity,
    /// It would fit, but the capacity is held for a starving request.
    HeldFor(RequestId),
    /// Its workstream already holds its share while others have ready work.
    WorkstreamShare { held: u32 },
    /// A running request holds one of its locks.
    Locked { lock: Lock, by: RequestId },
}

/// One scheduling decision with its rationale. The caller records these; they
/// are the audit trail.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Decision {
    /// Dispatch it now: `reserved` is held until it finishes or is cancelled.
    Admitted {
        id: RequestId,
        class: Class,
        reserved: Resources,
        rank: Rank,
    },
    Deferred {
        id: RequestId,
        reason: Deferral,
        rank: Rank,
    },
    /// Settled from passing evidence with an identical key; nothing runs.
    Reused { id: RequestId, from: RequestId },
    /// Follows a running request with an identical key; nothing runs.
    Coalesced { id: RequestId, leader: RequestId },
    /// A prerequisite ended without passing.
    Blocked {
        id: RequestId,
        prerequisite: RequestId,
    },
    /// Settled with the result of the identical request it followed.
    Shared {
        id: RequestId,
        leader: RequestId,
        passed: bool,
    },
    /// Back in the queue after its run or its leader's run ended without
    /// evidence.
    Requeued { id: RequestId },
}

#[derive(Clone, Debug)]
struct Entry {
    request: Request,
    since: Millis,
    status: Status,
}

/// A ready request in one pass, with its rank.
struct Candidate {
    seq: u64,
    rank: Rank,
}

/// Deterministic scheduler state. See the crate docs.
#[derive(Clone, Debug)]
pub struct Scheduler {
    policy: Policy,
    /// By submission sequence: iteration order is submission order.
    entries: BTreeMap<u64, Entry>,
    index: BTreeMap<RequestId, u64>,
    /// Passing evidence by key, and the request that produced it.
    passing: BTreeMap<EvidenceKey, RequestId>,
}

impl Scheduler {
    pub fn new(policy: Policy) -> Result<Self, Error> {
        policy.validate()?;
        Ok(Self {
            policy,
            entries: BTreeMap::new(),
            index: BTreeMap::new(),
            passing: BTreeMap::new(),
        })
    }

    pub fn policy(&self) -> &Policy {
        &self.policy
    }

    /// Queues a request at `now`. Refused, changing nothing, if it is invalid,
    /// could never fit its class's budget, or too many requests are waiting.
    pub fn submit(&mut self, request: Request, now: Millis) -> Result<(), Error> {
        self.check(&request)?;
        let waiting = self.waiting();
        if waiting >= self.policy.max_waiting {
            return Err(Error::Saturated {
                waiting,
                limit: self.policy.max_waiting,
            });
        }
        self.insert(request, now, Status::Queued);
        Ok(())
    }

    /// Records a request that already ended before this scheduler existed
    /// (for example, a job a previous run verified), so dependents see its
    /// outcome: a passing one satisfies them, any other blocks them. It never
    /// runs, reserves nothing and does not count as waiting. A passing
    /// `Reused` or `Shared` is recorded as `Passed`. Refused, changing nothing,
    /// on the same grounds as [`Scheduler::submit`] except backpressure.
    pub fn restore(
        &mut self,
        request: Request,
        settled: Settled,
        now: Millis,
    ) -> Result<(), Error> {
        self.check(&request)?;
        let settled = match settled {
            Settled::Reused { .. } | Settled::Shared { passed: true, .. } => Settled::Passed,
            other => other,
        };
        if let (Settled::Passed, Some(key)) = (settled, request.evidence) {
            self.passing.entry(key).or_insert(request.id);
        }
        self.insert(request, now, Status::Settled(settled));
        Ok(())
    }

    fn check(&self, request: &Request) -> Result<(), Error> {
        let id = request.id;
        if self.index.contains_key(&id) {
            return Err(Error::Duplicate(id));
        }
        if request.demand.slots == 0 {
            return Err(Error::NoSlots(id));
        }
        if !request.demand.fits(self.policy.capacity(request.class)) {
            return Err(Error::Unserved {
                request: id,
                class: request.class,
            });
        }
        if let Some(needs) = request.needs.iter().find(|n| !self.index.contains_key(n)) {
            return Err(Error::UnknownPrerequisite {
                request: id,
                needs: *needs,
            });
        }
        Ok(())
    }

    fn insert(&mut self, request: Request, since: Millis, status: Status) {
        let seq = self.entries.last_key_value().map_or(0, |(s, _)| s + 1);
        self.index.insert(request.id, seq);
        self.entries.insert(
            seq,
            Entry {
                request,
                since,
                status,
            },
        );
    }

    pub fn status(&self, id: &RequestId) -> Option<Status> {
        self.entry(id).map(|e| e.status)
    }

    /// Requests queued or following.
    pub fn waiting(&self) -> usize {
        self.entries
            .values()
            .filter(|e| matches!(e.status, Status::Queued | Status::Following { .. }))
            .count()
    }

    /// The class's budget not reserved by running requests.
    pub fn free(&self, class: Class) -> Resources {
        let used = self
            .entries
            .values()
            .filter(|e| e.request.class == class)
            .filter_map(|e| match e.status {
                Status::Running { reserved } => Some(reserved),
                _ => None,
            })
            .fold(Resources::ZERO, |acc, r| acc.saturating_add(&r));
        self.policy.capacity(class).saturating_sub(&used)
    }

    /// One scheduling pass at `now`: settles blocked requests, reuses passing
    /// evidence, then takes ready requests by rank: each follows a running or
    /// just-admitted request with an identical key, or is admitted if it fits. Returns every decision, in a deterministic order.
    pub fn decide(&mut self, now: Millis) -> Vec<Decision> {
        let mut decisions = self.settle_blocked();
        decisions.extend(self.reuse_evidence());
        decisions.extend(self.admit(now));
        decisions
    }

    /// Reports how an admitted request's run ended, releasing its reservation.
    pub fn finish(&mut self, id: &RequestId, finished: Finished) -> Result<Vec<Decision>, Error> {
        let seq = self.seq(id)?;
        let entry = self.entries.get_mut(&seq).ok_or(Error::Unknown(*id))?;
        if !matches!(entry.status, Status::Running { .. }) {
            return Err(Error::NotRunning(*id));
        }
        let evidence = entry.request.evidence;
        let (status, followers) = match finished {
            Finished::Passed => (Status::Settled(Settled::Passed), Some(true)),
            Finished::Failed => (Status::Settled(Settled::Failed), Some(false)),
            Finished::Aborted => (Status::Queued, None),
        };
        entry.status = status;
        let mut decisions = Vec::new();
        if finished == Finished::Aborted {
            decisions.push(Decision::Requeued { id: *id });
        }
        if let (Finished::Passed, Some(key)) = (finished, evidence) {
            self.passing.entry(key).or_insert(*id);
        }
        decisions.extend(self.release_followers(id, followers));
        Ok(decisions)
    }

    /// Cancels a request that has not settled, releasing any reservation. A
    /// cancelled leader's followers queue again.
    pub fn cancel(&mut self, id: &RequestId) -> Result<Vec<Decision>, Error> {
        let seq = self.seq(id)?;
        let entry = self.entries.get_mut(&seq).ok_or(Error::Unknown(*id))?;
        if matches!(entry.status, Status::Settled(_)) {
            return Err(Error::Settled(*id));
        }
        entry.status = Status::Settled(Settled::Cancelled);
        Ok(self.release_followers(id, None))
    }

    fn entry(&self, id: &RequestId) -> Option<&Entry> {
        self.index.get(id).and_then(|s| self.entries.get(s))
    }

    fn seq(&self, id: &RequestId) -> Result<u64, Error> {
        self.index.get(id).copied().ok_or(Error::Unknown(*id))
    }

    fn settled(&self, id: &RequestId) -> Option<Settled> {
        match self.entry(id)?.status {
            Status::Settled(s) => Some(s),
            _ => None,
        }
    }

    /// Settles followers of `leader` with its result, or requeues them.
    fn release_followers(&mut self, leader: &RequestId, passed: Option<bool>) -> Vec<Decision> {
        let mut decisions = Vec::new();
        for entry in self.entries.values_mut() {
            if entry.status != (Status::Following { leader: *leader }) {
                continue;
            }
            let id = entry.request.id;
            match passed {
                Some(passed) => {
                    entry.status = Status::Settled(Settled::Shared {
                        leader: *leader,
                        passed,
                    });
                    decisions.push(Decision::Shared {
                        id,
                        leader: *leader,
                        passed,
                    });
                }
                None => {
                    entry.status = Status::Queued;
                    decisions.push(Decision::Requeued { id });
                }
            }
        }
        decisions
    }

    /// Queued requests whose prerequisite ended without passing are blocked.
    /// Submission order settles a chain in one pass: prerequisites come first.
    fn settle_blocked(&mut self) -> Vec<Decision> {
        let mut decisions = Vec::new();
        let seqs: Vec<u64> = self.queued().collect();
        for seq in seqs {
            let Some(entry) = self.entries.get(&seq) else {
                continue;
            };
            let failed = entry
                .request
                .needs
                .iter()
                .find(|n| self.settled(n).is_some_and(|s| !s.passed()))
                .copied();
            let Some(prerequisite) = failed else { continue };
            let id = entry.request.id;
            if let Some(e) = self.entries.get_mut(&seq) {
                e.status = Status::Settled(Settled::Blocked { prerequisite });
            }
            decisions.push(Decision::Blocked { id, prerequisite });
        }
        decisions
    }

    /// Ready requests whose key has passing evidence reuse it. Failed evidence
    /// is never reused.
    fn reuse_evidence(&mut self) -> Vec<Decision> {
        let mut decisions = Vec::new();
        let seqs: Vec<u64> = self.ready().collect();
        for seq in seqs {
            let Some(entry) = self.entries.get_mut(&seq) else {
                continue;
            };
            let Some(from) = entry.request.evidence.and_then(|k| self.passing.get(&k)) else {
                continue;
            };
            entry.status = Status::Settled(Settled::Reused { from: *from });
            decisions.push(Decision::Reused {
                id: entry.request.id,
                from: *from,
            });
        }
        decisions
    }

    fn queued(&self) -> impl Iterator<Item = u64> + '_ {
        self.entries
            .iter()
            .filter(|(_, e)| e.status == Status::Queued)
            .map(|(s, _)| *s)
    }

    /// Queued requests whose every prerequisite passed, in submission order.
    fn ready(&self) -> impl Iterator<Item = u64> + '_ {
        self.queued().filter(|s| {
            self.entries.get(s).is_some_and(|e| {
                e.request
                    .needs
                    .iter()
                    .all(|n| self.settled(n).is_some_and(|x| x.passed()))
            })
        })
    }

    /// Ready requests in rank order: starving first (longest wait first), then
    /// effective priority, then how much waiting work they unblock, then wait,
    /// then submission order.
    fn ranked(&self, now: Millis) -> Vec<Candidate> {
        let mut unblocks: BTreeMap<RequestId, u32> = BTreeMap::new();
        for entry in self.entries.values() {
            if matches!(entry.status, Status::Settled(_)) {
                continue;
            }
            for need in &entry.request.needs {
                *unblocks.entry(*need).or_default() += 1;
            }
        }
        let mut candidates: Vec<Candidate> = self
            .ready()
            .filter_map(|seq| {
                let entry = self.entries.get(&seq)?;
                let waited_ms = now.saturating_sub(entry.since);
                let priority = entry.request.priority;
                let rank = Rank {
                    position: 0,
                    priority,
                    effective: u64::from(priority.0)
                        .saturating_add(waited_ms / self.policy.aging_step_ms),
                    unblocks: unblocks.get(&entry.request.id).copied().unwrap_or(0),
                    waited_ms,
                    starving: waited_ms >= self.policy.starvation_ms,
                };
                Some(Candidate { seq, rank })
            })
            .collect();
        candidates.sort_by_key(|c| {
            let r = &c.rank;
            let starving_wait = if r.starving { r.waited_ms } else { 0 };
            (
                Reverse(r.starving),
                Reverse(starving_wait),
                Reverse(r.effective),
                Reverse(r.unblocks),
                Reverse(r.waited_ms),
                c.seq,
            )
        });
        for (position, c) in candidates.iter_mut().enumerate() {
            c.rank.position = u32::try_from(position).unwrap_or(u32::MAX);
        }
        candidates
    }

    /// Admits ranked requests while they fit, per class.
    fn admit(&mut self, now: Millis) -> Vec<Decision> {
        let candidates = self.ranked(now);
        let mut pass = Pass::new(self);
        let decisions: Vec<Decision> = candidates
            .iter()
            .filter_map(|c| {
                self.entries
                    .get(&c.seq)
                    .map(|e| pass.consider(&e.request, c.rank))
            })
            .collect();
        for decision in &decisions {
            let (id, status) = match decision {
                Decision::Admitted { id, reserved, .. } => (
                    id,
                    Status::Running {
                        reserved: *reserved,
                    },
                ),
                Decision::Coalesced { id, leader } => (id, Status::Following { leader: *leader }),
                _ => continue,
            };
            if let Some(entry) = self.index.get(id).and_then(|s| self.entries.get_mut(s)) {
                entry.status = status;
            }
        }
        decisions
    }
}

/// Mutable view of capacity, shares and locks during one admission pass.
struct Pass {
    workstream_slots: u32,
    free: BTreeMap<Class, Resources>,
    /// Capacity held back for a starving request, per class (at most one).
    held: BTreeMap<Class, (RequestId, Resources)>,
    /// Locks held back for a starving request, so lower-ranked requests
    /// cannot take them while it waits for capacity.
    held_locks: BTreeMap<Lock, RequestId>,
    slots: BTreeMap<(Class, Workstream), u32>,
    locks: BTreeMap<Lock, RequestId>,
    /// Evidence keys being produced, by the request producing them.
    producing: BTreeMap<EvidenceKey, RequestId>,
    /// Workstreams with ready work, per class.
    contenders: BTreeMap<Class, BTreeSet<Workstream>>,
}

impl Pass {
    fn new(scheduler: &Scheduler) -> Self {
        let mut slots: BTreeMap<(Class, Workstream), u32> = BTreeMap::new();
        let mut locks = BTreeMap::new();
        let mut producing = BTreeMap::new();
        let mut contenders: BTreeMap<Class, BTreeSet<Workstream>> = BTreeMap::new();
        let ready: BTreeSet<u64> = scheduler.ready().collect();
        for (seq, entry) in &scheduler.entries {
            let r = &entry.request;
            if let Status::Running { reserved } = entry.status {
                *slots.entry((r.class, r.workstream.clone())).or_default() += reserved.slots;
                locks.extend(r.locks.iter().map(|l| (l.clone(), r.id)));
                if let Some(k) = r.evidence {
                    producing.entry(k).or_insert(r.id);
                }
            } else if ready.contains(seq) {
                contenders
                    .entry(r.class)
                    .or_default()
                    .insert(r.workstream.clone());
            }
        }
        let free = [Class::Validation, Class::Development]
            .into_iter()
            .map(|c| (c, scheduler.free(c)))
            .collect();
        Self {
            workstream_slots: scheduler.policy.workstream_slots,
            free,
            held: BTreeMap::new(),
            held_locks: BTreeMap::new(),
            slots,
            locks,
            producing,
            contenders,
        }
    }

    fn consider(&mut self, request: &Request, rank: Rank) -> Decision {
        let id = request.id;
        let deferred = |reason| Decision::Deferred { id, reason, rank };
        if let Some(leader) = request.evidence.and_then(|k| self.producing.get(&k)) {
            return Decision::Coalesced {
                id,
                leader: *leader,
            };
        }
        if let Some((lock, by)) = request
            .locks
            .iter()
            .find_map(|l| self.locks.get(l).map(|by| (l.clone(), *by)))
        {
            // A starving request waits for the lock with its capacity held, so
            // it fits when the lock frees.
            self.hold(request, rank);
            return deferred(Deferral::Locked { lock, by });
        }
        if let Some(holder) = request.locks.iter().find_map(|l| self.held_locks.get(l)) {
            return deferred(Deferral::HeldFor(*holder));
        }
        let key = (request.class, request.workstream.clone());
        let held = self.slots.get(&key).copied().unwrap_or(0);
        let others_waiting = self
            .contenders
            .get(&request.class)
            .is_some_and(|ws| ws.iter().any(|w| *w != request.workstream));
        // A workstream holding nothing may always start, so a request larger
        // than the share is not starved by it.
        if held > 0
            && others_waiting
            && held.saturating_add(request.demand.slots) > self.workstream_slots
        {
            return deferred(Deferral::WorkstreamShare { held });
        }
        let free = self
            .free
            .get(&request.class)
            .copied()
            .unwrap_or(Resources::ZERO);
        let holding = self.held.get(&request.class).copied();
        let available = holding.map_or(free, |(_, h)| free.saturating_sub(&h));
        if request.demand.fits(&available) {
            self.free
                .insert(request.class, free.saturating_sub(&request.demand));
            *self.slots.entry(key).or_default() += request.demand.slots;
            self.locks
                .extend(request.locks.iter().map(|l| (l.clone(), id)));
            if let Some(k) = request.evidence {
                self.producing.insert(k, id);
            }
            return Decision::Admitted {
                id,
                class: request.class,
                reserved: request.demand,
                rank,
            };
        }
        match holding {
            Some((holder, _)) if request.demand.fits(&free) => deferred(Deferral::HeldFor(holder)),
            _ => {
                self.hold(request, rank);
                deferred(Deferral::Capacity)
            }
        }
    }

    /// Holds a starving request's demand and locks back from lower-ranked
    /// requests in this pass: at most one hold per class.
    fn hold(&mut self, request: &Request, rank: Rank) {
        if !rank.starving || self.held.contains_key(&request.class) {
            return;
        }
        self.held
            .insert(request.class, (request.id, request.demand));
        for lock in &request.locks {
            self.held_locks.entry(lock.clone()).or_insert(request.id);
        }
    }
}
