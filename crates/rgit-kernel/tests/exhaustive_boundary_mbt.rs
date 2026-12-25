//! Exhaustive byte-domain, arithmetic-boundary, truncation/corruption, and
//! deterministic model-based property tests across all `rgit-kernel` modules.
#![forbid(unsafe_code)]

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet, VecDeque};

use rgit_kernel::{
    KernelError, bundle,
    commit_graph::{self, Commit},
    config,
    dag::{Dag, reached_from_both},
    index::{self, Entry, Version},
    merge::{self, BlobPlan},
    object,
    oid::{HashKind, ObjectHeader, ObjectKind, Oid, hex_byte},
    pack, path, pktline, refname, reftable as rt, resolve_undo, ssh_argv, sshsig, transport,
    tree::{self, TreeEntry, TreeMode},
    write_plan,
};

#[derive(Clone, Copy)]
struct SplitMix64(u64);

impl SplitMix64 {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn range(&mut self, upper: usize) -> usize {
        (self.next() as usize) % upper
    }
}

fn make_oid(kind: HashKind, seed: u8) -> Result<Oid, KernelError> {
    let bytes = [seed; 32];
    Oid::from_bytes(kind, &bytes[..kind.byte_len()])
}

#[test]
fn exhaustive_256_byte_domain_sweep_across_all_kernel_predicates() {
    for b in 0u8..=255 {
        // bundle
        assert_eq!(bundle::capability_delimiter(b), b == b'=');
        assert_eq!(
            bundle::capability_key_byte(b),
            b.is_ascii_lowercase() || b == b'-'
        );
        assert_eq!(bundle::capability_value_byte(b), (33..=126).contains(&b));

        // commit_graph
        assert_eq!(commit_graph::direct_parent(b), b < 0x70);
        assert_eq!(commit_graph::index_high(b), b & 0x7f);
        assert_eq!(commit_graph::last_edge(b), b >= 0x80);

        // config
        assert_eq!(config::key_first_byte(b), b.is_ascii_alphabetic());
        assert_eq!(
            config::key_name_byte(b),
            b.is_ascii_alphanumeric() || b == b'-'
        );
        assert_eq!(
            config::section_name_byte(b),
            b.is_ascii_alphanumeric() || b == b'-' || b == b'.'
        );

        // dag
        assert_eq!(reached_from_both(b), b % 4 == 3);

        // merge
        assert_eq!(merge::binary_byte(b), b == 0);
        assert_eq!(merge::space_byte(b), matches!(b, 9..=13 | 32));
        let expected_choice = match b % 8 {
            1 | 3 | 4 | 5 | 7 => 0,
            2 | 6 => 1,
            _ => 2,
        };
        assert_eq!(merge::select_entry(b), expected_choice);

        // object
        assert_eq!(object::header_size_digit(b), b.is_ascii_digit());
        assert_eq!(
            object::identity_forbidden_byte(b),
            matches!(b, 0 | b'\n' | b'<' | b'>')
        );
        assert_eq!(
            object::reflog_message_byte(b),
            !matches!(b, 0 | b'\t' | b'\n' | b'\r' | b' ')
        );

        // oid
        let hex = hex_byte(b);
        assert_eq!(hex, format!("{b:02x}").as_bytes());

        // pack
        assert_eq!(pack::entry_type(b), (b >> 4) & 7);
        assert_eq!(pack::size_nibble(b), b & 15);
        assert_eq!(pack::varint_continues(b), b >= 128);
        assert_eq!(pack::varint_digit(b), b & 127);

        // path & refname
        assert_eq!(path::fold_ascii(b), b.to_ascii_lowercase());
        assert_eq!(
            refname::forbidden_byte(b),
            b <= 32 || b == 127 || b"~^:?*[\\".contains(&b)
        );

        // pktline
        let expected_pkt_hex = match b {
            b'0'..=b'9' => b - b'0',
            b'a'..=b'f' => b - b'a' + 10,
            b'A'..=b'F' => b - b'A' + 10,
            _ => 255,
        };
        assert_eq!(pktline::hex_digit(b), expected_pkt_hex);

        // resolve_undo
        assert_eq!(resolve_undo::field_terminator(b), b == 0);
        assert_eq!(resolve_undo::mode_digit(b), (b'0'..=b'7').contains(&b));

        // ssh_argv
        assert_eq!(ssh_argv::first_byte_allowed(b), b != b'-');
        assert_eq!(
            ssh_argv::name_byte(b),
            b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_')
        );
        assert_eq!(ssh_argv::path_byte(b), b >= 32 && b != 127);
        assert_eq!(ssh_argv::quote_byte(b), b == b'\'');

        // transport
        assert_eq!(
            transport::capability_key_byte(b),
            b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_')
        );
        assert_eq!(transport::server_option_byte(b), b != 0 && b != b'\n');
        assert_eq!(transport::shallow_revision_byte(b), b > 32 && b != 127);

        // tree
        assert_eq!(tree::mode_separator(b), b == b' ');
        assert_eq!(tree::name_terminator(b), b == 0);

        // write_plan
        assert_eq!(write_plan::needs_head_lock(b), (b & 0b11) != 0);
    }
}

