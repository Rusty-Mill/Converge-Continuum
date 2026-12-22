//! Appending a report to the journal, on behalf of an authenticated agent.

use continuum_journal::{
    Command, CommandKey, EventKind, ExpectedVersion, InvalidName, Journal, JournalError, NewEvent,
    Outcome, StreamId,
};
use continuum_ports::{
    Applied, AuthContext, ChangePort, IdempotencyKey, Permission, PortError, RepositoryId,
};
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;

use crate::{
    MAX_QUANTITY, Model, Report,
    wire::{self, KIND, SCHEMA},
};

const KEY_DOMAIN: &[u8] = b"converge.continuum/agent-cost-key\0";

/// A recorded report.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Receipt {
    /// Journal position of the event.
    pub seq: u64,
    /// `true` when this call retried a report already recorded under its key.
    pub replayed: bool,
}

/// Records reports naming only the models the host listed. The list is what keeps
/// the one text an agent supplies from carrying anything else into the journal.
#[derive(Clone, Debug)]
pub struct Recorder {
    models: BTreeSet<Model>,
}

impl Recorder {
    pub fn new(models: impl IntoIterator<Item = Model>) -> Self {
        Self {
            models: models.into_iter().collect(),
        }
    }

    /// Record `report` as `auth`'s principal states it. Needs `ReadChanges` and
    /// `AppendEvents` on the change's repository.
    ///
    /// A retry under the same key returns the first receipt; the same key with
    /// another report is `IdempotencyConflict`. A refused report writes nothing
    /// and binds no key. The key itself is stored only as a hash.
    pub fn record(
        &self,
        journal: &mut Journal,
        changes: &impl ChangePort,
        auth: &AuthContext,
        key: &IdempotencyKey,
        report: &Report,
    ) -> Result<Receipt, PortError> {
        if !report.spend.valid() {
            return Err(PortError::Invalid(format!(
                "a reported quantity is over {MAX_QUANTITY}"
            )));
        }
        if report
            .model
            .as_ref()
            .is_some_and(|m| !self.models.contains(m))
        {
            // Not echoed: an unlisted name may not be a model name at all.
            return Err(PortError::Invalid(
                "model is not on the host's list; report it as unknown".into(),
            ));
        }
        let change = changes.change(auth, &report.change)?;
        let repository = RepositoryId::new(change.manifest().base().repository.as_str())?;
        auth.require(Permission::AppendEvents, &repository)?;
        let receipt = journal
            .append(command(auth, key, report).map_err(internal)?)
            .map_err(|e| append_error(e, key))?;
        Ok(Receipt {
            seq: receipt.first_seq,
            replayed: receipt.outcome == Outcome::Replayed,
        })
    }
}

fn command(
    auth: &AuthContext,
    key: &IdempotencyKey,
    report: &Report,
) -> Result<Command, InvalidName> {
    Ok(Command {
        key: journal_key(auth, key)?,
        stream: StreamId::new(wire::stream_name(&report.change))?,
        // Reports are independent facts; none depends on an earlier one.
        expected: ExpectedVersion::Any,
        events: vec![NewEvent {
            kind: EventKind::new(KIND)?,
            schema: SCHEMA,
            artifacts: Vec::new(),
            payload: wire::encode(auth.principal(), report),
        }],
    })
}

/// SHA-256 of the principal and its key, so two principals never share a binding.
fn journal_key(auth: &AuthContext, key: &IdempotencyKey) -> Result<CommandKey, InvalidName> {
    let mut hash = Sha256::new();
    hash.update(KEY_DOMAIN);
    for part in [auth.principal().as_str(), key.as_str()] {
        hash.update((part.len() as u32).to_be_bytes());
        hash.update(part.as_bytes());
    }
    CommandKey::new(format!("ac1:{}", wire::hex(&hash.finalize())))
}

fn unavailable(applied: Applied, detail: String) -> PortError {
    PortError::Unavailable { applied, detail }
}

/// A name this crate derives failed validation: nothing was written.
fn internal(e: InvalidName) -> PortError {
    unavailable(Applied::No, e.to_string())
}

fn append_error(error: JournalError, key: &IdempotencyKey) -> PortError {
    match error {
        JournalError::KeyConflict { .. } => PortError::IdempotencyConflict(key.clone()),
        JournalError::Invalid(m) => PortError::Invalid(m.to_string()),
        JournalError::Poisoned => unavailable(Applied::No, error.to_string()),
        // A write or sync may have failed part-way: retry under the same key.
        other => unavailable(Applied::Unknown, other.to_string()),
    }
}
