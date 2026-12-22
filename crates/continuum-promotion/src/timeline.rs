//! A read-only view of every operation with the journal events behind it, for
//! reporting. Built by the same replay rules as [`Promotions`](crate::Promotions);
//! it exposes no encoding and cannot write.

use continuum_authority::Millis;
use continuum_journal::{CommandKey, Cursor, Journal, RecordedEvent, ReplayError};
use std::collections::BTreeMap;

use crate::{
    PromotionError, codec,
    model::{Operation, OperationId},
    promotions::{Applied, SCHEMA, apply},
};

/// When a [`Step`] was recorded, and the `promotion.time` event that says so.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RecordedAt {
    pub seq: u64,
    pub schema: u16,
    /// By the clock given to `Promotions::load`.
    pub at: Millis,
}

impl RecordedAt {
    pub const KIND: &'static str = codec::TIME_KIND;
}

/// One accepted `promotion.*` transition.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Step {
    /// Journal sequence number.
    pub seq: u64,
    /// `promotion.intent`, `promotion.attempt` or `promotion.outcome`.
    pub kind: &'static str,
    /// Payload schema.
    pub schema: u16,
    /// `None` for a transition written by a build that stored no times.
    pub time: Option<RecordedAt>,
}

/// One operation as the journal leaves it, and the events that took it there.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Timeline {
    pub operation: Operation,
    /// The `promotion.intent` event.
    pub intent: Step,
    /// Every accepted event after the intent, in journal order. Each one set the
    /// operation's phase, so the last one set the current phase.
    pub later: Vec<Step>,
}

impl Timeline {
    /// The event that set the current phase.
    pub fn latest(&self) -> Step {
        self.later.last().copied().unwrap_or(self.intent)
    }
}

/// Every operation in one journal, and the events replay refused.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Timelines {
    /// In operation id order.
    pub operations: Vec<Timeline>,
    /// Journal positions of `promotion.*` events that confer nothing: the ones
    /// [`Promotions::rejected`](crate::Promotions::rejected) lists, and times
    /// that are malformed or not in the commit of the transition they follow.
    pub rejected: Vec<u64>,
}

impl Timelines {
    /// Decode the whole journal. Reads only.
    pub fn read(journal: &Journal) -> Result<Self, PromotionError> {
        let mut operations: BTreeMap<OperationId, Operation> = BTreeMap::new();
        let mut steps: BTreeMap<OperationId, (Step, Vec<Step>)> = BTreeMap::new();
        let mut rejected = Vec::new();
        // The transition a time event may follow: its operation, position and command.
        let mut last: Option<(OperationId, u64, CommandKey)> = None;
        journal
            .replay(Cursor::START, |recorded| {
                if recorded.kind.as_str() == RecordedAt::KIND {
                    let step = last
                        .take()
                        .filter(|(_, seq, key)| recorded.seq == seq + 1 && recorded.key == *key)
                        .and_then(|(id, ..)| steps.get_mut(&id))
                        .map(|(intent, later)| later.last_mut().unwrap_or(intent));
                    match (step, time(recorded)) {
                        (Some(step), Some(time)) => step.time = Some(time),
                        _ => rejected.push(recorded.seq),
                    }
                    return Ok(());
                }
                match apply(&mut operations, recorded) {
                    Applied::Other => {}
                    Applied::Rejected => rejected.push(recorded.seq),
                    Applied::Accepted(id, kind) => {
                        let step = Step {
                            seq: recorded.seq,
                            kind,
                            schema: recorded.schema,
                            time: None,
                        };
                        // Replay accepts an operation's intent first, and only once.
                        steps
                            .entry(id)
                            .and_modify(|(_, later)| later.push(step))
                            .or_insert((step, Vec::new()));
                        last = Some((id, recorded.seq, recorded.key.clone()));
                    }
                }
                Ok::<(), std::convert::Infallible>(())
            })
            .map_err(|e| match e {
                ReplayError::Journal(e) => PromotionError::Journal(e),
                ReplayError::Apply(never) => match never {},
            })?;
        let operations = operations
            .into_iter()
            .filter_map(|(id, operation)| {
                let (intent, later) = steps.remove(&id)?;
                Some(Timeline {
                    operation,
                    intent,
                    later,
                })
            })
            .collect();
        Ok(Self {
            operations,
            rejected,
        })
    }
}

fn time(recorded: &RecordedEvent) -> Option<RecordedAt> {
    let at = codec::decode_time(&recorded.payload).filter(|_| recorded.schema == SCHEMA)?;
    Some(RecordedAt {
        seq: recorded.seq,
        schema: recorded.schema,
        at,
    })
}
