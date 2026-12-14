//! The M1 vertical-slice demo (#899), run as a test: the same code as
//! `cargo run -p continuum-conformance --example m1_slice`.

mod support;

#[path = "../examples/m1_slice.rs"]
mod slice;

use continuum_api::Command;
use continuum_git::{Error, GitCli, hex, reconstruct_tree};
use continuum_store::Publication;
use support::Scratch;

/// Everything `docs/m1-slice-demo.md` publishes. It depends only on the fixture's
/// bytes, so it must match on every platform and every run.
const BASE_REVISION: &str = "70181a8288688ca6982a5094c1b96f6dea4a7263";
const BASE_TREE: &str = "fc1468553de99a3025edeb819bf4e2375ed2aa08";
/// (agent, commit, change ID, result tree)
const EXPECTED: [(&str, &str, &str, &str); 2] = [
    (
        "alpha",
        "1cec1735cd41a08e417c37ed5b8a03b1765e5192",
        "cc-change:v1:sha256:5632e0342058fcfa85cda1092843266d015aad28e2a2ce1368f190ddc32f76b2",
        "a19bf12406ba88977935966bd1333cfca2b4c200",
    ),
    (
        "beta",
        "501fe3f707fae32c0fcaa8e344aaa19936b48dc7",
        "cc-change:v1:sha256:b208a8fb5e996b72ce923420567dc306190426bd24451e1483c9c2e869532c8b",
        "23cec55093830e0f73002d81c9b78c044e7af3b1",
    ),
];

#[test]
fn slice_rebuilds_both_agent_trees_with_stable_ids_across_restart() {
    let scratch = Scratch::new("m1-slice");
    let run = slice::run(&scratch.path().join("run")).expect("slice");
    assert_eq!(run.changes.len(), EXPECTED.len());
    for (c, (agent, commit, id, result)) in run.changes.iter().zip(EXPECTED) {
        assert_eq!(
            (c.agent, c.commit.as_str(), c.id.to_string().as_str()),
            (agent, commit, id)
        );
        assert_eq!(hex(&c.result_tree), result, "{agent}");
        assert_eq!(c.rebuilt_tree, c.result_tree, "{agent}");
        assert_ne!(
            c.rebuilt_tree, c.base_tree,
            "{agent}: the change does something"
        );
        assert_eq!(hex(&c.base_revision), BASE_REVISION);
        assert_eq!(hex(&c.base_tree), BASE_TREE);
        assert_eq!(
            c.first,
            (Command::Accepted, Publication::Created),
            "{agent}"
        );
        assert_eq!(
            c.after_restart,
            (Command::Replayed, Publication::AlreadyPresent),
            "{agent}"
        );
        assert_eq!(c.work_items, [format!("mill:#899-{agent}")]);
        assert_eq!(c.stored.id(), &c.id);
    }
    let [alpha, beta] = run.changes.as_slice() else {
        unreachable!("length checked above");
    };
    assert_eq!(alpha.actor, "Agent Alpha <alpha@agents.invalid>");
    assert_eq!(beta.actor, "Agent Beta <beta@agents.invalid>");
    assert_eq!((alpha.paths, beta.paths), (4, 3));
    assert_eq!((run.store_bytes, run.log_bytes), (709, 284));

    // Negative control: a stored change refuses a tree whose before-states differ
    // from its base (here, its own result), so the rebuild check can fail.
    let mut git = GitCli::open(&run.repo).expect("open git");
    let wrong = reconstruct_tree(
        &mut git,
        &alpha.result_tree,
        alpha.stored.manifest().modifications(),
    );
    assert!(matches!(wrong, Err(Error::BaseMismatch(_))), "{wrong:?}");

    // A second, independent run reproduces every identity and tree.
    let again = slice::run(&scratch.path().join("again")).expect("slice");
    for (a, b) in run.changes.iter().zip(&again.changes) {
        assert_eq!((&a.id, &a.commit), (&b.id, &b.commit));
        assert_eq!(a.result_tree, b.result_tree);
    }
}

#[test]
fn slice_refuses_a_non_empty_directory() {
    let scratch = Scratch::new("m1-slice-busy");
    std::fs::write(scratch.path().join("keep.txt"), b"mine").expect("file");
    assert!(slice::run(scratch.path()).is_err());
    assert_eq!(
        std::fs::read(scratch.path().join("keep.txt")).expect("file"),
        b"mine"
    );
}
