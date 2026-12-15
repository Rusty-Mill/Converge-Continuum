//! Tool arguments and the text form of cursors. Everything here is untrusted input.

use continuum_intel::{Budget, Cursor, Request, Snapshot};
use continuum_kernel::{ChangeId, HASH_SHA256, SCHEMA_VERSION};
use rusty_mcp_server::json::Value;

/// Budget used for any limit a call leaves out.
pub const DEFAULT_DEPTH: usize = 8;
/// Budget used for any limit a call leaves out.
pub const DEFAULT_NODES: usize = 1024;
/// Budget used for any limit a call leaves out.
pub const DEFAULT_PAGE: usize = 50;

const CHANGE_PREFIX: &str = "cc-change:v1:sha256:";
const CURSOR_VERSION: &str = "c1";

/// The queries offered as tools. Provenance travels inline on every step instead.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToolKind {
    Impact,
    Related,
    Dependencies,
    Order,
    Conflicts,
}

/// Whether a tool's `change` argument is required, optional or not taken.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChangeArg {
    Required,
    Optional,
    None,
}

impl ToolKind {
    pub const ALL: [Self; 5] = [
        Self::Impact,
        Self::Related,
        Self::Dependencies,
        Self::Order,
        Self::Conflicts,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Self::Impact => "change_impact",
            Self::Related => "related_changes",
            Self::Dependencies => "change_dependencies",
            Self::Order => "integration_order",
            Self::Conflicts => "change_conflicts",
        }
    }
    pub fn change_arg(self) -> ChangeArg {
        match self {
            Self::Impact | Self::Related | Self::Dependencies => ChangeArg::Required,
            Self::Conflicts => ChangeArg::Optional,
            Self::Order => ChangeArg::None,
        }
    }
    /// Graph tools walk, so they take traversal limits; closure tools do not.
    pub fn takes_limits(self) -> bool {
        matches!(self, Self::Impact | Self::Related)
    }
    fn request(self, change: Option<ChangeId>) -> Option<Request> {
        match (self, change) {
            (Self::Order, None) => Some(Request::Order),
            (Self::Impact, Some(c)) => Some(Request::Impact(c)),
            (Self::Related, Some(c)) => Some(Request::Related(c)),
            (Self::Dependencies, Some(c)) => Some(Request::Dependencies(c)),
            (Self::Conflicts, change) => Some(Request::Conflicts(change)),
            _ => None,
        }
    }
}

/// A parsed call: a fresh query or the continuation of one.
#[derive(Debug, PartialEq, Eq)]
pub enum Call {
    Query(Request, Budget),
    Resume(Cursor),
}

/// Why a call's arguments were refused, with its stable error code.
#[derive(Debug, PartialEq, Eq)]
pub struct Invalid {
    pub code: &'static str,
    pub message: String,
}

fn invalid(message: impl Into<String>) -> Invalid {
    Invalid {
        code: "invalid_arguments",
        message: message.into(),
    }
}

fn budget(depth: usize, nodes: usize, page: usize) -> Result<Budget, Invalid> {
    Budget::new(depth, nodes, page).map_err(|e| Invalid {
        code: "invalid_budget",
        message: e.to_string(),
    })
}

/// Parse the arguments of `tool`. A `cursor` stands alone: it already carries
/// the request and budget.
pub fn parse(tool: ToolKind, arguments: Option<&Value>) -> Result<Call, Invalid> {
    let empty = Value::object();
    let arguments = arguments.unwrap_or(&empty);
    let map = arguments
        .as_object()
        .ok_or_else(|| invalid("arguments must be an object"))?;
    let allowed: &[&str] = match (tool.change_arg(), tool.takes_limits()) {
        (ChangeArg::None, _) => &["cursor", "page"],
        (_, true) => &["change", "cursor", "depth", "nodes", "page"],
        (_, false) => &["change", "cursor", "page"],
    };
    if let Some(key) = map.keys().find(|k| !allowed.contains(&k.as_str())) {
        return Err(invalid(format!("unknown argument `{key}`")));
    }
    if let Some(cursor) = arguments.get("cursor") {
        if map.len() > 1 {
            return Err(invalid("`cursor` cannot be combined with other arguments"));
        }
        let text = cursor
            .as_str()
            .ok_or_else(|| invalid("`cursor` must be a string"))?;
        return decode_cursor(tool, text).map(Call::Resume);
    }
    let text = arguments.get("change").map(|v| {
        v.as_str()
            .ok_or_else(|| invalid("`change` must be a cc-change id string"))
    });
    let change = match (tool.change_arg(), text.transpose()?) {
        (ChangeArg::None, _) | (ChangeArg::Optional, None) => None,
        (ChangeArg::Required, None) => {
            return Err(invalid("`change` (a cc-change id) is required"));
        }
        (_, Some(text)) => Some(parse_change(text)?),
    };
    let depth = limit(arguments, "depth", DEFAULT_DEPTH)?;
    let nodes = limit(arguments, "nodes", DEFAULT_NODES)?;
    let page = limit(arguments, "page", DEFAULT_PAGE)?;
    let budget = budget(depth, nodes, page)?;
    let request = tool
        .request(change)
        .ok_or_else(|| invalid("arguments do not fit the tool"))?;
    Ok(Call::Query(request, budget))
}

