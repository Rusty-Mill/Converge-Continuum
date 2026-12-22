//! M3 proof (Mill Board #912): the six v1.0 recovery cases (specification
//! p. 24) run across several agents' validated changes against a real bare Git
//! remote, with faults injected around real compare-and-swap updates. Shared by
//! `tests/m3_proof.rs` (CI) and `examples/m3_proof.rs` (the bounded demo), so the
//! report and the assertions come from the same runs. See `docs/m3-proof-v1.md`.
// The test binary asserts per case; the example renders the report.
#![allow(dead_code)]

use crate::common::*;
use continuum_promotion::{Disposition, Recovered};
use std::{
    fmt::Write as _,
    sync::{Arc, Barrier, mpsc},
    thread,
    time::Instant,
};

/// Agents and their changes on the shared base: name, path, marker line.
pub const AGENTS: [(&str, &str, &str); 3] = [
    ("alpha", "alpha.txt", "alpha-1"),
    ("beta", "beta.txt", "beta-1"),
    ("gamma", "gamma.txt", "gamma-1"),
];

/// Rounds of the two-instance race in case 4b.
pub const RACE_ROUNDS: usize = 4;

/// A real [`GitRemote`] with one fault injected around each compare-and-swap,
/// counting what was sent and what the remote actually applied.
pub struct Faulty {
    pub inner: GitRemote,
    pub steps: VecDeque<Step>,
    /// Crash on the read-back that follows the next update (confirmation).
    pub crash_on_read_back: bool,
    pub sent: usize,
    pub applied: Vec<GitObjectId>,
    armed: bool,
}

impl Faulty {
    pub fn over(inner: GitRemote) -> Self {
        Self {
            inner,
            steps: VecDeque::new(),
            crash_on_read_back: false,
            sent: 0,
            applied: Vec::new(),
            armed: false,
        }
    }
}

impl Remote for Faulty {
    fn repository(&self) -> &RepositoryId {
        self.inner.repository()
    }

    fn read(&mut self, branch: &Branch) -> Result<Option<GitObjectId>, RemoteError> {
        if std::mem::take(&mut self.armed) {
            panic!("crash during confirmation, before the outcome was recorded");
        }
        self.inner.read(branch)
    }

    fn compare_and_swap(
        &mut self,
        branch: &Branch,
        expected: &GitObjectId,
        new: &GitObjectId,
    ) -> Cas {
        let step = self.steps.pop_front().unwrap_or(Step::Honest);
        match step {
            Step::CrashBeforeSend => panic!("crash before the update was sent"),
            Step::Unsupported => return Cas::NotSent("provider lacks compare-and-swap".into()),
            Step::Lose => {
                self.sent += 1;
                return Cas::Unknown("timed out".into());
            }
            Step::Honest | Step::ApplyThenLose | Step::ApplyThenCrash => {}
        }
        self.sent += 1;
        let reply = self.inner.compare_and_swap(branch, expected, new);
        if reply == Cas::Updated {
            self.applied.push(new.clone());
        }
        self.armed = self.crash_on_read_back;
        match step {
            Step::ApplyThenLose => Cas::Unknown("connection reset".into()),
            Step::ApplyThenCrash => panic!("crash after the remote applied the update"),
            _ => reply,
        }
    }
}

/// One Converge instance: a journal, authority and promotion projection over a
/// local repository, several agents' validated changes on its base, and a bare
/// remote holding that base.
pub struct World {
    pub f: Fixture,
    pub agents: Vec<Agent>,
    /// Operations prepared so far: agent index, operation, candidate.
    pub ops: Vec<(usize, OperationId, GitObjectId)>,
}

impl World {
    /// An instance with the agents at `which` (indexes into [`AGENTS`]).
    pub fn new(which: &[usize]) -> Self {
        let f = Fixture::new();
        let agents = which
            .iter()
            .map(|&i| {
                let (name, path, marker) = AGENTS[i];
                Agent::validate(&f.repo, &f.main, &f.artifacts, name, path, marker)
            })
            .collect();
        Self {
            f,
            agents,
            ops: Vec::new(),
        }
    }

