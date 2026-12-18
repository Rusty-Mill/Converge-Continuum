//! A fixture Mill Board: a real MCP server serving the subset of Mill Board's
//! tools the adapter calls, with the board's revision, claim, if_rev and gate
//! rules and its refusal texts. No live board is touched by these tests.

use rusty_mcp_server::json::Value;
use rusty_mcp_server::proto::{
    CallToolParams, CallToolResult, ContentBlock, ErrorCode, ErrorData, Tool,
};
use rusty_mcp_server::{Server, StdioConfig, serve_lines};
use std::collections::BTreeMap;
use std::io::BufReader;
use std::sync::{Arc, Mutex, MutexGuard};

pub const COLUMNS: &[(&str, &str)] = &[
    ("backlog", "backlog"),
    ("ready", "queue"),
    ("building", "work"),
    ("v_and_ving", "work"),
    ("done", "done"),
    ("blocked", "blocked"),
];

#[derive(Clone, Debug)]
pub struct FixtureCard {
    pub number: u64,
    pub rev: u64,
    pub column: String,
    pub claim: Option<String>,
    pub deps: Vec<String>,
    /// (by, kind, text)
    pub comments: Vec<(String, String, String)>,
}

#[derive(Default)]
pub struct State {
    pub cards: BTreeMap<String, FixtureCard>,
    /// Every tool call, by name, in order.
    pub calls: Vec<String>,
}

/// Shared board state; each connection is one agent.
#[derive(Clone, Default)]
pub struct Fixture(Arc<Mutex<State>>);

impl Fixture {
    pub fn state(&self) -> MutexGuard<'_, State> {
        self.0.lock().expect("fixture lock")
    }

    pub fn add(&self, id: &str, number: u64, column: &str, deps: &[&str]) {
        self.state().cards.insert(
            id.to_owned(),
            FixtureCard {
                number,
                rev: 1,
                column: column.to_owned(),
                claim: None,
                deps: deps.iter().map(|d| (*d).to_owned()).collect(),
                comments: vec![],
            },
        );
    }

    pub fn card(&self, id: &str) -> FixtureCard {
        self.state().cards.get(id).cloned().expect("fixture card")
    }

    pub fn server(&self) -> Server {
        let tools = [
            "board_columns",
            "card_get",
            "card_claim",
            "card_release",
            "card_comment",
            "card_move",
        ];
        tools
            .into_iter()
            .fold(Server::builder("mill-board-fixture", "0"), |b, name| {
                let fixture = self.clone();
                let mut schema = Value::object();
                schema.insert("type", "object");
                b.tool(Tool::new(name, schema), move |_ctx, call| {
                    fixture.run(name, &call)
                })
            })
            .build()
            .expect("fixture server")
    }

    fn run(&self, tool: &str, call: &CallToolParams) -> Result<CallToolResult, ErrorData> {
        let empty = Value::object();
        let args = call.arguments.as_ref().unwrap_or(&empty);
        let mut state = self.state();
        state.calls.push(tool.to_owned());
        // As on the board, bad arguments are a JSON-RPC error, not a tool error.
        let needs_id = tool != "board_columns";
        if needs_id && arg(args, "id").is_none() {
            return Err(ErrorData::new(
                ErrorCode::INVALID_PARAMS,
                "invalid arguments: missing field `id`",
            ));
        }
        let answer = match tool {
            "board_columns" => Ok(columns()),
            "card_get" => read(&state, args),
            _ => write(&mut state, tool, args),
        };
        Ok(match answer {
            Ok(value) => CallToolResult {
                content: vec![ContentBlock::text(value.to_json_string())],
                ..Default::default()
            },
            Err(text) => CallToolResult {
                content: vec![ContentBlock::text(text)],
                is_error: Some(true),
                ..Default::default()
            },
        })
    }
}

fn kind(column: &str) -> &'static str {
    COLUMNS
        .iter()
        .find(|(id, _)| *id == column)
        .map_or("backlog", |(_, k)| k)
}

fn columns() -> Value {
    let mut cols = Value::array();
    for (id, k) in COLUMNS {
        let mut c = Value::object();
        c.insert("id", *id).insert("kind", *k).insert("label", *id);
        cols.push(c);
    }
    let mut gate = Value::object();
    gate.insert("cap", "triage")
        .insert("from", "blocked")
        .insert("to", "ready")
        .insert("gate", true);
    let mut plain = Value::object();
    plain
        .insert("cap", "plan")
        .insert("from", "ready")
        .insert("to", "building");
    let mut sign_off = Value::object();
    sign_off
        .insert("cap", "close")
        .insert("from", "v_and_ving")
        .insert("to", "done")
        .insert("gate", true);
    let mut transitions = Value::array();
    transitions.push(gate).push(plain).push(sign_off);
    let mut out = Value::object();
    out.insert("columns", cols)
        .insert("transitions", transitions)
        .insert("movement", "open");
    out
}

