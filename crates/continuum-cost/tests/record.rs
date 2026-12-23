//! Recording reports over the real Change API and a real journal.

use continuum_api::{ChangeApi, LocalCommandLog};
use continuum_cost::{
    KIND, MAX_QUANTITY, Model, Purpose, Recorded, Recorder, Report, Spend, decode,
};
use continuum_journal::{
    Command, CommandKey, Cursor, EventKind, ExpectedVersion, Journal, NewEvent, StreamId,
};
use continuum_kernel::*;
use continuum_ports::{
    AuthContext, ChangePort, IdempotencyKey, Permission, PortError, Principal, RepositoryId,
    Subject,
};
use continuum_store::LocalChangeStore;
use std::{
    fs,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU32, Ordering},
};

type Api = ChangeApi<LocalChangeStore, LocalCommandLog>;

static NEXT: AtomicU32 = AtomicU32::new(0);

struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Self {
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("cc-cost-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("scratch dir");
        Self(dir)
    }
    fn api(&self) -> Api {
        ChangeApi::new(
            LocalChangeStore::open(self.0.join("store")).expect("store"),
            LocalCommandLog::open(self.0.join("log")).expect("log"),
        )
    }
    fn journal(&self) -> Journal {
        Journal::open(self.0.join("journal")).expect("journal").0
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn repo() -> RepositoryId {
    RepositoryId::new("repo:cost").expect("repository")
}

fn auth(name: &str, permissions: &[Permission]) -> AuthContext {
    AuthContext::new(
        Principal::new(name).expect("principal"),
        permissions.iter().map(|&p| (p, repo())),
    )
}

fn reporter(name: &str) -> AuthContext {
    auth(name, &[Permission::ReadChanges, Permission::AppendEvents])
}

fn key(k: &str) -> IdempotencyKey {
    IdempotencyKey::new(k).expect("key")
}

fn model(name: &str) -> Model {
    Model::new(name).expect("model")
}

fn recorder() -> Recorder {
    Recorder::new([model("model-a"), model("model-b")])
}

fn draft(seed: u8) -> WorkingChange {
    WorkingChange {
        base: GitBase {
            repository: repo().as_str().into(),
            revision: GitObjectId::Sha1([0x11; 20]),
            tree: GitObjectId::Sha1([0x22; 20]),
        },
        modifications: vec![Modification {
            path: GitPath::new(format!("src/f{seed}.rs").into_bytes()).expect("path"),
            before: None,
            after: Some(FileState {
                mode: FileMode::Regular,
                object: GitObjectId::Sha1([seed; 20]),
            }),
        }],
        parents: vec![],
        dependencies: vec![],
        provenance: Provenance {
            actor: "agent:test".into(),
            work_items: vec!["mill:1929".into()],
        },
        annotations: Annotations::default(),
    }
}

fn publish(api: &Api, seed: u8) -> ChangeId {
    let auth = auth("agent:publisher", &[Permission::PublishChanges]);
    ChangePort::publish(api, &auth, &key(&format!("pub-{seed}")), &draft(seed))
        .expect("publish")
        .change
}

fn report(change: &ChangeId) -> Report {
    Report {
        change: change.clone(),
        purpose: Purpose::Produce,
        model: Some(model("model-a")),
        spend: Spend {
            input_tokens: Some(1_000),
            output_tokens: Some(200),
            cost_micro_usd: Some(4_500),
            ..Spend::default()
        },
    }
}

fn events(journal: &Journal) -> Vec<Recorded> {
    let mut out = Vec::new();
    journal
        .replay(Cursor::START, |e| {
            out.push(decode(e).expect("a cost event").expect("decodes"));
            Ok::<(), ()>(())
        })
        .expect("replay");
    out
}

/// Whether any file under `dir` contains `needle`.
fn on_disk(dir: &Path, needle: &str) -> bool {
    fs::read_dir(dir).expect("read dir").any(|entry| {
        let path = entry.expect("entry").path();
        if path.is_dir() {
            return on_disk(&path, needle);
        }
        // The lock file is held by this process and has no content to read.
        let bytes = match path.file_name().is_some_and(|n| n == "LOCK") {
            true => Vec::new(),
            false => fs::read(&path).expect("read file"),
        };
        bytes.windows(needle.len()).any(|w| w == needle.as_bytes())
    })
}

#[test]
fn a_report_is_bound_to_its_change_and_reporter_and_survives_reopen() {
    let scratch = Scratch::new();
    let (api, mut journal) = (scratch.api(), scratch.journal());
    let change = publish(&api, 1);
    let first = report(&change);
    let receipt = recorder()
        .record(&mut journal, &api, &reporter("agent:a"), &key("r1"), &first)
        .expect("record");
    assert_eq!((receipt.seq, receipt.replayed), (1, false));
    drop(journal);

    let got = events(&scratch.journal());
    assert_eq!(got.len(), 1);
    assert_eq!(got[0].report, first);
    assert_eq!(got[0].reporter.as_str(), "agent:a");
    assert_eq!(got[0].report.spend.cache_read_tokens, None, "not zero");
}

#[test]
fn a_retry_adds_nothing_and_a_reused_key_is_refused() {
    let scratch = Scratch::new();
    let (api, mut journal) = (scratch.api(), scratch.journal());
    let change = publish(&api, 1);
    let mut send = |who: &str, r: &Report| {
        recorder().record(&mut journal, &api, &reporter(who), &key("r1"), r)
    };
    let first = report(&change);
    let sent = send("agent:a", &first).expect("record");
    let again = send("agent:a", &first).expect("retry");
    assert_eq!((again.seq, again.replayed), (sent.seq, true));

    let mut other = first.clone();
    other.purpose = Purpose::Rework;
    assert_eq!(
        send("agent:a", &other),
        Err(PortError::IdempotencyConflict(key("r1")))
    );
    // Keys are scoped per principal.
    assert!(!send("agent:b", &other).expect("other agent").replayed);
    assert_eq!(events(&journal).len(), 2);
}

#[test]
fn refused_reports_write_nothing() {
    let scratch = Scratch::new();
    let (api, mut journal) = (scratch.api(), scratch.journal());
    let change = publish(&api, 1);
    let unpublished = draft(9).publish().expect("draft").id().clone();
    let mut send =
        |auth: &AuthContext, r: &Report| recorder().record(&mut journal, &api, auth, &key("r"), r);

    assert_eq!(
        send(&reporter("agent:a"), &report(&unpublished)),
        Err(PortError::NotFound(Subject::Change(unpublished)))
    );
    // A change the caller may not read looks absent.
    assert_eq!(
        send(
            &auth("agent:a", &[Permission::AppendEvents]),
            &report(&change)
        ),
        Err(PortError::NotFound(Subject::Change(change.clone())))
    );
    assert_eq!(
        send(
            &auth("agent:a", &[Permission::ReadChanges]),
            &report(&change)
        ),
        Err(PortError::Forbidden {
            permission: Permission::AppendEvents,
            repository: repo(),
        })
    );
    let mut huge = report(&change);
    huge.spend.cost_micro_usd = Some(MAX_QUANTITY + 1);
    assert!(matches!(
        send(&reporter("agent:a"), &huge),
        Err(PortError::Invalid(_))
    ));
    assert_eq!(journal.head().seq, 0);
}

/// The only texts an agent supplies are the model name and the key. A prompt
/// does not fit a model name, a token-like one is not on the host's list, and
/// the key is stored as a hash. Neither refusal repeats the text.
#[test]
fn no_prompt_text_or_secret_reaches_the_journal() {
    const PROMPT: &str = "Refactor the billing module";
    const SECRET: &str = "sk-hunter2-secret";
    let scratch = Scratch::new();
    let (api, mut journal) = (scratch.api(), scratch.journal());
    let change = publish(&api, 1);

    let refused = Model::new(PROMPT).expect_err("a prompt is not a model name");
    assert!(!refused.to_string().contains("billing"));

    let mut leaking = report(&change);
    leaking.model = Some(model(SECRET));
    let who = reporter("agent:a");
    let refused = recorder()
        .record(&mut journal, &api, &who, &key("r1"), &leaking)
        .expect_err("unlisted model");
    assert!(!refused.to_string().contains(SECRET));
    assert_eq!(journal.head().seq, 0);

    recorder()
        .record(&mut journal, &api, &who, &key(SECRET), &report(&change))
        .expect("record");
    let root = scratch.0.join("journal");
    assert!(
        on_disk(&root, "model-a"),
        "the search does find stored text"
    );
    assert!(!on_disk(&root, SECRET));
}

#[test]
fn a_cost_event_on_another_stream_or_schema_is_refused() {
    let scratch = Scratch::new();
    let (api, mut journal) = (scratch.api(), scratch.journal());
    let change = publish(&api, 1);
    recorder()
        .record(
            &mut journal,
            &api,
            &reporter("agent:a"),
            &key("r1"),
            &report(&change),
        )
        .expect("record");
    let mut good = None;
    journal
        .replay(Cursor::START, |e| {
            good = Some(e.clone());
            Ok::<(), ()>(())
        })
        .expect("replay");
    let good = good.expect("event");
    for (n, (stream, schema)) in [("agent-cost/other", 1), (good.stream.as_str(), 2)]
        .into_iter()
        .enumerate()
    {
        let command = Command {
            key: CommandKey::new(format!("forged-{n}")).expect("key"),
            stream: StreamId::new(stream).expect("stream"),
            expected: ExpectedVersion::Any,
            events: vec![NewEvent {
                kind: EventKind::new(KIND).expect("kind"),
                schema,
                artifacts: Vec::new(),
                payload: good.payload.clone(),
            }],
        };
        journal.append(command).expect("append");
    }
    let mut seen = Vec::new();
    journal
        .replay(Cursor::START, |e| {
            seen.push(decode(e).expect("cost kind").map(|_| ()));
            Ok::<(), ()>(())
        })
        .expect("replay");
    assert_eq!(
        seen,
        [
            Ok(()),
            Err("on another change's stream"),
            Err("unknown schema")
        ]
    );
}
