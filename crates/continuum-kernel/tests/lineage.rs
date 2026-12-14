use continuum_kernel::*;
use std::collections::BTreeSet;

fn id(byte: u8) -> ChangeId {
    ChangeId::from_parts(1, 1, [byte; 32]).expect("test ID")
}
fn provenance(items: &[&str]) -> Provenance {
    Provenance {
        actor: "agent:test".into(),
        work_items: items.iter().map(|s| s.to_string()).collect(),
    }
}
fn record(predecessor: &ChangeId, disposition: Disposition) -> SupersessionRecord {
    SupersessionRecord::new(predecessor.clone(), disposition, provenance(&["mill:896"]))
        .expect("record")
}
fn replaced(predecessor: &PublishedChange, by: &PublishedChange) -> SupersessionRecord {
    record(predecessor.id(), Disposition::Replaced(by.id().clone()))
}
fn withdrawn(predecessor: &PublishedChange) -> SupersessionRecord {
    record(predecessor.id(), Disposition::Withdrawn)
}
fn unhex(hex: &str) -> Vec<u8> {
    let hex = hex.trim();
    (0..hex.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).expect("fixture hex"))
        .collect()
}

/// A distinct change per `blob` byte, with the given ancestry and dependencies.
fn change(
    blob: u8,
    parents: &[&PublishedChange],
    dependencies: &[&PublishedChange],
) -> PublishedChange {
    WorkingChange {
        base: GitBase {
            repository: "repo:example".into(),
            revision: GitObjectId::Sha1([0x11; 20]),
            tree: GitObjectId::Sha1([0x22; 20]),
        },
        modifications: vec![Modification {
            path: GitPath::new(b"src/lib.rs".to_vec()).expect("path"),
            before: None,
            after: Some(FileState {
                mode: FileMode::Regular,
                object: GitObjectId::Sha1([blob; 20]),
            }),
        }],
        parents: parents.iter().map(|p| p.id().clone()).collect(),
        dependencies: dependencies
            .iter()
            .map(|d| Dependency {
                change: d.id().clone(),
                kind: DependencyKind::Required,
            })
            .collect(),
        provenance: provenance(&["mill:896"]),
        annotations: Annotations::default(),
    }
    .publish()
    .expect("publish")
}

/// DAG fixture:
///
/// ```text
///        root            dep (no ancestry; `merge` depends on it)
///       /    \
///   left      right      fork at root
///       \    /
///       merge            two parents
/// ```
struct Dag {
    root: PublishedChange,
    left: PublishedChange,
    right: PublishedChange,
    merge: PublishedChange,
    dep: PublishedChange,
    lineage: Lineage,
}
fn dag() -> Dag {
    let root = change(1, &[], &[]);
    let left = change(2, &[&root], &[]);
    let right = change(3, &[&root], &[]);
    let dep = change(4, &[], &[]);
    let merge = change(5, &[&right, &left], &[&dep]);
    let mut lineage = Lineage::new();
    for c in [&root, &left, &right, &dep, &merge] {
        assert_eq!(lineage.add_change(c), Ok(Insertion::Added));
    }
    Dag {
        root,
        left,
        right,
        merge,
        dep,
        lineage,
    }
}
fn set(ids: &[&PublishedChange]) -> BTreeSet<ChangeId> {
    ids.iter().map(|c| c.id().clone()).collect()
}

// --- Record encoding and identity -------------------------------------------------

#[test]
fn independent_record_vectors_and_strict_round_trip() {
    let cases = [
        (
            Disposition::Replaced(id(0x66)),
            include_str!("fixtures/supersession-replaced-v1.hex"),
            include_str!("fixtures/supersession-replaced-v1.id"),
        ),
        (
            Disposition::Withdrawn,
            include_str!("fixtures/supersession-withdrawn-v1.hex"),
            include_str!("fixtures/supersession-withdrawn-v1.id"),
        ),
    ];
    for (disposition, hex, expected_id) in cases {
        // Work items are a set: given unsorted, canonicalized like change provenance.
        let r =
            SupersessionRecord::new(id(0x44), disposition, provenance(&["mill:896", "mill:872"]))
                .expect("record");
        let bytes = unhex(hex);
        assert_eq!(r.canonical_bytes(), bytes);
        assert_eq!(r.id().to_string(), expected_id.trim());
        assert_eq!(r.provenance().work_items, ["mill:872", "mill:896"]);
        assert_eq!(SupersessionRecord::verify(r.id(), &bytes), Ok(r.clone()));
        assert_eq!(SupersessionRecord::from_canonical(&bytes), Ok(r));
    }
}

