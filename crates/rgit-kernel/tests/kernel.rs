use rgit_kernel::KernelError;
use rgit_kernel::dag::{Dag, reached_from_both};
use rgit_kernel::index::{self, Entry, Version};
use rgit_kernel::oid::{HashKind, ObjectHeader, ObjectKind, Oid, hex_byte, parse_loose};
use rgit_kernel::path::{fold_ascii, validate_path};
use rgit_kernel::refname::{forbidden_byte, validate_refname};
use rgit_kernel::tree::{self, TreeEntry, TreeMode};
use rgit_kernel::write_plan::{Effect, ObjectAction, Publication, Target, plan};

#[test]
fn oid_and_loose_objects() -> Result<(), KernelError> {
    for byte in 0u8..=255 {
        assert_eq!(hex_byte(byte), format!("{byte:02x}").as_bytes());
    }
    for byte in 0u8..=255 {
        for oid in [Oid::Sha1([byte; 20]), Oid::Sha256([byte; 32])] {
            let expected = format!("{byte:02x}").repeat(oid.kind().byte_len());
            assert_eq!(oid.to_hex()?, expected.as_bytes());
            assert_eq!(Oid::from_hex(expected.as_bytes())?, oid);
        }
    }
    assert_eq!(Oid::from_hex(&[b'A'; 40]), Err(KernelError::InvalidHex));
    assert_eq!(Oid::from_hex(&[b'0'; 41]), Err(KernelError::InvalidOid));
    assert_eq!(
        Oid::from_bytes(HashKind::Sha1, &[0; 32]),
        Err(KernelError::InvalidOid)
    );
    for (name, kind) in [
        ("blob", ObjectKind::Blob),
        ("tree", ObjectKind::Tree),
        ("commit", ObjectKind::Commit),
        ("tag", ObjectKind::Tag),
    ] {
        for size in [0, 1, 9, 10, 255, 1024, usize::MAX] {
            let header = ObjectHeader { kind, size };
            let wire = format!("{name} {size}\0");
            assert_eq!(header.encode()?, wire.as_bytes());
            assert_eq!(ObjectHeader::parse(wire.as_bytes())?, (header, wire.len()));
        }
    }
    assert_eq!(parse_loose(b"blob 3\0a\0b")?.1, b"a\0b");
    assert_eq!(
        parse_loose(b"blob 2\0a"),
        Err(KernelError::ObjectLengthMismatch)
    );
    assert_eq!(
        parse_loose(b"blob 0\0a"),
        Err(KernelError::ObjectLengthMismatch)
    );
    for input in [
        b"bad 0\0".as_slice(),
        b"blob",
        b"blob \0",
        b"blob 00\0",
        b"blob -1\0",
        b"blob  0\0",
        b"blob 0",
        b"blob x\0",
    ] {
        assert_eq!(
            ObjectHeader::parse(input),
            Err(KernelError::InvalidObjectHeader)
        );
    }
    assert_eq!(
        ObjectHeader::parse(format!("blob {}0\0", usize::MAX).as_bytes()),
        Err(KernelError::Overflow)
    );
    Ok(())
}

#[test]
fn path_and_ref_byte_rules() {
    for byte in 0u8..=255 {
        assert_eq!(fold_ascii(byte), byte.to_ascii_lowercase());
        assert_eq!(
            forbidden_byte(byte),
            byte.is_ascii_control() || b" ~^:?*[\\".contains(&byte)
        );
    }
    for path in [
        b"a".as_slice(),
        b".gitignore",
        b"a/.gitkeep/b",
        b"a/\xff",
        b"...x",
        b"git~12",
    ] {
        assert_eq!(validate_path(path), Ok(()));
    }
    for path in [
        b"".as_slice(),
        b"/a",
        b"a/",
        b"a//b",
        b"a/.",
        b"../a",
        b"a\0b",
        b"a\\b",
        b"a/.Git/b",
        b".GIT ",
        b".git.",
        b"a/git~1/b",
        b"C:evil",
        b".git:stream",
        b"a./b",
        b"a /b",
        ".\u{200c}g\u{202e}i\u{feff}t".as_bytes(),
        "a/.\u{206a}git/b".as_bytes(),
    ] {
        assert_eq!(
            validate_path(path),
            Err(KernelError::InvalidPath),
            "{path:?}"
        );
    }
    for name in [
        b"refs/a".as_slice(),
        b"refs/slash/dot.name",
        b"refs/@x",
        b"refs/\xff",
    ] {
        assert_eq!(validate_refname(name), Ok(()));
    }
    for name in [
        b"".as_slice(),
        b"@",
        b"HEAD",
        b"/a",
        b"a/",
        b"a//b",
        b"a/.x",
        b"a/b.lock/c",
        b"a/b.lock",
        b"a/b.",
        b"a/b..c",
        b"a/b@{c",
        b"a/b c",
        b"a/b\\c",
        b"a/b\x7f",
    ] {
        assert_eq!(
            validate_refname(name),
            Err(KernelError::InvalidRefName),
            "{name:?}"
        );
    }
}

