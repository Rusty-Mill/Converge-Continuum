//! Validated names and content digests used in journal records.

use sha2::{Digest as _, Sha256};
use std::fmt;

/// Longest name, in bytes.
pub const MAX_NAME: usize = 128;

/// 32-byte SHA-256 digest.
pub type Digest = [u8; 32];

pub(crate) fn sha256(domain: &[u8], parts: &[&[u8]]) -> Digest {
    let mut hash = Sha256::new();
    hash.update(domain);
    for part in parts {
        hash.update(part);
    }
    hash.finalize().into()
}

pub(crate) fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// A name was empty, longer than [`MAX_NAME`] or not visible ASCII.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InvalidName {
    pub what: &'static str,
    pub value: String,
}

impl fmt::Display for InvalidName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "invalid {}: {:?} (need 1-{MAX_NAME} visible ASCII bytes)",
            self.what, self.value
        )
    }
}

impl std::error::Error for InvalidName {}

fn valid(value: &str) -> bool {
    (1..=MAX_NAME).contains(&value.len()) && value.bytes().all(|b| b.is_ascii_graphic())
}

macro_rules! name_type {
    ($(#[$doc:meta])* $name:ident, $what:literal) => {
        $(#[$doc])*
        #[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
        pub struct $name(String);

        impl $name {
            /// 1 to 128 bytes of visible ASCII (`!` to `~`), compared exactly.
            pub fn new(value: impl Into<String>) -> Result<Self, InvalidName> {
                let value = value.into();
                if valid(&value) {
                    Ok(Self(value))
                } else {
                    Err(InvalidName { what: $what, value })
                }
            }

            pub fn as_str(&self) -> &str {
                &self.0
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(&self.0)
            }
        }
    };
}

name_type!(
    /// Consistency scope of an expected-version check, e.g. `transaction/T-17`.
    StreamId,
    "stream id"
);
name_type!(
    /// Event type name; its payload schema is versioned by [`crate::NewEvent::schema`].
    EventKind,
    "event kind"
);
name_type!(
    /// Idempotency key naming one command. Callers use a fresh random value per command.
    CommandKey,
    "command key"
);

const ARTIFACT_DOMAIN: &[u8] = b"converge.continuum/artifact\0";

/// Content identity of a Converge artifact: SHA-256 of a domain tag and the bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ArtifactId(pub Digest);

impl ArtifactId {
    /// Identity of `bytes`.
    pub fn of(bytes: &[u8]) -> Self {
        Self(sha256(ARTIFACT_DOMAIN, &[bytes]))
    }

    /// Lowercase hex, 64 characters.
    pub fn to_hex(&self) -> String {
        hex(&self.0)
    }

    /// Parse 64 lowercase hex characters.
    pub fn from_hex(text: &str) -> Option<Self> {
        if text.len() != 64 || !text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
            return None;
        }
        let mut out = [0u8; 32];
        for (i, byte) in out.iter_mut().enumerate() {
            *byte = u8::from_str_radix(&text[2 * i..2 * i + 2], 16).ok()?;
        }
        Some(Self(out))
    }
}

impl fmt::Display for ArtifactId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "artifact:sha256:{}", self.to_hex())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_reject_empty_long_and_invisible() {
        assert!(StreamId::new("tx/1").is_ok());
        assert!(StreamId::new("").is_err());
        assert!(StreamId::new("a b").is_err());
        assert!(StreamId::new("é").is_err());
        assert!(StreamId::new("x".repeat(MAX_NAME)).is_ok());
        assert!(StreamId::new("x".repeat(MAX_NAME + 1)).is_err());
    }

    #[test]
    fn artifact_hex_round_trips() {
        let id = ArtifactId::of(b"evidence");
        assert_eq!(ArtifactId::from_hex(&id.to_hex()), Some(id));
        assert_eq!(ArtifactId::from_hex(&id.to_hex().to_uppercase()), None);
        assert_eq!(ArtifactId::from_hex("ab"), None);
    }
}
