//! The M1 vertical-slice demo (#899), run as a test: the same code as
//! `cargo run -p continuum-conformance --example m1_slice`.

mod support;

#[path = "../examples/m1_slice.rs"]
mod slice;

use continuum_api::Command;
use continuum_git::hex;
use continuum_store::Publication;
use support::Scratch;

/// Stable identities of the two demo changes. They depend only on the fixture's
/// bytes, so they must match on every platform and every run.
const ALPHA: &str =
    "cc-change:v1:sha256:5632e0342058fcfa85cda1092843266d015aad28e2a2ce1368f190ddc32f76b2";
const BETA: &str =
    "cc-change:v1:sha256:b208a8fb5e996b72ce923420567dc306190426bd24451e1483c9c2e869532c8b";

#[test]
fn slice_rebuilds_both_agent_trees_with_stable_ids_across_restart() {
    let scratch = Scratch::new("m1-slice");
    let run = slice::run(&scratch.path().join("run")).expect("slice");
    let [alpha, beta] = run.changes.as_slice() else {
        panic!("two changes expected, got {}", run.changes.len());
    };
    assert_eq!(alpha.id.to_string(), ALPHA);
    assert_eq!(beta.id.to_string(), BETA);
    for c in [alpha, beta] {
        assert_eq!(c.rebuilt_tree, c.result_tree, "{}", c.agent);
        assert_eq!(
            c.first,
            (Command::Accepted, Publication::Created),
            "{}",
            c.agent
        );
        assert_eq!(
            c.after_restart,
            (Command::Replayed, Publication::AlreadyPresent),
            "{}",
            c.agent
        );
        assert_eq!(c.work_items, [format!("mill:#899-{}", c.agent)]);
    }
    // Independent changes on one base: same base, different results and actors.
    assert_eq!(alpha.base_revision, beta.base_revision);
    assert_eq!(alpha.base_tree, beta.base_tree);
    assert_ne!(alpha.result_tree, beta.result_tree);
    assert_eq!(alpha.actor, "Agent Alpha <alpha@agents.invalid>");
    assert_eq!(beta.actor, "Agent Beta <beta@agents.invalid>");
    assert_eq!((alpha.paths, beta.paths), (4, 3));
    assert!(run.store_bytes > 0 && run.log_bytes > 0);

    // A second, independent run reproduces every identity and tree.
    let again = slice::run(&scratch.path().join("again")).expect("slice");
    for (a, b) in run.changes.iter().zip(&again.changes) {
        assert_eq!((&a.id, &a.commit), (&b.id, &b.commit));
        assert_eq!(hex(&a.result_tree), hex(&b.result_tree));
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
