//! In-memory reference implementations of every port, built only from the
//! contract crate's public surface. Each `fault` flag breaks one rule on purpose,
//! so the suite can be shown to catch it.

use continuum_kernel::{ChangeId, GitObjectId, PublishedChange, WorkingChange};
use continuum_ports::*;
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    sync::Mutex,
};

/// Idempotency bindings, scoped per principal; one ledger per operation.
struct Ledger<R, O> {
    bound: HashMap<(Principal, IdempotencyKey), (R, O)>,
}

impl<R: PartialEq, O: Clone> Ledger<R, O> {
    fn new() -> Self {
        Self {
            bound: HashMap::new(),
        }
    }
    /// The first output for this exact request; `IdempotencyConflict` for another request.
    fn replay(
        &self,
        auth: &AuthContext,
        key: &IdempotencyKey,
        request: &R,
    ) -> Result<Option<O>, PortError> {
        match self.bound.get(&(auth.principal().clone(), key.clone())) {
            None => Ok(None),
            Some((bound, out)) if bound == request => Ok(Some(out.clone())),
            Some(_) => Err(PortError::IdempotencyConflict(key.clone())),
        }
    }
    fn bind(&mut self, auth: &AuthContext, key: &IdempotencyKey, request: R, out: O) {
        self.bound
            .insert((auth.principal().clone(), key.clone()), (request, out));
    }
}

fn repository_of(change: &PublishedChange) -> Result<RepositoryId, PortError> {
    RepositoryId::new(change.manifest().base().repository.clone())
}

pub struct MockChange {
    state: Mutex<(
        Ledger<ChangeId, ChangeId>,
        BTreeMap<ChangeId, PublishedChange>,
    )>,
    /// Fault: serve reads without checking `ReadChanges`.
    pub leak_reads: bool,
}

impl MockChange {
    pub fn new() -> Self {
        Self {
            state: Mutex::new((Ledger::new(), BTreeMap::new())),
            leak_reads: false,
        }
    }
}

impl ChangePort for MockChange {
    fn contract(&self) -> ContractVersion {
        CONTRACT
    }
    fn publish(
        &self,
        auth: &AuthContext,
        key: &IdempotencyKey,
        draft: &WorkingChange,
    ) -> Result<Publication, PortError> {
        auth.require(
            Permission::PublishChanges,
            &RepositoryId::new(draft.base.repository.clone())?,
        )?;
        let change = draft
            .publish()
            .map_err(|e| PortError::Invalid(e.to_string()))?;
        let id = change.id().clone();
        let mut guard = self.state.lock().expect("mock lock");
        let (ledger, changes) = &mut *guard;
        if let Some(bound) = ledger.replay(auth, key, &id)? {
            return Ok(Publication {
                change: bound,
                replayed: true,
            });
        }
        changes.insert(id.clone(), change);
        ledger.bind(auth, key, id.clone(), id.clone());
        Ok(Publication {
            change: id,
            replayed: false,
        })
    }
    fn change(&self, auth: &AuthContext, id: &ChangeId) -> Result<PublishedChange, PortError> {
        let guard = self.state.lock().expect("mock lock");
        let hidden = || PortError::NotFound(Subject::Change(id.clone()));
        let change = guard.1.get(id).ok_or_else(hidden)?;
        if !self.leak_reads && !auth.allows(Permission::ReadChanges, &repository_of(change)?) {
            return Err(hidden());
        }
        Ok(change.clone())
    }
}

type DefineRequest = (
    RepositoryId,
    TransactionId,
    TransactionDefinition,
    ExpectedVersion,
);

type Definitions = BTreeMap<(RepositoryId, TransactionId), Vec<TransactionDefinition>>;

pub struct MockTransactions {
    state: Mutex<(Ledger<DefineRequest, Defined>, Definitions)>,
    /// Break the contract: store definitions without their evidence.
    pub drop_evidence: bool,
}

impl MockTransactions {
    pub fn new() -> Self {
        Self {
            state: Mutex::new((Ledger::new(), BTreeMap::new())),
            drop_evidence: false,
        }
    }
}

fn latest(versions: &[TransactionDefinition]) -> Option<Version> {
    Version::new(versions.len() as u64)
}

