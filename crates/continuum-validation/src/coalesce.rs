//! In-flight request registry: one run per key at a time, shared with waiters.

use continuum_journal::Journal;
use std::collections::BTreeMap;
use std::sync::{Arc, Condvar, Mutex, PoisonError};

use crate::evidence::{Artifacts, Evidence};
use crate::inputs::{Inputs, ValidationKey};
use crate::store::{EvidenceStore, StoreError};

/// How [`obtain`] produced its evidence.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Obtained {
    /// Run by this request, then recorded.
    Ran(Evidence),
    /// Recorded earlier for exactly these inputs, passed and intact.
    Reused(Evidence),
    /// Run by an equivalent request in flight at the same time, and recorded.
    Shared(Evidence),
}

impl Obtained {
    pub fn evidence(&self) -> &Evidence {
        match self {
            Self::Ran(e) | Self::Reused(e) | Self::Shared(e) => e,
        }
    }
}

/// Why [`obtain`] has no evidence. A waiter never receives a failed leader's
/// error: it runs again itself instead.
#[derive(Debug)]
pub enum ObtainError {
    /// The run itself failed or was canceled before any check started.
    Run(crate::Error),
    /// The run returned evidence for other inputs.
    Mismatch(crate::Field),
    /// The evidence could not be recorded or read back.
    Store(StoreError),
}

impl std::fmt::Display for ObtainError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Run(e) => e.fmt(f),
            Self::Mismatch(field) => write!(f, "validation: evidence {field:?} differs"),
            Self::Store(e) => e.fmt(f),
        }
    }
}

impl std::error::Error for ObtainError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Run(e) => Some(e),
            Self::Store(e) => Some(e),
            Self::Mismatch(_) => None,
        }
    }
}

impl From<StoreError> for ObtainError {
    fn from(e: StoreError) -> Self {
        Self::Store(e)
    }
}

/// The keys being validated right now, in this process. Nothing here is
/// durable: after a restart no run is in flight, and only recorded evidence
/// exists.
#[derive(Debug, Default)]
pub struct Coalescer {
    slots: Mutex<BTreeMap<ValidationKey, Arc<Slot>>>,
}

#[derive(Debug, Default)]
struct Slot {
    /// `None` while running; then the leader's recorded evidence, or `None`
    /// inside when it ended without any.
    done: Mutex<Option<Option<Evidence>>>,
    finished: Condvar,
}

/// The caller's turn for one key.
pub enum Turn<'a> {
    /// No equivalent run is in flight: this caller runs it.
    Lead(Lead<'a>),
    /// An equivalent run is in flight: wait for it with [`Follow::wait`].
    Follow(Follow),
}

impl Coalescer {
    pub fn new() -> Self {
        Self::default()
    }

    /// Lead the run for `key`, or follow the one in flight.
    pub fn join(&self, key: &ValidationKey) -> Turn<'_> {
        let mut slots = self.slots.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(slot) = slots.get(key) {
            return Turn::Follow(Follow(Arc::clone(slot)));
        }
        let slot = Arc::new(Slot::default());
        slots.insert(key.clone(), Arc::clone(&slot));
        Turn::Lead(Lead {
            coalescer: self,
            key: key.clone(),
            slot,
        })
    }

    /// Keys with a run in flight.
    pub fn in_flight(&self) -> usize {
        self.slots
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .len()
    }
}

/// The right and duty to run one key. Dropping it without [`Lead::finish`],
/// on an error or a panic, releases the key with no evidence, so every waiter
/// runs again rather than trust an unfinished run.
pub struct Lead<'a> {
    coalescer: &'a Coalescer,
    key: ValidationKey,
    slot: Arc<Slot>,
}

impl Lead<'_> {
    /// Hand `evidence`, already recorded, to every waiter and release the key.
    pub fn finish(self, evidence: &Evidence) {
        self.release(Some(evidence.clone()));
    }

    fn release(&self, evidence: Option<Evidence>) {
        let mut done = self
            .slot
            .done
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if done.is_none() {
            *done = Some(evidence);
        }
        drop(done);
        self.slot.finished.notify_all();
        let mut slots = self
            .coalescer
            .slots
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if slots
            .get(&self.key)
            .is_some_and(|s| Arc::ptr_eq(s, &self.slot))
        {
            slots.remove(&self.key);
        }
    }
}

impl Drop for Lead<'_> {
    fn drop(&mut self) {
        self.release(None);
    }
}

/// A wait on an equivalent run in flight.
pub struct Follow(Arc<Slot>);

impl Follow {
    /// Block until the leader ends: its evidence, or `None` if it ended with
    /// none (then join again).
    pub fn wait(self) -> Option<Evidence> {
        let mut done = self.0.done.lock().unwrap_or_else(PoisonError::into_inner);
        loop {
            if let Some(result) = done.as_ref() {
                return result.clone();
            }
            done = self
                .0
                .finished
                .wait(done)
                .unwrap_or_else(PoisonError::into_inner);
        }
    }
}

/// Evidence for exactly `inputs`, run at most once among equivalent requests.
///
/// In order: wait for an equivalent run in flight and share its evidence;
/// else reuse recorded evidence that passed and whose logs are intact; else
/// call `run`, record its evidence (logs copied from `logs` into the
/// journal) and only then hand it to waiters. A run that fails, is canceled
/// or cannot be recorded gives waiters nothing, and they run again. Locks are
/// taken journal first, then store, and never held while `run` runs.
pub fn obtain(
    coalescer: &Coalescer,
    journal: &Mutex<Journal>,
    store: &Mutex<EvidenceStore>,
    logs: &impl Artifacts,
    inputs: &Inputs,
    run: impl FnOnce() -> Result<Evidence, crate::Error>,
) -> Result<Obtained, ObtainError> {
    let key = inputs.key();
    let lead = loop {
        match coalescer.join(&key) {
            Turn::Lead(lead) => break lead,
            Turn::Follow(follow) => {
                if let Some(evidence) = follow.wait() {
                    return Ok(Obtained::Shared(evidence));
                }
            }
        }
    };
    if let Some(evidence) = locked(journal, store, |j, s| s.reusable(j, inputs))? {
        lead.finish(&evidence);
        return Ok(Obtained::Reused(evidence));
    }
    let evidence = run().map_err(ObtainError::Run)?;
    if let Some(field) = inputs.differs(evidence.inputs()) {
        return Err(ObtainError::Mismatch(field));
    }
    locked(journal, store, |j, s| s.record(j, logs, &evidence))?;
    lead.finish(&evidence);
    Ok(Obtained::Ran(evidence))
}

fn locked<T>(
    journal: &Mutex<Journal>,
    store: &Mutex<EvidenceStore>,
    f: impl FnOnce(&mut Journal, &mut EvidenceStore) -> Result<T, StoreError>,
) -> Result<T, StoreError> {
    let mut journal = journal.lock().map_err(|_| StoreError::Poisoned)?;
    let mut store = store.lock().map_err(|_| StoreError::Poisoned)?;
    f(&mut journal, &mut store)
}
