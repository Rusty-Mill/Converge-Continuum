//! An agent submits a job over MCP; a local worker runs it at the submitted
//! revision and the agent reads its verdict and evidence back (Mill Board
//! #1931). Everything is real except the agent: the MCP server, the pool, its
//! journal, the Git revision and the process that checks it.
#[path = "../../continuum-validation/tests/common/mod.rs"]
mod common;

use common::support::{KEY, put};
use common::{Fixture, requirements, sh};
use continuum_agent_mcp::{CachePolicy, Fixed, Gateway, Limits as Quota, server};
use continuum_coordinator::{Coordinator, Name, SystemClock};
use continuum_journal::{ArtifactId, Journal, JournalEventPort};
use continuum_ports::{AuthContext, Limits, Permission, Principal, RepositoryId, TaskName};
use continuum_validation::EvidenceStore;
use continuum_worker::{
    Admission, Capabilities, Catalog, Config, Definition, LocalWorker, Policy, Pool, PoolPort,
    Resources, WorkerReport, Workstream,
};
use rusty_mcp_server::json::Value;
use rusty_mcp_server::{ChangeBroadcaster, Server, StdioConfig, serve_lines};
use std::io::{self, BufReader, Write};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const BUDGET: Resources = Resources {
    cpu_millis: 4_000,
    memory_mib: 4_096,
    disk_mib: 4_096,
    slots: 1,
};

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

/// Call `tool` over the stdio transport: structured content and whether it is an error.
fn call(server: &Arc<Server>, tool: &str, arguments: &str) -> (Value, bool) {
    let line = format!(
        r#"{{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{{"name":"{tool}","arguments":{arguments},"_meta":{{"io.modelcontextprotocol/protocolVersion":"2026-07-28","io.modelcontextprotocol/clientCapabilities":{{}}}}}}}}"#
    ) + "\n";
    let out = Out::default();
    serve_lines(
        Arc::clone(server),
        BufReader::new(io::Cursor::new(line.into_bytes())),
        out.clone(),
        StdioConfig::default(),
    )
    .expect("serve");
    let bytes = out.0.lock().expect("lock").clone();
    let text = String::from_utf8(bytes).expect("utf8");
    let reply = text
        .lines()
        .map(|l| Value::from_json_str(l).expect("json"))
        .find(|m| m.get("id").and_then(Value::as_i64) == Some(1))
        .unwrap_or_else(|| panic!("no reply: {text}"));
    let result = &reply["result"];
    (
        result["structuredContent"].clone(),
        result.get("isError").and_then(Value::as_bool) == Some(true),
    )
}

fn repository() -> RepositoryId {
    RepositoryId::new(KEY).expect("repository")
}

/// The host's side: one worker, and one task agents may name.
fn pool_port(repo: &Path, root: &Path) -> PoolPort {
    let journal = Journal::open(root.join("jobs")).expect("journal").0;
    let coordinator = Coordinator::load(&journal, Box::new(SystemClock)).expect("load");
    let worker = LocalWorker::new(
        Name::new("local/0").expect("name"),
        repo,
        Capabilities {
            max_checks: 4,
            max_process: Duration::from_secs(60),
            max_log_bytes: 1 << 20,
        },
    );
    let config = Config {
        max_attempts: 1,
        allowance: Duration::from_secs(60),
        policy: Policy {
            validation: BUDGET,
            development: BUDGET,
            aging_step_ms: 60_000,
            starvation_ms: u64::MAX,
            workstream_slots: 1,
            max_waiting: 8,
        },
    };
    let pool = Pool::new(
        &journal,
        coordinator,
        vec![Arc::new(worker)],
        &root.join("pool"),
        config,
    )
    .expect("pool");
    let mut catalog = Catalog::new(repository(), repo);
    let definition = Definition {
        requirements: requirements(vec![sh("greets", "grep -q hello a.txt")]),
        lock: "Cargo.lock".into(),
        admission: Admission::slot(Workstream::new("agents").expect("workstream")),
        needs: Limits::new(10, 64).expect("limits"),
    };
    catalog
        .register(TaskName::new("greets").expect("task"), definition)
        .expect("register");
    PoolPort::open(journal, pool, catalog).expect("open")
}