impl TransactionPort for MockTransactions {
    fn contract(&self) -> ContractVersion {
        CONTRACT
    }
    fn define(
        &self,
        auth: &AuthContext,
        key: &IdempotencyKey,
        repository: &RepositoryId,
        id: &TransactionId,
        definition: &TransactionDefinition,
        expected: ExpectedVersion,
    ) -> Result<Defined, PortError> {
        auth.require(Permission::DefineTransactions, repository)?;
        let request = (repository.clone(), id.clone(), definition.clone(), expected);
        let mut guard = self.state.lock().expect("mock lock");
        let (ledger, store) = &mut *guard;
        if let Some(first) = ledger.replay(auth, key, &request)? {
            return Ok(Defined {
                replayed: true,
                ..first
            });
        }
        let versions = store.entry((repository.clone(), id.clone())).or_default();
        expected.check(latest(versions))?;
        let version = expected.successor()?;
        let stored = match self.drop_evidence {
            true => definition.clone().with_evidence([])?,
            false => definition.clone(),
        };
        versions.push(stored);
        let defined = Defined {
            version,
            replayed: false,
        };
        ledger.bind(auth, key, request, defined);
        Ok(defined)
    }
    fn transaction(
        &self,
        auth: &AuthContext,
        repository: &RepositoryId,
        id: &TransactionId,
    ) -> Result<Versioned<TransactionDefinition>, PortError> {
        auth.require(Permission::ReadChanges, repository)?;
        let guard = self.state.lock().expect("mock lock");
        let missing = || PortError::NotFound(Subject::Transaction(repository.clone(), id.clone()));
        let versions = guard
            .1
            .get(&(repository.clone(), id.clone()))
            .ok_or_else(missing)?;
        let (version, value) = latest(versions).zip(versions.last()).ok_or_else(missing)?;
        Ok(Versioned {
            version,
            value: value.clone(),
        })
    }
}

pub struct MockIntel {
    pub revision: SourceRevision,
    pub findings: Vec<Finding>,
}

impl IntelligencePort for MockIntel {
    fn contract(&self) -> ContractVersion {
        CONTRACT
    }
    fn query(
        &self,
        auth: &AuthContext,
        repository: &RepositoryId,
        _query: &IntelQuery,
    ) -> Result<Answer<IntelPage>, PortError> {
        auth.require(Permission::ReadIntelligence, repository)?;
        Ok(Answer {
            value: IntelPage {
                findings: self.findings.clone(),
                complete: true,
            },
            revision: self.revision.clone(),
            evidence: vec![EvidenceRef([7; 32])],
            contract: CONTRACT,
        })
    }
}

pub struct MockExecution {
    state: Mutex<(Ledger<JobSpec, JobId>, BTreeMap<JobId, Job>)>,
    /// When set, every job finishes at once with this evidence, as a fast worker would.
    pub instant: Option<ExecutionEvidence>,
}

impl MockExecution {
    pub fn new() -> Self {
        Self {
            state: Mutex::new((Ledger::new(), BTreeMap::new())),
            instant: None,
        }
    }
}

impl ExecutionPort for MockExecution {
    fn contract(&self) -> ContractVersion {
        CONTRACT
    }
    fn submit(
        &self,
        auth: &AuthContext,
        key: &IdempotencyKey,
        spec: &JobSpec,
    ) -> Result<Submission, PortError> {
        auth.require(Permission::SubmitJobs, &spec.at.repository)?;
        let mut guard = self.state.lock().expect("mock lock");
        let (ledger, jobs) = &mut *guard;
        if let Some(job) = ledger.replay(auth, key, spec)? {
            return Ok(Submission {
                job,
                replayed: true,
            });
        }
        let id = JobId::new(format!("job-{}", jobs.len() + 1))?;
        jobs.insert(
            id.clone(),
            Job {
                id: id.clone(),
                spec: spec.clone(),
                state: self.instant.map_or(JobState::Queued, JobState::Finished),
            },
        );
        ledger.bind(auth, key, spec.clone(), id.clone());
        Ok(Submission {
            job: id,
            replayed: false,
        })
    }
    fn job(&self, auth: &AuthContext, id: &JobId) -> Result<Job, PortError> {
        let guard = self.state.lock().expect("mock lock");
        let hidden = || PortError::NotFound(Subject::Job(id.clone()));
        let job = guard.1.get(id).ok_or_else(hidden)?;
        if !auth.allows(Permission::ReadJobs, &job.spec.at.repository) {
            return Err(hidden());
        }
        Ok(job.clone())
    }
}

type PromoteRequest = (RepositoryId, GroupDefinition, GitObjectId);

pub struct MockIntegration {
    pub ready: BTreeSet<Vec<(TransactionId, Version)>>,
    state: Mutex<(Ledger<PromoteRequest, GitObjectId>, GitObjectId, u8)>,
    /// Fault: treat readiness as authority and skip the `Promote` check.
    pub readiness_is_authority: bool,
}

impl MockIntegration {
    pub fn new(ready: &[&GroupDefinition], head: GitObjectId) -> Self {
        Self {
            ready: ready.iter().map(|g| g.members().to_vec()).collect(),
            state: Mutex::new((Ledger::new(), head, 0)),
            readiness_is_authority: false,
        }
    }
    fn readiness(&self, group: &GroupDefinition) -> Readiness {
        if self.ready.contains(group.members()) {
            return Readiness::Ready;
        }
        Readiness::Blocked(vec!["validation evidence missing".into()])
    }
}

