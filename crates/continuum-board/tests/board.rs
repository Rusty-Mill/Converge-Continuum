//! Round-trip card lifecycle through the MCP adapter against a fixture Mill
//! Board, with a coordinator job reporting back, plus stale-write, conflict,
//! claim and gate refusals. Two agents share one fixture board.

#[path = "support/fixture.rs"]
mod fixture;

use continuum_board::{
    Actor, Board, BoardError, CardId, ColumnId, CommentKind, Credentials, Ineligible, McpBoard,
    Rev, ToolCaller, card_of, eligible, job_spec, report,
};
use continuum_coordinator::{Clock, Coordinator, Millis, Name, Phase};
use continuum_journal::Journal;
use fixture::Fixture;
use rusty_mcp_client_native::json::Value;
use std::{
    fs,
    path::PathBuf,
    sync::atomic::{AtomicU32, Ordering},
};

const CARD: &str = "e21dbcdb-f13e-4764-97d8-93074f2b1b70";
const DEP: &str = "08f7cbca-36ed-49d6-bdc3-f598d35434c8";
const OPEN_DEP: &str = "0b98b6f2-0733-4138-9a4f-bc2ab14bcbf0";

fn id(s: &str) -> CardId {
    CardId::parse(s).expect("card id")
}

fn col(s: &str) -> ColumnId {
    ColumnId::parse(s).expect("column")
}

fn creds(agent: &str) -> Option<Credentials> {
    Some(Credentials {
        agent_id: agent.into(),
        agent_key: format!("{agent}-key"),
    })
}

type Mcp = rusty_mcp_client_native::Client<rusty_mcp_client_native::StdioTransport>;

fn actor(name: &str) -> Actor {
    Actor::parse(name).expect("actor")
}

fn agent(fixture: &Fixture, name: &str) -> McpBoard<Mcp> {
    McpBoard::connect(fixture::client(fixture), actor(name), creds(name)).expect("adapter")
}

fn board() -> Fixture {
    let f = Fixture::default();
    f.add(DEP, 914, "done", &[]);
    f.add(CARD, 915, "ready", &[DEP]);
    f
}

static NEXT: AtomicU32 = AtomicU32::new(0);

struct Dir(PathBuf);