fn arg<'a>(args: &'a Value, key: &str) -> Option<&'a str> {
    args.get(key).and_then(Value::as_str)
}

fn encode(id: &str, card: &FixtureCard) -> Value {
    let mut deps = Value::array();
    for d in &card.deps {
        deps.push(d.as_str());
    }
    let mut c = Value::object();
    c.insert("id", id)
        .insert("number", card.number)
        .insert("rev", card.rev)
        .insert("column", card.column.as_str())
        .insert("deps", deps)
        .insert("priority", 3u64)
        .insert("project", "converge_continuum")
        .insert("title", "fixture");
    match &card.claim {
        Some(h) => c.insert("claim", h.as_str()),
        None => c.insert("claim", Value::Null),
    };
    let mut out = Value::object();
    out.insert("card", c);
    out
}

fn read(state: &State, args: &Value) -> Result<Value, String> {
    let id = arg(args, "id").ok_or("invalid input: id")?;
    let card = state.cards.get(id).ok_or(format!("no card {id}"))?;
    Ok(encode(id, card))
}

fn write(state: &mut State, tool: &str, args: &Value) -> Result<Value, String> {
    let actor = arg(args, "agent_id")
        .ok_or("invalid input: agent_id")?
        .to_owned();
    let id = arg(args, "id").ok_or("invalid input: id")?.to_owned();
    let card = state.cards.get_mut(&id).ok_or(format!("no card {id}"))?;
    match tool {
        "card_claim" => match &card.claim {
            Some(h) if *h != actor => return Err(format!("claimed by {h}")),
            _ => card.claim = Some(actor),
        },
        // As on the board (`Card::release`, without Triage): another holder's
        // claim is `claimed by`; releasing an unclaimed card still writes.
        "card_release" => match &card.claim {
            Some(h) if *h != actor => return Err(format!("claimed by {h}")),
            _ => card.claim = None,
        },
        "card_comment" => {
            let kind = arg(args, "kind").unwrap_or("note").to_owned();
            let text = arg(args, "text").ok_or("invalid input: text")?.to_owned();
            card.comments.push((actor, kind, text));
        }
        "card_move" => {
            let to = arg(args, "to").ok_or("invalid input: to")?.to_owned();
            if let Some(expected) = args.get("if_rev").and_then(Value::as_u64)
                && expected != card.rev
            {
                return Err(format!(
                    "card is at rev {}, not the rev {expected} you saw (if_rev); \
                     read the card again and confirm",
                    card.rev
                ));
            }
            if kind(&card.column) == "done" {
                return Err("done cards cannot move".into());
            }
            if card.column == "blocked" && to == "ready" {
                return Err("requires capability \"admin\"".into());
            }
            if kind(&card.column) == "work" && card.claim.as_deref() != Some(actor.as_str()) {
                return Err("only the claim holder may move this card".into());
            }
            card.column = to;
            // As on the live board, a move drops the claim.
            card.claim = None;
        }
        other => return Err(format!("unknown tool {other}")),
    }
    card.rev += 1;
    Ok(encode(&id, card))
}

/// A connected MCP client for one agent of `fixture`.
pub fn client(
    fixture: &Fixture,
) -> rusty_mcp_client_native::Client<rusty_mcp_client_native::StdioTransport> {
    let server = fixture.server();
    let (server_in, client_out) = std::io::pipe().expect("pipe");
    let (client_in, server_out) = std::io::pipe().expect("pipe");
    std::thread::spawn(move || {
        let _ = serve_lines(
            Arc::new(server),
            BufReader::new(server_in),
            server_out,
            StdioConfig::default(),
        );
    });
    let transport = rusty_mcp_client_native::StdioTransport::new(client_in, client_out);
    rusty_mcp_client_native::Client::connect(
        transport,
        rusty_mcp_client_native::ClientConfig::new("continuum-board-test", "0"),
        rusty_mcp_client_native::NoHandler,
        std::time::Duration::from_secs(5),
    )
    .expect("connect to fixture")
}