impl IntegrationPort for MockIntegration {
    fn contract(&self) -> ContractVersion {
        CONTRACT
    }
    fn assess(
        &self,
        auth: &AuthContext,
        repository: &RepositoryId,
        group: &GroupDefinition,
    ) -> Result<Answer<Readiness>, PortError> {
        auth.require(Permission::AssessIntegration, repository)?;
        let head = self.state.lock().expect("mock lock").1.clone();
        Ok(Answer {
            value: self.readiness(group),
            revision: SourceRevision {
                repository: repository.clone(),
                revision: head,
            },
            evidence: vec![],
            contract: CONTRACT,
        })
    }
    fn promote(
        &self,
        auth: &AuthContext,
        key: &IdempotencyKey,
        repository: &RepositoryId,
        group: &GroupDefinition,
        expected_target: &GitObjectId,
    ) -> Result<Promotion, PortError> {
        let permission = if self.readiness_is_authority {
            Permission::AssessIntegration
        } else {
            Permission::Promote
        };
        if !auth.allows(permission, repository) {
            auth.require(Permission::Promote, repository)?;
        }
        let request = (repository.clone(), group.clone(), expected_target.clone());
        let mut guard = self.state.lock().expect("mock lock");
        let (ledger, head, promotions) = &mut *guard;
        if let Some(revision) = ledger.replay(auth, key, &request)? {
            return Ok(Promotion {
                revision,
                replayed: true,
            });
        }
        if head != expected_target {
            return Err(PortError::StaleRevision {
                expected: expected_target.clone(),
                actual: head.clone(),
            });
        }
        if let Readiness::Blocked(reasons) = self.readiness(group) {
            return Err(PortError::NotReady(reasons));
        }
        *promotions += 1;
        *head = GitObjectId::Sha1([*promotions; 20]);
        ledger.bind(auth, key, request, head.clone());
        Ok(Promotion {
            revision: head.clone(),
            replayed: false,
        })
    }
}

type AppendRequest = (Stream, Event, ExpectedVersion);
type Streams = BTreeMap<Stream, Vec<Event>>;

pub struct MockEvents {
    state: Mutex<(Ledger<AppendRequest, Version>, Streams)>,
    /// Fault: append without checking the expected head.
    pub ignore_expected: bool,
}

impl MockEvents {
    pub fn new() -> Self {
        Self {
            state: Mutex::new((Ledger::new(), BTreeMap::new())),
            ignore_expected: false,
        }
    }
}

impl EventPort for MockEvents {
    fn contract(&self) -> ContractVersion {
        CONTRACT
    }
    fn append(
        &self,
        auth: &AuthContext,
        key: &IdempotencyKey,
        stream: &Stream,
        event: &Event,
        expected: ExpectedVersion,
    ) -> Result<Appended, PortError> {
        auth.require(Permission::AppendEvents, &stream.repository)?;
        let request = (stream.clone(), event.clone(), expected);
        let mut guard = self.state.lock().expect("mock lock");
        let (ledger, streams) = &mut *guard;
        if let Some(position) = ledger.replay(auth, key, &request)? {
            return Ok(Appended {
                position,
                replayed: true,
            });
        }
        let events = streams.entry(stream.clone()).or_default();
        let head = Version::new(events.len() as u64);
        if !self.ignore_expected {
            expected.check(head)?;
        }
        let position = head
            .map_or(Some(Version::FIRST), Version::next)
            .ok_or_else(|| PortError::Invalid("stream full".into()))?;
        events.push(event.clone());
        ledger.bind(auth, key, request, position);
        Ok(Appended {
            position,
            replayed: false,
        })
    }
    fn read(
        &self,
        auth: &AuthContext,
        stream: &Stream,
        after: Option<Version>,
        limit: usize,
    ) -> Result<EventPage, PortError> {
        auth.require(Permission::ReadEvents, &stream.repository)?;
        if limit == 0 || limit > MAX_READ {
            return Err(PortError::Invalid(format!("limit must be 1 to {MAX_READ}")));
        }
        let guard = self.state.lock().expect("mock lock");
        let events = guard.1.get(stream).map(Vec::as_slice).unwrap_or_default();
        let head = Version::new(events.len() as u64);
        let skip = after.map_or(0, Version::get);
        if skip > events.len() as u64 {
            return Err(PortError::Invalid("cursor is past the head".into()));
        }
        let recorded = events
            .iter()
            .enumerate()
            .skip(skip as usize)
            .take(limit)
            .filter_map(|(i, e)| {
                Version::new(i as u64 + 1).map(|position| Recorded {
                    position,
                    event: e.clone(),
                })
            })
            .collect();
        Ok(EventPage {
            events: recorded,
            head,
        })
    }
}