#[test]
fn tree_order_and_malformed_entries() -> Result<(), KernelError> {
    for kind in [HashKind::Sha1, HashKind::Sha256] {
        let oid = Oid::from_bytes(kind, &[42; 32][..kind.byte_len()])?;
        let entries = [
            TreeEntry {
                mode: TreeMode::File,
                name: b"a.c",
                oid,
            },
            TreeEntry {
                mode: TreeMode::Tree,
                name: b"a",
                oid,
            },
            TreeEntry {
                mode: TreeMode::Executable,
                name: b"a0",
                oid,
            },
            TreeEntry {
                mode: TreeMode::Symlink,
                name: b"link",
                oid,
            },
            TreeEntry {
                mode: TreeMode::Gitlink,
                name: b"\xff",
                oid,
            },
        ];
        let encoded = tree::encode(&entries, kind)?;
        assert_eq!(tree::decode(&encoded, kind)?, entries);
        let (first, rest) = tree::parse_entry(&encoded, kind)?;
        assert_eq!(first, entries[0]);
        assert_eq!(tree::decode(rest, kind)?, entries[1..]);
        assert_eq!(
            tree::decode(&encoded[..encoded.len() - 1], kind),
            Err(KernelError::Truncated)
        );
        assert_eq!(
            tree::encode(&[entries[1], entries[0]], kind),
            Err(KernelError::InvalidTreeOrder)
        );
        let file = TreeEntry {
            mode: TreeMode::File,
            ..entries[1]
        };
        assert_eq!(
            tree::encode(&[file, entries[0], entries[1]], kind),
            Err(KernelError::InvalidTreeOrder)
        );
        assert_eq!(
            tree::decode(b"040000 a\0", kind),
            Err(KernelError::InvalidTreeMode)
        );
        assert_eq!(
            tree::decode(b"100644 .GIT\0", kind),
            Err(KernelError::InvalidPath)
        );
    }
    Ok(())
}

#[test]
fn raw_tree_delimiters_preserve_spaces_in_names_and_binary_oids() -> Result<(), KernelError> {
    for kind in [HashKind::Sha1, HashKind::Sha256] {
        let mut raw = b"100644 a b\0".to_vec();
        let oid = [0; 32];
        raw.extend_from_slice(&oid[..kind.byte_len()]);
        raw.extend_from_slice(b"next");
        let (entry, rest) = tree::parse_entry(&raw, kind)?;
        assert_eq!(entry.mode, TreeMode::File);
        assert_eq!(entry.name, b"a b");
        assert_eq!(entry.oid.as_bytes(), &oid[..kind.byte_len()]);
        assert_eq!(rest, b"next");

        assert_eq!(
            tree::parse_entry(b"100644\ta\0", kind),
            Err(KernelError::Truncated)
        );
        assert_eq!(
            tree::parse_entry(b"100644 a", kind),
            Err(KernelError::Truncated)
        );
    }
    Ok(())
}

fn index_entry(path: &[u8], oid: Oid, stage: u8) -> Entry<'_> {
    Entry {
        stat: [1, 2, 3, 4, 5, 6, 0o100644, 8, 9, 10],
        oid,
        stage,
        assume_valid: false,
        intent_to_add: false,
        skip_worktree: false,
        path,
    }
}

