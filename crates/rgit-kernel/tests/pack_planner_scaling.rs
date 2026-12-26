//! Controlled `n / 2n / 4n` scaling audit (`rgit-scaling-audit`) with deterministic
//! operation counters proving linear / near-linear scaling (zero `O(n²)` cliffs) across:
//! 1. Repetitive JSON/JSONL & all-zero blobs in `encode_blob_delta` / `PreparedBase`.
//! 2. Large binary Git trees (SHA-1 and SHA-256) in `encode_tree_delta`.
//! 3. Large groups in Kruskal MST + `O(N)` hierarchical hub contraction (`plan_group`).
//! 4. Large root-base sets in Stage 4 11-bit MSB radix-bucketed CSR inverted index
//!    (including both diverse keys and worst-case all-identical key collisions).
#![forbid(unsafe_code)]

use rgit_kernel::KernelError;
use rgit_kernel::oid::{HashKind, ObjectKind, Oid};
use rgit_kernel::pack::delta::{
    DeltaScratch, PreparedBase, apply_delta, encode_blob_delta_with_prepared_into,
    encode_tree_delta_into,
};
use rgit_kernel::pack::plan::{
    CrossPathConfig, CrossPathRoot, GroupMember, ObjectRole, RoleDepthBudgets,
    discover_cross_path_candidates, plan_group, sketch_object,
};
use rgit_kernel::tree::{self, TreeEntry, TreeMode};

fn assert_subquadratic_4x(label: &str, w1: usize, w2: usize, w4: usize, max_4x_ratio: usize) {
    assert!(w1 > 0, "{label}: n work must be nonzero");
    assert!(
        w2 >= w1,
        "{label}: 2n work ({w2}) unexpectedly < n work ({w1})"
    );
    assert!(
        w4 <= w1.saturating_mul(max_4x_ratio),
        "{label}: 4x input exploded from {w1} -> {w2} -> {w4} (ratio {:.2}x, budget {max_4x_ratio}x; quadratic would be ~16x)",
        w4 as f64 / w1 as f64
    );
}

fn oid(hash: HashKind, n: u32) -> Oid {
    let mut raw = [0u8; 32];
    raw[..4].copy_from_slice(&n.to_be_bytes());
    raw[4..8].copy_from_slice(&n.wrapping_mul(0x9e37_79b9).to_be_bytes());
    match hash {
        HashKind::Sha1 => {
            let mut b = [0u8; 20];
            b.copy_from_slice(&raw[..20]);
            Oid::Sha1(b)
        }
        HashKind::Sha256 => Oid::Sha256(raw),
    }
}

#[test]
fn scaling_all_zero_and_repetitive_blobs_in_delta_encoder() -> Result<(), KernelError> {
    let measure_all_zero = |n: usize| -> Result<usize, KernelError> {
        let mut base = vec![0u8; n];
        base[0] = b'A';
        base[n - 1] = b'B';
        let mut target = vec![0u8; n];
        target[0] = b'X';
        target[n - 1] = b'Y';
        // Break up into 250-byte runs with alternating sentinels (classic hash-chain trap).
        for pos in (250..n - 1).step_by(251) {
            base[pos] = b'1';
            target[pos] = b'2';
        }
        let mut scratch = DeltaScratch::new();
        let mut out = Vec::new();
        let ok = encode_blob_delta_with_prepared_into(
            &base,
            None,
            &target,
            target.len().saturating_add(1024),
            &mut scratch,
            &mut out,
        )?;
        assert!(ok);
        assert_eq!(apply_delta(&base, &out)?, target);
        let st = scratch.last_stats();
        Ok(st.index_entries_built + st.hash_probes + st.byte_comparisons)
    };

    let w1 = measure_all_zero(16_384)?;
    let w2 = measure_all_zero(32_768)?;
    let w4 = measure_all_zero(65_536)?;
    assert_subquadratic_4x("repetitive-zero-blob-delta", w1, w2, w4, 7);
    Ok(())
}

