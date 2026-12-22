//! A read-only view of every operation with the journal events behind it, for
//! reporting. Built by the same replay rules as [`Promotions`](crate::Promotions);
//! it exposes no encoding and cannot write.

use continuum_authority::Millis;
use continuum_journal::{Cursor, Journal, ReplayError};
use std::collections::BTreeMap;

use crate::{
    PromotionError,
    model::{Operation, OperationId},
    promotions::{Applied, apply},
};

/// One accepted `promotion.*` event.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Step {
    /// Journal sequence number.
    pub seq: u64,
    /// `promotion.intent`, `promotion.attempt` or `promotion.outcome`.
    pub kind: &'static str,
    /// Payload schema.
    pub schema: u16,
    /// When it was recorded, by the clock given to `Promotions::load`; `None`
    /// for schema 1, which stored no time.
    pub at: Option<Millis>,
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
    /// Journal positions of `promotion.*` events that confer nothing, the same
    /// ones [`Promotions::rejected`](crate::Promotions::rejected) lists.
    pub rejected: Vec<u64>,
}

impl Timelines {
    /// Decode the whole journal. Reads only.
    pub fn read(journal: &Journal) -> Result<Self, PromotionError> {
        let mut operations: BTreeMap<OperationId, Operation> = BTreeMap::new();
        let mut steps: BTreeMap<OperationId, (Step, Vec<Step>)> = BTreeMap::new();
        let mut rejected = Vec::new();
        journal
            .replay(Cursor::START, |recorded| {
                match apply(&mut operations, recorded) {
                    Applied::Other => {}
                    Applied::Rejected => rejected.push(recorded.seq),
                    Applied::Accepted(id, kind, at) => {
                        let step = Step {
                            seq: recorded.seq,
                            kind,
                            schema: recorded.schema,
                            at,
                        };
                        // Replay accepts an operation's intent first, and only once.
                        steps
                            .entry(id)
                            .and_modify(|(_, later)| later.push(step))
                            .or_insert((step, Vec::new()));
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