#[test]
fn commit_graph_arithmetic_helpers_match_unbounded_specifications() {
    let edges = [
        0u64,
        1,
        2,
        1_879_048_190,
        1_879_048_191,
        1_879_048_192,
        2_147_483_647,
        2_147_483_648,
        2_147_483_649,
        u64::MAX - 1,
        u64::MAX,
    ];
    for a in edges {
        for b in edges {
            let sum = u128::from(a) + u128::from(b);
            let expected_layer = if sum < 1_879_048_192 { a + b } else { 0 };
            assert_eq!(
                commit_graph::checked_layer_end(a, b),
                expected_layer,
                "layer_end({a}, {b})"
            );
            assert_eq!(commit_graph::clamp_level(a, b), a.min(b));
            assert_eq!(
                commit_graph::select_offset(a, b),
                if a < 2_147_483_648 { a } else { b }
            );
        }
    }
}

#[test]
fn object_header_decimal_overflow_and_format_boundaries() -> Result<(), KernelError> {
    // Exact u64::MAX / usize::MAX boundary and u64::MAX + 1 overflow.
    let max_wire = format!("blob {}\0", usize::MAX);
    assert_eq!(
        ObjectHeader::parse(max_wire.as_bytes())?,
        (
            ObjectHeader {
                kind: ObjectKind::Blob,
                size: usize::MAX,
            },
            max_wire.len()
        )
    );
    let over_max = format!("blob {}\0", (usize::MAX as u128) + 1);
    assert_eq!(
        ObjectHeader::parse(over_max.as_bytes()),
        Err(KernelError::Overflow)
    );
    let ten_times = format!("commit {}0\0", usize::MAX / 10 + 1);
    assert_eq!(
        ObjectHeader::parse(ten_times.as_bytes()),
        Err(KernelError::Overflow)
    );
    for invalid in [
        b"".as_slice(),
        b" ",
        b"blob\0",
        b"blob 01\0",
        b"blob +1\0",
        b"blob 1a\0",
        b"BLOB 1\0",
        b"tree 12",
    ] {
        assert_eq!(
            ObjectHeader::parse(invalid),
            Err(KernelError::InvalidObjectHeader),
            "{invalid:?}"
        );
    }
    Ok(())
}

