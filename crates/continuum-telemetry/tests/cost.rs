//! Agent cost, observed from real reports on changes of a real transaction.

use continuum_api::{ChangeApi, LocalCommandLog};
use continuum_cost::{KIND, Model, Purpose, Recorder, Report, SCHEMA, Spend};
use continuum_journal::{
    Command, CommandKey, EventKind, ExpectedVersion, Journal, NewEvent, StreamId,
};
use continuum_kernel::*;
use continuum_ports::{
    AuthContext, ChangePort, ExpectedVersion as PortExpected, IdempotencyKey, Permission,
    Principal, RepositoryId,
};
use continuum_store::LocalChangeStore;
use continuum_telemetry::model::{
    Config, Coverage, LiveMetric, Metric, Missing, Observation, Role, Snapshot, Source, Subject,
    Unit, Value,
};
use continuum_telemetry::{findings, live, report};
use continuum_transaction::{
    Branch, CheckName, Manifest, Membership, PolicyRef, Target, TransactionId, Transactions,
};
use std::fs;
use std::path::PathBuf;

type Api = ChangeApi<LocalChangeStore, LocalCommandLog>;

struct Dir(PathBuf);

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn repo() -> RepositoryId {
    RepositoryId::new("repo:cost").expect("repository")
}

fn agent() -> AuthContext {
    AuthContext::new(
        Principal::new("agent:a").expect("principal"),
        [
            Permission::PublishChanges,
            Permission::ReadChanges,
            Permission::DefineTransactions,
            Permission::AppendEvents,
        ]
        .map(|p| (p, repo())),
    )
}

fn key(k: &str) -> IdempotencyKey {
    IdempotencyKey::new(k).expect("key")
}

fn publish(api: &Api, seed: u8) -> ChangeId {
    let draft = WorkingChange {
        base: GitBase {
            repository: repo().as_str().into(),
            revision: GitObjectId::Sha1([0x11; 20]),
            tree: GitObjectId::Sha1([0x22; 20]),
        },
        modifications: vec![Modification {
            path: GitPath::new(format!("src/f{seed}.rs").into_bytes()).expect("path"),
            before: None,
            after: Some(FileState {
                mode: FileMode::Regular,
                object: GitObjectId::Sha1([seed; 20]),
            }),
        }],
        parents: vec![],
        dependencies: vec![],
        provenance: Provenance {
            actor: "agent:a".into(),
            work_items: vec!["mill:1929".into()],
        },
        annotations: Annotations::default(),
    };
    ChangePort::publish(api, &agent(), &key(&format!("pub-{seed}")), &draft)
        .expect("publish")
        .change
}

/// The one observation of `metric` on `change` for `purpose`.
fn find<'a>(
    s: &'a Snapshot,
    metric: LiveMetric,
    change: &ChangeId,
    purpose: Option<Purpose>,
) -> &'a Observation {
    let mut hits = s.observations.iter().filter(|o| {
        o.metric == Metric::Live(metric)
            && matches!(&o.subject, Subject::Spend { change: c, purpose: p, .. }
                if c == change && *p == purpose)
    });
    let hit = hits.next().expect("observation");
    assert!(hits.next().is_none(), "one per change, purpose and model");
    hit
}