#[test]
fn scaling_jsonl_patience_anchors_with_interleaved_gaps_and_prepared_base()
-> Result<(), KernelError> {
    let measure_jsonl = |lines: usize| -> Result<(usize, usize), KernelError> {
        let mut base = Vec::new();
        let mut target_a = Vec::new();
        let mut target_b = Vec::new();
        for i in 0..lines {
            let line = format!(
                "{{\"id\":\"row-{i:06}\",\"payload\":\"deterministic-jsonl-field-{i:06}\"}}\n"
            );
            base.extend_from_slice(line.as_bytes());
            if i == 0 || i + 1 == lines || i % 10 == 5 {
                // Every 10th line becomes a ~70-byte unmatched gap between unique line anchors.
                let edited_a = format!(
                    "{{\"id\":\"mod-{i:06}\",\"payload\":\"edited-alpha-jsonl-field-{i:06}-extra\"}}\n"
                );
                let edited_b = format!(
                    "{{\"id\":\"alt-{i:06}\",\"payload\":\"edited-beta-jsonl-field-{i:06}-extra\"}}\n"
                );
                target_a.extend_from_slice(edited_a.as_bytes());
                target_b.extend_from_slice(edited_b.as_bytes());
            } else {
                target_a.extend_from_slice(line.as_bytes());
                target_b.extend_from_slice(line.as_bytes());
            }
        }

        let mut prep = PreparedBase::for_planned_children(2);
        let mut scratch = DeltaScratch::new();
        let mut out = Vec::new();

        assert!(encode_blob_delta_with_prepared_into(
            &base,
            Some(&mut prep),
            &target_a,
            target_a.len(),
            &mut scratch,
            &mut out,
        )?);
        assert_eq!(apply_delta(&base, &out)?, target_a);
        let st1 = scratch.last_stats();
        let work1 = st1.index_entries_built + st1.hash_probes + st1.byte_comparisons;

        assert!(encode_blob_delta_with_prepared_into(
            &base,
            Some(&mut prep),
            &target_b,
            target_b.len(),
            &mut scratch,
            &mut out,
        )?);
        assert_eq!(apply_delta(&base, &out)?, target_b);
        let st2 = scratch.last_stats();
        let work2 = st2.index_entries_built + st2.hash_probes + st2.byte_comparisons;

        // Second child reuses the cached line index so it must do strictly less index-build work.
        assert!(
            st2.index_entries_built < st1.index_entries_built,
            "hub PreparedBase failed to avoid re-indexing on child 2 ({} vs {})",
            st2.index_entries_built,
            st1.index_entries_built
        );
        Ok((work1, work2))
    };

    // Start at 600 lines (~40 KiB, above the 32 KiB Patience line-anchor threshold).
    let (w1, r1) = measure_jsonl(600)?;
    let (w2, r2) = measure_jsonl(1_200)?;
    let (w4, r4) = measure_jsonl(2_400)?;
    assert_subquadratic_4x("jsonl-patience-interleaved-gaps-child1", w1, w2, w4, 7);
    assert_subquadratic_4x("jsonl-patience-interleaved-gaps-child2", r1, r2, r4, 7);
    Ok(())
}

#[test]
fn scaling_binary_tree_merge_diff_sha1_and_sha256() -> Result<(), KernelError> {
    for hash in [HashKind::Sha1, HashKind::Sha256] {
        let measure = |entries: usize| -> Result<usize, KernelError> {
            let names: Vec<Vec<u8>> = (0..entries)
                .map(|i| format!("entry-{i:06}.rs").into_bytes())
                .collect();
            let base_entries: Vec<TreeEntry<'_>> = names
                .iter()
                .enumerate()
                .map(|(i, name)| TreeEntry {
                    mode: if i.is_multiple_of(7) {
                        TreeMode::Tree
                    } else {
                        TreeMode::File
                    },
                    name: name.as_slice(),
                    oid: oid(hash, i as u32 + 1),
                })
                .collect();
            let target_entries: Vec<TreeEntry<'_>> = names
                .iter()
                .enumerate()
                .filter(|(i, _)| i % 20 != 3)
                .map(|(i, name)| TreeEntry {
                    mode: if i.is_multiple_of(7) {
                        TreeMode::Tree
                    } else {
                        TreeMode::File
                    },
                    name: name.as_slice(),
                    oid: if i.is_multiple_of(25) {
                        oid(hash, (i as u32) + 1_000_000)
                    } else {
                        oid(hash, i as u32 + 1)
                    },
                })
                .collect();

            let base = tree::encode(&base_entries, hash)?;
            let target = tree::encode(&target_entries, hash)?;
            let mut scratch = DeltaScratch::new();
            let mut out = Vec::new();
            assert!(encode_tree_delta_into(
                &base,
                &target,
                hash,
                target.len(),
                &mut scratch,
                &mut out,
            )?);
            assert_eq!(apply_delta(&base, &out)?, target);
            let st = scratch.last_stats();
            Ok(st.tree_entries_scanned + st.byte_comparisons)
        };

        let w1 = measure(500)?;
        let w2 = measure(1_000)?;
        let w4 = measure(2_000)?;
        assert_subquadratic_4x(&format!("tree-merge-diff-{hash:?}"), w1, w2, w4, 5);
    }
    Ok(())
}