impl Dir {
    fn new() -> Self {
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("continuum-board-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("temp dir");
        Self(dir)
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct FixedClock;

impl Clock for FixedClock {
    fn now(&self) -> Millis {
        Millis(1_000)
    }
}

#[test]
fn round_trip_card_lifecycle_with_a_coordinator_job() {
    let fixture = board();
    let mut a = agent(&fixture, "agent-a");
    let me = Actor::parse("agent-a").expect("actor");

    // Read and check eligibility from the board's own state.
    let card = a.card(&id(CARD)).expect("read");
    assert_eq!(
        (card.number, card.rev, card.column.as_str()),
        (Some(915), Rev(1), "ready")
    );
    let deps: Vec<_> = card.deps.iter().map(|d| a.card(d).expect("dep")).collect();
    eligible(a.workflow(), &card, &deps, &me).expect("eligible");

    // Claim, start (the move drops the claim, as on the live board), re-claim.
    let card = a.claim(&card.seen()).expect("claim");
    assert_eq!(card.claim.as_ref(), Some(&me));
    let card = a.move_to(&card.seen(), &col("building")).expect("start");
    assert_eq!(
        (card.column.as_str(), card.claim.as_ref()),
        ("building", None)
    );
    let card = a.claim(&card.seen()).expect("re-claim");

    // Converge runs the job; the job names the card by its board id.
    let dir = Dir::new();
    let (mut journal, _) = Journal::open(dir.0.join("j")).expect("journal");
    let mut coordinator = Coordinator::load(&journal, Box::new(FixedClock)).expect("load");
    let work = Name::new("validate:workspace-tests").expect("work");
    let spec = job_spec(&card.id, work, 2).expect("spec");
    assert_eq!(card_of(&spec), Some(card.id.clone()));
    let (job_id, _) = coordinator.submit(&mut journal, spec).expect("submit");
    let worker = Name::new("worker-1").expect("worker");
    let lease = coordinator
        .claim(&mut journal, job_id, worker, 60_000)
        .expect("lease");
    coordinator.start(&mut journal, &lease).expect("start");
    let (evidence, _) = journal.artifacts().put(b"tests passed").expect("artifact");
    coordinator
        .succeed(&mut journal, &lease, evidence)
        .expect("succeed");
    let job = coordinator.job(&job_id).expect("job");
    assert!(matches!(job.phase, Phase::Verified { .. }));

    // Report runtime state back as a comment, then hand off for review.
    let (kind, text) = report(job).expect("settled");
    let card = a.comment(&card.seen(), kind, &text).expect("comment");
    let card = a
        .move_to(&card.seen(), &col("v_and_ving"))
        .expect("hand off");

    let live = fixture.card(CARD);
    assert_eq!(live.rev, card.rev.0);
    assert_eq!(live.column, "v_and_ving");
    assert_eq!(live.claim, None);
    let (by, kind, text) = live.comments.last().expect("comment");
    assert_eq!((by.as_str(), kind.as_str()), ("agent-a", "note"));
    assert!(text.contains(&job_id.to_hex()) && text.contains(&evidence.to_hex()));
    // Board-owned fields were never written.
    assert_eq!(live.deps, vec![DEP.to_owned()]);
    assert_eq!(live.number, 915);
}

#[test]
fn a_write_decided_on_an_old_read_is_refused_and_writes_nothing() {
    let fixture = board();
    let mut a = agent(&fixture, "agent-a");
    let mut b = agent(&fixture, "agent-b");
    let old = a.card(&id(CARD)).expect("read");
    let newer = b
        .comment(&old.seen(), CommentKind::Note, "b was here")
        .expect("b comments");
    let stale = Err(BoardError::Stale {
        expected: old.rev,
        actual: newer.rev,
    });

    assert_eq!(a.claim(&old.seen()), stale);
    assert_eq!(a.comment(&old.seen(), CommentKind::Note, "late"), stale);
    assert_eq!(a.move_to(&old.seen(), &col("building")), stale);
    assert_eq!(a.release(&old.seen()), stale);

    let live = fixture.card(CARD);
    assert_eq!((live.rev, live.column.as_str()), (newer.rev.0, "ready"));
    assert_eq!((live.claim, live.comments.len()), (None, 1));
}

/// Forwards every call, but lets another writer act just before `card_move`:
/// the write lands between the adapter's read and its move.
struct Racing<C, F> {
    inner: C,
    before_move: Option<F>,
}

impl<C: ToolCaller, F: FnOnce()> ToolCaller for Racing<C, F> {
    fn call(&mut self, tool: &str, args: Value) -> Result<String, BoardError> {
        if tool == "card_move"
            && let Some(race) = self.before_move.take()
        {
            race();
        }
        self.inner.call(tool, args)
    }
}

#[test]
fn the_board_fences_a_move_that_loses_a_race() {
    let fixture = board();
    let mut b = agent(&fixture, "agent-b");
    let racing = Racing {
        inner: fixture::client(&fixture),
        before_move: Some(move || {
            let seen = b.card(&id(CARD)).expect("read").seen();
            b.claim(&seen).expect("b claims first");
        }),
    };
    let mut a = McpBoard::connect(racing, actor("agent-a"), creds("agent-a")).expect("adapter");
    let card = a.card(&id(CARD)).expect("read");
    assert_eq!(
        a.move_to(&card.seen(), &col("building")),
        Err(BoardError::Stale {
            expected: Rev(1),
            actual: Rev(2)
        })
    );
    let live = fixture.card(CARD);
    assert_eq!(live.column, "ready");
    assert_eq!(live.claim.as_deref(), Some("agent-b"));
}

#[test]
fn another_holders_claim_wins() {
    let fixture = board();
    let mut a = agent(&fixture, "agent-a");
    let mut b = agent(&fixture, "agent-b");
    let card = b.card(&id(CARD)).expect("read");
    let card = b.claim(&card.seen()).expect("b claims");
    let card = b.move_to(&card.seen(), &col("building")).expect("b starts");
    let card = b.claim(&card.seen()).expect("b holds it");

    let held = Err(BoardError::ClaimedBy("agent-b".into()));
    let calls = fixture.state().calls.len();
    // Refused locally, so even a credential with override capabilities
    // (Triage, Admin) never takes or moves another holder's card.
    assert_eq!(a.claim(&card.seen()), held);
    assert_eq!(a.move_to(&card.seen(), &col("v_and_ving")), held);
    assert_eq!(a.release(&card.seen()), held);
    let writes = ["card_claim", "card_move", "card_release"];
    assert!(
        !fixture.state().calls[calls..]
            .iter()
            .any(|c| writes.contains(&c.as_str()))
    );
    let me = Actor::parse("agent-a").expect("actor");
    assert_eq!(
        eligible(a.workflow(), &card, &[], &me),
        Err(Ineligible::ClaimedBy(
            Actor::parse("agent-b").expect("actor")
        ))
    );
    assert_eq!(fixture.card(CARD).rev, card.rev.0);
}

#[test]
fn a_human_gate_is_refused_without_a_call() {
    let fixture = board();
    fixture.add(OPEN_DEP, 917, "blocked", &[]);
    let mut a = agent(&fixture, "agent-a");
    let card = a.card(&id(OPEN_DEP)).expect("read");
    let calls = fixture.state().calls.len();
    assert_eq!(
        a.move_to(&card.seen(), &col("ready")),
        Err(BoardError::Gate {
            from: col("blocked"),
            to: col("ready")
        })
    );
    // Only the workflow refresh and the freshness read went out; no card_move.
    let state = fixture.state();
    assert_eq!(&state.calls[calls..], ["board_columns", "card_get"]);
    assert_eq!(state.cards[OPEN_DEP].column, "blocked");
}

#[test]
fn an_unlisted_move_that_jumps_a_gate_is_refused_without_a_call() {
    let fixture = board();
    let mut a = agent(&fixture, "agent-a");
    let card = a.card(&id(CARD)).expect("read");
    let card = a.claim(&card.seen()).expect("claim");
    let calls = fixture.state().calls.len();
    // ready -> done skips the v_and_ving -> done sign-off gate.
    assert_eq!(
        a.move_to(&card.seen(), &col("done")),
        Err(BoardError::Gate {
            from: col("ready"),
            to: col("done")
        })
    );
    assert!(!fixture.state().calls[calls..].contains(&"card_move".to_owned()));
    assert_eq!(fixture.card(CARD).column, "ready");
}

#[test]
fn releasing_an_unclaimed_card_writes_nothing() {
    let fixture = board();
    let mut a = agent(&fixture, "agent-a");
    let card = a.card(&id(CARD)).expect("read");
    assert_eq!(a.release(&card.seen()), Ok(card));
    assert_eq!(fixture.card(CARD).rev, 1);
}

#[test]
fn a_protocol_refusal_is_known_to_have_written_nothing() {
    let fixture = board();
    let mut client = fixture::client(&fixture);
    let refused = ToolCaller::call(&mut client, "card_claim", Value::object()).expect_err("no id");
    assert!(matches!(refused, BoardError::Refused(_)));
    assert!(refused.nothing_written());
}

#[test]
fn open_dependencies_and_unknown_cards() {
    let fixture = Fixture::default();
    fixture.add(OPEN_DEP, 917, "building", &[]);
    fixture.add(CARD, 915, "ready", &[OPEN_DEP]);
    let mut a = agent(&fixture, "agent-a");
    let card = a.card(&id(CARD)).expect("read");
    let dep = a.card(&id(OPEN_DEP)).expect("dep");
    let me = Actor::parse("agent-a").expect("actor");
    assert_eq!(
        eligible(a.workflow(), &card, &[dep], &me),
        Err(Ineligible::DependencyOpen(id(OPEN_DEP)))
    );
    assert_eq!(a.card(&id(DEP)), Err(BoardError::NotFound));
    assert!(matches!(
        a.move_to(&card.seen(), &col("nowhere")),
        Err(BoardError::Invalid(_))
    ));
    let long = "x".repeat(continuum_board::MAX_COMMENT + 1);
    for (kind, text) in [
        (CommentKind::Note, long.as_str()),
        (CommentKind::Note, "  \n "),
        (CommentKind::Handoff, "a\nb\nc\nd"),
    ] {
        assert!(matches!(
            a.comment(&card.seen(), kind, text),
            Err(BoardError::Invalid(_))
        ));
    }
}

#[test]
fn a_failed_job_reports_a_blocker() {
    let dir = Dir::new();
    let (mut journal, _) = Journal::open(dir.0.join("j")).expect("journal");
    let mut coordinator = Coordinator::load(&journal, Box::new(FixedClock)).expect("load");
    let work = Name::new("validate:clippy").expect("work");
    let spec = job_spec(&id(CARD), work, 1).expect("spec");
    let (job_id, _) = coordinator.submit(&mut journal, spec).expect("submit");
    assert_eq!(report(coordinator.job(&job_id).expect("job")), None);
    let lease = coordinator
        .claim(&mut journal, job_id, Name::new("w").expect("w"), 1_000)
        .expect("lease");
    coordinator.start(&mut journal, &lease).expect("start");
    coordinator
        .fail(&mut journal, &lease, Name::new("clippy").expect("reason"))
        .expect("fail");
    let job = coordinator.job(&job_id).expect("job");
    assert_eq!(job.phase, Phase::Failed);
    let (kind, text) = report(job).expect("settled");
    assert_eq!(kind, CommentKind::Blocker);
    assert!(text.contains("failed after 1 attempts"));
}