#[test]
fn commit_graph_round_trip_octopus_edges_and_truncation_matrix() -> Result<(), KernelError> {
    for hash in [HashKind::Sha1, HashKind::Sha256] {
        let mut commits: Vec<Commit> = Vec::new();
        for i in 0u8..8 {
            let mut id_bytes = [0u8; 32];
            id_bytes[0] = i + 1;
            id_bytes[1] = i.wrapping_mul(37);
            let id = Oid::from_bytes(hash, &id_bytes[..hash.byte_len()])?;
            let tree = make_oid(hash, 100 + i)?;
            let parents: Vec<Oid> = match i {
                0 => vec![],
                1 => vec![commits[0].id],
                2 => vec![commits[0].id, commits[1].id],
                // Octopus merge (4 parents) exercises EDGE chunk encoding/decoding.
                5 => vec![commits[0].id, commits[1].id, commits[2].id, commits[4].id],
                _ => vec![commits[usize::from(i - 1)].id],
            };
            // Exercise 34-bit timestamp high bits (bits 32..34) as well as skewed timestamps.
            let time = if i == 5 {
                (3u64 << 32) | 0x1234_5678
            } else {
                1_700_000_000 + u64::from(8 - i)
            };
            commits.push(Commit {
                id,
                tree,
                parents,
                time,
            });
        }
        commits.sort_by_key(|c| c.id);
        let encoded = commit_graph::encode(hash, &commits)?;
        let decoded = commit_graph::decode(hash, &encoded)?;
        assert_eq!(decoded.commits, commits);
        assert_eq!(decoded.generations.len(), commits.len());

        // Wrong hash kind must fail cleanly.
        let other_hash = match hash {
            HashKind::Sha1 => HashKind::Sha256,
            HashKind::Sha256 => HashKind::Sha1,
        };
        assert_eq!(
            commit_graph::decode(other_hash, &encoded),
            Err(KernelError::InvalidGraph)
        );

        // Every truncated prefix must return an error without panicking.
        for cut in 0..encoded.len() {
            assert!(
                commit_graph::decode(hash, &encoded[..cut]).is_err(),
                "{hash:?} prefix {cut} should fail"
            );
        }
    }
    Ok(())
}

#[test]
fn index_v2_v3_flags_stages_checksum_and_truncation_matrix() -> Result<(), KernelError> {
    for hash in [HashKind::Sha1, HashKind::Sha256] {
        let oid = make_oid(hash, 7)?;
        let zero_oid = make_oid(hash, 0)?;
        let other_oid = make_oid(hash, 8)?;
        let other_hash_oid = make_oid(
            match hash {
                HashKind::Sha1 => HashKind::Sha256,
                HashKind::Sha256 => HashKind::Sha1,
            },
            7,
        )?;

        assert_eq!(index::verify_checksum(oid, oid), Ok(()));
        assert_eq!(index::verify_checksum(zero_oid, oid), Ok(()));
        assert_eq!(
            index::verify_checksum(other_oid, oid),
            Err(KernelError::InvalidIndexChecksum)
        );
        assert_eq!(
            index::verify_checksum(other_hash_oid, oid),
            Err(KernelError::InvalidIndexChecksum)
        );

        let mut stat = [0u32; 10];
        stat[6] = 0o100644;
        // Include a path exceeding the 12-bit inline name length (4095 bytes).
        let long_name = format!("dir/{}", "x".repeat(4120));
        let entries = vec![
            Entry {
                stat,
                oid,
                stage: 0,
                assume_valid: true,
                skip_worktree: false,
                intent_to_add: false,
                path: b"a",
            },
            Entry {
                stat,
                oid,
                stage: 1,
                assume_valid: false,
                skip_worktree: false,
                intent_to_add: false,
                path: b"conflict",
            },
            Entry {
                stat,
                oid,
                stage: 2,
                assume_valid: false,
                skip_worktree: true,
                intent_to_add: false,
                path: b"conflict",
            },
            Entry {
                stat,
                oid,
                stage: 3,
                assume_valid: true,
                skip_worktree: false,
                intent_to_add: true,
                path: b"conflict",
            },
            Entry {
                stat,
                oid,
                stage: 0,
                assume_valid: false,
                skip_worktree: false,
                intent_to_add: false,
                path: long_name.as_bytes(),
            },
        ];

        // V2 refuses extended flags (skip_worktree / intent_to_add).
        assert_eq!(
            index::encode_body(&entries, Version::V2, hash),
            Err(KernelError::InvalidIndexEntry)
        );

        // V3 round-trips every flag, conflict stage, and >4095-byte path cleanly.
        let mut wire = index::encode_body(&entries, Version::V3, hash)?;
        wire.extend_from_slice(oid.as_bytes());
        let decoded = index::decode(&wire, hash)?;
        assert_eq!(decoded.version, Version::V3);
        assert_eq!(decoded.entries, entries);
        assert_eq!(decoded.checksum, oid);

        // Truncating at key offsets and every offset of a compact V2 index fails cleanly.
        let compact = [entries[0]];
        let mut compact_wire = index::encode_body(&compact, Version::V2, hash)?;
        compact_wire.extend_from_slice(oid.as_bytes());
        for cut in 0..compact_wire.len() {
            assert!(
                index::decode(&compact_wire[..cut], hash).is_err(),
                "{hash:?} compact index cut {cut}"
            );
        }
    }
    Ok(())
}

