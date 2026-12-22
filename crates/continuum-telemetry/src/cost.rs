//! Agent cost per change, from the reports in the journal.
//!
//! The changes that ought to have a cost are the members of every journaled
//! transaction. One that no report names is observed with every quantity
//! missing, so an unreported change never reads as a free one.

use continuum_cost::{KIND, Model, Purpose, SCHEMA, Spend};
use continuum_journal::RecordedEvent;
use continuum_kernel::ChangeId;
use continuum_transaction::{EVENT_KIND, EVENT_SCHEMA};
use std::collections::{BTreeMap, BTreeSet};

use crate::model::{
    EventRef, LiveMetric, Metric, Missing, Observation, Snapshot, Source, Subject, Value,
};

type Read = fn(&Spend) -> Option<u64>;

const QUANTITIES: [(LiveMetric, Read); 5] = [
    (LiveMetric::ReportedInputTokens, |s| s.input_tokens),
    (LiveMetric::ReportedOutputTokens, |s| s.output_tokens),
    (LiveMetric::ReportedCacheReadTokens, |s| s.cache_read_tokens),
    (LiveMetric::ReportedCacheWriteTokens, |s| {
        s.cache_write_tokens
    }),
    (LiveMetric::ReportedCost, |s| s.cost_micro_usd),
];

/// Where a change was first seen as a transaction member.
#[derive(Debug)]
struct Member {
    stream: String,
    seq: u64,
}

/// Reports on one change for one purpose on one model, which add up.
#[derive(Debug)]
struct Group {
    stream: String,
    reports: Vec<(u64, Spend)>,
}

#[derive(Debug, Default)]
pub(crate) struct Costs {
    members: BTreeMap<ChangeId, Member>,
    groups: BTreeMap<(ChangeId, Purpose, Option<Model>), Group>,
    rejected: Vec<u64>,
}

impl Costs {
    /// Fold one journal event; other domains' events are skipped.
    pub(crate) fn apply(&mut self, e: &RecordedEvent) {
        match continuum_transaction::recorded(e) {
            Some(Ok(version)) => {
                for change in version.manifest.membership().changes() {
                    self.members
                        .entry(change.clone())
                        .or_insert_with(|| Member {
                            stream: e.stream.as_str().to_owned(),
                            seq: e.seq,
                        });
                }
            }
            Some(Err(_)) => self.rejected.push(e.seq),
            None => {}
        }
        match continuum_cost::decode(e) {
            Some(Ok(recorded)) => {
                let r = recorded.report;
                self.groups
                    .entry((r.change, r.purpose, r.model))
                    .or_insert_with(|| Group {
                        stream: e.stream.as_str().to_owned(),
                        reports: Vec::new(),
                    })
                    .reports
                    .push((e.seq, r.spend));
            }
            Some(Err(_)) => self.rejected.push(e.seq),
            None => {}
        }
    }

    /// Events that name a cost or a transaction but do not decode.
    pub(crate) fn rejected(&self) -> Vec<u64> {
        self.rejected.clone()
    }

    pub(crate) fn observe(&self, s: &mut Snapshot) {
        for ((change, purpose, model), group) in &self.groups {
            let subject = Subject::Spend {
                change: change.clone(),
                purpose: Some(*purpose),
                model: model.clone(),
            };
            let events: Vec<EventRef> = group
                .reports
                .iter()
                .map(|&(seq, _)| EventRef {
                    seq,
                    kind: KIND,
                    schema: SCHEMA,
                })
                .collect();
            for (metric, read) in QUANTITIES {
                let value = total(group.reports.iter().map(|(_, spend)| read(spend)));
                push(s, metric, &subject, value, &group.stream, &events);
            }
        }
        let reported: BTreeSet<&ChangeId> = self.groups.keys().map(|(c, _, _)| c).collect();
        for (change, member) in &self.members {
            if reported.contains(change) {
                continue;
            }
            let subject = Subject::Spend {
                change: change.clone(),
                purpose: None,
                model: None,
            };
            let events = [EventRef {
                seq: member.seq,
                kind: EVENT_KIND,
                schema: EVENT_SCHEMA,
            }];
            for (metric, _) in QUANTITIES {
                let value = Value::Missing(Missing::NotReported);
                push(s, metric, &subject, value, &member.stream, &events);
            }
        }
    }
}

/// The sum when every report states the quantity. A sum over only some of them
/// would read as the whole, so it is missing instead.
fn total(values: impl Iterator<Item = Option<u64>>) -> Value {
    let (mut sum, mut stated, mut omitted) = (0u64, false, false);
    for value in values {
        match value {
            Some(n) => {
                stated = true;
                sum = sum.saturating_add(n);
            }
            None => omitted = true,
        }
    }
    match (stated, omitted) {
        (true, false) => Value::Reported(i64::try_from(sum).unwrap_or(i64::MAX)),
        (true, true) => Value::Missing(Missing::PartlyReported),
        (false, _) => Value::Missing(Missing::NotReported),
    }
}

fn push(
    s: &mut Snapshot,
    metric: LiveMetric,
    subject: &Subject,
    value: Value,
    stream: &str,
    events: &[EventRef],
) {
    let Subject::Spend { change, .. } = subject else {
        return;
    };
    s.push(Observation {
        metric: Metric::Live(metric),
        subject: subject.clone(),
        value,
        revision: Some(change.to_string()),
        source: Source::Journal {
            stream: stream.to_owned(),
            events: events.to_vec(),
        },
        clock: None,
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_total_needs_every_report_to_state_it() {
        let sum = |v: &[Option<u64>]| total(v.iter().copied());
        assert_eq!(sum(&[Some(2), Some(3)]), Value::Reported(5));
        assert_eq!(sum(&[Some(0)]), Value::Reported(0));
        assert_eq!(
            sum(&[Some(2), None]),
            Value::Missing(Missing::PartlyReported)
        );
        assert_eq!(sum(&[None, None]), Value::Missing(Missing::NotReported));
    }
}
