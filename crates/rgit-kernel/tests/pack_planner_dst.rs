//! Deterministic Simulation Testing (DST) and state-machine boundary audit for
//! `rgit_kernel::pack::{delta, plan}`.
//!
//! Exercises planner state transitions, depth/role budget clamping, Stage-4 subtree-slack
//! hijack prevention, memory/hit budget caps, strictly AND-gated Bloom rejection,
//! parallel vs. sequential view-merge equivalence, hub-gated `PreparedBase`, and
//! hostile/corrupt delta streams.
#![forbid(unsafe_code)]

use rgit_kernel::KernelError;
use rgit_kernel::oid::{HashKind, ObjectKind, Oid};
use rgit_kernel::pack::delta::{
    COPY_SHORTHAND_LEN, DeltaScratch, HUB_PREPARED_MIN_CHILDREN, MAX_COPY_CHUNK, PreparedBase,
    apply_delta, apply_delta_bounded, decode_delta_header, encode_blob_delta,
    encode_blob_delta_with_prepared_into, encode_tree_delta,
};
use rgit_kernel::pack::plan::{
    CROSS_PATH_VIEWS, CommitDeltaGate, CrossPathConfig, CrossPathIndex, CrossPathProposal,
    CrossPathRoot, CrossPathViewScratch, EmissionNode, GroupMember, HybridSketch, NO_PARENT,
    ObjectRole, RoleDepthBudgets, SKETCH_LANES, accept_cross_path_edges, compute_emission_order,
    compute_subtree_bounds, discover_cross_path_candidates, plan_group, sketch_object,
    validate_delta_forest,
};

fn oid(n: u32) -> Oid {
    let mut b = [0u8; 20];
    b[..4].copy_from_slice(&n.to_be_bytes());
    Oid::Sha1(b)
}

#[test]
fn dst_role_depth_budgets_hold_across_hostile_chain_and_every_limit() -> Result<(), KernelError> {
    // 180-version linear chain with embedded HeadTree, HeadBlob, RecentBlob, and Commit nodes
    // placed deep inside the chain (worst-case positions where naive contraction leaves them deep).
    let n = 180usize;
    let mut members = Vec::with_capacity(n);
    let mut hist = Vec::with_capacity(n - 1);
    let mut body = Vec::new();
    for i in 0..n {
        body.extend_from_slice(format!("record-{i:04}-deterministic-content-line\n").as_bytes());
        let role = match i {
            50 | 120 => ObjectRole::HeadTree,
            60 | 130 => ObjectRole::HeadBlob,
            70 | 140 => ObjectRole::RecentBlob,
            80 | 150 => ObjectRole::Commit,
            _ => ObjectRole::General,
        };
        members.push(GroupMember {
            oid: oid(i as u32 + 1),
            sketch: sketch_object(ObjectKind::Blob, HashKind::Sha1, &body),
            recency: (n - i) as u32,
            role,
        });
        if i > 0 {
            hist.push((i as u32, (i - 1) as u32));
        }
    }

    for max_depth in [0u8, 1, 2, 3, 4, 5, 6, 10, 40, 255] {
        let budgets = RoleDepthBudgets::with_max_depth(max_depth);
        let plan = plan_group(&members, &hist, budgets)?;
        let roles: Vec<ObjectRole> = members.iter().map(|m| m.role).collect();
        let bounds = validate_delta_forest(&plan.parent, &roles, budgets)?;
        assert_eq!(bounds.depth, plan.depth);
        assert_eq!(bounds.subtree_height, plan.subtree_height);
        assert_eq!(bounds.max_root_depth, plan.max_root_depth);

        // Specifically verify every pinned role obeys its exact ceiling.
        for (i, m) in members.iter().enumerate() {
            let cap = budgets.limit_for(m.role);
            assert!(
                plan.depth[i] <= cap,
                "max_depth={max_depth} node={i} ({:?}): depth {} > cap {cap}",
                m.role,
                plan.depth[i]
            );
            assert!(
                usize::from(plan.depth[i]) + usize::from(plan.subtree_height[i])
                    <= usize::from(max_depth),
                "max_depth={max_depth} node={i}: depth+sub_h overflow"
            );
        }
    }
    Ok(())
}

