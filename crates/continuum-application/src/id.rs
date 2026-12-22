//! Content-derived application identity.

use sha2::{Digest, Sha256};
use std::fmt;

use crate::{APPLICATION_SCHEMA, Inputs};

const DOMAIN: &[u8] = b"converge.continuum/application\0";

/// SHA-256 of an attempt's canonical inputs. Two attempts share an identity only
/// if every input matches, attempt number and causal link included.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ApplicationId([u8; 32]);

impl ApplicationId {
    pub(crate) fn of(inputs: &Inputs) -> Self {
        let mut hash = Sha256::new();
        hash.update(DOMAIN);
        hash.update(APPLICATION_SCHEMA.to_be_bytes());
        field(&mut hash, inputs.repository.as_bytes());
        field(&mut hash, inputs.closure.digest());
        hash.update((inputs.members.len() as u64).to_be_bytes());
        for member in &inputs.members {
            hash.update(member.schema_version().to_be_bytes());
            hash.update([member.hash_algorithm()]);
            hash.update(member.digest());
        }
        hash.update([inputs.expected_base.format()]);
        field(&mut hash, inputs.expected_base.as_bytes());
        field(&mut hash, inputs.strategy.name().as_bytes());
        field(&mut hash, inputs.strategy.tool().as_bytes());
        field(&mut hash, inputs.actor.as_str().as_bytes());
        hash.update(inputs.attempt.to_be_bytes());
        match &inputs.retry_of {
            None => hash.update([0]),
            Some(previous) => {
                hash.update([1]);
                hash.update(previous.0);
            }
        }
        Self(hash.finalize().into())
    }

    /// The attempt a recorded retry names; checked against the record it names.
    pub(crate) fn from_digest(digest: [u8; 32]) -> Self {
        Self(digest)
    }

    /// The raw SHA-256 digest.
    pub fn digest(&self) -> &[u8; 32] {
        &self.0
    }
}

/// Length-prefixed, so adjacent fields cannot run into each other.
fn field(hash: &mut Sha256, bytes: &[u8]) {
    hash.update((bytes.len() as u64).to_be_bytes());
    hash.update(bytes);
}

impl fmt::Display for ApplicationId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "cc-application:v{APPLICATION_SCHEMA}:sha256:")?;
        self.0.iter().try_for_each(|b| write!(f, "{b:02x}"))
    }
}
