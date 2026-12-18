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

/// A board actor or claim holder, as the board names it (e.g. `claude-cloud#bfb8d2`).
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Actor(String);

impl Actor {
    /// 1 to 128 bytes of visible ASCII.
    pub fn parse(text: &str) -> Option<Self> {
        let ok = (1..=128).contains(&text.len()) && text.bytes().all(|b| b.is_ascii_graphic());
        ok.then(|| Self(text.to_owned()))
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
    /// Display number (`#915`).
    pub number: u64,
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

    /// Whether the board lists `from -> to` as a human gate.
    pub fn is_gate(&self, from: &ColumnId, to: &ColumnId) -> bool {
        self.transitions
            .iter()
            .any(|t| t.gate && &t.from == from && &t.to == to)
    }
}

/// What a comment is, as the board types it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CommentKind {
    Note,
    /// At most 3 lines and 400 bytes (the board checks).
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