#[test]
fn dst_stage4_subtree_slack_prevents_descendant_role_and_depth_hijack() -> Result<(), KernelError> {
    let budgets = RoleDepthBudgets::default(); // max=40, head_tree=0, head_blob=1, recent_blob=2, commit=4

    // Group A: General root (0) -> HeadBlob child (1).
    // Child (1) has depth 1 and cap 1, so root (0) has `max_root_depth = 0`!
    // Attaching root (0) to ANY Stage-4 base would push child (1) to depth 2 > 1.
    let bounds_a = compute_subtree_bounds(
        &[NO_PARENT, 0],
        &[ObjectRole::General, ObjectRole::HeadBlob],
        budgets,
    )?;
    assert_eq!(bounds_a.subtree_height[0], 1);
    assert_eq!(bounds_a.max_root_depth[0], 0);

    // Group B: General root (0) -> RecentBlob child (1).
    // Child (1) has cap 2, so root (0) has `max_root_depth = 1` (can attach at depth 1, NOT 2).
    let bounds_b = compute_subtree_bounds(
        &[NO_PARENT, 0],
        &[ObjectRole::General, ObjectRole::RecentBlob],
        budgets,
    )?;
    assert_eq!(bounds_b.subtree_height[0], 1);
    assert_eq!(bounds_b.max_root_depth[0], 1);

    // Group C: General root (0) with deep General chain of height 39 -> `max_root_depth = 1`.
    let mut parent_c = vec![NO_PARENT; 40];
    for (i, slot) in parent_c.iter_mut().enumerate().skip(1) {
        *slot = (i - 1) as u32;
    }
    let bounds_c = compute_subtree_bounds(&parent_c, &[ObjectRole::General; 40], budgets)?;
    assert_eq!(bounds_c.subtree_height[0], 39);
    assert_eq!(bounds_c.max_root_depth[0], 1);

    let sk = |sz: u32| HybridSketch {
        size: sz,
        feature_count: 10,
        lanes: [1; SKETCH_LANES],
        xor_fp: [0; 4],
        bloom: [u64::MAX; 4],
    };

    // Roots in descending size order:
    // 0: Base0 (size 5000, depth 0)
    // 1: Mid1 (size 4000, attaches to Base0 -> depth 1)
    // 2: RootA (size 3000, max_root_depth=0 because of HeadBlob child -> MUST reject Base0!)
    // 3: RootB (size 2000, max_root_depth=1 because of RecentBlob child -> MUST reject Mid1 at d=2, fallback to Base0 at d=1!)
    // 4: RootC (size 1000, subtree_height=39 -> MUST reject Mid1 at d=2 (2+39=41>40), accept Base0 at d=1 (1+39=40)!)
    // 5: HeadTreeRoot (size 500, role=HeadTree -> MUST reject all!)
    let roots = [
        CrossPathRoot {
            oid: oid(1),
            sketch: sk(5000),
            path: b"a/base0",
            recency: 0,
            role: ObjectRole::General,
            subtree_height: 0,
            max_root_depth: 40,
        },
        CrossPathRoot {
            oid: oid(2),
            sketch: sk(4000),
            path: b"b/mid1",
            recency: 1,
            role: ObjectRole::General,
            subtree_height: 0,
            max_root_depth: 40,
        },
        CrossPathRoot {
            oid: oid(3),
            sketch: sk(3000),
            path: b"c/root_a",
            recency: 2,
            role: ObjectRole::General,
            subtree_height: bounds_a.subtree_height[0],
            max_root_depth: bounds_a.max_root_depth[0],
        },
        CrossPathRoot {
            oid: oid(4),
            sketch: sk(2000),
            path: b"d/root_b",
            recency: 3,
            role: ObjectRole::General,
            subtree_height: bounds_b.subtree_height[0],
            max_root_depth: bounds_b.max_root_depth[0],
        },
        CrossPathRoot {
            oid: oid(5),
            sketch: sk(1000),
            path: b"e/root_c",
            recency: 4,
            role: ObjectRole::General,
            subtree_height: bounds_c.subtree_height[0],
            max_root_depth: bounds_c.max_root_depth[0],
        },
        CrossPathRoot {
            oid: oid(6),
            sketch: sk(500),
            path: b"f/head_tree",
            recency: 5,
            role: ObjectRole::HeadTree,
            subtree_height: 0,
            max_root_depth: 0,
        },
    ];

    let proposals = [
        // Mid1 attaches to Base0 (depth 1).
        CrossPathProposal {
            child: 1,
            base: 0,
            score: 900,
        },
        // RootA tries Base0 -> MUST be rejected (max_root_depth=0 protects HeadBlob child!).
        CrossPathProposal {
            child: 2,
            base: 0,
            score: 950,
        },
        // RootB prefers Mid1 (higher score, would put RootB at d=2 -> RecentBlob child at d=3 > 2),
        // fallback Base0 (lower score, puts RootB at d=1 -> RecentBlob child at d=2 <= 2!).
        CrossPathProposal {
            child: 3,
            base: 1,
            score: 999,
        },
        CrossPathProposal {
            child: 3,
            base: 0,
            score: 800,
        },
        // RootC prefers Mid1 (would exceed 40: 2+39=41), fallback Base0 (1+39=40 <= 40).
        CrossPathProposal {
            child: 4,
            base: 1,
            score: 999,
        },
        CrossPathProposal {
            child: 4,
            base: 0,
            score: 700,
        },
        // HeadTree tries Base0 -> MUST be rejected.
        CrossPathProposal {
            child: 5,
            base: 0,
            score: 999,
        },
        // Backward DAG proposal (Base0 -> Mid1) -> MUST be rejected as order violation.
        CrossPathProposal {
            child: 0,
            base: 1,
            score: 999,
        },
        // Self-loop -> MUST be rejected as order violation.
        CrossPathProposal {
            child: 1,
            base: 1,
            score: 999,
        },
    ];

    let acc = accept_cross_path_edges(&roots, &proposals, budgets)?;
    assert_eq!(acc.parent[0], NO_PARENT);
    assert_eq!(acc.parent[1], 0);
    assert_eq!(acc.depth[1], 1);
    assert_eq!(acc.parent[2], NO_PARENT, "HeadBlob descendant protected");
    assert_eq!(
        acc.parent[3], 0,
        "RootB must reject Mid1 (d=2) and fall back to Base0 (d=1)"
    );
    assert_eq!(acc.depth[3], 1);
    assert_eq!(
        acc.parent[4], 0,
        "RootC must reject Mid1 (2+39>40) and fall back to Base0 (1+39=40)"
    );
    assert_eq!(acc.depth[4], 1);
    assert_eq!(acc.parent[5], NO_PARENT, "HeadTree stays at depth 0");
    assert_eq!(acc.accepted_edges, 3);
    assert_eq!(acc.rejected_depth, 4);
    assert_eq!(acc.rejected_order, 2);
    Ok(())
}