#[test]
fn costs_are_reported_per_change_and_missing_ones_say_so() {
    let dir = Dir(std::env::temp_dir().join(format!("cc-telemetry-cost-{}", std::process::id())));
    let _ = fs::remove_dir_all(&dir.0);
    fs::create_dir_all(&dir.0).expect("scratch");
    let api = || {
        ChangeApi::new(
            LocalChangeStore::open(dir.0.join("store")).expect("store"),
            LocalCommandLog::open(dir.0.join("log")).expect("log"),
        )
    };
    let port = api();
    let [paid, silent] = [1, 2].map(|seed| publish(&port, seed));

    let root = dir.0.join("journal");
    let (transactions, _) = Transactions::open(&root, api()).expect("transactions");
    let target = Target {
        repository: repo(),
        branch: Branch::new("refs/heads/main").expect("branch"),
        base: GitObjectId::Sha1([0x11; 20]),
    };
    let manifest = Manifest::new(
        Membership::new(target, vec![paid.clone(), silent.clone()], []).expect("membership"),
        [CheckName::new("tests").expect("check")],
        [PolicyRef::new("policy:default@1").expect("policy")],
    )
    .expect("manifest");
    let id = TransactionId::new("T-1").expect("id");
    transactions
        .define(&agent(), &key("t"), &id, &manifest, PortExpected::Absent)
        .expect("define");
    drop(transactions);

    let (mut journal, _) = Journal::open(&root).expect("journal");
    let model = Model::new("model-a").expect("model");
    let recorder = Recorder::new([model.clone()]);
    let mut spend = |k: &str, purpose, spend| {
        let report = Report {
            change: paid.clone(),
            purpose,
            model: Some(model.clone()),
            spend,
        };
        recorder
            .record(&mut journal, &port, &agent(), &key(k), &report)
            .expect("record")
            .seq
    };
    let run = |input, output, cost| Spend {
        input_tokens: Some(input),
        output_tokens: output,
        cost_micro_usd: Some(cost),
        ..Spend::default()
    };
    let first = spend("r1", Purpose::Produce, run(1_000, Some(200), 4_000));
    let second = spend("r2", Purpose::Produce, run(500, None, 2_000));
    spend("r3", Purpose::Rework, run(0, Some(50), 1_250_000));
    // An unreadable cost event is listed, never observed.
    let bad = journal
        .append(Command {
            key: CommandKey::new("bad").expect("key"),
            stream: StreamId::new("agent-cost/bad").expect("stream"),
            expected: ExpectedVersion::Any,
            events: vec![NewEvent {
                kind: EventKind::new(KIND).expect("kind"),
                schema: SCHEMA,
                artifacts: Vec::new(),
                payload: vec![1],
            }],
        })
        .expect("append")
        .first_seq;

    let s = live::observe(&journal, Config::default()).expect("observe");
    assert_eq!(s.rejected, [bad]);
    assert!(
        s.coverage
            .iter()
            .any(|(area, c)| *area == "model and agent cost"
                && matches!(c, Coverage::ReportedOnly(_)))
    );

    let produce = Some(Purpose::Produce);
    let cost = find(&s, LiveMetric::ReportedCost, &paid, produce);
    assert_eq!(cost.value, Value::Reported(6_000));
    assert_eq!(cost.revision, Some(paid.to_string()));
    assert_eq!(cost.metric.role(), Role::Cost);
    assert_eq!(cost.metric.unit(), Unit::MicroUsd);
    assert!(matches!(&cost.subject, Subject::Spend { model: Some(m), .. } if *m == model));
    let Source::Journal { events, .. } = &cost.source else {
        panic!("journal source");
    };
    let cited: Vec<_> = events.iter().map(|e| (e.seq, e.kind, e.schema)).collect();
    assert_eq!(cited, [(first, KIND, SCHEMA), (second, KIND, SCHEMA)]);

    let value = |metric, change, purpose| find(&s, metric, change, purpose).value;
    assert_eq!(
        value(LiveMetric::ReportedOutputTokens, &paid, produce),
        Value::Missing(Missing::PartlyReported),
        "a partial sum is not a total"
    );
    assert_eq!(
        value(LiveMetric::ReportedCacheReadTokens, &paid, produce),
        Value::Missing(Missing::NotReported)
    );
    // Rework is priced on its own, and a stated zero stays a zero.
    let rework = Some(Purpose::Rework);
    assert_eq!(
        value(LiveMetric::ReportedCost, &paid, rework),
        Value::Reported(1_250_000)
    );
    assert_eq!(
        value(LiveMetric::ReportedInputTokens, &paid, rework),
        Value::Reported(0)
    );
    // The member no agent reported on is missing, not free.
    assert_eq!(
        value(LiveMetric::ReportedCost, &silent, None),
        Value::Missing(Missing::NotReported)
    );

    let stats = findings::stats(&s, Metric::Live(LiveMetric::ReportedCost));
    assert_eq!((stats.n, stats.min), (2, Some(6_000)));
    assert_eq!(stats.missing.get("not_reported"), Some(&1));
    let lines = report::observations_jsonl(&s);
    assert!(lines.contains(r#""value":{"reported":6000}"#));
    assert!(!lines.contains(r#""measured":6000"#));
    assert!(report::render(&s).contains("1.250000"));
}
