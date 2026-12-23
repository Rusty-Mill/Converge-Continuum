//! What an agent reports it spent to produce or rework one exact change.
//! See `docs/agent-cost-v1.md`.
//!
//! A [`Report`] holds only a change ID, closed enumerations, bounded numbers and
//! a model name from the host's own list, so there is no field an agent could
//! put a prompt, transcript or credential in. [`Recorder`] appends it to the
//! journal as one `agent-cost.reported` event; [`decode`] reads it back. The
//! numbers are the agent's claim: nothing here measures or bills, and no policy
//! reads them.
#![forbid(unsafe_code)]

mod record;
mod wire;

pub use record::{Receipt, Recorder};
pub use wire::{KIND, Recorded, SCHEMA, decode};

use continuum_kernel::ChangeId;
use continuum_ports::PortError;
use std::fmt;

/// Longest model name, in bytes.
pub const MAX_MODEL_BYTES: usize = 64;
/// Largest token count or cost in one report: far above any real run, and low
/// enough to catch a wrong unit.
pub const MAX_QUANTITY: u64 = 1_000_000_000_000;

/// Why the agent spent it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Purpose {
    /// Producing the change the first time.
    Produce,
    /// Reworking an earlier revision into this one, for example after a
    /// conflict, a failed check or a review.
    Rework,
}

impl Purpose {
    pub fn name(self) -> &'static str {
        match self {
            Self::Produce => "produce",
            Self::Rework => "rework",
        }
    }
}

/// A model name, as the host spells it: 1 to [`MAX_MODEL_BYTES`] visible ASCII bytes.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Model(String);

impl Model {
    pub fn new(name: impl Into<String>) -> Result<Self, PortError> {
        let name = name.into();
        let visible = name.bytes().all(|b| b.is_ascii_graphic());
        if name.is_empty() || name.len() > MAX_MODEL_BYTES || !visible {
            // The text is not echoed: it may not be a model name at all.
            return Err(PortError::Invalid(format!(
                "Model: 1 to {MAX_MODEL_BYTES} bytes of visible ASCII"
            )));
        }
        Ok(Self(name))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for Model {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Reported quantities. `None` is "not known", which is never the same as zero.
/// The four token counts are disjoint: no token is in two of them.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Spend {
    /// Input tokens neither read from nor written to a prompt cache.
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    pub cache_read_tokens: Option<u64>,
    pub cache_write_tokens: Option<u64>,
    /// Millionths of a US dollar.
    pub cost_micro_usd: Option<u64>,
}

impl Spend {
    fn quantities(&self) -> [Option<u64>; 5] {
        [
            self.input_tokens,
            self.output_tokens,
            self.cache_read_tokens,
            self.cache_write_tokens,
            self.cost_micro_usd,
        ]
    }

    fn valid(&self) -> bool {
        self.quantities()
            .iter()
            .flatten()
            .all(|&n| n <= MAX_QUANTITY)
    }
}

/// One agent run's spend on one change with one model. Reports add up, so spend
/// already in one report must not be repeated in another.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Report {
    /// The exact revision: a change ID is derived from the change's content.
    pub change: ChangeId,
    pub purpose: Purpose,
    /// `None` when the agent does not know which model it ran on.
    pub model: Option<Model>,
    pub spend: Spend,
}