#[test]
fn tree_comparator_is_strict_total_order_and_rejects_malformed_wires() -> Result<(), KernelError> {
    let mut rng = SplitMix64(0x7ee0_0990);
    let modes = [
        TreeMode::File,
        TreeMode::Executable,
        TreeMode::Symlink,
        TreeMode::Tree,
        TreeMode::Gitlink,
    ];
    let alphabet = *b"a-.0_z";

    for hash in [HashKind::Sha1, HashKind::Sha256] {
        let oid = make_oid(hash, 3)?;
        let mut names = BTreeSet::new();
        while names.len() < 40 {
            let len = 1 + rng.range(6);
            let name: Vec<u8> = (0..len)
                .map(|_| alphabet[rng.range(alphabet.len())])
                .collect();
            if path::validate_component(&name).is_ok() {
                names.insert(name);
            }
        }
        let name_list: Vec<Vec<u8>> = names.into_iter().collect();
        let mut entries: Vec<TreeEntry<'_>> = name_list
            .iter()
            .enumerate()
            .map(|(i, name)| TreeEntry {
                mode: modes[i % modes.len()],
                name: name.as_slice(),
                oid,
            })
            .collect();

        // Check antisymmetry and irreflexivity over all pairs.
        for a in &entries {
            assert_eq!(tree::compare(a, a), Ordering::Equal);
            for b in &entries {
                assert_eq!(tree::compare(a, b), tree::compare(b, a).reverse());
            }
        }

        entries.sort_by(tree::compare);
        tree::validate_order(&entries)?;
        let encoded = tree::encode(&entries, hash)?;
        assert_eq!(tree::decode(&encoded, hash)?, entries);
        assert!(tree::decode(&encoded[..encoded.len() - 1], hash).is_err());
    }
    Ok(())
}

#[test]
fn reftable_varint_and_block_truncation_boundaries() -> Result<(), rt::Error> {
    // Varint round-trip at every 64-bit boundary + overflow rejection.
    let mut buf = Vec::new();
    for bit in 0..64 {
        for v in [(1u64 << bit) - 1, 1u64 << bit, u64::MAX >> bit] {
            buf.clear();
            rt::put_varint(v, &mut buf);
            let (decoded, used) = rt::read_varint(&buf)?;
            assert_eq!(decoded, v);
            assert_eq!(used, buf.len());
            for cut in 0..buf.len() {
                assert!(rt::read_varint(&buf[..cut]).is_err(), "varint cut {cut}");
            }
        }
    }
    // 10 continuation bytes must overflow cleanly.
    assert_eq!(rt::read_varint(&[0xff; 10]), Err(rt::Error::Overflow));

    // Truncating an encoded ref block at every byte offset must fail cleanly.
    for hash in [rt::Hash::Sha1, rt::Hash::Sha256] {
        let header = rt::Header::unaligned(hash, 1, 2);
        let mut builder = rt::BlockBuilder::new(rt::BlockKind::Ref, header, false, 4096);
        let entries = [
            rt::Entry {
                key: b"HEAD".to_vec(),
                record: rt::Record::Ref {
                    update: 1,
                    value: rt::RefValue::Symbolic(b"refs/heads/main".to_vec()),
                },
            },
            rt::Entry {
                key: b"refs/heads/main".to_vec(),
                record: rt::Record::Ref {
                    update: 2,
                    value: rt::RefValue::Direct(vec![0xab; hash.width()]),
                },
            },
        ];
        for e in &entries {
            assert!(builder.push(e)?);
        }
        let block_bytes = builder.finish()?;
        let decoded = rt::Block::decode(&block_bytes, header, false)?;
        assert_eq!(decoded.into_entries(), entries);
        for cut in 0..block_bytes.len() {
            assert!(
                rt::Block::decode(&block_bytes[..cut], header, false).is_err(),
                "{hash:?} block cut {cut}"
            );
        }
    }
    Ok(())
}

