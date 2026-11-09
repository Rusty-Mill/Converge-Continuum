use continuum_kernel::*;

fn id(byte: u8) -> ChangeId {
    ChangeId::from_parts(1, 1, [byte; 32]).expect("test ID")
}
fn state(byte: u8, mode: FileMode) -> FileState {
    FileState {
        mode,
        object: GitObjectId::Sha1([byte; 20]),
    }
}
fn add(path: &[u8], byte: u8) -> Modification {
    Modification {
        path: GitPath::new(path).expect("test path"),
        before: None,
        after: Some(state(byte, FileMode::Regular)),
    }
}
fn draft() -> WorkingChange {
    WorkingChange {
        base: GitBase {
            repository: "repo:example".into(),
            revision: GitObjectId::Sha1([0x11; 20]),
            tree: GitObjectId::Sha1([0x22; 20]),
        },
        modifications: vec![add(b"a\xff\n", 0x33)],
        parents: vec![id(0x44)],
        dependencies: vec![Dependency {
            change: id(0x55),
            kind: DependencyKind::Required,
        }],
        provenance: Provenance {
            actor: "agent:test".into(),
            work_items: vec!["mill:893".into()],
        },
        annotations: Annotations::default(),
    }
}
fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}
fn fixture() -> Vec<u8> {
    let hex = include_str!("fixtures/change-v1.hex").trim();
    (0..hex.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).expect("fixture hex"))
        .collect()
}

#[test]
fn independent_fixed_vector_and_strict_round_trip() {
    let published = draft().publish().expect("publish");
    assert_eq!(published.canonical_bytes(), fixture());
    assert_eq!(
        published.id().to_string(),
        include_str!("fixtures/change-v1.id").trim()
    );
    assert_eq!(
        PublishedChange::verify(published.id(), &fixture()),
        Ok(published.clone())
    );
    assert_eq!(
        PublishedChange::from_canonical(published.canonical_bytes()),
        Ok(published)
    );
}

#[test]
fn canonical_sets_are_order_independent() {
    let mut a = draft();
    a.modifications.extend([add(b"z", 1), add(b"A", 2)]);
    a.parents.extend([id(1), id(2)]);
    a.dependencies.extend([
        Dependency {
            change: id(2),
            kind: DependencyKind::Optional,
        },
        Dependency {
            change: id(1),
            kind: DependencyKind::Required,
        },
    ]);
    a.provenance.work_items.extend(["z".into(), "a".into()]);
    let mut b = a.clone();
    b.modifications.reverse();
    b.parents.reverse();
    b.dependencies.reverse();
    b.provenance.work_items.reverse();
    assert_eq!(a.publish(), b.publish());
    assert_eq!(
        b.publish().expect("publish").manifest().modifications()[0]
            .path
            .as_bytes(),
        b"A"
    );
}

#[test]
fn mutable_work_and_annotations_do_not_mutate_a_publication() {
    let mut work = draft();
    let published = work.publish().expect("publish");
    work.annotations.labels.push("ready".into());
    work.annotations.note = "a later review".into();
    work.annotations.observed_at = Some("2026-11-09T00:00:00Z".into());
    assert_eq!(published, work.publish().expect("annotations ignored"));
    work.modifications[0].after = Some(state(0x99, FileMode::Executable));
    assert_ne!(published.id(), work.publish().expect("new content").id());
    assert_eq!(published.canonical_bytes(), fixture());
    // Editing a cloned getter value also cannot mutate the original publication.
    let mut origin = published.manifest().provenance().clone();
    origin.actor = "other".into();
    assert_eq!(published.manifest().provenance().actor, "agent:test");
}