fn limit(arguments: &Value, key: &str, default: usize) -> Result<usize, Invalid> {
    let Some(value) = arguments.get(key) else {
        return Ok(default);
    };
    value
        .as_u64()
        .and_then(|n| usize::try_from(n).ok())
        .ok_or_else(|| invalid(format!("`{key}` must be a non-negative integer")))
}

/// Parse the canonical text form `cc-change:v1:sha256:<64 lowercase hex>`.
pub fn parse_change(text: &str) -> Result<ChangeId, Invalid> {
    let hex = text
        .strip_prefix(CHANGE_PREFIX)
        .ok_or_else(|| invalid("change id must start with cc-change:v1:sha256:"))?;
    let digest = parse_digest(hex).ok_or_else(|| invalid("change id digest must be 64 hex"))?;
    ChangeId::from_parts(SCHEMA_VERSION, HASH_SHA256, digest).map_err(|e| invalid(e.to_string()))
}

fn parse_digest(hex: &str) -> Option<[u8; 32]> {
    let bytes = hex.as_bytes();
    if bytes.len() != 64 {
        return None;
    }
    let mut digest = [0u8; 32];
    for (slot, pair) in digest.iter_mut().zip(bytes.as_chunks::<2>().0) {
        *slot = (nibble(pair[0])? << 4) | nibble(pair[1])?;
    }
    Some(digest)
}

fn nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        _ => None,
    }
}

/// `c1.<snapshot>.<tool>.<depth>.<nodes>.<page>.<offset>[.<change>]`. Not a
/// secret and not a capability: every page re-checks snapshot and scope.
pub fn encode_cursor(tool: ToolKind, cursor: &Cursor) -> String {
    let budget = cursor.budget();
    let mut text = format!(
        "{CURSOR_VERSION}.{}.{}.{}.{}.{}.{}",
        cursor.snapshot().0,
        tool.name(),
        budget.depth(),
        budget.nodes(),
        budget.page(),
        cursor.offset()
    );
    if let Some(change) = request_change(cursor.request()) {
        text.push('.');
        text.push_str(&change.to_string());
    }
    text
}

fn request_change(request: &Request) -> Option<&ChangeId> {
    match request {
        Request::Impact(c) | Request::Related(c) | Request::Dependencies(c) => Some(c),
        Request::Conflicts(c) => c.as_ref(),
        Request::Order | Request::Provenance(_) => None,
    }
}

fn decode_cursor(tool: ToolKind, text: &str) -> Result<Cursor, Invalid> {
    let bad = || invalid("malformed cursor");
    let parts: Vec<&str> = text.split('.').collect();
    let [
        version,
        snapshot,
        name,
        depth,
        nodes,
        page,
        offset,
        change @ ..,
    ] = parts.as_slice()
    else {
        return Err(bad());
    };
    if *version != CURSOR_VERSION {
        return Err(bad());
    }
    if *name != tool.name() {
        return Err(invalid("cursor belongs to another tool"));
    }
    let size = |p: &str| p.parse::<usize>().map_err(|_| bad());
    let snapshot = Snapshot(snapshot.parse::<u64>().map_err(|_| bad())?);
    let budget = budget(size(depth)?, size(nodes)?, size(page)?)?;
    let change = match change {
        [] => None,
        [one] => Some(parse_change(one)?),
        _ => return Err(bad()),
    };
    let request = tool.request(change).ok_or_else(bad)?;
    Ok(Cursor::new(snapshot, request, budget, size(offset)?))
}