    pub fn url(&self) -> String {
        self.f.remote_dir.to_string_lossy().into_owned()
    }

    /// Agent `a`'s candidate commit: its validated tree on the base.
    pub fn candidate(&self, a: usize) -> GitObjectId {
        let agent = &self.agents[a];
        let hex = self.f.repo.git(
            &[
                "commit-tree",
                &agent.tree,
                "-p",
                &self.f.main,
                "-m",
                agent.name,
            ],
            b"",
        );
        self.f.repo.oid(&hex)
    }

    fn target(&self, a: usize, candidate: &GitObjectId) -> Target {
        Target {
            repository: repo_id(),
            branch: Branch::new("main").expect("branch"),
            expected_base: self.f.base.clone(),
            candidate: candidate.clone(),
            group: self.agents[a].group.definition().expect("group"),
        }
    }

    /// Authorize agent `a`'s candidate under a scoped test grant, without
    /// recording an intent (the process stops here in case 1).
    pub fn authorize_only(&mut self, a: usize) -> Permit {
        let candidate = self.candidate(a);
        let target = self.target(a, &candidate);
        let name = self.agents[a].name;
        let grant = self.f.grant_for(&target, name);
        let request = continuum_authority::Request {
            target,
            evidence: vec![EvidenceRef(*self.agents[a].inputs.key().digest())],
            grant: Some(grant),
        };
        let (_, permit) = self
            .f
            .authority
            .authorize(&mut self.f.journal, &auth(name, true), request)
            .expect("authorize");
        permit.expect("allowed")
    }

    /// Prepare agent `a`'s candidate: gate, authorize, record the intent.
    pub fn prepare(&mut self, a: usize) -> (OperationId, Permit) {
        let candidate = self.candidate(a);
        let target = self.target(a, &candidate);
        let agent = &self.agents[a];
        let grant = self.f.grant_for(&target, agent.name);
        let (id, permit) = self
            .f
            .prepare_as(
                agent.name,
                target,
                grant,
                &agent.group,
                &agent.inputs,
                Some(&agent.evidence),
            )
            .expect("prepare");
        self.ops.push((a, id, candidate));
        (id, permit)
    }

    pub fn remote(&self) -> Faulty {
        Faulty::over(self.f.git_remote())
    }

    pub fn promote(
        &mut self,
        a: usize,
        permit: &Permit,
        remote: &mut dyn Remote,
        id: &OperationId,
    ) -> Phase {
        self.f
            .promotions
            .promote(
                &mut self.f.journal,
                &mut self.f.authority,
                &auth(self.agents[a].name, true),
                permit,
                remote,
                id,
            )
            .expect("promote")
    }

    /// Promote, stopping the process if the remote panics (an injected crash).
    pub fn promote_until_crash(
        &mut self,
        a: usize,
        permit: &Permit,
        remote: &mut Faulty,
        id: &OperationId,
    ) {
        let _ = catch_unwind(AssertUnwindSafe(|| self.promote(a, permit, remote, id)));
    }

    /// Restart (journal reopened, projections rebuilt), recover against the
    /// remote, and resume what recovery allows. Returns what recovery found and
    /// the time from restart to every operation settled.
    pub fn restart_and_recover(&mut self, remote: &mut Faulty) -> (Vec<Recovered>, Duration) {
        let start = Instant::now();
        self.f.restart();
        let mut objects = GitCli::open(&self.f.repo.dir()).expect("open");
        let found = self
            .f
            .promotions
            .recover(&mut self.f.journal, remote, &mut objects)
            .expect("recover");
        for r in &found {
            if let Disposition::Resume { .. } = r.disposition {
                self.resume(remote, &r.id);
            }
        }
        (found, start.elapsed())
    }

    /// Re-authorize the intent after a restart and promote it again.
    pub fn resume(&mut self, remote: &mut Faulty, id: &OperationId) -> Phase {
        let a = self.agent_of(id);
        let intent = self.f.promotions.get(id).expect("op").intent.clone();
        let (_, permit) = self
            .f
            .authority
            .authorize(
                &mut self.f.journal,
                &auth(self.agents[a].name, true),
                intent.request(),
            )
            .expect("authorize");
        self.promote(a, &permit.expect("allowed"), remote, id)
    }

