//! [`Board`] over Mill Board's existing MCP tools (`card_get`, `card_claim`,
//! `card_release`, `card_comment`, `card_move`, `board_columns`).

use crate::error::BoardError;
use crate::model::{
    Actor, Card, CardId, ColumnId, ColumnKind, CommentKind, MAX_COMMENT, Rev, Seen, Transition,
    Workflow,
};
use crate::port::Board;
use crate::rules;
use rusty_mcp_client_native::json::Value;
use rusty_mcp_client_native::proto::ContentBlock;
use rusty_mcp_client_native::{Client, Handler, Transport};
use std::fmt;

/// One MCP tool call: the result text, or the board's refusal.
///
/// Implemented for [`Client`]; a test can implement it directly.
pub trait ToolCaller {
    /// Call `tool` with `args`. A tool error (`isError`) is mapped with
    /// [`BoardError::from_board_text`]; a failed call is `Transport`.
    fn call(&mut self, tool: &str, args: Value) -> Result<String, BoardError>;
}

impl<T: Transport, H: Handler> ToolCaller for Client<T, H> {
    fn call(&mut self, tool: &str, args: Value) -> Result<String, BoardError> {
        let result = self
            .call_tool(tool, Some(args))
            .map_err(|e| BoardError::Transport(e.to_string()))?;
        let text: String = result
            .content
            .iter()
            .filter_map(|block| match block {
                ContentBlock::Text { text, .. } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        if result.is_error == Some(true) {
            return Err(BoardError::from_board_text(&text));
        }
        Ok(text)
    }
}

/// A registered Mill Board agent identity (`agent_register`), sent on every
/// write. Leave it out on a connector whose identity is fixed by its credential.
#[derive(Clone)]
pub struct Credentials {
    pub agent_id: String,
    pub agent_key: String,
}

impl fmt::Debug for Credentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Credentials")
            .field("agent_id", &self.agent_id)
            .field("agent_key", &"<redacted>")
            .finish()
    }
}

/// [`Board`] over a [`ToolCaller`].
///
/// Stale writes are refused two ways. `move_to` passes `if_rev`, which the
/// board checks inside the same write. Claim, release and comment have no
/// server-side fence, so the adapter reads the card first and refuses if its
/// revision is not `seen.rev`; a write can still land between that read and
/// the call, which the board's own claim rules (one holder) bound.
pub struct McpBoard<C> {
    caller: C,
    credentials: Option<Credentials>,
    workflow: Workflow,
}

impl<C: ToolCaller> McpBoard<C> {
    /// Read the board's workflow and keep it for gate checks.
    pub fn connect(mut caller: C, credentials: Option<Credentials>) -> Result<Self, BoardError> {
        let text = caller.call("board_columns", Value::object())?;
        let workflow = decode_workflow(&parse(&text)?)?;
        Ok(Self {
            caller,
            credentials,
            workflow,
        })
    }

    /// Arguments naming `id`, with credentials when set.
    fn args(&self, id: &CardId) -> Value {
        let mut args = Value::object();
        args.insert("id", id.as_str());
        if let Some(c) = &self.credentials {
            args.insert("agent_id", c.agent_id.as_str())
                .insert("agent_key", c.agent_key.as_str());
        }
        args
    }

    fn write(&mut self, tool: &str, args: Value) -> Result<Card, BoardError> {
        let text = self.caller.call(tool, args)?;
        decode_card(&parse(&text)?)
    }

    /// Read the card and refuse unless it is still at `seen.rev`.
    fn checked(&mut self, seen: &Seen) -> Result<Card, BoardError> {
        let live = self.card(&seen.id)?;
        rules::fresh(seen, &live)?;
        Ok(live)
    }
}

impl<C: ToolCaller> Board for McpBoard<C> {
    fn card(&mut self, id: &CardId) -> Result<Card, BoardError> {
        let mut args = Value::object();
        args.insert("id", id.as_str()).insert("history", "recent");
        let text = self.caller.call("card_get", args)?;
        let card = decode_card(&parse(&text)?)?;
        if &card.id != id {
            return Err(BoardError::Unreadable(format!(
                "asked for {id}, got {}",
                card.id
            )));
        }
        Ok(card)
    }

    fn workflow(&self) -> &Workflow {
        &self.workflow
    }

    fn claim(&mut self, seen: &Seen) -> Result<Card, BoardError> {
        self.checked(seen)?;
        let args = self.args(&seen.id);
        self.write("card_claim", args)
    }

    fn release(&mut self, seen: &Seen) -> Result<Card, BoardError> {
        self.checked(seen)?;
        let args = self.args(&seen.id);
        self.write("card_release", args)
    }

    fn comment(&mut self, seen: &Seen, kind: CommentKind, text: &str) -> Result<Card, BoardError> {
        if text.is_empty() || text.len() > MAX_COMMENT {
            return Err(BoardError::Invalid(format!(
                "comment must be 1 to {MAX_COMMENT} bytes"
            )));
        }
        self.checked(seen)?;
        let mut args = self.args(&seen.id);
        args.insert("kind", kind.as_str()).insert("text", text);
        self.write("card_comment", args)
    }

    fn move_to(&mut self, seen: &Seen, to: &ColumnId) -> Result<Card, BoardError> {
        if self.workflow.kind(to).is_none() {
            return Err(BoardError::Invalid(format!("no column {to}")));
        }
        let live = self.checked(seen)?;
        rules::not_gate(&self.workflow, &live.column, to)?;
        let mut args = self.args(&seen.id);
        args.insert("to", to.as_str()).insert("if_rev", seen.rev.0);
        self.write("card_move", args)
    }
}