#[test]
fn every_immutable_field_binds_identity() {
    let original = draft().publish().expect("publish").id().clone();
    let mut variants = Vec::new();
    let mut d = draft();
    d.base.repository.push('2');
    variants.push(d);
    let mut d = draft();
    d.base.revision = GitObjectId::Sha1([7; 20]);
    variants.push(d);
    let mut d = draft();
    d.base.tree = GitObjectId::Sha1([8; 20]);
    variants.push(d);
    let mut d = draft();
    d.modifications[0].path = GitPath::new(b"different").expect("path");
    variants.push(d);
    let mut d = draft();
    d.modifications[0].before = Some(state(9, FileMode::Regular));
    variants.push(d);
    let mut d = draft();
    d.modifications[0].after = Some(state(9, FileMode::Regular));
    variants.push(d);
    let mut d = draft();
    d.modifications[0].after.as_mut().expect("state").mode = FileMode::Executable;
    variants.push(d);
    let mut d = draft();
    d.parents.push(id(6));
    variants.push(d);
    let mut d = draft();
    d.dependencies[0].change = id(6);
    variants.push(d);
    let mut d = draft();
    d.dependencies[0].kind = DependencyKind::Optional;
    variants.push(d);
    let mut d = draft();
    d.provenance.actor.push('2');
    variants.push(d);
    let mut d = draft();
    d.provenance.work_items.push("mill:994".into());
    variants.push(d);
    for d in variants {
        assert_ne!(d.publish().expect("valid variant").id(), &original);
    }
}

#[test]
fn preserves_real_git_path_distinctions() {
    let paths: &[&[u8]] = &[
        b"A",
        b"a",
        b"a\\b",
        b"a/b",
        b"\xc3\xa9",
        b"e\xcc\x81",
        b"\xff",
        b"x\t\ny",
        b"C:x",
    ];
    let mut ids = std::collections::BTreeSet::new();
    for path in paths {
        let mut d = draft();
        d.modifications = vec![add(path, 1)];
        let p = d.publish().expect("path supported");
        assert_eq!(p.manifest().modifications()[0].path.as_bytes(), *path);
        assert!(ids.insert(p.id().clone()));
        assert_eq!(PublishedChange::from_canonical(p.canonical_bytes()), Ok(p));
    }
    for invalid in [
        b"".as_slice(),
        b"/a",
        b"a/",
        b"a//b",
        b".",
        b"..",
        b"a/../b",
        b"a/./b",
        b"a\0b",
    ] {
        assert_eq!(GitPath::new(invalid), Err(Error::InvalidPath));
    }
}

#[test]
fn modes_deletion_rename_and_file_directory_transitions() {
    let mut d = draft();
    d.modifications = vec![
        Modification {
            path: GitPath::new(b"old").expect("path"),
            before: Some(state(3, FileMode::Regular)),
            after: None,
        },
        add(b"new", 3), // same blob: explicit rename policy is deletion + addition
        Modification {
            path: GitPath::new(b"exec").expect("path"),
            before: Some(state(4, FileMode::Regular)),
            after: Some(state(4, FileMode::Executable)),
        },
        Modification {
            path: GitPath::new(b"link").expect("path"),
            before: None,
            after: Some(state(5, FileMode::Symlink)),
        },
        Modification {
            path: GitPath::new(b"submodule").expect("path"),
            before: None,
            after: Some(state(6, FileMode::Gitlink)),
        },
        Modification {
            path: GitPath::new(b"dir").expect("path"),
            before: Some(state(7, FileMode::Regular)),
            after: None,
        },
        add(b"dir/file", 8),
    ];
    let p = d.publish().expect("supported operations");
    assert_eq!(PublishedChange::from_canonical(p.canonical_bytes()), Ok(p));
}

#[test]
fn binary_content_uses_git_object_framing_and_explicit_formats() {
    let bytes = [0, 255, 10, 13, 128];
    assert_eq!(
        hex(GitObjectId::blob_sha256(&bytes).as_bytes()),
        include_str!("fixtures/binary-blob-sha256.id").trim()
    );
    assert_ne!(
        GitObjectId::blob_sha256(&bytes),
        GitObjectId::blob_sha256(&[0, 255, 10, 13])
    );
    let mut d = draft();
    d.base.revision = GitObjectId::Sha256([1; 32]);
    d.base.tree = GitObjectId::Sha256([2; 32]);
    d.modifications[0].after.as_mut().expect("state").object = GitObjectId::blob_sha256(&bytes);
    let p = d.publish().expect("sha256 Git repo");
    assert_eq!(PublishedChange::from_canonical(p.canonical_bytes()), Ok(p));
    assert_eq!(
        GitObjectId::from_hex(1, &"ab".repeat(20)),
        Ok(GitObjectId::Sha1([0xab; 20]))
    );
    assert_eq!(
        GitObjectId::from_hex(2, &"cd".repeat(32)),
        Ok(GitObjectId::Sha256([0xcd; 32]))
    );
    for bad in [
        "ABCDEF".repeat(7),
        "g0".repeat(20),
        "é".repeat(20),
        "ab".repeat(19),
    ] {
        assert_eq!(GitObjectId::from_hex(1, &bad), Err(Error::InvalidObjectId));
    }
    assert_eq!(GitObjectId::from_hex(3, ""), Err(Error::UnsupportedHash(3)));
}

