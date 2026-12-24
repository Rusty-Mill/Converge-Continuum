//! `land` and `dry-run` from the plan's file to the merge request, with the
//! engine and Git for real and a stand-in for GitHub.

use crate::land_tests::{Fixture, Forge, PULL, Reply, git, toolchain};
use crate::{Block, LandError, Runner, SignError, Tools};
use continuum_kernel::GitObjectId;
use continuum_merge::Hold;
use continuum_shadow::sandbox::Isolation;
use serde_json::json;

impl Fixture {
    fn runner(&self, forge: &Forge) -> Runner<Forge> {
        let work = self.root.join("command");
        std::fs::create_dir_all(&work).expect("work");
        Runner {
            fetch: forge.clone(),
            host: self.root.join("host").to_str().expect("utf-8").to_owned(),
            isolation: Isolation::Trusted,
            work,
        }
    }

    /// `land` as the program runs it, for the plan file as it is now.
    fn land(&self, forge: &Forge) -> Result<GitObjectId, LandError> {
        let head = GitObjectId::from_hex(1, &self.head).expect("oid");
        let plan = self.root.join("plan.json");
        self.runner(forge).land(&self.site(), &plan, PULL, &head)
    }

    /// How many times a head was validated.
    fn validations(&self) -> usize {
        let records = std::fs::read_to_string(self.root.join("command/records.jsonl"));
        records.map_or(0, |r| r.lines().count())
    }

    fn journals(&self) -> usize {
        std::fs::read_dir(self.root.join("books"))
            .expect("books")
            .count()
    }
}

#[test]
fn the_command_lands_the_exact_head_on_the_exact_base_once() {
    let f = Fixture::new();
    let forge = f.forge(Reply::Merged);
    f.signed();
    let merged = f.land(&forge).expect("lands");
    assert_eq!(continuum_git::hex(&merged), forge.tip());
    let parents = git(&f.dir(), &["rev-list", "--parents", "-n1", "pilot"]);
    assert_eq!(parents, format!("{} {} {}", forge.tip(), f.base, f.head));

    let again = f.land(&forge);
    assert!(matches!(again, Err(LandError::Blocked(_))), "{again:?}");
    assert_eq!((forge.0.sent.get(), f.validations()), (1, 1));
}

#[test]
fn without_a_signature_or_activation_nothing_even_starts() {
    let f = Fixture::new();
    let forge = f.forge(Reply::Merged);
    f.signed();
    let (plan, active) = (f.root.join("plan.json"), f.root.join("active"));
    let refused = || match f.land(&forge) {
        Err(LandError::Failed(e)) => *e.downcast::<SignError>().expect("not signed"),
        other => panic!("{other:?}"),
    };

    let on = std::fs::read_to_string(&active).expect("active");
    std::fs::remove_file(&active).expect("off");
    assert!(matches!(refused(), SignError::Inactive(..)));
    // Switched on for another plan.
    std::fs::write(&active, "0".repeat(64)).expect("other");
    assert!(matches!(refused(), SignError::Inactive(..)));
    std::fs::write(&active, on).expect("on");

    let text = std::fs::read_to_string(&plan).expect("plan");
    std::fs::write(&plan, format!("{text} ")).expect("edit");
    assert!(matches!(refused(), SignError::Unsigned(..)));
    std::fs::write(&plan, text).expect("undo");

    // Signed, but not by anybody this machine trusts.
    let list = f.root.join("allowed_signers");
    std::fs::write(&list, "").expect("nobody");
    assert!(matches!(refused(), SignError::Unsigned(..)));

    let seen = (forge.0.sent.get(), f.validations(), f.journals());
    assert_eq!(seen, (0, 0, 0));
}

#[test]
fn a_head_or_branch_that_moved_is_never_merged() {
    let f = Fixture::new();
    let forge = f.forge(Reply::Merged);
    f.signed();
    let tree = format!("{}^{{tree}}", f.head);
    let pushed = git(&f.dir(), &["commit-tree", &tree, "-p", &f.base, "-m", "n"]);
    git(&f.dir(), &["update-ref", "refs/pull/7/head", &pushed]);
    let Err(LandError::Blocked(blocks)) = f.land(&forge) else {
        panic!("not held")
    };
    let stale = |b: &Block| matches!(b, Block::Held(Hold::StaleHead(_)));
    assert!(blocks.iter().any(stale), "{blocks:?}");
    assert_eq!((forge.0.sent.get(), f.validations()), (0, 0));

    // Somebody else lands, one read of the branch later in each try, until every
    // read before the request has had its turn.
    let mut late = 0;
    for reads in 0.. {
        let f = Fixture::new();
        let forge = f.forge(Reply::Merged);
        f.signed();
        forge.0.moves_after.set(Some(reads));
        let result = f.land(&forge);
        if forge.0.sent.get() > 0 {
            break;
        }
        assert!(result.is_err(), "after {reads} reads");
        late += f.validations();
    }
    assert!(late > 0, "some moved after the head was validated");
}

