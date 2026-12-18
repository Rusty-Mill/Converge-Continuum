//! Board adapter failures, and the mapping from Mill Board's refusal texts.

use crate::model::{ColumnId, Rev};
use std::fmt;

/// Why a board read or write did not happen. Every variant except `Transport`
/// and `Unreadable` means nothing was written.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BoardError {
    /// The card moved on since it was read: read it again and re-decide.
    Stale { expected: Rev, actual: Rev },
    /// Someone else holds the claim.
    ClaimedBy(String),
    /// Only the claim holder may do this.
    NotClaimant,
    /// The board lost a race committing the write; nothing was saved.
    Conflict,
    /// No such card.
    NotFound,
    /// The move is a human approval gate; Converge never takes it.
    Gate { from: ColumnId, to: ColumnId },
    /// Refused before any call: the input breaks a local rule.
    Invalid(String),
    /// The board refused for another reason (capability, scope, workflow), verbatim.
    Refused(String),
    /// The board answered with something this adapter cannot read. The write's
    /// outcome is unknown: read the card before retrying.
    Unreadable(String),
    /// The call did not complete. The outcome is unknown: read before retrying.
    Transport(String),
    /// The board says the write failed in storage or was only partly saved,
    /// verbatim. Read the card before retrying.
    Uncertain(String),
}

impl BoardError {
    /// Map a Mill Board tool error text to a typed refusal.
    ///
    /// The texts are those of Mill Board's `BoardError` display; anything else
    /// is kept verbatim as `Refused`.
    pub fn from_board_text(text: &str) -> Self {
        if let Some(stale) = parse_stale(text) {
            return stale;
        }
        if let Some(holder) = text.strip_prefix("claimed by ") {
            return Self::ClaimedBy(holder.to_owned());
        }
        if text.starts_with("only the claim holder") {
            return Self::NotClaimant;
        }
        if text.starts_with("card changed concurrently") {
            return Self::Conflict;
        }
        if text.starts_with("no card ") {
            return Self::NotFound;
        }
        if text.starts_with("storage error") || text.starts_with("only part of this change") {
            return Self::Uncertain(text.to_owned());
        }
        Self::Refused(text.to_owned())
    }

    /// Whether the write certainly did not happen.
    pub fn nothing_written(&self) -> bool {
        !matches!(
            self,
            Self::Transport(_) | Self::Unreadable(_) | Self::Uncertain(_)
        )
    }
}

/// `card is at rev {actual}, not the rev {expected} you saw (if_rev); ...`
fn parse_stale(text: &str) -> Option<BoardError> {
    let rest = text.strip_prefix("card is at rev ")?;
    let (actual, rest) = rest.split_once(", not the rev ")?;
    let (expected, _) = rest.split_once(' ')?;
    Some(BoardError::Stale {
        expected: Rev(expected.parse().ok()?),
        actual: Rev(actual.parse().ok()?),
    })
}

impl fmt::Display for BoardError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Stale { expected, actual } => {
                write!(
                    f,
                    "board: stale write: decided at rev {expected}, card is at rev {actual}"
                )
            }
            Self::ClaimedBy(holder) => write!(f, "board: claimed by {holder}"),
            Self::NotClaimant => f.write_str("board: only the claim holder may do this"),
            Self::Conflict => f.write_str("board: concurrent write; nothing saved"),
            Self::NotFound => f.write_str("board: no such card"),
            Self::Gate { from, to } => {
                write!(f, "board: {from} -> {to} is a human approval gate")
            }
            Self::Invalid(why) => write!(f, "board: invalid: {why}"),
            Self::Refused(why) => write!(f, "board: refused: {why}"),
            Self::Unreadable(why) => write!(f, "board: unreadable answer (outcome unknown): {why}"),
            Self::Transport(why) => write!(f, "board: call failed (outcome unknown): {why}"),
            Self::Uncertain(why) => write!(f, "board: write may be partial: {why}"),
        }
    }
}

impl std::error::Error for BoardError {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_mill_board_texts() {
        let stale =
            "card is at rev 14, not the rev 12 you saw (if_rev); read the card again and confirm";
        assert_eq!(
            BoardError::from_board_text(stale),
            BoardError::Stale {
                expected: Rev(12),
                actual: Rev(14)
            }
        );
        assert_eq!(
            BoardError::from_board_text("claimed by codex#1"),
            BoardError::ClaimedBy("codex#1".into())
        );
        assert_eq!(
            BoardError::from_board_text("only the claim holder may move this card"),
            BoardError::NotClaimant
        );
        assert_eq!(
            BoardError::from_board_text("card changed concurrently; retry"),
            BoardError::Conflict
        );
        assert_eq!(
            BoardError::from_board_text("no card x"),
            BoardError::NotFound
        );
        assert_eq!(
            BoardError::from_board_text("requires capability \"close\""),
            BoardError::Refused("requires capability \"close\"".into())
        );
    }

    #[test]
    fn a_malformed_stale_text_stays_verbatim() {
        let text = "card is at rev x, not the rev 1 you saw";
        assert_eq!(
            BoardError::from_board_text(text),
            BoardError::Refused(text.into())
        );
    }

    #[test]
    fn only_transport_and_unreadable_leave_the_outcome_open() {
        assert!(BoardError::Conflict.nothing_written());
        assert!(!BoardError::Transport("eof".into()).nothing_written());
        assert!(!BoardError::Unreadable("x".into()).nothing_written());
        let partial = BoardError::from_board_text("only part of this change was saved: ...");
        assert!(matches!(partial, BoardError::Uncertain(_)));
        assert!(!partial.nothing_written());
        assert!(!BoardError::from_board_text("storage error: disk").nothing_written());
    }
}
