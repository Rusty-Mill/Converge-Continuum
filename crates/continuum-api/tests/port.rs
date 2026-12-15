//! The Change API against the shared Change port compatibility suite.

use continuum_api::{ChangeApi, LocalCommandLog, port_key};
use continuum_kernel::*;
use continuum_ports::{
    AuthContext, ChangePort, IdempotencyKey, Permission, PortError, Principal, RepositoryId,
    Subject, compat,
};
use continuum_store::LocalChangeStore;
use std::{
    fs,
    path::PathBuf,
    time::{SystemTime, UNIX_EPOCH},
};

/// A unique scratch directory removed on drop.
struct Scratch(PathBuf);
impl Scratch {
    fn new(name: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        let dir =
            std::env::temp_dir().join(format!("cc-port-{name}-{}-{nanos}", std::process::id()));
        fs::create_dir_all(&dir).expect("scratch dir");
        Self(dir)
    }
    fn open(&self) -> ChangeApi<LocalChangeStore, LocalCommandLog> {
        ChangeApi::new(
            LocalChangeStore::open(self.0.join("store")).expect("store"),
            LocalCommandLog::open(self.0.join("log")).expect("log"),
        )
    }
}
impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn repo() -> RepositoryId {
    RepositoryId::new("repo:port").expect("repository")
}

fn draft() -> WorkingChange {
    WorkingChange {
        base: GitBase {
            repository: repo().as_str().into(),
            revision: GitObjectId::Sha1([0x11; 20]),
            tree: GitObjectId::Sha1([0x22; 20]),
        },
        modifications: vec![Modification {
            path: GitPath::new(*b"README.md").expect("path"),
            before: None,
            after: Some(FileState {
                mode: FileMode::Regular,
                object: GitObjectId::Sha1([9; 20]),
            }),
        }],
        parents: vec![],
        dependencies: vec![],
        provenance: Provenance {
            actor: "agent:test".into(),
            work_items: vec![],
        },
        annotations: Annotations::default(),
    }
}

fn writer(name: &str) -> AuthContext {
    AuthContext::new(
        Principal::new(name).expect("principal"),
        [(Permission::PublishChanges, repo())],
    )
}

#[test]
fn change_api_passes_the_change_port_suite() {
    let scratch = Scratch::new("compat");
    compat::change_port(&scratch.open(), &repo()).expect("compatible");
}

#[test]
fn port_replays_survive_a_restart_and_reconcile_by_key() {
    let scratch = Scratch::new("restart");
    let (auth, key) = (writer("agent:a"), IdempotencyKey::new("k1").expect("key"));
    let first = ChangePort::publish(&scratch.open(), &auth, &key, &draft()).expect("publish");
    let reopened = scratch.open();
    let replay = ChangePort::publish(&reopened, &auth, &key, &draft()).expect("replay");
    assert!(replay.replayed && replay.change == first.change);
    let bound = reopened
        .lookup(&port_key(&auth, &key).expect("port key"))
        .expect("lookup");
    assert_eq!(bound, Some(first.change));
}

#[test]
fn port_keys_differ_per_principal_and_are_valid_log_keys() {
    let key = IdempotencyKey::new("same").expect("key");
    let a = port_key(&writer("agent:a"), &key).expect("a");
    let b = port_key(&writer("agent:b"), &key).expect("b");
    assert_ne!(a, b);
    assert_eq!(a.as_str().len(), 67);
}

#[test]
fn unreadable_changes_are_not_found_for_every_caller() {
    let scratch = Scratch::new("corrupt");
    let api = scratch.open();
    let auth = AuthContext::new(
        Principal::new("agent:a").expect("principal"),
        [
            (Permission::PublishChanges, repo()),
            (Permission::ReadChanges, repo()),
        ],
    );
    let id = ChangePort::publish(
        &api,
        &auth,
        &IdempotencyKey::new("k").expect("key"),
        &draft(),
    )
    .expect("publish")
    .change;
    let store = LocalChangeStore::open(scratch.0.join("store")).expect("store");
    fs::write(store.object_path(&id), b"garbage").expect("corrupt");
    let nobody = AuthContext::new(Principal::new("nobody").expect("principal"), []);
    for caller in [&nobody, &auth] {
        let got = ChangePort::change(&api, caller, &id);
        assert_eq!(got, Err(PortError::NotFound(Subject::Change(id.clone()))));
    }
}