#[test]
fn raw_index_high_flags_decode_independently() -> Result<(), KernelError> {
    for kind in [HashKind::Sha1, HashKind::Sha256] {
        for stage in 0u8..4 {
            for assume_valid in [false, true] {
                for extended in [false, true] {
                    // Length 0x101 exercises both bytes of the name-length field.
                    let stage_bits = [0x00, 0x10, 0x20, 0x30][usize::from(stage)];
                    let assume_bit = if assume_valid { 0x80 } else { 0 };
                    let extended_bit = if extended { 0x40 } else { 0 };
                    let mut wire = b"DIRC\0\0\0\x03\0\0\0\x01".to_vec();
                    let start = wire.len();
                    wire.extend_from_slice(&[0; 24]);
                    wire.extend_from_slice(&0o100644u32.to_be_bytes());
                    wire.resize(start + 40 + kind.byte_len(), 0);
                    wire.extend_from_slice(&[stage_bits | assume_bit | extended_bit | 1, 1]);
                    if extended {
                        wire.extend_from_slice(&[0x40, 0]);
                    }
                    wire.resize(wire.len() + 0x101, b'a');
                    let padding = 8 - (wire.len() - start) % 8;
                    wire.resize(wire.len() + padding + kind.byte_len(), 0);

                    let decoded = index::decode(&wire, kind)?;
                    assert_eq!(decoded.entries.len(), 1);
                    let entry = decoded.entries[0];
                    assert_eq!(entry.stage, stage);
                    assert_eq!(entry.assume_valid, assume_valid);
                    assert_eq!(entry.skip_worktree, extended);
                    assert_eq!(entry.path, &[b'a'; 0x101]);

                    let mut v2 = wire.clone();
                    v2[7] = 2;
                    if extended {
                        assert_eq!(
                            index::decode(&v2, kind),
                            Err(KernelError::InvalidIndexEntry)
                        );
                    } else {
                        assert_eq!(index::decode(&v2, kind)?.entries[0], entry);
                    }
                }
            }
        }
    }
    Ok(())
}

#[test]
fn index_stage_exclusivity_and_layout() -> Result<(), KernelError> {
    let long = [b'l'; 4100];
    for kind in [HashKind::Sha1, HashKind::Sha256] {
        let oid = Oid::from_bytes(kind, &[42; 32][..kind.byte_len()])?;
        let zero = Oid::from_bytes(kind, &[0; 32][..kind.byte_len()])?;
        for left in 0..=4 {
            for right in 0..=4 {
                let result = index::validate_order(&[
                    index_entry(b"a", oid, left),
                    index_entry(b"a", oid, right),
                ]);
                assert_eq!(result.is_ok(), left > 0 && left < right && right <= 3);
            }
        }
        for version in [Version::V2, Version::V3] {
            let mut entries = [
                index_entry(b"a", oid, 1),
                index_entry(b"a", oid, 3),
                index_entry(b"dir/\xff", oid, 0),
                index_entry(&long, oid, 0),
            ];
            entries[3].assume_valid = true;
            entries[3].skip_worktree = version == Version::V3;
            let body = index::encode_body(&entries, version, kind)?;
            let mut file = body.clone();
            file.extend_from_slice(b"TEST\0\0\0\x02ok");
            file.extend_from_slice(oid.as_bytes());
            let decoded = index::decode(&file, kind)?;
            assert_eq!(decoded.entries, entries);
            assert_eq!(decoded.version, version);
            assert_eq!(decoded.extensions, b"TEST\0\0\0\x02ok");
            assert_eq!(decoded.checksum, oid);
            index::verify_checksum(decoded.checksum, oid)?;
            index::verify_checksum(zero, oid)?;
            assert_eq!(
                index::verify_checksum(oid, zero),
                Err(KernelError::InvalidIndexChecksum)
            );
            file[body.len()] = b'l';
            assert_eq!(
                index::decode(&file, kind),
                Err(KernelError::UnsupportedIndexExtension)
            );

            let mut file = body;
            file.extend_from_slice(zero.as_bytes());
            let full = file.len();
            for length in [0, 4, 12, 25, full - 1] {
                assert!(
                    index::decode(&file[..length], kind).is_err(),
                    "{length} of {full}"
                );
            }
            file[12 + 40 + kind.byte_len() + 2 + 1] = 1;
            assert_eq!(
                index::decode(&file, kind),
                Err(KernelError::InvalidIndexEntry)
            );
        }
    }
    Ok(())
}