fn mcp(port: &PoolPort, root: &Path) -> Arc<Server> {
    let events = Journal::open(root.join("events")).expect("journal").0;
    let quota = Quota {
        reads: 100_000,
        writes: 100,
        window_ms: 60_000,
    };
    let cache = CachePolicy {
        events: 8,
        streams: 1,
        max_age_ms: 1_000,
    };
    let gateway = Gateway::new(
        JournalEventPort::new(events),
        Box::new(SystemClock),
        quota,
        cache,
    );
    let agent = AuthContext::new(
        Principal::new("agent:a").expect("principal"),
        [Permission::SubmitJobs, Permission::ReadJobs].map(|p| (p, repository())),
    );
    let changes = ChangeBroadcaster::new();
    let jobs = Box::new(port.clone());
    Arc::new(
        server(
            Arc::new(gateway),
            Some(jobs),
            Arc::new(Fixed(agent)),
            &changes,
        )
        .expect("server"),
    )
}

#[test]
fn an_agents_job_runs_on_a_local_worker_and_returns_its_evidence() {
    let fx = Fixture::new();
    let good = fx
        .repo
        .commit(Some(&fx.main), &[put("100644", "a.txt", b"hello\n")]);
    let bad = fx
        .repo
        .commit(Some(&fx.main), &[put("100644", "a.txt", b"bye\n")]);
    let port = pool_port(&fx.repo.dir(), &fx.repo.root);
    let server = mcp(&port, &fx.repo.root);
    let arguments = |revision: &str, task: &str, key: &str| {
        format!(
            r#"{{"repository":"{KEY}","revision":"{revision}","task":"{task}","cpu_seconds":60,"memory_mib":512,"key":"{key}"}}"#
        )
    };
    let head = || port.with_pool(|_, j| j.head().seq).expect("head");

    // A name the host did not register is refused and leaves no trace.
    let (refused, error) = call(&server, "jobs_submit", &arguments(&good, "rm -rf /", "k0"));
    assert!(error, "{refused:?}");
    assert_eq!(refused["error"].as_str(), Some("invalid"));
    assert_eq!(head(), 0, "nothing written");

    // The host's loop is the only thing that moves jobs.
    let stop = AtomicBool::new(false);
    std::thread::scope(|scope| {
        scope.spawn(|| {
            while !stop.load(Ordering::SeqCst) {
                port.step().expect("step");
                std::thread::sleep(Duration::from_millis(5));
            }
        });
        let finished = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            for (revision, key, verdict) in [(&good, "k1", "passed"), (&bad, "k2", "failed")] {
                let (job, error) =
                    call(&server, "jobs_submit", &arguments(revision, "greets", key));
                assert!(!error, "{job:?}");
                let id = job["job"].as_str().expect("job id").to_owned();
                let done = wait(&server, &id);
                assert_eq!(done["revision"].as_str(), Some(revision.as_str()));
                assert_eq!(done["verdict"].as_str(), Some(verdict));
                if verdict == "passed" {
                    passing_evidence(&port, done["evidence"].as_str().expect("evidence"));
                }
            }
        }));
        stop.store(true, Ordering::SeqCst);
        if let Err(panic) = finished {
            std::panic::resume_unwind(panic);
        }
    });
}

/// Poll `job_get` until the job is finished.
fn wait(server: &Arc<Server>, id: &str) -> Value {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let (job, error) = call(server, "job_get", &format!(r#"{{"job":"{id}"}}"#));
        assert!(!error, "{job:?}");
        if job["state"].as_str() == Some("finished") {
            return job;
        }
        assert!(Instant::now() < deadline, "not finished: {job:?}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// The evidence an agent was given names the worker's report, which names the
/// recorded passing run.
fn passing_evidence(port: &PoolPort, evidence: &str) {
    let hex = evidence.strip_prefix("sha256:").expect("digest");
    let id = ArtifactId::from_hex(hex).expect("artifact id");
    port.with_pool(|_, journal| {
        let bytes = journal.artifacts().get(&id).expect("read").expect("stored");
        let report = WorkerReport::decode(&bytes).expect("report");
        assert_eq!(report.worker.as_str(), "local/0");
        let store = EvidenceStore::load(journal).expect("store");
        let runs = store.runs();
        let run = runs.iter().find(|r| *r.key.digest() == report.key);
        assert_eq!(run.expect("recorded run").results().count(), 1);
    })
    .expect("pool");
}