#[test]
fn sshsig_envelope_and_armor_truncation_and_adversarial_inputs() -> Result<(), sshsig::Error> {
    for hash in [sshsig::Hash::Sha256, sshsig::Hash::Sha512] {
        let env = sshsig::Envelope {
            key: b"ssh-ed25519-key-blob",
            reserved: b"",
            hash,
            signature: b"signature-bytes-0123456789",
        };
        let wire = env.encode()?;
        let decoded = sshsig::decode(&wire)?;
        assert_eq!(decoded.key, env.key);
        assert_eq!(decoded.reserved, env.reserved);
        assert_eq!(decoded.hash, env.hash);
        assert_eq!(decoded.signature, env.signature);

        // Trailing byte fails with Framing; every prefix fails cleanly.
        let mut trailing = wire.clone();
        trailing.push(0);
        assert_eq!(
            sshsig::decode(&trailing).err(),
            Some(sshsig::Error::Framing)
        );
        for cut in 0..wire.len() {
            assert!(sshsig::decode(&wire[..cut]).is_err(), "sshsig cut {cut}");
        }

        // signed_data checks exact digest length.
        let digest_len = match hash {
            sshsig::Hash::Sha256 => 32,
            sshsig::Hash::Sha512 => 64,
        };
        assert!(env.signed_data(&vec![1; digest_len]).is_ok());
        assert_eq!(
            env.signed_data(&vec![1; digest_len - 1]),
            Err(sshsig::Error::Hash)
        );
        assert_eq!(
            env.signed_data(&vec![1; digest_len + 1]),
            Err(sshsig::Error::Hash)
        );

        let armored = sshsig::armor(&wire)?;
        assert_eq!(sshsig::unarmor(&armored)?, wire);
        for cut in 0..armored.len() - 1 {
            // Cutting off only the final trailing '\n' is accepted by unarmor; every earlier cut fails.
            assert!(sshsig::unarmor(&armored[..cut]).is_err(), "armor cut {cut}");
        }
    }
    assert_eq!(sshsig::armor(&[]), Err(sshsig::Error::Size));
    assert_eq!(
        sshsig::armor(&vec![0; sshsig::MAX_ARMOR / 2 + 1]),
        Err(sshsig::Error::Size)
    );
    assert_eq!(
        sshsig::unarmor(&vec![b'A'; sshsig::MAX_ARMOR + 1]),
        Err(sshsig::Error::Size)
    );
    Ok(())
}

/// Independent brute-force reachability oracle for DAG merge-base verification.
fn oracle_ancestors(adj: &[Vec<usize>], start: usize) -> Vec<bool> {
    let mut seen = vec![false; adj.len()];
    let mut queue = VecDeque::new();
    seen[start] = true;
    queue.push_back(start);
    while let Some(node) = queue.pop_front() {
        for &parent in &adj[node] {
            if !seen[parent] {
                seen[parent] = true;
                queue.push_back(parent);
            }
        }
    }
    seen
}

fn oracle_merge_bases(adj: &[Vec<usize>], left: usize, right: usize) -> Vec<usize> {
    let from_left = oracle_ancestors(adj, left);
    let from_right = oracle_ancestors(adj, right);
    let common: Vec<usize> = (0..adj.len())
        .filter(|&n| from_left[n] && from_right[n])
        .collect();
    let mut bases = Vec::new();
    for &cand in &common {
        // cand is a best common ancestor iff no *other* common ancestor can reach cand.
        let dominated = common
            .iter()
            .any(|&other| other != cand && oracle_ancestors(adj, other)[cand]);
        if !dominated {
            bases.push(cand);
        }
    }
    bases
}