#[test]
fn record_identity_binds_every_field() {
    let base = record(&id(1), Disposition::Withdrawn);
    let variants = [
        record(&id(2), Disposition::Withdrawn),
        record(&id(1), Disposition::Replaced(id(3))),
        SupersessionRecord::new(id(1), Disposition::Withdrawn, provenance(&["mill:897"]))
            .expect("record"),
        SupersessionRecord::new(
            id(1),
            Disposition::Withdrawn,
            Provenance {
                actor: "agent:other".into(),
                work_items: vec!["mill:896".into()],
            },
        )
        .expect("record"),
    ];
    for variant in variants {
        assert_ne!(variant.id(), base.id());
    }
    assert_ne!(
        record(&id(1), Disposition::Replaced(id(3))).id(),
        record(&id(1), Disposition::Replaced(id(4))).id()
    );
}

#[test]
fn record_rejects_invalid_input() {
    assert_eq!(
        SupersessionRecord::new(id(1), Disposition::Replaced(id(1)), provenance(&[])),
        Err(Error::SelfReference)
    );
    let bad = |actor: &str, items: &[&str]| {
        SupersessionRecord::new(
            id(1),
            Disposition::Withdrawn,
            Provenance {
                actor: actor.into(),
                work_items: items.iter().map(|s| s.to_string()).collect(),
            },
        )
    };
    assert_eq!(bad("", &[]), Err(Error::InvalidText));
    assert_eq!(bad("a\0b", &[]), Err(Error::InvalidText));
    assert_eq!(bad("agent", &[""]), Err(Error::InvalidText));
    assert_eq!(bad("agent", &["x", "x"]), Err(Error::Duplicate));
}

#[test]
fn record_decoder_fails_closed() {
    let bytes = unhex(include_str!("fixtures/supersession-replaced-v1.hex"));
    for len in 0..bytes.len() {
        assert!(
            SupersessionRecord::from_canonical(&bytes[..len]).is_err(),
            "prefix {len} accepted"
        );
    }
    let mut trailing = bytes.clone();
    trailing.push(0);
    assert_eq!(
        SupersessionRecord::from_canonical(&trailing),
        Err(Error::TrailingBytes)
    );

    let tamper = |at: usize, value: u8| {
        let mut b = bytes.clone();
        b[at] = value;
        SupersessionRecord::from_canonical(&b)
    };
    // Layout offsets: domain 0..32, schema 32..34, hash 34, predecessor 35..70, tag 70.
    assert_eq!(tamper(0, b'x'), Err(Error::NonCanonical));
    assert_eq!(tamper(33, 2), Err(Error::UnsupportedSchema(2)));
    assert_eq!(tamper(34, 2), Err(Error::UnsupportedHash(2)));
    assert_eq!(tamper(36, 2), Err(Error::UnsupportedSchema(2)));
    assert_eq!(tamper(70, 3), Err(Error::InvalidTag(3)));
    assert_eq!(tamper(70, 0), Err(Error::InvalidTag(0)));

    // Replacement equal to predecessor is structurally invalid even when well framed.
    let mut self_ref = bytes.clone();
    let predecessor = self_ref[35..70].to_vec();
    self_ref[71..106].copy_from_slice(&predecessor);
    assert_eq!(
        SupersessionRecord::from_canonical(&self_ref),
        Err(Error::SelfReference)
    );

    // Work items in non-canonical order are an alias, not normalized at read time.
    let r = record(&id(1), Disposition::Withdrawn);
    let sorted = SupersessionRecord::new(id(1), Disposition::Withdrawn, provenance(&["a", "b"]))
        .expect("record");
    let mut swapped = sorted.canonical_bytes().to_vec();
    let tail = swapped.len() - 10; // two (u32 length + 1 byte) fields
    swapped[tail..].copy_from_slice(&[0, 0, 0, 1, b'b', 0, 0, 0, 1, b'a']);
    assert_eq!(
        SupersessionRecord::from_canonical(&swapped),
        Err(Error::NonCanonical)
    );

    assert_eq!(
        SupersessionRecord::verify(r.id(), sorted.canonical_bytes()),
        Err(Error::IdentityMismatch)
    );
    // A change manifest is never accepted as a record: separate domains.
    let c = change(1, &[], &[]);
    assert_eq!(
        SupersessionRecord::from_canonical(c.canonical_bytes()),
        Err(Error::NonCanonical)
    );
    assert!(PublishedChange::from_canonical(r.canonical_bytes()).is_err());
}

// --- Ancestry DAG -----------------------------------------------------------------

