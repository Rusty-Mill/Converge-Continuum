//! Pure checks Converge makes before acting on a card. No I/O.

use crate::error::BoardError;
use crate::model::{Actor, Card, CardId, ColumnId, ColumnKind, Seen, Workflow};

/// Refuse a write decided at `seen` when the card is now at another revision.
pub fn fresh(seen: &Seen, live: &Card) -> Result<(), BoardError> {
    if live.id != seen.id {
        return Err(BoardError::Invalid(format!(
            "read {} while deciding on {}",
            live.id, seen.id
        )));
    }
    if live.rev != seen.rev {
        return Err(BoardError::Stale {
            expected: seen.rev,
            actual: live.rev,
        });
    }
    Ok(())
}

/// Refuse a move that takes or jumps over a human approval gate.
pub fn not_gate(workflow: &Workflow, from: &ColumnId, to: &ColumnId) -> Result<(), BoardError> {
    if workflow.crosses_gate(from, to) {
        return Err(BoardError::Gate {
            from: from.clone(),
            to: to.clone(),
        });
    }
    Ok(())
}

/// Refuse to act on a card someone else holds, even where the board would let
/// a credential with override capabilities (Triage, Admin) do it.
pub fn not_held_by_other(live: &Card, me: &Actor) -> Result<(), BoardError> {
    match &live.claim {
        Some(holder) if holder != me => Err(BoardError::ClaimedBy(holder.to_string())),
        _ => Ok(()),
    }
}

/// Why Converge may not start work on a card.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Ineligible {
    /// The card is not in a queue or work column (e.g. backlog, blocked, done).
    Column(ColumnId),
    /// Another actor holds the claim.
    ClaimedBy(Actor),
    /// A dependency is not done.
    DependencyOpen(CardId),
    /// A dependency was not supplied, so it cannot be checked.
    DependencyUnread(CardId),
}

/// Whether `me` may start work on `card`, by the board's own state: its column
/// kind, its claim and its dependencies (each of which must be in a done
/// column). `deps` are the dependency cards as read; Converge decides nothing
/// the board has not recorded.
pub fn eligible(
    workflow: &Workflow,
    card: &Card,
    deps: &[Card],
    me: &Actor,
) -> Result<(), Ineligible> {
    let kind = workflow.kind(&card.column);
    if !matches!(kind, Some(ColumnKind::Queue | ColumnKind::Work)) {
        return Err(Ineligible::Column(card.column.clone()));
    }
    if let Some(holder) = card.claim.as_ref().filter(|h| *h != me) {
        return Err(Ineligible::ClaimedBy(holder.clone()));
    }
    for dep in &card.deps {
        let Some(read) = deps.iter().find(|d| &d.id == dep) else {
            return Err(Ineligible::DependencyUnread(dep.clone()));
        };
        if workflow.kind(&read.column) != Some(ColumnKind::Done) {
            return Err(Ineligible::DependencyOpen(dep.clone()));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Rev, Transition};

    fn col(s: &str) -> ColumnId {
        ColumnId::parse(s).expect("column")
    }

    fn id(n: u8) -> CardId {
        CardId::parse(&format!("{n:08x}-0000-0000-0000-000000000000")).expect("id")
    }

    fn workflow() -> Workflow {
        Workflow {
            columns: vec![
                (col("backlog"), ColumnKind::Backlog),
                (col("ready"), ColumnKind::Queue),
                (col("building"), ColumnKind::Work),
                (col("done"), ColumnKind::Done),
                (col("blocked"), ColumnKind::Blocked),
            ],
            transitions: vec![
                Transition {
                    from: col("blocked"),
                    to: col("ready"),
                    gate: true,
                },
                Transition {
                    from: col("building"),
                    to: col("done"),
                    gate: true,
                },
            ],
        }
    }

    fn card(n: u8, column: &str, deps: Vec<CardId>) -> Card {
        Card {
            id: id(n),
            number: Some(n.into()),
            rev: Rev(1),
            column: col(column),
            claim: None,
            deps,
            project: "p".into(),
        }
    }

    fn me() -> Actor {
        Actor::parse("me").expect("actor")
    }

    #[test]
    fn fresh_refuses_another_revision_and_another_card() {
        let c = card(1, "ready", vec![]);
        assert!(fresh(&c.seen(), &c).is_ok());
        let mut later = c.clone();
        later.rev = Rev(2);
        assert_eq!(
            fresh(&c.seen(), &later),
            Err(BoardError::Stale {
                expected: Rev(1),
                actual: Rev(2)
            })
        );
        assert!(matches!(
            fresh(&c.seen(), &card(2, "ready", vec![])),
            Err(BoardError::Invalid(_))
        ));
    }

    #[test]
    fn gates_are_refused() {
        let w = workflow();
        assert!(not_gate(&w, &col("ready"), &col("building")).is_ok());
        assert!(matches!(
            not_gate(&w, &col("blocked"), &col("ready")),
            Err(BoardError::Gate { .. })
        ));
        // Unlisted moves that jump the building -> done gate.
        assert!(not_gate(&w, &col("ready"), &col("done")).is_err());
        assert!(not_gate(&w, &col("blocked"), &col("done")).is_err());
        assert!(not_gate(&w, &col("done"), &col("ready")).is_ok());
    }

    #[test]
    fn another_holder_is_refused_locally() {
        let mut c = card(1, "building", vec![]);
        assert!(not_held_by_other(&c, &me()).is_ok());
        c.claim = Some(me());
        assert!(not_held_by_other(&c, &me()).is_ok());
        c.claim = Some(Actor::parse("Ada Lovelace").expect("actor"));
        assert_eq!(
            not_held_by_other(&c, &me()),
            Err(BoardError::ClaimedBy("Ada Lovelace".into()))
        );
    }

    #[test]
    fn eligibility_follows_column_claim_and_dependencies() {
        let w = workflow();
        let dep_done = card(2, "done", vec![]);
        let dep_open = card(3, "building", vec![]);
        let c = card(1, "ready", vec![id(2)]);
        assert_eq!(eligible(&w, &c, &[dep_done], &me()), Ok(()));
        assert_eq!(
            eligible(&w, &c, &[], &me()),
            Err(Ineligible::DependencyUnread(id(2)))
        );
        let c3 = card(1, "ready", vec![id(3)]);
        assert_eq!(
            eligible(&w, &c3, &[dep_open], &me()),
            Err(Ineligible::DependencyOpen(id(3)))
        );
        let backlog = card(1, "backlog", vec![]);
        assert_eq!(
            eligible(&w, &backlog, &[], &me()),
            Err(Ineligible::Column(col("backlog")))
        );
        let mut held = card(1, "building", vec![]);
        let other = Actor::parse("other").expect("actor");
        held.claim = Some(other.clone());
        assert_eq!(
            eligible(&w, &held, &[], &me()),
            Err(Ineligible::ClaimedBy(other))
        );
        held.claim = Some(me());
        assert_eq!(eligible(&w, &held, &[], &me()), Ok(()));
    }
}
