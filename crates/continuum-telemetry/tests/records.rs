//! Application attempts and integration groups, observed from a real journal.

use continuum_application::{
    Application, Applications, Attempt, Conflict, Report, RetryPolicy, Strategy,
};
use continuum_closure::{Closure, Target as ClosureTarget, resolve};
use continuum_group::{Combination, Group, Groups};
use continuum_journal::{Command, CommandKey, EventKind, ExpectedVersion, Journal, NewEvent};
use continuum_kernel::{
    Annotations, FileMode, FileState, GitBase, GitObjectId, GitPath, Modification, Provenance,
    PublishedChange, WorkingChange,
};
use continuum_ports::{Principal, RepositoryId, TransactionId, Version};
use continuum_store::{ChangeStore, LocalChangeStore};
use continuum_telemetry::findings::{self, Kind};
use continuum_telemetry::model::{
    Config, Coverage, LiveMetric, Metric, Observation, Role, Snapshot, Source, Subject, Value,
};
use continuum_telemetry::{live, report};
use continuum_transaction::{Branch, Manifest, Membership, Target, TransactionVersion};
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};

const REPOSITORY: &str = "repo:telemetry";
const SECRET: &str = "token=hunter2-secret";
const ACTOR: &str = "agent:private-name";
const PATH: &str = "src/private-path.rs";

static NEXT: AtomicU32 = AtomicU32::new(0);

/// A journal and one published change to apply.
struct Fixture {
    root: PathBuf,
    journal: Journal,
    store: LocalChangeStore,
    change: PublishedChange,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn commit(byte: u8) -> GitObjectId {
    GitObjectId::Sha1([byte; 20])
}

fn path() -> GitPath {
    GitPath::new(PATH.as_bytes().to_vec()).expect("path")
}

fn strategy(tool: &str) -> Strategy {
    Strategy::new("exact-path", tool).expect("strategy")
}

fn actor() -> Principal {
    Principal::new(ACTOR).expect("principal")
}

fn applied() -> Report {
    Report::Applied {
        tree: commit(0x99),
        evidence: Vec::new(),
    }
}

impl Fixture {
    fn new() -> Self {
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let name = format!("continuum-telemetry-records-{}-{n}", std::process::id());
        let root = std::env::temp_dir().join(name);
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).expect("create temp dir");
        let change = WorkingChange {
            base: GitBase {
                repository: REPOSITORY.into(),
                revision: commit(0x11),
                tree: commit(0x22),
            },
            modifications: vec![Modification {
                path: path(),
                before: None,
                after: Some(FileState {
                    mode: FileMode::Regular,
                    object: commit(1),
                }),
            }],
            parents: vec![],
            dependencies: vec![],
            provenance: Provenance {
                actor: ACTOR.into(),
                work_items: vec!["mill:1927".into()],
            },
            annotations: Annotations::default(),
        }
        .publish()
        .expect("publish");
        let store = LocalChangeStore::open(root.join("store")).expect("store");
        store.publish(&change).expect("store change");
        Self {
            journal: Journal::open(root.join("j")).expect("journal").0,
            root,
            store,
            change,
        }
    }

    fn closure(&self, base: u8) -> Closure {
        let target = ClosureTarget {
            repository: REPOSITORY.into(),
            revision: commit(base),
        };
        resolve(&self.store, &target, &[self.change.id().clone()]).expect("closure")
    }

    /// Record applications in order; their events are the next of the journal.
    fn record(&mut self, all: &[&Application]) {
        let mut store = Applications::load(&self.journal).expect("load");
        for application in all {
            store
                .record(&mut self.journal, application)
                .expect("record");
        }
    }

    fn observe(&self, config: Config) -> Snapshot {
        live::observe(&self.journal, config).expect("observe")
    }

    /// One attempt per outcome; the stale one is retried and then applies.
    fn outcomes(&self) -> [Application; 5] {
        let finish = |tool: &str, base: u8, report| {
            Attempt::begin(&self.closure(0x11), strategy(tool), actor())
                .finish(&commit(base), report)
                .expect("finish")
        };
        let conflict = Conflict {
            change: self.change.id().clone(),
            path: path(),
        };
        let stale = finish("git 1", 0x12, applied());
        let policy = RetryPolicy::new(2).expect("policy");
        let retry = stale
            .retry(policy, &self.closure(0x12), actor())
            .expect("retry")
            .finish(&commit(0x12), applied())
            .expect("finish");
        [
            stale,
            retry,
            finish("git 2", 0x11, Report::Conflicted(vec![conflict])),
            finish("git 3", 0x11, Report::Failed(SECRET.into())),
            finish("git 4", 0x11, applied()),
        ]
    }