#[test]
fn rejects_duplicates_noops_mixed_formats_and_invalid_origin() {
    let mut d = draft();
    d.modifications.push(d.modifications[0].clone());
    assert_eq!(d.publish(), Err(Error::Duplicate));
    let mut d = draft();
    d.parents.push(d.parents[0].clone());
    assert_eq!(d.publish(), Err(Error::Duplicate));
    let mut d = draft();
    d.dependencies.push(d.dependencies[0].clone());
    assert_eq!(d.publish(), Err(Error::Duplicate));
    let mut d = draft();
    let mut dep = d.dependencies[0].clone();
    dep.kind = DependencyKind::Optional;
    d.dependencies.push(dep);
    assert_eq!(d.publish(), Err(Error::Duplicate));
    let mut d = draft();
    d.provenance.work_items.push("mill:893".into());
    assert_eq!(d.publish(), Err(Error::Duplicate));
    let mut d = draft();
    d.modifications.clear();
    assert_eq!(d.publish(), Err(Error::InvalidModification));
    let mut d = draft();
    d.modifications[0].after = None;
    assert_eq!(d.publish(), Err(Error::InvalidModification));
    let mut d = draft();
    d.modifications[0].before = d.modifications[0].after.clone();
    assert_eq!(d.publish(), Err(Error::InvalidModification));
    let mut d = draft();
    d.base.tree = GitObjectId::Sha256([1; 32]);
    assert_eq!(d.publish(), Err(Error::MixedObjectFormats));
    let mut d = draft();
    d.modifications[0].after.as_mut().expect("state").object = GitObjectId::Sha256([1; 32]);
    assert_eq!(d.publish(), Err(Error::MixedObjectFormats));
    let mut d = draft();
    d.provenance.actor = "".into();
    assert_eq!(d.publish(), Err(Error::InvalidText));
    let mut d = draft();
    d.base.repository = "bad\0key".into();
    assert_eq!(d.publish(), Err(Error::InvalidText));
    let mut d = draft();
    d.provenance.work_items.push("".into());
    assert_eq!(d.publish(), Err(Error::InvalidText));
}

#[test]
fn rejects_every_truncation_trailing_bytes_and_wrong_identity() {
    let bytes = fixture();
    for end in 0..bytes.len() {
        assert!(
            PublishedChange::from_canonical(&bytes[..end]).is_err(),
            "prefix {end}"
        );
    }
    let mut trailing = bytes.clone();
    trailing.push(0);
    assert_eq!(
        PublishedChange::from_canonical(&trailing),
        Err(Error::TrailingBytes)
    );
    assert_eq!(
        PublishedChange::verify(&id(0), &bytes),
        Err(Error::IdentityMismatch)
    );
    let mut corrupted = bytes;
    corrupted[74] ^= 1; // base tree digest remains structurally valid
    let expected = draft().publish().expect("publish");
    assert_eq!(
        PublishedChange::verify(expected.id(), &corrupted),
        Err(Error::IdentityMismatch)
    );
}