#[test]
fn a_head_that_fails_validation_is_never_merged() {
    let mut f = Fixture::new();
    let forge = f.forge(Reply::Merged);
    f.signed();
    std::fs::write(f.dir().join("app/src/lib.rs"), "fn broken( {\n").expect("write");
    git(&f.dir(), &["reset", "--quiet", "--soft", &f.base]);
    git(&f.dir(), &["commit", "--quiet", "-am", "broken"]);
    f.head = git(&f.dir(), &["rev-parse", "HEAD"]);
    git(&f.dir(), &["update-ref", "refs/pull/7/head", &f.head]);

    let failed = f.land(&forge);
    assert!(
        matches!(failed, Err(LandError::NotValidated(PULL))),
        "{failed:?}"
    );
    assert_eq!((forge.0.sent.get(), f.validations()), (0, 1));
}

#[test]
fn an_unfinished_merge_is_read_first_and_never_sent_again() {
    let f = Fixture::new();
    let forge = f.forge(Reply::Delayed);
    f.signed();
    for _ in 0..2 {
        let unknown = f.land(&forge);
        assert!(
            matches!(unknown, Err(LandError::Unsettled(PULL))),
            "{unknown:?}"
        );
        assert_eq!((forge.0.sent.get(), f.validations()), (1, 1));
    }
}

#[test]
fn a_refusal_from_github_is_reported_as_one() {
    let f = Fixture::new();
    let forge = f.forge(Reply::Refused);
    f.signed();
    let refused = f.land(&forge);
    assert!(
        matches!(refused, Err(LandError::Refused(PULL))),
        "{refused:?}"
    );
    assert_eq!(forge.tip(), f.base);
}

#[test]
fn a_dry_run_writes_nothing_and_needs_no_signature() {
    let f = Fixture::new();
    let forge = f.forge(Reply::Merged);
    let plan = f.signed_with("pulls", json!([7])).plan().clone();
    std::fs::remove_file(f.root.join("active")).expect("off");
    let head = GitObjectId::from_hex(1, &f.head).expect("oid");
    let tools = Tools {
        toolchain: toolchain(),
        seed: None,
    };
    f.runner(&forge)
        .dry_run(&plan, PULL, &head, &tools)
        .expect("passes");
    assert_eq!((forge.0.sent.get(), f.journals()), (0, 0));
    assert_eq!((forge.tip(), f.validations()), (f.base.clone(), 1));
}

/// Where a head is validated and with what decides what counts as validated.
#[cfg(target_os = "linux")]
#[test]
fn places_that_others_can_write_are_not_used_to_validate() {
    use crate::site::{ours, tree};
    use std::os::unix::fs::{PermissionsExt, symlink};
    ours(std::path::Path::new("/usr/bin")).expect("root's");
    let f = Fixture::new();
    let tools = f.root.join("tools");
    let shared = tools.join("lib/shared");
    std::fs::create_dir_all(&shared).expect("dir");
    let mode = |path: &std::path::Path, mode| {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).expect("mode");
    };
    // As `protected`, but without the owner: these tests do not run as root.
    let private = |path: &std::path::Path| {
        let found = std::fs::symlink_metadata(path).expect("metadata");
        let safe = !found.is_symlink() && found.permissions().mode() & 0o022 == 0;
        safe.then_some(())
            .ok_or_else(|| SignError::Unprotected(path.into()))
    };
    for dir in [&tools, &tools.join("lib"), &shared] {
        mode(dir, 0o755);
    }
    tree(&tools, &private).expect("all private");
    mode(&shared, 0o777);
    let refused = |r| matches!(r, Err(SignError::Unprotected(p)) if p == shared);
    assert!(refused(tree(&tools, &private)), "deep inside too");
    assert!(refused(ours(&shared)));
    assert!(Runner::live(&shared).is_err());
    // A link could lead to files that nobody looked at.
    mode(&shared, 0o755);
    symlink("/usr/bin", shared.join("bin")).expect("link");
    assert!(tree(&tools, &private).is_err());
}