#[test]
fn dst_cross_path_bloom_is_strictly_and_gated_and_budgets_are_exact() -> Result<(), KernelError> {
    // 1. Construct a pair where Bloom containment passes 100% (base Bloom is all-ones)
    //    but MinHash lanes and XOR-FP are maximally disjoint (hamming=256, jaccard=0).
    //    Strictly AND-gated Bloom MUST reject this pair!
    let base_full_bloom = HybridSketch {
        size: 10_000,
        feature_count: 100,
        lanes: [1; SKETCH_LANES],
        xor_fp: [0; 4],
        bloom: [u64::MAX; 4],
    };
    let child_disjoint = HybridSketch {
        size: 9_000,
        feature_count: 100,
        lanes: [2; SKETCH_LANES],
        xor_fp: [u64::MAX; 4],
        bloom: [0x00FF_00FF_00FF_00FF; 4],
    };
    // Give identical basename so view 0 definitely compares them!
    let roots_and_gate = [
        CrossPathRoot {
            oid: oid(1),
            sketch: base_full_bloom,
            path: b"dir_a/shared.json",
            recency: 0,
            role: ObjectRole::General,
            subtree_height: 0,
            max_root_depth: 40,
        },
        CrossPathRoot {
            oid: oid(2),
            sketch: child_disjoint,
            path: b"dir_b/shared.json",
            recency: 1,
            role: ObjectRole::General,
            subtree_height: 0,
            max_root_depth: 40,
        },
    ];
    let disc = discover_cross_path_candidates(&roots_and_gate, CrossPathConfig::default())?;
    assert!(
        disc.candidates[1].is_empty(),
        "Bloom-only match with zero Jaccard and max XOR distance must be rejected"
    );
    assert!(disc.stats.similarity_rejections > 0);

    // 2. Construct a pair where Bloom misses 100% (base bloom == 0, child bloom != 0)
    //    even with identical MinHash & XOR-FP -> Bloom rejection MUST reject FIRST!
    let base_zero_bloom = HybridSketch {
        size: 10_000,
        feature_count: 100,
        lanes: [7; SKETCH_LANES],
        xor_fp: [0x1234; 4],
        bloom: [0; 4],
    };
    let child_same_lsh = HybridSketch {
        size: 9_000,
        feature_count: 100,
        lanes: [7; SKETCH_LANES],
        xor_fp: [0x1234; 4],
        bloom: [u64::MAX; 4],
    };
    let roots_bloom_reject = [
        CrossPathRoot {
            oid: oid(10),
            sketch: base_zero_bloom,
            path: b"dir_a/same.json",
            recency: 0,
            role: ObjectRole::General,
            subtree_height: 0,
            max_root_depth: 40,
        },
        CrossPathRoot {
            oid: oid(11),
            sketch: child_same_lsh,
            path: b"dir_b/same.json",
            recency: 1,
            role: ObjectRole::General,
            subtree_height: 0,
            max_root_depth: 40,
        },
    ];
    let disc2 = discover_cross_path_candidates(&roots_bloom_reject, CrossPathConfig::default())?;
    assert!(disc2.candidates[1].is_empty());
    assert!(disc2.stats.bloom_rejections > 0);
    assert_eq!(disc2.stats.similarity_rejections, 0);

    // 3. Budget sweeps: memory_budget_bytes and max_total_hits (including < 19) never panic
    //    and strictly obey estimated_memory_bytes <= budget.
    let mut similar_roots = Vec::new();
    let payload: Vec<u8> = (0..200)
        .flat_map(|i| format!("export const item_{i} = \"val-{i}\";\n").into_bytes())
        .collect();
    let sk = sketch_object(ObjectKind::Blob, HashKind::Sha1, &payload);
    let paths: Vec<Vec<u8>> = (0..24)
        .map(|i| format!("pkg_{i}/index.ts").into_bytes())
        .collect();
    for (i, path) in paths.iter().enumerate() {
        let mut s = sk;
        s.size = (payload.len() as u32) + (24 - i as u32);
        similar_roots.push(CrossPathRoot {
            oid: oid(100 + i as u32),
            sketch: s,
            path: path.as_slice(),
            recency: i as u32,
            role: ObjectRole::General,
            subtree_height: 0,
            max_root_depth: 40,
        });
    }

    for &mem_budget in &[0usize, 1024, 30_000, 48_000, 128_000] {
        let res = discover_cross_path_candidates(
            &similar_roots,
            CrossPathConfig {
                top_k: 4,
                memory_budget_bytes: Some(mem_budget),
                ..CrossPathConfig::default()
            },
        )?;
        assert!(
            res.stats.estimated_memory_bytes <= mem_budget,
            "estimated {} exceeded budget {mem_budget}",
            res.stats.estimated_memory_bytes
        );
    }

    for &hit_cap in &[0usize, 1, 5, 10, 19, 25] {
        let res = discover_cross_path_candidates(
            &similar_roots,
            CrossPathConfig {
                top_k: 4,
                max_total_hits: Some(hit_cap),
                ..CrossPathConfig::default()
            },
        )?;
        assert!(
            res.stats.hits_accepted <= hit_cap,
            "hits {} exceeded cap {hit_cap}",
            res.stats.hits_accepted
        );
        if hit_cap > 0 {
            assert!(
                res.stats.hits_accepted > 0,
                "positive hit cap {hit_cap} (< 19 too!) must still admit hits"
            );
        }
    }

    // 4. Hit caps `0 < max_total_hits < 19` must still mark `budget_capped = true`
    //    when views `0..max_total_hits` yield zero hits and views `max_total_hits..19`
    //    are skipped with `view_hit_cap == 0`.
    let xor_only_a = HybridSketch {
        size: 10_000,
        feature_count: 100,
        lanes: [1; SKETCH_LANES],
        xor_fp: [0x1111_2222_3333_4444; 4],
        bloom: [u64::MAX; 4],
    };
    let xor_only_b = HybridSketch {
        size: 9_800,
        feature_count: 100,
        lanes: [2; SKETCH_LANES],
        xor_fp: [0x1111_2222_3333_4444; 4],
        bloom: [u64::MAX; 4],
    };
    let xor_only_roots = [
        CrossPathRoot {
            oid: oid(300),
            sketch: xor_only_a,
            path: b"alpha/one.bin",
            recency: 0,
            role: ObjectRole::General,
            subtree_height: 0,
            max_root_depth: 40,
        },
        CrossPathRoot {
            oid: oid(301),
            sketch: xor_only_b,
            path: b"omega/two.dat",
            recency: 1,
            role: ObjectRole::General,
            subtree_height: 0,
            max_root_depth: 40,
        },
    ];
    let xor_uncapped = discover_cross_path_candidates(&xor_only_roots, CrossPathConfig::default())?;
    assert!(
        xor_uncapped.stats.hits_accepted > 0,
        "views 11..18 should match identical XOR-FP"
    );
    assert!(!xor_uncapped.stats.budget_capped);
    let xor_small_cap = discover_cross_path_candidates(
        &xor_only_roots,
        CrossPathConfig {
            max_total_hits: Some(5),
            ..CrossPathConfig::default()
        },
    )?;
    assert_eq!(xor_small_cap.stats.hits_accepted, 0);
    assert!(
        xor_small_cap.stats.budget_capped,
        "skipped views with view_hit_cap == 0 must set budget_capped"
    );

    // 5. Generous `memory_budget_bytes` (e.g. 256 MiB) on 2 roots must NOT inflate
    //    `estimated_memory_bytes` to 256 MiB, uncapped builds still report bounded hit
    //    memory, and truncated `max_indexed_roots` retains exact length.
    let generous = CrossPathIndex::build(
        &xor_only_roots,
        CrossPathConfig {
            memory_budget_bytes: Some(256 * 1024 * 1024),
            ..CrossPathConfig::default()
        },
    )?;
    assert!(
        generous.estimated_memory_bytes() < 128 * 1024,
        "2-root generous budget estimate should stay bounded (~37 KiB), got {}",
        generous.estimated_memory_bytes()
    );
    let uncapped_idx = CrossPathIndex::build(&similar_roots, CrossPathConfig::default())?;
    assert_eq!(
        uncapped_idx.estimated_memory_bytes(),
        CrossPathIndex::build(
            &similar_roots,
            CrossPathConfig {
                memory_budget_bytes: Some(256 * 1024 * 1024),
                ..CrossPathConfig::default()
            }
        )?
        .estimated_memory_bytes()
    );
    let truncated_idx = CrossPathIndex::build(
        &similar_roots,
        CrossPathConfig {
            max_indexed_roots: Some(4),
            ..CrossPathConfig::default()
        },
    )?;
    assert_eq!(truncated_idx.indexed_count(), 4);
    assert_eq!(truncated_idx.canon_to_input().len(), 4);
    assert!(truncated_idx.was_budget_capped());

    // 6. Parallel / reversed view scan order produces bit-for-bit identical candidates as sequential.
    let idx = CrossPathIndex::build(&similar_roots, CrossPathConfig::default())?;
    let seq = discover_cross_path_candidates(&similar_roots, CrossPathConfig::default())?;
    let mut rev_hits = Vec::with_capacity(CROSS_PATH_VIEWS);
    let mut scratch = CrossPathViewScratch::new();
    for vid in (0..CROSS_PATH_VIEWS).rev() {
        let (hits, _) = idx.scan_view(vid, &mut scratch)?;
        rev_hits.push(hits);
    }
    let merged_rev = idx.merge_view_hits(&rev_hits)?;
    assert_eq!(merged_rev, seq.candidates);
    Ok(())
}