fn parse(text: &str) -> Result<Value, BoardError> {
    Value::parse(text).map_err(|e| BoardError::Unreadable(format!("not JSON: {e}")))
}

fn unreadable(what: &str) -> BoardError {
    BoardError::Unreadable(format!("missing or invalid {what}"))
}

fn str_field<'a>(v: &'a Value, key: &str) -> Result<&'a str, BoardError> {
    v.get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| unreadable(key))
}

fn u64_field(v: &Value, key: &str) -> Result<u64, BoardError> {
    v.get(key)
        .and_then(Value::as_u64)
        .ok_or_else(|| unreadable(key))
}

/// A tool answer `{"card": {...}, ...}`.
pub(crate) fn decode_card(answer: &Value) -> Result<Card, BoardError> {
    let card = answer.get("card").ok_or_else(|| unreadable("card"))?;
    let id = CardId::parse(str_field(card, "id")?).ok_or_else(|| unreadable("id"))?;
    let column = ColumnId::parse(str_field(card, "column")?).ok_or_else(|| unreadable("column"))?;
    let claim = match card.get("claim") {
        None | Some(Value::Null) => None,
        Some(v) => Some(
            v.as_str()
                .and_then(Actor::parse)
                .ok_or_else(|| unreadable("claim"))?,
        ),
    };
    let deps = card
        .get("deps")
        .and_then(Value::as_array)
        .ok_or_else(|| unreadable("deps"))?
        .iter()
        .map(|d| {
            d.as_str()
                .and_then(CardId::parse)
                .ok_or_else(|| unreadable("deps"))
        })
        .collect::<Result<_, _>>()?;
    Ok(Card {
        id,
        number: u64_field(card, "number")?,
        rev: Rev(u64_field(card, "rev")?),
        column,
        claim,
        deps,
        project: str_field(card, "project")?.to_owned(),
    })
}

/// A `board_columns` answer.
pub(crate) fn decode_workflow(answer: &Value) -> Result<Workflow, BoardError> {
    let list = |key: &str| {
        answer
            .get(key)
            .and_then(Value::as_array)
            .ok_or_else(|| unreadable(key))
    };
    let column =
        |v: &Value, key: &str| ColumnId::parse(str_field(v, key)?).ok_or_else(|| unreadable(key));
    let columns = list("columns")?
        .iter()
        .map(|c| {
            let kind =
                ColumnKind::parse(str_field(c, "kind")?).ok_or_else(|| unreadable("kind"))?;
            Ok((column(c, "id")?, kind))
        })
        .collect::<Result<_, BoardError>>()?;
    let transitions = list("transitions")?
        .iter()
        .map(|t| {
            Ok(Transition {
                from: column(t, "from")?,
                to: column(t, "to")?,
                gate: t.get("gate").and_then(Value::as_bool).unwrap_or(false),
            })
        })
        .collect::<Result<_, BoardError>>()?;
    Ok(Workflow {
        columns,
        transitions,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const CARD: &str = r#"{"card":{"id":"e21dbcdb-f13e-4764-97d8-93074f2b1b70","number":915,"rev":12,
        "column":"building","claim":null,"deps":["08f7cbca-36ed-49d6-bdc3-f598d35434c8"],
        "priority":3,"project":"converge_continuum","title":"t"},"refs":[]}"#;

    #[test]
    fn decodes_a_real_card_answer_and_ignores_board_owned_fields() {
        let card = decode_card(&parse(CARD).expect("json")).expect("card");
        assert_eq!(card.number, 915);
        assert_eq!(card.rev, Rev(12));
        assert_eq!(card.column.as_str(), "building");
        assert_eq!(card.claim, None);
        assert_eq!(card.deps.len(), 1);
    }

    #[test]
    fn refuses_a_card_without_a_revision_or_with_a_bad_id() {
        let no_rev = CARD.replace("\"rev\":12,", "");
        assert!(matches!(
            decode_card(&parse(&no_rev).expect("json")),
            Err(BoardError::Unreadable(_))
        ));
        let bad_id = CARD.replace("e21dbcdb", "E21DBCDB");
        assert!(decode_card(&parse(&bad_id).expect("json")).is_err());
        assert!(matches!(parse("nope"), Err(BoardError::Unreadable(_))));
    }

    #[test]
    fn decodes_workflow_with_gates() {
        let text = r#"{"columns":[{"id":"ready","kind":"queue","label":"Ready"},
            {"id":"blocked","kind":"blocked","label":"Blocked"}],"movement":"open",
            "transitions":[{"cap":"triage","from":"blocked","gate":true,"to":"ready"}]}"#;
        let w = decode_workflow(&parse(text).expect("json")).expect("workflow");
        assert_eq!(w.columns.len(), 2);
        let (blocked, ready) = (
            ColumnId::parse("blocked").expect("c"),
            ColumnId::parse("ready").expect("c"),
        );
        assert!(w.is_gate(&blocked, &ready));
        assert!(!w.is_gate(&ready, &blocked));
    }

    #[test]
    fn credentials_never_print_the_key() {
        let c = Credentials {
            agent_id: "a#1".into(),
            agent_key: "secret-key".into(),
        };
        assert!(!format!("{c:?}").contains("secret-key"));
    }
}