    fn agent_of(&self, id: &OperationId) -> usize {
        self.ops
            .iter()
            .find(|(_, op, _)| op == id)
            .expect("prepared here")
            .0
    }

    /// Someone outside Converge moves the branch: a fast-forward push of an
    /// unrelated commit straight to the bare remote.
    pub fn push_external(&self) -> GitObjectId {
        let hex = self.f.repo.git(
            &[
                "commit-tree",
                &self.f.repo.tree(&self.f.main),
                "-p",
                &self.f.main,
                "-m",
                "external",
            ],
            b"",
        );
        let url = self.url();
        self.f.repo.git(
            &["push", "--quiet", &url, &format!("{hex}:refs/heads/main")],
            b"",
        );
        self.f.repo.oid(&hex)
    }

    pub fn remote_value(&self) -> GitObjectId {
        self.f.repo.oid(&self.f.remote_main())
    }

    pub fn phase(&self, id: &OperationId) -> Phase {
        self.f.phase(id)
    }

    /// Each agent's source change, re-imported from its Git commit, still has
    /// the published identity and canonical bytes.
    pub fn sources_intact(&self) -> bool {
        self.agents.iter().all(|a| {
            let again = self.f.repo.change(&a.commit, &[]);
            again == a.change
                && PublishedChange::verify(a.change.id(), a.change.canonical_bytes()).is_ok()
        })
    }

    /// Judge every operation against the remote ref and the updates applied.
    pub fn tally(&self, name: &'static str, remote: &Faulty, recovery: Option<Duration>) -> Case {
        let mut case = Case::new(name, self.agents.len(), recovery);
        let value = self.remote_value();
        for (_, id, candidate) in &self.ops {
            let applied = remote.applied.contains(candidate);
            case.judge(&self.phase(id), candidate, &value, applied);
        }
        case.sent = remote.sent;
        case.applied = remote.applied.len();
        case.duplicate = duplicates(&remote.applied);
        case.sources_intact = self.sources_intact();
        case.rejected = self.f.promotions.rejected().len();
        case
    }
}

fn duplicates(applied: &[GitObjectId]) -> usize {
    let unique: BTreeSet<_> = applied.iter().map(continuum_git::hex).collect();
    applied.len() - unique.len()
}

/// The measured outcome of one case.
#[derive(Clone, Debug, Default)]
pub struct Case {
    pub name: &'static str,
    pub agents: usize,
    pub operations: usize,
    /// Compare-and-swap requests sent to the remote.
    pub sent: usize,
    /// Updates the remote actually applied.
    pub applied: usize,
    pub confirmed: usize,
    pub diverged: usize,
    /// `Confirmed` while the remote does not hold the candidate.
    pub false_success: usize,
    /// Not confirmed although the remote holds (or applied) the candidate.
    pub false_failure: usize,
    /// The same candidate applied more than once.
    pub duplicate: usize,
    /// An operation still unfinished at the end.
    pub unsettled: usize,
    /// `Diverged` without the observed value, or not matching the remote.
    pub silent_divergence: usize,
    pub sources_intact: bool,
    /// Journal events replay refused (injected duplicates).
    pub rejected: usize,
    pub recovery: Option<Duration>,
}

impl Case {
    fn new(name: &'static str, agents: usize, recovery: Option<Duration>) -> Self {
        Self {
            name,
            agents,
            recovery,
            ..Self::default()
        }
    }

    fn judge(
        &mut self,
        phase: &Phase,
        candidate: &GitObjectId,
        remote: &GitObjectId,
        applied: bool,
    ) {
        self.operations += 1;
        let holds = remote == candidate;
        match phase {
            Phase::Confirmed => {
                self.confirmed += 1;
                self.false_success += usize::from(!holds);
            }
            Phase::Diverged { observed } => {
                self.diverged += 1;
                self.false_failure += usize::from(holds || applied);
                self.silent_divergence += usize::from(observed.as_ref() != Some(remote));
            }
            Phase::Failed { .. } | Phase::Canceled => {
                self.false_failure += usize::from(holds || applied);
            }
            _ => self.unsettled += 1,
        }
    }

