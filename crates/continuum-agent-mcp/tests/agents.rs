//! Agents over the real MCP stdio loop and the HTTP handler: two agents with
//! narrow grants coordinate through one stream, subscriptions are scoped by
//! permission, and refusals come back as readable tool errors.

mod common;

use common::*;
use continuum_agent_mcp::{
    Authenticate, Fixed, Gateway, Http, Jobs, STATUS_PATH, server, stream_uri,
};
use continuum_ports::{AuthContext, Permission};
use rusty_http::{HeaderMap, Method, StatusCode};
use rusty_mcp_server::json::Value;
use rusty_mcp_server::{Caller, ChangeBroadcaster, HttpConfig, StdioConfig, serve_lines};
use rusty_serve::{Body, Request, SharedHandler};
use std::io::{self, BufReader, Read, Write};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

const META: &str = r#""_meta":{"io.modelcontextprotocol/protocolVersion":"2026-07-28","io.modelcontextprotocol/clientCapabilities":{}}"#;

#[derive(Clone, Default)]
struct Out(Arc<Mutex<Vec<u8>>>);

impl Write for Out {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.lock().expect("lock").extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Out {
    fn messages(&self) -> Vec<Value> {
        let bytes = self.0.lock().expect("lock").clone();
        String::from_utf8(bytes)
            .expect("utf8")
            .lines()
            .map(|l| Value::from_json_str(l).expect("json"))
            .collect()
    }
}

struct Feed(Receiver<Vec<u8>>, Vec<u8>);

impl Read for Feed {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.1.is_empty() {
            match self.0.recv() {
                Ok(chunk) => self.1 = chunk,
                Err(_) => return Ok(0),
            }
        }
        let n = buf.len().min(self.1.len());
        buf[..n].copy_from_slice(&self.1[..n]);
        self.1.drain(..n);
        Ok(n)
    }
}

/// One agent's live stdio connection.
struct Agent {
    input: Option<Sender<Vec<u8>>>,
    out: Out,
    thread: Option<JoinHandle<()>>,
    next_id: i64,
}

impl Agent {
    fn connect(
        gateway: &Arc<Gateway<Faulty>>,
        auth: Arc<dyn Authenticate>,
        changes: &ChangeBroadcaster,
    ) -> Self {
        Self::with_jobs(gateway, None, auth, changes)
    }

    fn with_jobs(
        gateway: &Arc<Gateway<Faulty>>,
        jobs: Option<Arc<Jobs>>,
        auth: Arc<dyn Authenticate>,
        changes: &ChangeBroadcaster,
    ) -> Self {
        let server = Arc::new(server(Arc::clone(gateway), jobs, auth, changes).expect("server"));
        let (tx, rx) = channel();
        let out = Out::default();
        let sink = out.clone();
        let thread = std::thread::spawn(move || {
            serve_lines(
                server,
                BufReader::new(Feed(rx, Vec::new())),
                sink,
                StdioConfig::default(),
            )
            .expect("serve");
        });
        Self {
            input: Some(tx),
            out,
            thread: Some(thread),
            next_id: 100,
        }
    }

    fn send(&self, line: &str) {
        let input = self.input.as_ref().expect("open");
        input.send(format!("{line}\n").into_bytes()).expect("send");
    }