#[test]
fn ancestry_forks_and_merges() {
    let d = dag();
    let l = &d.lineage;
    assert_eq!(l.parents(d.root.id()), Ok(&[][..]));
    assert_eq!(
        l.children(d.root.id()),
        Ok(set(&[&d.left, &d.right]).into_iter().collect())
    );
    assert_eq!(l.children(d.merge.id()), Ok(vec![]));
    // Parent order given at publication is irrelevant: the set is canonical.
    assert_eq!(
        l.parents(d.merge.id())
            .map(|p| p.iter().cloned().collect::<BTreeSet<_>>()),
        Ok(set(&[&d.left, &d.right]))
    );
    assert_eq!(
        change(5, &[&d.left, &d.right], &[&d.dep]).id(),
        d.merge.id()
    );
    assert_eq!(
        l.ancestors(d.merge.id()),
        Ok(set(&[&d.root, &d.left, &d.right]))
    );
    assert_eq!(l.ancestors(d.root.id()), Ok(BTreeSet::new()));
    assert_eq!(l.descends_from(d.merge.id(), d.root.id()), Ok(true));
    assert_eq!(l.descends_from(d.left.id(), d.right.id()), Ok(false));
    assert_eq!(l.descends_from(d.root.id(), d.root.id()), Ok(false));
}

#[test]
fn dependencies_are_not_ancestry() {
    let d = dag();
    assert_eq!(d.lineage.descends_from(d.merge.id(), d.dep.id()), Ok(false));
    assert_eq!(d.lineage.children(d.dep.id()), Ok(vec![]));
    // An unknown dependency does not block lineage insertion (resolution is #984).
    let mut l = Lineage::new();
    let orphan_dep = change(9, &[], &[]);
    assert_eq!(
        l.add_change(&change(8, &[], &[&orphan_dep])),
        Ok(Insertion::Added)
    );
}

#[test]
fn parents_must_precede_children_and_insertion_is_idempotent() {
    let d = dag();
    let mut l = Lineage::new();
    assert_eq!(
        l.add_change(&d.left),
        Err(LineageError::UnknownChange(d.root.id().clone()))
    );
    assert!(!l.contains(d.left.id()));
    assert_eq!(l.add_change(&d.root), Ok(Insertion::Added));
    assert_eq!(l.add_change(&d.root), Ok(Insertion::AlreadyPresent));
    assert_eq!(l.add_change(&d.left), Ok(Insertion::Added));
    assert_eq!(l.children(d.root.id()), Ok(vec![d.left.id().clone()]));
    let unknown = id(0xee);
    assert_eq!(
        l.parents(&unknown),
        Err(LineageError::UnknownChange(unknown.clone()))
    );
    assert_eq!(
        l.ancestors(&unknown),
        Err(LineageError::UnknownChange(unknown.clone()))
    );
    assert_eq!(
        l.heads(&unknown),
        Err(LineageError::UnknownChange(unknown.clone()))
    );
    assert_eq!(
        l.is_live(&unknown),
        Err(LineageError::UnknownChange(unknown))
    );
}

#[test]
fn annotations_do_not_affect_lineage_identity() {
    let root = change(1, &[], &[]);
    let mut annotated = WorkingChange {
        base: root.manifest().base().clone(),
        modifications: root.manifest().modifications().to_vec(),
        parents: vec![],
        dependencies: vec![],
        provenance: root.manifest().provenance().clone(),
        annotations: Annotations::default(),
    };
    annotated.annotations.labels.push("superseded".into());
    annotated.annotations.note = "replaced by a revision".into();
    assert_eq!(annotated.publish().expect("publish").id(), root.id());
}

// --- Supersession -----------------------------------------------------------------

#[test]
fn revision_supersedes_without_rewriting_the_predecessor() {
    let mut d = dag();
    let before = d.left.canonical_bytes().to_vec();
    let revision = change(6, &[&d.left], &[]);
    d.lineage.add_change(&revision).expect("add");
    // Ancestry alone does not supersede: a child is a fork or a revision only by record.
    assert_eq!(d.lineage.is_live(d.left.id()), Ok(true));
    let r = replaced(&d.left, &revision);
    assert_eq!(d.lineage.add_record(&r), Ok(Insertion::Added));
    assert_eq!(d.lineage.add_record(&r), Ok(Insertion::AlreadyPresent));

    assert_eq!(d.lineage.is_live(d.left.id()), Ok(false));
    assert_eq!(d.lineage.heads(d.left.id()), Ok(set(&[&revision])));
    assert_eq!(d.lineage.dispositions(d.left.id()), Ok(vec![&r]));
    assert_eq!(d.lineage.heads(d.right.id()), Ok(set(&[&d.right])));
    // The predecessor and its existing descendants are unchanged.
    assert_eq!(d.left.canonical_bytes(), before);
    assert_eq!(
        PublishedChange::verify(d.left.id(), &before),
        Ok(d.left.clone())
    );
    assert_eq!(d.lineage.descends_from(d.merge.id(), d.left.id()), Ok(true));
    assert_eq!(d.lineage.is_live(d.merge.id()), Ok(true));
}