#[test]
fn exhaustive_small_dags_match_transitive_closure() -> Result<(), KernelError> {
    // Exhaust all 5-node DAGs in a fixed topological numbering, using a
    // non-monotonic relabeling so the ordinal order is not topological.
    let labels = [2, 4, 0, 3, 1];
    for edges in 0u16..1024 {
        let mut direct = [[false; 5]; 5];
        let mut bit = 0;
        for child in 0..5 {
            for parent in 0..child {
                direct[labels[child]][labels[parent]] = (edges >> bit) & 1 == 1;
                bit += 1;
            }
        }
        let mut offsets = vec![0];
        let mut parents = Vec::new();
        for row in direct {
            for (parent, present) in row.into_iter().enumerate() {
                if present {
                    parents.push(parent);
                }
            }
            offsets.push(parents.len());
        }
        let dag = Dag::new(&offsets, &parents)?;
        let mut closure = direct;
        for (node, row) in closure.iter_mut().enumerate() {
            row[node] = true;
        }
        for middle in 0..5 {
            let via = closure[middle];
            for row in &mut closure {
                if row[middle] {
                    for (dest, present) in row.iter_mut().zip(via) {
                        *dest |= present;
                    }
                }
            }
        }
        for left in 0..5 {
            assert_eq!(
                dag.reachable_count(left)?,
                closure[left].iter().filter(|&&yes| yes).count()
            );
            for right in 0..5 {
                assert_eq!(dag.is_ancestor(right, left)?, closure[left][right]);
                let common = |node| closure[left][node] && closure[right][node];
                let expected: Vec<_> = (0..5)
                    .filter(|&node| {
                        common(node)
                            && !(0..5)
                                .any(|other| other != node && common(other) && closure[other][node])
                    })
                    .collect();
                assert_eq!(
                    dag.merge_base_all(left, right)?,
                    expected,
                    "edges {edges}, {left}, {right}"
                );
            }
        }
    }
    for mark in 0u8..=255 {
        assert_eq!(reached_from_both(mark), mark % 4 == 3);
    }
    Ok(())
}

#[test]
fn dag_rejects_invalid_inputs_and_handles_long_chains() -> Result<(), KernelError> {
    for (offsets, parents) in [([0, 1, 2], [1, 0]), ([0, 1, 2], [0, 1])] {
        assert!(matches!(
            Dag::new(&offsets, &parents),
            Err(KernelError::Cycle)
        ));
    }
    assert!(matches!(
        Dag::new(&[0, 1], &[1]),
        Err(KernelError::InvalidGraph)
    ));
    assert!(matches!(
        Dag::new(&[0, 2, 1], &[0]),
        Err(KernelError::InvalidGraph)
    ));
    assert!(matches!(Dag::new(&[], &[]), Err(KernelError::InvalidGraph)));
    assert_eq!(
        Dag::new(&[0], &[])?.reachable_count(0),
        Err(KernelError::InvalidGraph)
    );
    assert_eq!(Dag::new(&[0, 0, 2], &[0, 0])?.reachable_count(1)?, 2);
    let offsets: Vec<_> = core::iter::once(0).chain(0..=20_000).collect();
    let parents: Vec<_> = (0..20_000).collect();
    let dag = Dag::new(&offsets, &parents)?;
    assert_eq!(dag.reachable_count(20_000)?, 20_001);
    assert_eq!(dag.merge_base_all(10_000, 20_000)?, vec![10_000]);
    Ok(())
}

#[test]
fn named_ref_head_lock_tracks_both_publication_options() -> Result<(), KernelError> {
    let name = b"refs/heads/main";
    let new = Oid::Sha1([2; 20]);
    for (log, require_head_target, expect_head_lock) in [
        (false, false, false),
        (true, false, true),
        (false, true, true),
        (true, true, true),
    ] {
        let effects = plan(
            true,
            HashKind::Sha1,
            &[],
            Publication::Ref {
                name,
                expected: None,
                new,
                log,
                require_head_target,
            },
        )?;
        if expect_head_lock {
            assert_eq!(effects[2], Effect::AcquireHeadLock);
            assert_eq!(
                effects[3],
                Effect::ReadHeadTarget {
                    name,
                    require_match: require_head_target
                }
            );
            assert_eq!(effects.last(), Some(&Effect::ReleaseHeadLock));
        } else {
            assert_eq!(effects[2], Effect::AcquireTargetLock(Target::Ref(name)));
            assert_eq!(
                effects.last(),
                Some(&Effect::SyncTargetDirectory(Target::Ref(name)))
            );
        }
        assert_eq!(
            effects.contains(&Effect::AppendAndSyncHeadReflogIfMatched { old: None, new }),
            log
        );
    }
    Ok(())
}