    fn wait(&self, pred: impl Fn(&Value) -> bool) -> Value {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let Some(hit) = self.out.messages().into_iter().find(|m| pred(m)) {
                return hit;
            }
            assert!(
                Instant::now() < deadline,
                "timed out: {:?}",
                self.out.messages()
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// Call `tool` and return its structured content and whether it is an error.
    fn call(&mut self, tool: &str, arguments: &str) -> (Value, bool) {
        self.next_id += 1;
        let id = self.next_id;
        self.send(&format!(
            r#"{{"jsonrpc":"2.0","id":{id},"method":"tools/call","params":{{"name":"{tool}","arguments":{arguments},{META}}}}}"#
        ));
        let reply = self.wait(|m| m.get("id").and_then(Value::as_i64) == Some(id));
        let result = reply.get("result").unwrap_or_else(|| panic!("{reply:?}"));
        let error = result.get("isError").and_then(Value::as_bool) == Some(true);
        let content = result.get("structuredContent").expect("structured").clone();
        (content, error)
    }

    fn listen(&self, id: i64, uri: &str) -> Value {
        self.send(&format!(
            r#"{{"jsonrpc":"2.0","id":{id},"method":"subscriptions/listen","params":{{"notifications":{{"resourceSubscriptions":["{uri}"]}},{META}}}}}"#
        ));
        let ack = self.wait(|m| {
            m.get("method").and_then(Value::as_str)
                == Some("notifications/subscriptions/acknowledged")
        });
        ack["params"]["notifications"].clone()
    }

    fn updates(&self) -> Vec<String> {
        self.out
            .messages()
            .into_iter()
            .filter(|m| {
                m.get("method").and_then(Value::as_str) == Some("notifications/resources/updated")
            })
            .filter_map(|m| m["params"]["uri"].as_str().map(str::to_owned))
            .collect()
    }
}

impl Drop for Agent {
    fn drop(&mut self) {
        drop(self.input.take());
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

fn shared(dir: &Dir) -> (Arc<Gateway<Faulty>>, ChangeBroadcaster) {
    (
        Arc::new(gateway(dir, &Manual::default(), generous())),
        ChangeBroadcaster::new(),
    )
}

fn fixed(auth: AuthContext) -> Arc<dyn Authenticate> {
    Arc::new(Fixed(auth))
}

fn code(v: &Value) -> Option<&str> {
    v.get("error").and_then(Value::as_str)
}

const COORD: &str = r#""repository":"repo:mill","stream":"coord""#;

#[test]
fn two_agents_with_narrow_grants_coordinate_through_one_stream() {
    let dir = Dir::new("two-agents");
    let (g, changes) = shared(&dir);
    let mut a = Agent::connect(&g, fixed(writer("agent-a")), &changes);
    let mut b = Agent::connect(&g, fixed(writer("agent-b")), &changes);
    let outsider = Agent::connect(
        &g,
        fixed(auth("outsider", &[Permission::ReadEvents], &[OTHER])),
        &changes,
    );
    let uri = stream_uri(&stream(MILL, "coord"));

    // b may follow the stream; the outsider's subscription is dropped.
    let granted = b.listen(1, &uri);
    assert_eq!(
        granted["resourceSubscriptions"][0].as_str(),
        Some(uri.as_str())
    );
    let granted = outsider.listen(1, &uri);
    assert!(
        granted.get("resourceSubscriptions").is_none(),
        "{granted:?}"
    );

    // a sees an empty stream and claims job-1 against it.
    let (snap, _) = a.call("events_snapshot", &format!("{{{COORD}}}"));
    assert!(snap["head"].is_null());
    assert_eq!(snap["freshness"]["state"].as_str(), Some("live"));
    let claim = format!(
        r#"{{{COORD},"kind":"job.claimed","payload":"job-1 by a","key":"a-claim-1","expect":0}}"#
    );
    let (done, err) = a.call("events_publish", &claim);
    assert!(!err, "{done:?}");
    assert_eq!(
        (done["position"].as_u64(), done["replayed"].as_bool()),
        (Some(1), Some(false))
    );

    // b is told the stream moved, but its stale claim on the same view is refused.
    b.wait(|m| m["params"]["uri"].as_str() == Some(uri.as_str()));
    let (refused, err) = b.call(
        "events_publish",
        &format!(r#"{{{COORD},"kind":"job.claimed","payload":"job-1 by b","key":"b-claim-1","expect":0}}"#),
    );
    assert!(err);
    assert_eq!(code(&refused), Some("stale_revision"));
    assert_eq!(refused["head"].as_u64(), Some(1));

    // b re-reads, sees a holds job-1, and claims job-2 at the head it saw.
    let (feed, _) = b.call("events_read", &format!(r#"{{{COORD},"after":0}}"#));
    assert_eq!(feed["events"][0]["payload"].as_str(), Some("job-1 by a"));
    assert_eq!(
        (feed["cursor"].as_u64(), feed["caught_up"].as_bool()),
        (Some(1), Some(true))
    );
    let (done, err) = b.call(
        "events_publish",
        &format!(r#"{{{COORD},"kind":"job.claimed","payload":"job-2 by b","key":"b-claim-2","expect":1}}"#),
    );
    assert!(!err, "{done:?}");
    assert_eq!(done["position"].as_u64(), Some(2));

    // a retries its first publish (a lost reply): same outcome, nothing new written.
    let (again, _) = a.call("events_publish", &claim);
    assert_eq!(
        (again["position"].as_u64(), again["replayed"].as_bool()),
        (Some(1), Some(true))
    );
    let (feed, _) = a.call("events_read", &format!(r#"{{{COORD},"after":1}}"#));
    assert_eq!(feed["events"].as_array().map(Vec::len), Some(1));
    assert_eq!(feed["events"][0]["payload"].as_str(), Some("job-2 by b"));

    // Two new publications, two hints for b; none for the outsider.
    let deadline = Instant::now() + Duration::from_secs(5);
    while b.updates().len() < 2 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(5));
    }
    std::thread::sleep(Duration::from_millis(100)); // room for anything wrongly sent
    assert_eq!(b.updates(), vec![uri.clone(), uri.clone()]);
    assert!(outsider.updates().is_empty());
}

#[test]
fn refusals_are_readable_tool_errors() {
    let dir = Dir::new("refusals");
    let (g, changes) = shared(&dir);
    let mut ro = Agent::connect(&g, fixed(reader("ro")), &changes);
    let (r, err) = ro.call(
        "events_publish",
        &format!(r#"{{{COORD},"kind":"k","payload":"x","key":"k1","expect":0}}"#),
    );
    assert!(err);
    assert_eq!(code(&r), Some("forbidden"));
    assert_eq!(
        r["message"].as_str(),
        Some("append_events not granted on repo:mill")
    );

    let (r, _) = ro.call("events_read", &format!(r#"{{{COORD},"after":7}}"#));
    assert_eq!(code(&r), Some("stale_cursor"));
    assert!(r["head"].is_null());

    let (r, _) = ro.call("events_read", &format!(r#"{{{COORD},"limit":0}}"#));
    assert_eq!(code(&r), Some("invalid_arguments"));
    let (r, _) = ro.call(
        "events_read",
        r#"{"repository":"repo:mill","stream":"coord","admin":true}"#,
    );
    assert_eq!(code(&r), Some("invalid_arguments"));
    let (r, _) = ro.call(
        "events_publish",
        &format!(r#"{{{COORD},"kind":"k","payload":"x","key":"k1"}}"#),
    );
    assert_eq!(code(&r), Some("invalid_arguments"), "expect is required");

    struct Nobody;
    impl Authenticate for Nobody {
        fn authenticate(&self, _: &Caller) -> Option<AuthContext> {
            None
        }
    }
    let mut anon = Agent::connect(&g, Arc::new(Nobody), &changes);
    let (r, err) = anon.call("events_snapshot", &format!("{{{COORD}}}"));
    assert!(err);
    assert_eq!(code(&r), Some("unauthenticated"));
}

#[test]
fn reads_fall_back_to_a_marked_cached_copy_and_publishing_is_refused_while_down() {
    let dir = Dir::new("mcp-offline");
    let (g, changes) = shared(&dir);
    let mut a = Agent::connect(&g, fixed(writer("agent-a")), &changes);
    a.call(
        "events_publish",
        &format!(r#"{{{COORD},"kind":"k","payload":"x","key":"k1","expect":0}}"#),
    );
    a.call("events_read", &format!("{{{COORD}}}"));
    g.port().set(Fault::Down);
    let (feed, err) = a.call("events_read", &format!("{{{COORD}}}"));
    assert!(!err);
    assert_eq!(feed["freshness"]["state"].as_str(), Some("cached"));
    assert_eq!(feed["freshness"]["as_of_ms"].as_u64(), Some(0));
    let (r, err) = a.call(
        "events_publish",
        &format!(r#"{{{COORD},"kind":"k","payload":"y","key":"k2","expect":1}}"#),
    );
    assert!(err);
    assert_eq!(
        (code(&r), r["applied"].as_str()),
        (Some("unavailable"), Some("no"))
    );
}

/// Bearer tokens for the HTTP test; a host verifies real credentials its own way.
struct Tokens;

impl Authenticate for Tokens {
    fn authenticate(&self, caller: &Caller) -> Option<AuthContext> {
        let (_, value) = caller.headers.iter().find(|(n, _)| n == "authorization")?;
        match value.as_str() {
            "Bearer token-a" => Some(writer("agent-a")),
            _ => None,
        }
    }
}

fn http_request(
    http: &Http,
    method: Method,
    path: &str,
    token: Option<&str>,
    body: &str,
) -> (StatusCode, Value) {
    http_call(http, method, path, "events_snapshot", token, body)
}

fn http_request_named(
    http: &Http,
    tool: &str,
    token: Option<&str>,
    body: &str,
) -> (StatusCode, Value) {
    http_call(http, Method::Post, "/mcp", tool, token, body)
}

fn http_call(
    http: &Http,
    method: Method,
    path: &str,
    tool: &str,
    token: Option<&str>,
    body: &str,
) -> (StatusCode, Value) {
    let mut headers = HeaderMap::new();
    headers.insert("host", "localhost").expect("header");
    headers
        .insert("content-type", "application/json")
        .expect("header");
    headers
        .insert("accept", "application/json, text/event-stream")
        .expect("header");
    headers
        .insert("mcp-protocol-version", "2026-07-28")
        .expect("header");
    headers.insert("mcp-method", "tools/call").expect("header");
    headers.insert("mcp-name", tool).expect("header");
    let bearer = token.map(|t| format!("Bearer {t}"));
    if let Some(b) = &bearer {
        headers.insert("authorization", b).expect("header");
    }
    let request = Request {
        method: &method,
        target: path,
        authorization: bearer.as_deref(),
        if_match: None,
        headers: &headers,
        body: body.as_bytes(),
    };
    let response = http.handle(&request);
    let Body::Json(bytes) = response.body else {
        panic!("expected a JSON body");
    };
    let text = String::from_utf8(bytes).expect("utf8");
    (response.status, Value::from_json_str(&text).expect("json"))
}

#[test]
fn http_serves_status_and_authenticated_mcp_only() {
    let dir = Dir::new("http");
    let (g, changes) = shared(&dir);
    let auth: Arc<dyn Authenticate> = Arc::new(Tokens);
    let jobs = Arc::new(Jobs::new(Box::new(MemoryJobs::default()), g.meter()));
    let server =
        Arc::new(server(Arc::clone(&g), Some(jobs), Arc::clone(&auth), &changes).expect("server"));
    let http = Http::new(server, HttpConfig::default(), auth);

    let (status, body) = http_request(&http, Method::Get, STATUS_PATH, None, "");
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["contract"].as_str(), Some("2.0"));
    assert_eq!(body["status"].as_str(), Some("ok"));

    let call = format!(
        r#"{{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{{"name":"events_snapshot","arguments":{{{COORD}}},{META}}}}}"#
    );
    let (status, body) = http_request(&http, Method::Post, "/mcp", None, &call);
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(body["error"]["code"].as_str(), Some("unauthenticated"));
    let (status, _) = http_request(&http, Method::Post, "/mcp", Some("forged"), &call);
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    let (status, body) = http_request(&http, Method::Post, "/mcp", Some("token-a"), &call);
    assert_eq!(status, StatusCode::OK, "{body:?}");
    let content = &body["result"]["structuredContent"];
    assert_eq!(
        content["uri"].as_str(),
        Some("continuum-events:///repo%3Amill/coord")
    );
    assert!(content["head"].is_null());

    let call = format!(
        r#"{{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{{"name":"job_get","arguments":{{"job":"job-9"}},{META}}}}}"#
    );
    let (status, body) = http_request_named(&http, "job_get", Some("token-a"), &call);
    assert_eq!(status, StatusCode::OK, "{body:?}");
    let content = &body["result"]["structuredContent"];
    assert_eq!(content["error"].as_str(), Some("not_found"));

    let (status, _) = http_request(&http, Method::Get, "/elsewhere", Some("token-a"), "");
    assert_eq!(status, StatusCode::NOT_FOUND);
}

const REV: &str = "1111111111111111111111111111111111111111";

fn submit_args(key: &str) -> String {
    format!(
        r#"{{"repository":"repo:mill","revision":"{REV}","task":"cargo-test","cpu_seconds":60,"memory_mib":512,"key":"{key}"}}"#
    )
}

#[test]
fn agents_submit_and_follow_jobs_within_their_grants() {
    let dir = Dir::new("jobs");
    let (g, changes) = shared(&dir);
    let port = MemoryJobs::default();
    let jobs = Arc::new(Jobs::new(Box::new(port.clone()), g.meter()));
    let connect =
        |auth: AuthContext| Agent::with_jobs(&g, Some(Arc::clone(&jobs)), fixed(auth), &changes);
    let mut submitter = connect(auth(
        "submitter",
        &[Permission::SubmitJobs, Permission::ReadJobs],
        &[MILL],
    ));
    let mut watcher = connect(auth("watcher", &[Permission::ReadJobs], &[MILL]));
    let mut outsider = connect(auth("outsider", &[Permission::ReadJobs], &[OTHER]));

    let (done, err) = submitter.call("jobs_submit", &submit_args("run-1"));
    assert!(!err, "{done:?}");
    assert_eq!(
        (done["job"].as_str(), done["replayed"].as_bool()),
        (Some("job-1"), Some(false))
    );
    // A lost reply retried under the same key is the same job.
    let (again, _) = submitter.call("jobs_submit", &submit_args("run-1"));
    assert_eq!(
        (again["job"].as_str(), again["replayed"].as_bool()),
        (Some("job-1"), Some(true))
    );
    // The same key for another command is refused.
    let (other, err) = submitter.call(
        "jobs_submit",
        &submit_args("run-1").replace("cargo-test", "cargo-clippy"),
    );
    assert!(err);
    assert_eq!(code(&other), Some("idempotency_conflict"));

    // A read-only agent follows the job but cannot submit.
    let (job, _) = watcher.call("job_get", r#"{"job":"job-1"}"#);
    assert_eq!(job["state"].as_str(), Some("queued"));
    assert_eq!(job["revision"].as_str(), Some(REV));
    assert_eq!(job["limits"]["memory_mib"].as_u64(), Some(512));
    let (refused, err) = watcher.call("jobs_submit", &submit_args("w-1"));
    assert!(err);
    assert_eq!(code(&refused), Some("forbidden"));
    assert_eq!(
        refused["message"].as_str(),
        Some("submit_jobs not granted on repo:mill")
    );

    port.finish("job-1", continuum_ports::Verdict::Passed);
    let (job, _) = watcher.call("job_get", r#"{"job":"job-1"}"#);
    assert_eq!(
        (job["state"].as_str(), job["verdict"].as_str()),
        (Some("finished"), Some("passed"))
    );
    assert_eq!(
        job["evidence"].as_str(),
        Some(format!("sha256:{}", "07".repeat(32)).as_str())
    );

    // Another repository's reader cannot tell the job exists.
    let (hidden, err) = outsider.call("job_get", r#"{"job":"job-1"}"#);
    assert!(err);
    assert_eq!(code(&hidden), Some("not_found"));
    let (unknown, _) = outsider.call("job_get", r#"{"job":"job-99"}"#);
    assert_eq!(hidden, unknown, "hidden and unknown answer alike");
}

#[test]
fn job_tools_refuse_bad_input_outages_and_absent_ports() {
    let dir = Dir::new("jobs-refusals");
    let (g, changes) = shared(&dir);
    let port = MemoryJobs::default();
    let jobs = Arc::new(Jobs::new(Box::new(port.clone()), g.meter()));
    let grants = auth(
        "submitter",
        &[Permission::SubmitJobs, Permission::ReadJobs],
        &[MILL],
    );
    let mut a = Agent::with_jobs(&g, Some(jobs), fixed(grants.clone()), &changes);
    for bad in [
        submit_args("k").replace(REV, "abc"),
        submit_args("k").replace(REV, &"G".repeat(40)),
        submit_args("k").replace(r#""cpu_seconds":60"#, r#""cpu_seconds":0"#),
        submit_args("k").replace(r#","memory_mib":512"#, ""),
        submit_args("k").replace(r#""key":"k""#, r#""key":"k","admin":true"#),
    ] {
        let (r, err) = a.call("jobs_submit", &bad);
        assert!(err, "{bad}");
        assert!(
            matches!(code(&r), Some("invalid_arguments" | "invalid")),
            "{bad}: {r:?}"
        );
    }
    port.down.store(true, std::sync::atomic::Ordering::Relaxed);
    let (r, _) = a.call("jobs_submit", &submit_args("k"));
    assert_eq!(
        (code(&r), r["applied"].as_str()),
        (Some("unavailable"), Some("unknown"))
    );

    // Without a job port the tools are not offered at all.
    let mut plain = Agent::connect(&g, fixed(grants), &changes);
    plain.next_id += 1;
    let id = plain.next_id;
    plain.send(&format!(
        r#"{{"jsonrpc":"2.0","id":{id},"method":"tools/call","params":{{"name":"job_get","arguments":{{"job":"job-1"}},{META}}}}}"#
    ));
    let reply = plain.wait(|m| m.get("id").and_then(Value::as_i64) == Some(id));
    assert!(reply.get("error").is_some(), "{reply:?}");
}

#[test]
fn jobs_and_events_share_one_budget_per_principal() {
    let dir = Dir::new("jobs-quota");
    let g = Arc::new(gateway(
        &dir,
        &Manual::default(),
        continuum_agent_mcp::Limits {
            reads: 1,
            writes: 1,
            window_ms: 60_000,
        },
    ));
    let changes = ChangeBroadcaster::new();
    let jobs = Arc::new(Jobs::new(Box::new(MemoryJobs::default()), g.meter()));
    let grants = auth(
        "busy",
        &[
            Permission::SubmitJobs,
            Permission::ReadJobs,
            Permission::ReadEvents,
            Permission::AppendEvents,
        ],
        &[MILL],
    );
    let mut a = Agent::with_jobs(&g, Some(jobs), fixed(grants), &changes);
    let (_, err) = a.call("jobs_submit", &submit_args("k"));
    assert!(!err);
    let (r, _) = a.call(
        "events_publish",
        &format!(r#"{{{COORD},"kind":"k","payload":"x","key":"e1","expect":0}}"#),
    );
    assert_eq!(code(&r), Some("quota_exceeded"));
    let (_, err) = a.call("job_get", r#"{"job":"job-1"}"#);
    assert!(!err);
    let (r, _) = a.call("events_read", &format!("{{{COORD}}}"));
    assert_eq!(code(&r), Some("quota_exceeded"));
}