#[test]
fn chains_divergence_and_unrelated_replacement() {
    let mut d = dag();
    let v2 = change(6, &[&d.left], &[]);
    let v3 = change(7, &[&v2], &[]);
    let alt = change(8, &[], &[]); // replacement need not descend from its predecessor
    for c in [&v2, &v3, &alt] {
        d.lineage.add_change(c).expect("add");
    }
    d.lineage
        .add_record(&replaced(&d.left, &v2))
        .expect("record");
    d.lineage.add_record(&replaced(&v2, &v3)).expect("record");
    assert_eq!(d.lineage.heads(d.left.id()), Ok(set(&[&v3])));

    // Two replacements for one predecessor are both kept; the lineage does not choose.
    d.lineage
        .add_record(&replaced(&d.left, &alt))
        .expect("record");
    assert_eq!(d.lineage.heads(d.left.id()), Ok(set(&[&v3, &alt])));
    assert_eq!(d.lineage.dispositions(d.left.id()).map(|r| r.len()), Ok(2));
}

#[test]
fn withdrawal_ends_a_chain() {
    let mut d = dag();
    d.lineage.add_record(&withdrawn(&d.right)).expect("record");
    assert_eq!(d.lineage.is_live(d.right.id()), Ok(false));
    assert_eq!(d.lineage.heads(d.right.id()), Ok(BTreeSet::new()));
    // Withdrawal is not deletion: ancestry through the withdrawn change remains.
    assert_eq!(
        d.lineage.descends_from(d.merge.id(), d.right.id()),
        Ok(true)
    );

    // Withdrawing a replacement leaves the predecessor with no live head.
    let v2 = change(6, &[&d.left], &[]);
    d.lineage.add_change(&v2).expect("add");
    d.lineage
        .add_record(&replaced(&d.left, &v2))
        .expect("record");
    d.lineage.add_record(&withdrawn(&v2)).expect("record");
    assert_eq!(d.lineage.heads(d.left.id()), Ok(BTreeSet::new()));

    // Replacement and withdrawal of the same predecessor coexist as records.
    let alt = change(7, &[], &[]);
    d.lineage.add_change(&alt).expect("add");
    d.lineage
        .add_record(&replaced(&d.right, &alt))
        .expect("record");
    assert_eq!(d.lineage.heads(d.right.id()), Ok(set(&[&alt])));
    assert_eq!(d.lineage.dispositions(d.right.id()).map(|r| r.len()), Ok(2));
}

#[test]
fn replacement_cycles_and_unknown_references_are_rejected() {
    let mut d = dag();
    let v2 = change(6, &[&d.left], &[]);
    let v3 = change(7, &[&v2], &[]);
    for c in [&v2, &v3] {
        d.lineage.add_change(c).expect("add");
    }
    d.lineage
        .add_record(&replaced(&d.left, &v2))
        .expect("record");
    d.lineage.add_record(&replaced(&v2, &v3)).expect("record");
    for back in [
        replaced(&v2, &d.left),
        replaced(&v3, &d.left),
        replaced(&v3, &v2),
    ] {
        assert_eq!(
            d.lineage.add_record(&back),
            Err(LineageError::ReplacementCycle(back.id().clone()))
        );
    }
    // An ancestor may replace a descendant when no replacement cycle results (a revert).
    let revert = replaced(&d.merge, &d.root);
    assert_eq!(d.lineage.add_record(&revert), Ok(Insertion::Added));

    let unknown = change(9, &[], &[]);
    let r = replaced(&d.right, &unknown);
    assert_eq!(
        d.lineage.add_record(&r),
        Err(LineageError::UnknownChange(unknown.id().clone()))
    );
    assert_eq!(
        d.lineage.add_record(&withdrawn(&unknown)),
        Err(LineageError::UnknownChange(unknown.id().clone()))
    );
    // Rejected records leave no trace.
    assert_eq!(d.lineage.is_live(d.right.id()), Ok(true));
    assert_eq!(d.lineage.heads(d.left.id()), Ok(set(&[&v3])));
}