    /// Fold race rounds into one row.
    fn absorb(&mut self, other: &Case) {
        self.operations += other.operations;
        self.sent += other.sent;
        self.applied += other.applied;
        self.confirmed += other.confirmed;
        self.diverged += other.diverged;
        self.false_success += other.false_success;
        self.false_failure += other.false_failure;
        self.duplicate += other.duplicate;
        self.unsettled += other.unsettled;
        self.silent_divergence += other.silent_divergence;
        self.rejected += other.rejected;
        self.sources_intact &= other.sources_intact;
    }

    /// The card's invariants: no false confirmation, no duplicate promotion,
    /// sources unchanged, divergence explicit, nothing left unfinished.
    pub fn assert_sound(&self) {
        let n = self.name;
        assert_eq!(self.false_success, 0, "{n}: false Confirmed");
        assert_eq!(self.false_failure, 0, "{n}: false failure");
        assert_eq!(self.duplicate, 0, "{n}: duplicate promotion");
        assert_eq!(self.unsettled, 0, "{n}: unsettled operation");
        assert_eq!(self.silent_divergence, 0, "{n}: divergence not explicit");
        assert!(self.sources_intact, "{n}: a source change was mutated");
        assert_eq!(
            self.applied, self.confirmed,
            "{n}: applied updates = confirmations"
        );
    }
}

/// Case 1. Alpha is authorized but the process stops before its intent is
/// durable; beta's intent is already recorded. Recovery finds only beta,
/// resumes it, and alpha leaves no trace on the remote.
pub fn crash_before_intent() -> Case {
    let mut w = World::new(&[0, 1]);
    let _alpha = w.authorize_only(0);
    let (beta, _) = w.prepare(1);
    let mut remote = w.remote();
    let (found, took) = w.restart_and_recover(&mut remote);
    assert_eq!(found.len(), 1, "only the durable intent is recovered");
    assert_eq!(found[0].id, beta);
    assert_eq!(w.phase(&beta), Phase::Confirmed);
    w.tally("1 crash before durable intent", &remote, Some(took))
}

/// Case 2. Three agents' intents on one base are recorded, then the process
/// stops before any update. Recovery resumes them in turn: the first confirms,
/// the other two find the base moved and diverge without sending.
pub fn crash_after_intent() -> Case {
    let mut w = World::new(&[0, 1, 2]);
    for a in 0..3 {
        w.prepare(a);
    }
    let mut remote = w.remote();
    let (found, took) = w.restart_and_recover(&mut remote);
    assert!(
        found
            .iter()
            .all(|r| matches!(r.disposition, Disposition::Resume { attempts: 0 }))
    );
    assert_eq!(
        remote.sent, 1,
        "the losers read the moved base and send nothing"
    );
    w.tally("2 crash after intent, before update", &remote, Some(took))
}

/// Case 3. Alpha's update is applied and the reply is lost (`OutcomeUnknown`);
/// beta waits on the same base. After a restart, recovery confirms alpha from
/// one read and records beta's divergence; nothing is sent again.
pub fn lost_response() -> Case {
    let mut w = World::new(&[0, 1]);
    let (alpha, permit) = w.prepare(0);
    let (beta, _) = w.prepare(1);
    let mut remote = w.remote();
    remote.steps.push_back(Step::ApplyThenLose);
    assert!(matches!(
        w.promote(0, &permit, &mut remote, &alpha),
        Phase::OutcomeUnknown { .. }
    ));
    let (_, took) = w.restart_and_recover(&mut remote);
    assert_eq!(w.phase(&alpha), Phase::Confirmed);
    assert!(matches!(w.phase(&beta), Phase::Diverged { .. }));
    assert_eq!(remote.sent, 1, "no blind retry");
    w.tally(
        "3 lost response after successful update",
        &remote,
        Some(took),
    )
}

