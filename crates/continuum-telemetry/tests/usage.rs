//! Resource use of real validation runs, observed from the journal.

#[path = "../../continuum-validation/tests/common/mod.rs"]
mod common;

use common::*;
use continuum_journal::{
    Command, CommandKey, EventKind, ExpectedVersion, Journal, NewEvent, StreamId,
};
use continuum_telemetry::model::{
    Clock, Config, Coverage, LiveMetric, Metric, Missing, Observation, Role, Snapshot, Source,
    Subject, Unit, Value,
};
use continuum_telemetry::{findings, live, report};
use continuum_validation::{Check, EVIDENCE_KIND, EVIDENCE_SCHEMA, EvidenceStore};

fn find<'a>(s: &'a Snapshot, metric: LiveMetric, name: &str) -> &'a Observation {
    let mut hits = s.observations.iter().filter(|o| {
        o.metric == Metric::Live(metric)
            && matches!(&o.subject, Subject::Check { check, .. } if check == name)
    });
    let hit = hits.next().expect("observation");
    assert!(hits.next().is_none(), "one per check");
    hit
}

#[test]
fn recorded_checks_report_cpu_and_peak_with_provenance() {
    let fx = Fixture::new();
    let closure = fx.group();
    let worktree = fx.prepare(&closure);
    let application = applied(&closure, &worktree, "agent");
    let spin = "i=0; while [ $i -lt 100000 ]; do i=$((i+1)); done";
    let hang = Check::new("hang", &["sh", "-c", "sleep 30"], SECOND / 2).expect("check");
    let inputs = bind(
        &application,
        &worktree,
        requirements(vec![sh("spin", spin), hang]),
    );
    let logs = fx.artifacts();
    let evidence = validate(&worktree, &inputs, &logs);
    let (mut journal, _) = Journal::open(fx.repo.root.join("journal")).expect("journal");
    let mut store = EvidenceStore::load(&journal).expect("store");
    let seq = store
        .record(&mut journal, &logs, &evidence)
        .expect("record")
        .first_seq;
    // An unreadable record is listed, never observed.
    let bad = journal
        .append(Command {
            key: CommandKey::new("bad").expect("key"),
            stream: StreamId::new("validation/bad").expect("stream"),
            expected: ExpectedVersion::Any,
            events: vec![NewEvent {
                kind: EventKind::new(EVIDENCE_KIND).expect("kind"),
                schema: EVIDENCE_SCHEMA,
                artifacts: Vec::new(),
                payload: vec![1],
            }],
        })
        .expect("append")
        .first_seq;

    let s = live::observe(&journal, Config::default()).expect("observe");
    assert_eq!(s.rejected, [bad]);
    assert_eq!(
        s.observations.len(),
        6,
        "three metrics for each of two checks"
    );
    assert!(s.coverage.iter().any(|(area, c)| {
        *area == "CPU and memory of recorded validation checks" && *c == Coverage::Observed
    }));

    let key: String = inputs
        .key()
        .digest()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    for o in &s.observations {
        assert_eq!(o.metric.role(), Role::Cost);
        assert_eq!(o.revision.as_deref(), Some(key.as_str()));
        let Source::Journal { stream, events } = &o.source else {
            panic!("journal source");
        };
        assert_eq!(stream, &format!("validation/{key}"));
        assert_eq!(events.len(), 1);
        assert_eq!(
            (events[0].seq, events[0].kind, events[0].schema),
            (seq, EVIDENCE_KIND, EVIDENCE_SCHEMA)
        );
        assert_ne!(o.value, Value::Measured(0));
    }

    let cpu = find(&s, LiveMetric::CheckCpu, "spin");
    assert_eq!(cpu.clock, Some(Clock::ProcessCpu));
    assert_eq!(cpu.metric.unit(), Unit::Millis);
    let resident = find(&s, LiveMetric::CheckPeakResident, "spin");
    let committed = find(&s, LiveMetric::CheckPeakCommitted, "spin");
    assert_eq!(resident.clock, None);
    assert_eq!(resident.metric.unit(), Unit::Bytes);
    if cfg!(any(target_os = "linux", windows)) {
        let us = evidence.results()[0].usage.cpu_us.expect("cpu").get();
        assert_eq!(cpu.value, Value::Measured(us.div_ceil(1000) as i64));
        // The other platform's kind of peak does not apply; it is not missing.
        let other = if cfg!(windows) { resident } else { committed };
        assert_eq!(other.value, Value::NotApplicable);
    }
    if cfg!(target_os = "linux") {
        let hang = find(&s, LiveMetric::CheckCpu, "hang");
        assert!(matches!(hang.value, Value::Missing(Missing::Usage(_))));
        let stats = findings::stats(&s, Metric::Live(LiveMetric::CheckCpu));
        assert_eq!(stats.n, 1, "a missing value is not counted as zero");
        assert_eq!(stats.missing.get("killed"), Some(&1));
        assert!(report::observations_jsonl(&s).contains(r#""value":{"missing":"killed"}"#));
    }
    assert!(report::render(&s).contains("live.check_peak_resident"));
}