#[test]
fn seeded_dag_mbt_matches_brute_force_reachability_and_detects_cycles() -> Result<(), KernelError> {
    // Empty graph and malformed offset/parent invariants.
    let empty = Dag::new(&[0], &[])?;
    assert_eq!(empty.is_ancestor(0, 0), Err(KernelError::InvalidGraph));
    assert_eq!(Dag::new(&[], &[]).err(), Some(KernelError::InvalidGraph));
    assert_eq!(Dag::new(&[1], &[]).err(), Some(KernelError::InvalidGraph));
    assert_eq!(
        Dag::new(&[0, 2, 1], &[0, 0]).err(),
        Some(KernelError::InvalidGraph)
    );
    assert_eq!(
        Dag::new(&[0, 1], &[1]).err(),
        Some(KernelError::InvalidGraph)
    );

    // Self-loop and 3-cycle are rejected with Cycle.
    assert_eq!(Dag::new(&[0, 1], &[0]).err(), Some(KernelError::Cycle));
    assert_eq!(
        Dag::new(&[0, 1, 2, 3], &[1, 2, 0]).err(),
        Some(KernelError::Cycle)
    );

    let mut rng = SplitMix64(0xda60_0990);
    for case in 0..160usize {
        let nodes = 2 + rng.range(15);
        // Generate a random topological permutation so edges can point in any index direction.
        let mut perm: Vec<usize> = (0..nodes).collect();
        for i in (1..nodes).rev() {
            let j = rng.range(i + 1);
            perm.swap(i, j);
        }
        let mut adj = vec![Vec::new(); nodes];
        for i in 0..nodes {
            for j in (i + 1)..nodes {
                if rng.range(4) == 0 {
                    adj[perm[i]].push(perm[j]);
                    // Occasionally duplicate an edge to verify duplicate-edge tolerance.
                    if rng.range(8) == 0 {
                        adj[perm[i]].push(perm[j]);
                    }
                }
            }
        }
        let mut offsets = Vec::with_capacity(nodes + 1);
        let mut parents = Vec::new();
        offsets.push(0);
        for list in &adj {
            parents.extend_from_slice(list);
            offsets.push(parents.len());
        }
        let dag = Dag::new(&offsets, &parents)?;
        for a in 0..nodes {
            let reach = oracle_ancestors(&adj, a);
            let expected_count = reach.iter().filter(|&&r| r).count();
            assert_eq!(
                dag.reachable_count(a)?,
                expected_count,
                "case {case} node {a}"
            );
            assert_eq!(dag.merge_base_all(a, a)?, vec![a], "case {case} self {a}");
            for (b, &is_anc) in reach.iter().enumerate() {
                assert_eq!(dag.is_ancestor(b, a)?, is_anc, "case {case} ({b}, {a})");
                if b > a {
                    let expected = oracle_merge_bases(&adj, a, b);
                    assert_eq!(dag.merge_base_all(a, b)?, expected, "case {case} ({a},{b})");
                    assert_eq!(
                        dag.merge_base_all(b, a)?,
                        expected,
                        "case {case} sym ({b},{a})"
                    );
                }
            }
        }
    }
    Ok(())
}