#[test]
fn dst_commit_gate_emission_order_and_delta_boundaries() -> Result<(), KernelError> {
    // CommitDeltaGate boundary sweep.
    let gate = CommitDeltaGate::default();
    for full in [0usize, 95, 96, 127, 128, 383, 384, 400, 10_000, usize::MAX] {
        assert!(!gate.accepts(full, full));
        if full >= 96 {
            let max_delta = full - (full / 4).max(96);
            // Check exact boundary around 25% & 96B without overflow.
            let ok = gate.accepts(full, max_delta);
            let saved = full - max_delta;
            assert_eq!(
                ok,
                saved >= 96 && (saved as u128) * 10_000 >= (full as u128) * 2500
            );
        }
    }

    // Emission order enforces Commits -> Tags -> Trees -> Blobs, rejects cross-kind
    // delta parent edges, and rejects cycles.
    let nodes = [
        EmissionNode {
            oid: oid(1),
            kind: ObjectKind::Blob,
            recency: 0,
            role: ObjectRole::HeadBlob,
        },
        EmissionNode {
            oid: oid(2),
            kind: ObjectKind::Tree,
            recency: 0,
            role: ObjectRole::HeadTree,
        },
        EmissionNode {
            oid: oid(3),
            kind: ObjectKind::Tag,
            recency: 0,
            role: ObjectRole::General,
        },
        EmissionNode {
            oid: oid(4),
            kind: ObjectKind::Commit,
            recency: 0,
            role: ObjectRole::Commit,
        },
    ];
    let order = compute_emission_order(&nodes, &[NO_PARENT; 4])?;
    assert_eq!(order, vec![3, 2, 1, 0]);
    // Cross-kind parent edges (Blob->Tree, Tree->Tag, Tag->Commit, Commit->Blob) MUST fail.
    assert_eq!(
        compute_emission_order(&nodes, &[1, NO_PARENT, NO_PARENT, NO_PARENT]),
        Err(KernelError::InvalidGraph)
    );
    assert_eq!(
        compute_emission_order(&nodes, &[NO_PARENT, 2, NO_PARENT, NO_PARENT]),
        Err(KernelError::InvalidGraph)
    );
    assert_eq!(
        compute_emission_order(&nodes, &[NO_PARENT, NO_PARENT, 3, NO_PARENT]),
        Err(KernelError::InvalidGraph)
    );
    assert_eq!(
        compute_emission_order(&nodes, &[NO_PARENT, NO_PARENT, NO_PARENT, 0]),
        Err(KernelError::InvalidGraph)
    );
    // Same-kind 2-cycle and self-loop MUST fail with `KernelError::Cycle`.
    let same_kind = [
        EmissionNode {
            oid: oid(10),
            kind: ObjectKind::Blob,
            recency: 0,
            role: ObjectRole::General,
        },
        EmissionNode {
            oid: oid(11),
            kind: ObjectKind::Blob,
            recency: 1,
            role: ObjectRole::General,
        },
    ];
    assert_eq!(
        compute_emission_order(&same_kind, &[1, 0]),
        Err(KernelError::Cycle)
    );
    assert_eq!(
        compute_emission_order(&same_kind, &[0, NO_PARENT]),
        Err(KernelError::Cycle)
    );
    assert_eq!(
        compute_emission_order(&nodes, &[99, NO_PARENT, NO_PARENT, NO_PARENT]),
        Err(KernelError::InvalidGraph)
    );

    // Hub-gating boundary on PreparedBase (0, 1 disabled; >= 2 enabled), plus
    // mismatched-base-length safety guard (returns InvalidPackDelta, never panics).
    for children in 0..=5u32 {
        let prep = PreparedBase::for_planned_children(children);
        assert_eq!(prep.is_enabled(), children >= HUB_PREPARED_MIN_CHILDREN);
    }
    let base_ok: Vec<u8> = (0..1024u32)
        .flat_map(|i| format!("k{i:04}=val_{i:04}\n").into_bytes())
        .collect();
    let mut tgt_ok = base_ok.clone();
    tgt_ok[0] ^= 1;
    let last_idx = tgt_ok.len() - 1;
    tgt_ok[last_idx] ^= 1;
    let mut prep_guard = PreparedBase::for_planned_children(2);
    let mut scratch_guard = DeltaScratch::new();
    let mut delta_guard = Vec::new();
    assert!(encode_blob_delta_with_prepared_into(
        &base_ok,
        Some(&mut prep_guard),
        &tgt_ok,
        tgt_ok.len(),
        &mut scratch_guard,
        &mut delta_guard,
    )?);
    assert_eq!(
        encode_blob_delta_with_prepared_into(
            &base_ok[..32],
            Some(&mut prep_guard),
            &tgt_ok,
            tgt_ok.len(),
            &mut scratch_guard,
            &mut delta_guard,
        ),
        Err(KernelError::InvalidPackDelta)
    );

    // Delta varint overflow at shift 63 / 70 and huge multi-chunk COPY (> 16 MiB - 1).
    let mut bad_varint = vec![0x80u8; 9];
    bad_varint.push(0x02); // shift=63, digit=2 overflows u64
    assert_eq!(
        decode_delta_header(&bad_varint),
        Err(KernelError::InvalidPackVarint)
    );

    // Multi-chunk COPY test (> MAX_COPY_CHUNK = 16 MiB - 1 -> emits 2 COPY opcodes!).
    let huge_len = MAX_COPY_CHUNK + COPY_SHORTHAND_LEN + 17;
    let huge = vec![0x3Cu8; huge_len];
    let mut scratch = DeltaScratch::new();
    let mut out = Vec::new();
    assert!(encode_blob_delta_with_prepared_into(
        &huge,
        None,
        &huge,
        64,
        &mut scratch,
        &mut out,
    )?);
    assert!(scratch.last_stats().emitted_ops >= 2);
    assert_eq!(apply_delta_bounded(&huge, &out, huge_len)?, huge);

    // Verify tree delta & blob delta reject empty base/target gracefully.
    assert_eq!(encode_blob_delta(b"short", b"short", 64)?, None);
    assert_eq!(
        encode_tree_delta(b"", b"100644 a\0", HashKind::Sha1, 64)?,
        None
    );
    assert_eq!(
        apply_delta(b"0123456789abcdef", b"\x10\x01\x01x\x01y"),
        Err(KernelError::InvalidPackDelta)
    );
    Ok(())
}