#[test]
fn write_effects_obey_lifecycle_at_every_prefix() -> Result<(), KernelError> {
    let old = Oid::Sha1([1; 20]);
    let new = Oid::Sha1([2; 20]);
    let name = b"refs/heads/main";
    let objects = [ObjectAction::Install(new), ObjectAction::Require(old)];
    for publication in [
        Publication::Index { expected: None },
        Publication::DetachedHead {
            expected: Some(old),
            new,
            log: true,
        },
        Publication::Ref {
            name,
            expected: Some(old),
            new,
            log: true,
            require_head_target: true,
        },
        Publication::Ref {
            name,
            expected: None,
            new,
            log: true,
            require_head_target: false,
        },
        Publication::Ref {
            name,
            expected: Some(old),
            new,
            log: false,
            require_head_target: false,
        },
    ] {
        let effects = plan(true, HashKind::Sha1, &objects, publication)?;
        assert_eq!(effects[0], Effect::Preflight);
        for cut in 0..=effects.len() {
            let (
                mut installed,
                mut durable,
                mut head,
                mut target,
                mut cas,
                mut written,
                mut confirmed,
                mut renamed,
                mut synced,
            ) = (false, false, false, None, false, false, false, false, false);
            for effect in &effects[..cut] {
                match *effect {
                    Effect::Preflight => assert!(!installed),
                    Effect::InstallObject(id) => {
                        assert_eq!(id, new);
                        assert!(target.is_none() && !head);
                        installed = true;
                    }
                    Effect::RequireDurableObject(id) => {
                        assert!(!head && target.is_none());
                        if id == new {
                            assert!(installed);
                            durable = true;
                        }
                    }
                    Effect::AcquireHeadLock => {
                        assert!(durable && target.is_none());
                        head = true;
                    }
                    Effect::ReadHeadTarget {
                        name: target_name, ..
                    } => {
                        assert!(head && target.is_none());
                        assert_eq!(target_name, name);
                    }
                    Effect::AcquireTargetLock(lock) => {
                        assert!(durable);
                        target = Some(lock);
                    }
                    Effect::CompareUnderLock { target: lock, .. } => {
                        assert_eq!(target, Some(lock));
                        cas = true;
                    }
                    Effect::WriteAndSyncLock { target: lock, .. } => {
                        assert_eq!(target, Some(lock));
                        assert!(cas);
                        written = true;
                    }
                    Effect::ConfirmLockOwnership(lock) => {
                        assert_eq!(target, Some(lock));
                        assert!(written);
                        confirmed = true;
                    }
                    Effect::AppendAndSyncReflog { target: lock, .. } => {
                        assert_eq!(target, Some(lock));
                        assert!(confirmed && !renamed);
                        assert!(!matches!(lock, Target::Ref(_)) || head);
                    }
                    Effect::AppendAndSyncHeadReflogIfMatched { .. } => {
                        assert!(head && confirmed && !renamed);
                    }
                    Effect::RenameOwnedLock(lock) => {
                        assert_eq!(target, Some(lock));
                        assert!(confirmed && durable);
                        renamed = true;
                    }
                    Effect::SyncTargetDirectory(lock) => {
                        assert_eq!(target, Some(lock));
                        assert!(renamed);
                        synced = true;
                    }
                    Effect::ReleaseHeadLock => {
                        assert!(head && synced);
                        head = false;
                    }
                }
            }
            if cut == effects.len() {
                assert!(synced && !head);
            }
        }
    }
    assert_eq!(
        plan(
            false,
            HashKind::Sha1,
            &objects,
            Publication::Index { expected: None }
        ),
        Err(KernelError::UnsupportedWrite)
    );
    assert_eq!(
        plan(
            true,
            HashKind::Sha256,
            &objects,
            Publication::Index { expected: None }
        ),
        Err(KernelError::InvalidOid)
    );
    assert_eq!(
        plan(
            true,
            HashKind::Sha1,
            &[],
            Publication::Ref {
                name: "refs/heads/\u{200c}.\u{200d}.\u{200c}".as_bytes(),
                expected: None,
                new,
                log: false,
                require_head_target: false,
            }
        ),
        Err(KernelError::InvalidPath)
    );
    Ok(())
}
