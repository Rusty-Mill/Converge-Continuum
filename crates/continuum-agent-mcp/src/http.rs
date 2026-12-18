//! Minimal HTTP face: `GET /status` (plain JSON, no auth, no stream data) and the
//! MCP Streamable HTTP endpoint for queries and commands. Credentials are checked
//! before MCP sees a request.

use crate::mcp::Authenticate;
use continuum_ports::CONTRACT;
use rusty_http::{Method, StatusCode};
use rusty_mcp_server::json::Value;
use rusty_mcp_server::{Caller, HttpConfig, HttpHandler, Server};
use rusty_serve::{Request, Response, SharedHandler};
use std::sync::Arc;

/// Path of the status document.
pub const STATUS_PATH: &str = "/status";

/// Routes `/status` and the MCP path of `config`. Serve it with
/// `rusty_serve::Server::bind_shared`; terminate TLS in front for anything
/// beyond loopback.
pub struct Http {
    mcp: HttpHandler,
    mcp_path: String,
    auth: Arc<dyn Authenticate>,
}

impl Http {
    pub fn new(server: Arc<Server>, config: HttpConfig, auth: Arc<dyn Authenticate>) -> Self {
        Self {
            mcp_path: config.path.clone(),
            mcp: HttpHandler::new(server, config),
            auth,
        }
    }

    fn status(&self) -> Response {
        let mut body = Value::object();
        body.insert("service", "continuum-agent")
            .insert("version", env!("CARGO_PKG_VERSION"))
            .insert("contract", CONTRACT.to_string())
            .insert("status", "ok");
        Response::json(StatusCode::OK, body.to_json_string().into_bytes())
    }
}

fn error(status: StatusCode, code: &str, message: &str) -> Response {
    let mut inner = Value::object();
    inner.insert("code", code).insert("message", message);
    let mut body = Value::object();
    body.insert("error", inner);
    Response::json(status, body.to_json_string().into_bytes())
}

impl SharedHandler for Http {
    fn handle(&self, request: &Request<'_>) -> Response {
        let path = request.target.split('?').next().unwrap_or_default();
        if path == STATUS_PATH {
            if *request.method != Method::Get {
                return error(StatusCode::METHOD_NOT_ALLOWED, "method", "GET only");
            }
            return self.status();
        }
        if path != self.mcp_path {
            return error(StatusCode::NOT_FOUND, "not_found", "no such path");
        }
        let caller = Caller {
            headers: request
                .headers
                .iter()
                .map(|(n, v)| (n.to_ascii_lowercase(), v.to_owned()))
                .collect(),
            principal: None,
        };
        let Some(auth) = self.auth.authenticate(&caller) else {
            return error(
                StatusCode::UNAUTHORIZED,
                "unauthenticated",
                "no credentials accepted for this caller",
            );
        };
        // Sessions and resumable streams are bound to this principal.
        let principal = Value::from(auth.principal().as_str());
        self.mcp.handle_with(request, Some(principal))
    }
}
