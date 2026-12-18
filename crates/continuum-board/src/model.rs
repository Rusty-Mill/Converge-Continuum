//! What Converge reads from Mill Board: card identity, revision, column, claim
//! and dependencies, and the board's workflow. Mill Board owns all of it; these
//! are read-only snapshots, each stamped with the revision it was read at.

use std::fmt;

/// A Mill Board card id: a UUID in its canonical lowercase hyphenated form.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct CardId(String);

impl CardId {
    /// Accept only `xxxxxxxx-xxxx-xxxx-xxxx-xxxxxxxxxxxx` in lowercase hex.
    pub fn parse(text: &str) -> Option<Self> {
        let groups: Vec<&str> = text.split('-').collect();
        let lengths = [8, 4, 4, 4, 12];
        let ok = groups.len() == lengths.len()
            && groups.iter().zip(lengths).all(|(g, n)| {
                g.len() == n && g.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
            });
        ok.then(|| Self(text.to_owned()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for CardId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// A card's revision. Mill Board bumps it on every write to the card.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Rev(pub u64);

impl fmt::Display for Rev {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// A board column id: 1 to 32 of `a-z 0-9 _`, starting with a letter.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ColumnId(String);

impl ColumnId {
    pub fn parse(text: &str) -> Option<Self> {
        let starts = text.bytes().next().is_some_and(|b| b.is_ascii_lowercase());
        let body = text
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_');
        (starts && body && text.len() <= 32).then(|| Self(text.to_owned()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for ColumnId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// A board actor or claim holder, as the board names it (e.g. `claude-cloud#bfb8d2`
/// or a person's name). Opaque: compared exactly.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Actor(String);

impl Actor {
    /// Any name that is not blank, as the board accepts.
    pub fn parse(text: &str) -> Option<Self> {
        (!text.trim().is_empty()).then(|| Self(text.to_owned()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for Actor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// A card as read, at one revision. Priority, assignment, title text and the
/// like stay on the board: Converge reads only what it needs to decide whether
/// it may act, and never writes them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Card {
    pub id: CardId,
    /// Display number (`#915`); `None` until the board numbers the card.
    pub number: Option<u64>,
    pub rev: Rev,
    pub column: ColumnId,
    /// Who holds the claim, if anyone.
    pub claim: Option<Actor>,
    /// Cards this one depends on (Mill Board's task dependencies).
    pub deps: Vec<CardId>,
    pub project: String,
}

impl Card {
    /// The (id, rev) a write decided on this card must name.
    pub fn seen(&self) -> Seen {
        Seen {
            id: self.id.clone(),
            rev: self.rev,
        }
    }
}

/// The revision a decision was made at. Every write carries one, so a write
/// decided on an older read is refused instead of overwriting newer state.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Seen {
    pub id: CardId,
    pub rev: Rev,
}

/// What a column is for, as the board declares it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ColumnKind {
    Backlog,
    /// Waits to be taken.
    Queue,
    /// Claimed work; leaving it needs the claim.
    Work,
    Done,
    Blocked,
    Parked,
}

impl ColumnKind {
    pub fn parse(text: &str) -> Option<Self> {
        Some(match text {
            "backlog" => Self::Backlog,
            "queue" => Self::Queue,
            "work" => Self::Work,
            "done" => Self::Done,
            "blocked" => Self::Blocked,
            "parked" => Self::Parked,
            _ => return None,
        })
    }
}

/// One move the board lists.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Transition {
    pub from: ColumnId,
    pub to: ColumnId,
    /// A human approval: Converge never takes it.
    pub gate: bool,
}

/// The board's columns and listed moves (`board_columns`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Workflow {
    pub columns: Vec<(ColumnId, ColumnKind)>,
    pub transitions: Vec<Transition>,
}

impl Workflow {
    pub fn kind(&self, column: &ColumnId) -> Option<ColumnKind> {
        self.columns
            .iter()
            .find(|(id, _)| id == column)
            .map(|&(_, kind)| kind)
    }

    /// Whether moving `from -> to` takes or jumps over a human gate: the move is
    /// itself a listed gate, or (as Mill Board's `gates_crossed` ranks it) it
    /// passes a forward gate between non-blocked, non-parked columns. A move
    /// out of blocked or parked starts from the first column.
    pub fn crosses_gate(&self, from: &ColumnId, to: &ColumnId) -> bool {
        let listed = self
            .transitions
            .iter()
            .any(|t| t.gate && &t.from == from && &t.to == to);
        listed || self.jumps_gate(from, to)
    }

    fn jumps_gate(&self, from: &ColumnId, to: &ColumnId) -> bool {
        let parked = |id: &ColumnId| {
            matches!(
                self.kind(id),
                Some(ColumnKind::Blocked | ColumnKind::Parked)
            )
        };
        let rank = |id: &ColumnId| {
            self.columns
                .iter()
                .filter(|(_, k)| !matches!(k, ColumnKind::Blocked | ColumnKind::Parked))
                .position(|(c, _)| c == id)
        };
        let Some(dest) = rank(to) else {
            return false;
        };
        let Some(start) = (if parked(from) { Some(0) } else { rank(from) }) else {
            return false;
        };
        self.transitions
            .iter()
            .filter(|t| t.gate)
            .any(|t| match (rank(&t.from), rank(&t.to)) {
                (Some(f), Some(g)) => f < g && start <= f && dest >= g,
                _ => false,
            })
    }
}

/// What a comment is, as the board types it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CommentKind {
    Note,
    /// At most [`MAX_HANDOFF_LINES`] non-empty lines and [`MAX_HANDOFF`] bytes.
    Handoff,
    Blocker,
    Question,
    Decision,
}

impl CommentKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Note => "note",
            Self::Handoff => "handoff",
            Self::Blocker => "blocker",
            Self::Question => "question",
            Self::Decision => "decision",
        }
    }
}

/// Longest comment text the board takes, in bytes.
pub const MAX_COMMENT: usize = 2048;
/// Longest handoff comment, in bytes.
pub const MAX_HANDOFF: usize = 400;
/// Most non-empty lines in a handoff comment.
pub const MAX_HANDOFF_LINES: usize = 3;

/// Refuse comment text the board would refuse, before any call.
pub fn check_comment(kind: CommentKind, text: &str) -> Result<(), String> {
    if text.trim().is_empty() || text.len() > MAX_COMMENT {
        return Err(format!(
            "comment must be non-blank and at most {MAX_COMMENT} bytes"
        ));
    }
    let lines = text.lines().filter(|l| !l.trim().is_empty()).count();
    if kind == CommentKind::Handoff && (text.len() > MAX_HANDOFF || lines > MAX_HANDOFF_LINES) {
        return Err(format!(
            "a handoff is at most {MAX_HANDOFF_LINES} lines and {MAX_HANDOFF} bytes"
        ));
    }
    Ok(())
}