#[test]
fn scaling_group_kruskal_mst_and_hub_contraction() -> Result<(), KernelError> {
    let measure = |n: usize| -> Result<(usize, usize), KernelError> {
        let mut members = Vec::with_capacity(n);
        let mut hist = Vec::with_capacity(n.saturating_sub(1));
        let mut line_buf = Vec::new();
        for i in 0..n {
            line_buf.clear();
            for j in 0..16 {
                let v = i.saturating_add(j);
                line_buf.extend_from_slice(format!("feature-line-{v:06}\n").as_bytes());
            }
            let role = match i {
                0 => ObjectRole::HeadBlob,
                1..=32 => ObjectRole::RecentBlob,
                _ => ObjectRole::General,
            };
            members.push(GroupMember {
                oid: oid(HashKind::Sha1, i as u32 + 1),
                sketch: sketch_object(ObjectKind::Blob, HashKind::Sha1, &line_buf),
                recency: i as u32,
                role,
            });
            if i > 0 {
                hist.push((i as u32, (i - 1) as u32));
            }
        }

        let plan = plan_group(&members, &hist, RoleDepthBudgets::default())?;
        assert_eq!(plan.dfs_order.len(), n);
        assert!(plan.stats.max_depth_observed <= 40);
        Ok((
            plan.stats.candidate_edges_scored,
            plan.stats.contraction_visits,
        ))
    };

    let (e1, c1) = measure(250)?;
    let (e2, c2) = measure(500)?;
    let (e4, c4) = measure(1_000)?;
    assert_subquadratic_4x("group-plan-candidate-edges", e1, e2, e4, 5);
    assert_subquadratic_4x("group-plan-contraction-visits", c1, c2, c4, 6);
    Ok(())
}

#[test]
fn scaling_stage4_radix_csr_index_diverse_and_all_colliding_keys() -> Result<(), KernelError> {
    // 1. Diverse keys crossing the 4096 radix-sort threshold (1500 -> 3000 -> 6000).
    let measure_diverse = |n: usize| -> Result<usize, KernelError> {
        let mut paths = Vec::with_capacity(n);
        let mut sketches = Vec::with_capacity(n);
        for i in 0..n {
            paths.push(format!("mod_{}/sub_{}/file_{}.rs", i % 64, i % 16, i % 32).into_bytes());
            let body = format!(
                "pub fn f_{}() -> usize {{ let x = {}; x + {} }}\n",
                i % 128,
                i % 32,
                i
            );
            sketches.push(sketch_object(
                ObjectKind::Blob,
                HashKind::Sha1,
                body.as_bytes(),
            ));
        }
        let roots: Vec<CrossPathRoot<'_>> = (0..n)
            .map(|i| CrossPathRoot {
                oid: oid(HashKind::Sha1, i as u32 + 1),
                sketch: sketches[i],
                path: paths[i].as_slice(),
                recency: i as u32,
                role: ObjectRole::General,
                subtree_height: 0,
                max_root_depth: 40,
            })
            .collect();
        let disc = discover_cross_path_candidates(&roots, CrossPathConfig::default())?;
        Ok(disc.stats.pair_comparisons)
    };

    let d1 = measure_diverse(1_500)?;
    let d2 = measure_diverse(3_000)?;
    let d4 = measure_diverse(6_000)?;
    assert_subquadratic_4x("stage4-radix-csr-diverse", d1, d2, d4, 5);

    // 2. Worst-case identical keys (every root shares the exact same path and sketch):
    //    must remain strictly linear (never O(n²) bucket explosion).
    let shared_sk = sketch_object(
        ObjectKind::Blob,
        HashKind::Sha1,
        b"identical content block repeated across every root base\nline 2\nline 3\nline 4\n",
    );
    let measure_colliding = |n: usize| -> Result<usize, KernelError> {
        let roots: Vec<CrossPathRoot<'_>> = (0..n)
            .map(|i| CrossPathRoot {
                oid: oid(HashKind::Sha1, i as u32 + 1),
                sketch: shared_sk,
                path: b"same/dir/same.json",
                recency: i as u32,
                role: ObjectRole::General,
                subtree_height: 0,
                max_root_depth: 40,
            })
            .collect();
        let disc = discover_cross_path_candidates(&roots, CrossPathConfig::default())?;
        Ok(disc.stats.pair_comparisons)
    };

    let c1 = measure_colliding(1_500)?;
    let c2 = measure_colliding(3_000)?;
    let c4 = measure_colliding(6_000)?;
    assert_subquadratic_4x("stage4-radix-csr-identical-collision", c1, c2, c4, 5);
    Ok(())
}