/// Case 4a. Three agents prepared on one base in one instance, promoted in
/// turn: exactly one confirms.
pub fn competing_in_one_instance() -> Case {
    let mut w = World::new(&[0, 1, 2]);
    let prepared: Vec<_> = (0..3).map(|a| w.prepare(a)).collect();
    let mut remote = w.remote();
    for (a, (id, permit)) in prepared.iter().enumerate() {
        w.promote(a, permit, &mut remote, id);
    }
    assert_eq!(remote.sent, 1);
    w.tally("4a competing promotions, one instance", &remote, None)
}

/// Case 4b. Two independent instances (own journal, authority and agent) race
/// promotions on the same base of one bare remote, released together by a
/// barrier, for [`RACE_ROUNDS`] rounds. Each round exactly one confirms.
pub fn competing_instances() -> Case {
    let mut total = Case::new("4b competing promotions, two instances racing", 2, None);
    total.sources_intact = true;
    for _ in 0..RACE_ROUNDS {
        let round = race_round();
        total.absorb(&round);
        assert_eq!(
            (round.confirmed, round.diverged),
            (1, 1),
            "one winner per round"
        );
    }
    total
}

fn race_round() -> Case {
    let barrier = Arc::new(Barrier::new(2));
    let (url_tx, url_rx) = mpsc::channel::<(String, GitObjectId)>();
    let host = {
        let barrier = Arc::clone(&barrier);
        thread::spawn(move || {
            let mut w = World::new(&[0]);
            let mut remote = w.remote();
            url_tx.send((w.url(), w.f.base.clone())).expect("send url");
            let (id, permit) = w.prepare(0);
            barrier.wait();
            w.promote(0, &permit, &mut remote, &id);
            barrier.wait();
            (w.tally("race host", &remote, None), w.remote_value())
        })
    };
    let guest = thread::spawn(move || {
        let mut w = World::new(&[1]);
        let (url, base) = url_rx.recv().expect("host url");
        assert_eq!(w.f.base, base, "both instances start from one base");
        let inner = GitRemote::new(repo_id(), &w.f.repo.dir(), &url, Duration::from_secs(30));
        let mut remote = Faulty::over(inner);
        let (id, permit) = w.prepare(0);
        barrier.wait();
        w.promote(0, &permit, &mut remote, &id);
        let phase = w.phase(&id);
        barrier.wait();
        (
            phase,
            w.ops[0].2.clone(),
            remote.sent,
            remote.applied,
            w.sources_intact(),
        )
    });
    let (guest_phase, guest_candidate, sent, applied, intact) = guest.join().expect("guest");
    let (mut round, value) = host.join().expect("host");
    // Judge the guest against the shared ref, read after both promoted.
    round.judge(
        &guest_phase,
        &guest_candidate,
        &value,
        applied.contains(&guest_candidate),
    );
    round.sent += sent;
    round.applied += applied.len();
    round.sources_intact &= intact;
    round
}

/// Case 5. Beta's process crashes before its update leaves; while it is down
/// an external push moves the branch. Alpha, still live in another worker,
/// reads the moved ref and diverges without sending. After the restart,
/// recovery records beta's divergence. The external commit stays.
pub fn external_change() -> Case {
    let mut w = World::new(&[0, 1]);
    let (alpha, alpha_permit) = w.prepare(0);
    let (beta, beta_permit) = w.prepare(1);
    let mut remote = w.remote();
    remote.steps.push_back(Step::CrashBeforeSend);
    w.promote_until_crash(1, &beta_permit, &mut remote, &beta);
    let external = w.push_external();
    let live = w.promote(0, &alpha_permit, &mut remote, &alpha);
    assert_eq!(
        live,
        Phase::Diverged {
            observed: Some(external.clone())
        }
    );
    let (found, took) = w.restart_and_recover(&mut remote);
    assert_eq!(found.len(), 1);
    assert!(matches!(w.phase(&beta), Phase::Diverged { .. }));
    assert_eq!(remote.sent, 0, "nothing sent over the external change");
    assert_eq!(
        w.remote_value(),
        external,
        "the external change is left in place"
    );
    w.tally("5 external unexpected ref change", &remote, Some(took))
}

