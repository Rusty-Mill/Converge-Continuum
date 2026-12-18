//! The board as Converge uses it.

use crate::error::BoardError;
use crate::model::{Card, CardId, ColumnId, CommentKind, Seen, Workflow};

/// Mill Board, narrowed to what Converge may do.
///
/// There are deliberately no writes for priority, assignment, dependencies,
/// card text or execution links: Mill Board owns work items and Converge only
/// reads them, claims work, reports runtime state as comments and moves cards
/// along. Every write names the revision it was decided at ([`Seen`]) and
/// returns the card as written, whose new revision the next write must name.
pub trait Board {
    /// Read one card.
    fn card(&mut self, id: &CardId) -> Result<Card, BoardError>;

    /// The board's columns and moves, as read when the adapter connected.
    fn workflow(&self) -> &Workflow;

    /// Claim the card for this actor.
    fn claim(&mut self, seen: &Seen) -> Result<Card, BoardError>;

    /// Drop this actor's claim.
    fn release(&mut self, seen: &Seen) -> Result<Card, BoardError>;

    /// Add a comment of at most [`crate::MAX_COMMENT`] bytes.
    fn comment(&mut self, seen: &Seen, kind: CommentKind, text: &str) -> Result<Card, BoardError>;

    /// Move the card to `to`, only if it is still at `seen.rev`. Human gates
    /// are refused without a call.
    fn move_to(&mut self, seen: &Seen, to: &ColumnId) -> Result<Card, BoardError>;
}