#[test]
fn rejects_unknown_versions_tags_and_noncanonical_order() {
    let bytes = fixture();
    let mut bad = bytes.clone();
    bad[0] ^= 1;
    assert_eq!(
        PublishedChange::from_canonical(&bad),
        Err(Error::NonCanonical)
    );
    let mut bad = bytes.clone();
    bad[27] = 2;
    assert_eq!(
        PublishedChange::from_canonical(&bad),
        Err(Error::UnsupportedSchema(2))
    );
    let mut bad = bytes.clone();
    bad[28] = 9;
    assert_eq!(
        PublishedChange::from_canonical(&bad),
        Err(Error::UnsupportedHash(9))
    );
    // Locate fields independently using the fixed layout, rather than implementation helpers.
    let object_start = 29 + 4 + b"repo:example".len();
    let mut bad = bytes.clone();
    bad[object_start] = 9;
    assert_eq!(
        PublishedChange::from_canonical(&bad),
        Err(Error::UnsupportedHash(9))
    );
    let modification_start = object_start + 21 + 21 + 4;
    let state_start = modification_start + 4 + b"a\xff\n".len();
    let mut bad = bytes.clone();
    bad[state_start] = 2;
    assert_eq!(
        PublishedChange::from_canonical(&bad),
        Err(Error::InvalidTag(2))
    );
    let mut bad = bytes.clone();
    bad[state_start + 2] = 9;
    assert_eq!(
        PublishedChange::from_canonical(&bad),
        Err(Error::InvalidTag(9))
    );
    let mut bad = bytes.clone();
    bad[object_start - b"repo:example".len()] = 255;
    assert_eq!(
        PublishedChange::from_canonical(&bad),
        Err(Error::InvalidText)
    );
    assert_eq!(
        ChangeId::from_parts(2, 1, [0; 32]),
        Err(Error::UnsupportedSchema(2))
    );
    assert_eq!(
        ChangeId::from_parts(1, 2, [0; 32]),
        Err(Error::UnsupportedHash(2))
    );
    // Two same-size additions: swap their wire records. Decoder must reject an alias.
    let mut d = draft();
    d.modifications = vec![add(b"a", 1), add(b"z", 2)];
    let p = d.publish().expect("publish");
    let record_len = 4 + 1 + 1 + 1 + 1 + 21;
    let mut bad = p.canonical_bytes().to_vec();
    let start = modification_start;
    let a = bad[start..start + record_len].to_vec();
    let z = bad[start + record_len..start + 2 * record_len].to_vec();
    bad[start..start + record_len].copy_from_slice(&z);
    bad[start + record_len..start + 2 * record_len].copy_from_slice(&a);
    assert_eq!(
        PublishedChange::from_canonical(&bad),
        Err(Error::NonCanonical)
    );
}

#[test]
fn bounded_lengths_counts_and_total_size() {
    assert_eq!(
        GitPath::new(vec![b'a'; MAX_FIELD_BYTES + 1]),
        Err(Error::LimitExceeded)
    );
    let mut d = draft();
    d.provenance.actor = "x".repeat(MAX_FIELD_BYTES + 1);
    assert_eq!(d.publish(), Err(Error::LimitExceeded));
    let mut d = draft();
    d.parents = vec![id(1); MAX_ITEMS + 1];
    assert_eq!(d.publish(), Err(Error::LimitExceeded));
    let mut bytes = fixture();
    bytes[29..33].copy_from_slice(&u32::MAX.to_be_bytes());
    assert_eq!(
        PublishedChange::from_canonical(&bytes),
        Err(Error::LimitExceeded)
    );
    let mut bytes = fixture();
    let count_start = 29 + 4 + b"repo:example".len() + 21 + 21;
    bytes[count_start..count_start + 4].copy_from_slice(&u32::MAX.to_be_bytes());
    assert_eq!(
        PublishedChange::from_canonical(&bytes),
        Err(Error::LimitExceeded)
    );
    assert_eq!(
        PublishedChange::from_canonical(&vec![0; MAX_WIRE_BYTES + 1]),
        Err(Error::LimitExceeded)
    );
    let mut d = draft();
    d.modifications = (0..17)
        .map(|i| {
            let mut path = vec![b'x'; MAX_FIELD_BYTES];
            path[0] = b'A' + i;
            add(&path, 1)
        })
        .collect();
    assert_eq!(d.publish(), Err(Error::LimitExceeded));
}

#[test]
fn deterministic_malformed_input_sweep_never_panics() {
    let mut seed = 7u64;
    for len in 0..1024 {
        let bytes: Vec<_> = (0..len)
            .map(|_| {
                seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
                (seed >> 32) as u8
            })
            .collect();
        assert!(PublishedChange::from_canonical(&bytes).is_err());
    }
    // Mutate every byte of a valid record, verifying any accepted mutation is canonical.
    let original = fixture();
    for i in 0..original.len() {
        let mut bytes = original.clone();
        bytes[i] ^= 0xff;
        if let Ok(p) = PublishedChange::from_canonical(&bytes) {
            assert_eq!(p.canonical_bytes(), bytes);
        }
    }
}