    fn group(&self) -> Group {
        let repository = RepositoryId::new(REPOSITORY).expect("repository");
        let target = Target {
            repository: repository.clone(),
            branch: Branch::new("refs/heads/main").expect("branch"),
            base: commit(0x11),
        };
        let membership =
            Membership::new(target, vec![self.change.id().clone()], []).expect("membership");
        let manifest = Manifest::new(membership, [], []).expect("manifest");
        let version = TransactionVersion {
            repository,
            id: TransactionId::new("T-1").expect("transaction"),
            version: Version::FIRST,
            digest: manifest.digest(),
            manifest,
            actor: actor(),
            seq: 1,
        };
        Group::assemble(Combination::Ordered, &[version]).expect("group")
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn find(s: &Snapshot, stream: String, metric: LiveMetric) -> &Observation {
    let subject = Subject::Stream(stream);
    let mut hits = s
        .observations
        .iter()
        .filter(|o| o.metric == Metric::Live(metric) && o.subject == subject);
    let hit = hits.next().expect("observation");
    assert!(hits.next().is_none(), "one per record");
    hit
}

/// Sequence number, kind and schema of every event an observation cites.
fn cited(o: &Observation) -> Vec<(u64, &'static str, u16)> {
    let Source::Journal { events, .. } = &o.source else {
        panic!("journal source");
    };
    events.iter().map(|e| (e.seq, e.kind, e.schema)).collect()
}

#[test]
fn every_attempt_is_observed_with_its_outcome_and_events() {
    let mut f = Fixture::new();
    let all = f.outcomes();
    f.record(&all.each_ref());
    let s = f.observe(Config::default());
    let expect = [
        ("stale_base", 0, vec![1]),
        ("applied", 1, vec![1, 2]),
        ("conflicted", 0, vec![3]),
        ("failed", 0, vec![4]),
        ("applied", 0, vec![5]),
    ];
    for ((seq, application), (class, retry, events)) in (1u64..).zip(&all).zip(expect) {
        let stream = format!("application/{}", hex(application.id().digest()));
        let outcome = find(&s, stream.clone(), LiveMetric::ApplicationOutcome);
        assert_eq!(outcome.value, Value::Class(class));
        assert_eq!(cited(outcome), [(seq, "application.recorded", 1)]);
        assert_eq!(
            outcome.revision,
            Some(application.closure().to_string()),
            "the exact closure applied"
        );
        let retried = find(&s, stream, LiveMetric::ApplicationRetry);
        assert_eq!(retried.value, Value::Measured(retry));
        let seqs: Vec<u64> = cited(retried).iter().map(|e| e.0).collect();
        assert_eq!(seqs, events, "a retry cites the attempt it retries");
    }
    assert_eq!(s.observations.len(), 2 * all.len());
    assert!(s.rejected.is_empty());
}

#[test]
fn groups_are_observed_with_their_size() {
    let mut f = Fixture::new();
    let group = f.group();
    Groups::load(&f.journal)
        .and_then(|mut groups| groups.record(&mut f.journal, &group))
        .expect("record");
    let s = f.observe(Config::default());
    for metric in [LiveMetric::GroupTransactions, LiveMetric::GroupChanges] {
        let o = find(&s, format!("group/{}", hex(&group.id().0)), metric);
        assert_eq!(o.value, Value::Measured(1));
        assert_eq!(cited(o), [(1, "group.recorded", 1)]);
        assert_eq!(o.revision, Some(group.id().to_string()));
        assert_eq!(o.metric.role(), Role::Volume);
    }
    assert_eq!(s.observations.len(), 2);
}

#[test]
fn applications_and_groups_are_covered() {
    let f = Fixture::new();
    let s = f.observe(Config::default());
    for area in ["application attempts", "integration groups"] {
        assert!(s.coverage.contains(&(area, Coverage::Observed)), "{area}");
    }
}

#[test]
fn forged_records_are_listed_and_never_observed() {
    let mut f = Fixture::new();
    f.record(&f.outcomes().each_ref()[..1]);
    let mut forged = Vec::new();
    for (n, kind) in ["application.recorded", "group.recorded"]
        .iter()
        .enumerate()
    {
        let command = Command {
            key: CommandKey::new(format!("forged-{n}")).expect("key"),
            stream: continuum_journal::StreamId::new(format!("forged/{n}")).expect("stream"),
            expected: ExpectedVersion::Any,
            events: vec![NewEvent {
                kind: EventKind::new(*kind).expect("kind"),
                schema: 1,
                artifacts: Vec::new(),
                payload: vec![1],
            }],
        };
        forged.push(f.journal.append(command).expect("append").first_seq);
    }
    let s = f.observe(Config::default());
    assert_eq!(s.rejected, forged);
    assert_eq!(s.observations.len(), 2, "only the genuine attempt");
}

#[test]
fn reasons_actors_and_paths_are_never_copied() {
    let mut f = Fixture::new();
    f.record(&f.outcomes().each_ref());
    let s = f.observe(Config::default());
    for text in [report::render(&s), report::observations_jsonl(&s)] {
        for private in ["hunter2", ACTOR, PATH] {
            assert!(!text.contains(private), "{private} leaked");
        }
    }
}

#[test]
fn outcome_rates_and_retries_reach_the_report() {
    let mut f = Fixture::new();
    f.record(&f.outcomes().each_ref());
    let s = f.observe(Config::default());
    let text = report::render(&s);
    assert!(
        text.contains("applied=2,conflicted=1,failed=1,stale_base=1"),
        "{text}"
    );
    let found = findings::findings(&s);
    let retry = found
        .iter()
        .find(|f| f.metric == Metric::Live(LiveMetric::ApplicationRetry))
        .expect("1 of 5 attempts is a retry, at the 20% threshold");
    assert_eq!((retry.rule, retry.kind), ("repeat_share", Kind::Observed));
}