/// Case 6. Alpha's update is applied and the process crashes while reading it
/// back to confirm. Recovery confirms it without a resend. Then a duplicate of
/// the confirmation event is written straight to the journal and the same
/// command is replayed: the rebuilt projection is unchanged, the duplicate is
/// refused, the replayed command adds nothing.
pub fn crash_during_confirmation() -> Case {
    let mut w = World::new(&[0, 1]);
    let (alpha, permit) = w.prepare(0);
    let (beta, _) = w.prepare(1);
    let mut remote = w.remote();
    remote.crash_on_read_back = true;
    w.promote_until_crash(0, &permit, &mut remote, &alpha);
    remote.crash_on_read_back = false;
    assert_eq!(
        remote.applied.len(),
        1,
        "the remote applied before the crash"
    );
    let (_, took) = w.restart_and_recover(&mut remote);
    assert_eq!(w.phase(&alpha), Phase::Confirmed);
    assert!(matches!(w.phase(&beta), Phase::Diverged { .. }));

    let before = w.f.promotions.get(&alpha).cloned();
    let stream = StreamId::new(format!("promotion/{}", alpha.hex())).expect("stream");
    let mut recorded =
        w.f.journal
            .read_stream(&stream, 0, usize::MAX)
            .expect("read");
    // The last command: the outcome and its time.
    let last = recorded.split_off(recorded.len() - 2);
    let events: Vec<NewEvent> = last
        .iter()
        .map(|e| NewEvent {
            kind: e.kind.clone(),
            schema: e.schema,
            artifacts: e.artifacts.clone(),
            payload: e.payload.clone(),
        })
        .collect();
    let replayed = Command {
        key: last[0].key.clone(),
        stream: stream.clone(),
        expected: ExpectedVersion::Exact(last[0].version - 1),
        events: events.clone(),
    };
    let head = w.f.journal.head();
    w.f.journal.append(replayed).expect("replay is idempotent");
    assert_eq!(w.f.journal.head(), head, "a replayed command adds nothing");
    w.f.journal
        .append(Command {
            key: CommandKey::new(format!("duplicate/{}", alpha.hex())).expect("key"),
            stream: stream.clone(),
            expected: ExpectedVersion::Exact(last[1].version),
            events,
        })
        .expect("append duplicate");
    w.f.restart();
    assert_eq!(
        w.f.promotions.get(&alpha).cloned(),
        before,
        "projection rebuilt unchanged"
    );
    assert_eq!(remote.sent, 1);
    w.tally(
        "6 crash during confirmation/projection",
        &remote,
        Some(took),
    )
}

/// Every case, in report order.
pub fn all() -> Vec<Case> {
    vec![
        crash_before_intent(),
        crash_after_intent(),
        lost_response(),
        competing_in_one_instance(),
        competing_instances(),
        external_change(),
        crash_during_confirmation(),
    ]
}

/// The report as a Markdown table.
pub fn markdown(cases: &[Case]) -> String {
    let mut out = String::from(
        "| Case | Agents | Ops | Sent | Applied | Confirmed | Diverged | False success | False failure | Duplicate | Sources intact | Refused events | Recovery |\n\
         | --- | --: | --: | --: | --: | --: | --: | --: | --: | --: | --- | --: | --: |\n",
    );
    for c in cases {
        let recovery = c.recovery.map_or_else(
            || "n/a".to_owned(),
            |d| format!("{:.1} ms", d.as_secs_f64() * 1e3),
        );
        let _ = writeln!(
            out,
            "| {} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} |",
            c.name,
            c.agents,
            c.operations,
            c.sent,
            c.applied,
            c.confirmed,
            c.diverged,
            c.false_success,
            c.false_failure,
            c.duplicate,
            if c.sources_intact { "yes" } else { "NO" },
            c.rejected,
            recovery,
        );
    }
    out
}