#[test]
fn seeded_three_way_blob_merge_obeys_algebraic_and_binary_invariants()
-> Result<(), merge::MergeError> {
    let mut rng = SplitMix64(0x9e36_0990);
    let lines: [&[u8]; 6] = [
        b"alpha\n",
        b"beta\n",
        b"gamma\n",
        b"delta\r\n",
        b"eps",
        b"\n",
    ];
    for _ in 0..150 {
        let make_doc = |rng: &mut SplitMix64| {
            let count = rng.range(7);
            let mut out = Vec::new();
            for _ in 0..count {
                out.extend_from_slice(lines[rng.range(lines.len())]);
            }
            out
        };
        let base = make_doc(&mut rng);
        let ours = make_doc(&mut rng);
        let theirs = make_doc(&mut rng);

        // Algebraic identities hold for all non-binary text inputs.
        assert_eq!(
            merge::merge_blob(&base, &ours, &ours, b"O", b"T")?,
            BlobPlan::Clean(ours.clone())
        );
        assert_eq!(
            merge::merge_blob(&base, &base, &theirs, b"O", b"T")?,
            BlobPlan::Clean(theirs.clone())
        );
        assert_eq!(
            merge::merge_blob(&base, &ours, &base, b"O", b"T")?,
            BlobPlan::Clean(ours.clone())
        );

        // Injecting NUL into a divergent side always classifies as BinaryConflict.
        let mut bin_ours = ours.clone();
        bin_ours.push(0);
        bin_ours.extend_from_slice(b"ours-bin");
        let mut bin_theirs = theirs.clone();
        bin_theirs.extend_from_slice(b"theirs-div");
        if bin_ours != bin_theirs && base != bin_ours && base != bin_theirs {
            assert_eq!(
                merge::merge_blob(&base, &bin_ours, &bin_theirs, b"O", b"T")?,
                BlobPlan::BinaryConflict
            );
        }
    }
    Ok(())
}

#[test]
fn resolve_undo_rejects_empty_nul_paths_and_invalid_modes_for_both_hashes()
-> Result<(), KernelError> {
    for hash in [HashKind::Sha1, HashKind::Sha256] {
        let id = make_oid(hash, 5)?;
        let bad_cases = [
            resolve_undo::Record {
                path: vec![],
                stages: [None, Some((0o100644, id)), None],
            },
            resolve_undo::Record {
                path: b"a\0b".to_vec(),
                stages: [None, Some((0o100644, id)), None],
            },
        ];
        for rec in bad_cases {
            assert_eq!(
                resolve_undo::encode(&[rec], hash),
                Err(KernelError::InvalidPath)
            );
        }
        let bad_modes = [0u32, 0o1_000_000];
        for mode in bad_modes {
            let rec = resolve_undo::Record {
                path: b"file".to_vec(),
                stages: [Some((mode, id)), None, None],
            };
            assert_eq!(
                resolve_undo::encode(&[rec], hash),
                Err(KernelError::InvalidIndexEntry)
            );
        }
        let empty_rec = resolve_undo::Record {
            path: b"file".to_vec(),
            stages: [None, None, None],
        };
        assert_eq!(
            resolve_undo::encode(&[empty_rec], hash),
            Err(KernelError::InvalidIndexOrder)
        );

        // Verify map-model equivalence over seeded upsert / take_record sequences.
        let mut rng = SplitMix64(0x4e0c_0990);
        let mut records = Vec::new();
        let mut oracle = BTreeMap::new();
        let keys: [&[u8]; 8] = [b"a", b"b", b"c/d", b"c/e", b"m", b"x", b"y", b"z"];
        for step in 0..80u8 {
            let key = keys[rng.range(keys.len())].to_vec();
            if rng.range(3) == 0 {
                let actual = resolve_undo::take_record(&mut records, &key);
                let expected = oracle.remove(&key);
                assert_eq!(actual, expected);
            } else {
                let rec = resolve_undo::Record {
                    path: key.clone(),
                    stages: [
                        Some((0o100644, make_oid(hash, step)?)),
                        None,
                        Some((0o100755, make_oid(hash, step.wrapping_add(1))?)),
                    ],
                };
                resolve_undo::upsert(&mut records, rec.clone());
                oracle.insert(key, rec);
            }
            let expected_vec: Vec<_> = oracle.values().cloned().collect();
            assert_eq!(records, expected_vec);
            let encoded = resolve_undo::encode(&records, hash)?;
            assert_eq!(resolve_undo::decode(&encoded, hash)?, expected_vec);
        }
    }
    Ok(())
}
