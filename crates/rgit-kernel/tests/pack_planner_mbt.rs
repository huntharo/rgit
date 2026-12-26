//! Model-based testing (MBT) and independent oracles for `rgit_kernel::pack::{delta, plan}`.
//!
//! Proves:
//! 1. Delta round-trip fidelity (`apply_delta(base, encode_blob_delta(base, target)) == target`
//!    and `apply_delta(base, encode_tree_delta(base, target, hash)) == target`) across random,
//!    adversarial, repetitive, and binary inputs for both SHA-1 (20B) and SHA-256 (32B),
//!    including black-box C Git tree fixtures.
//! 2. Planner graph invariants across randomized multi-group + Stage-4 cross-path graphs:
//!    zero cycles, strict base-before-target emission, `depth(node) <= role_budget(node) <= max_depth`
//!    for EVERY node including every descendant of Stage-4 re-parented roots.
//! 3. Exact bit-for-bit permutation invariance under arbitrary input permutations of group
//!    members, history edges, cross-path roots, proposals, and emission nodes.
#![forbid(unsafe_code)]

use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};

use rgit_kernel::KernelError;
use rgit_kernel::oid::{HashKind, ObjectKind, Oid};
use rgit_kernel::pack::delta::{
    DeltaScratch, PreparedBase, apply_delta, apply_delta_bounded, encode_blob_delta,
    encode_blob_delta_with_options_into, encode_delta, encode_tree_delta,
};
use rgit_kernel::pack::plan::{
    CrossPathConfig, CrossPathProposal, CrossPathRoot, EmissionNode, GroupMember, NO_PARENT,
    ObjectRole, RoleDepthBudgets, accept_cross_path_edges, compute_emission_order,
    compute_subtree_bounds, discover_cross_path_candidates, normalize_version_path, plan_group,
    sketch_object, validate_delta_forest,
};
use rgit_kernel::tree::{self, TreeEntry, TreeMode};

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

    fn shuffle<T>(&mut self, slice: &mut [T]) {
        for i in (1..slice.len()).rev() {
            let j = self.range(i + 1);
            slice.swap(i, j);
        }
    }
}

fn mbt_runs(default: usize) -> usize {
    std::env::var("RGIT_MBT_RUNS")
        .ok()
        .and_then(|s| s.parse::<usize>().ok())
        .filter(|&n| n > 0)
        .unwrap_or(default)
}

fn make_oid(hash: HashKind, id: u64) -> Oid {
    let mut raw = [0u8; 32];
    raw[..8].copy_from_slice(&id.to_be_bytes());
    raw[8..16].copy_from_slice(&id.wrapping_mul(0x9e37_79b9_7f4a_7c15).to_be_bytes());
    match hash {
        HashKind::Sha1 => {
            let mut b = [0u8; 20];
            b.copy_from_slice(&raw[..20]);
            Oid::Sha1(b)
        }
        HashKind::Sha256 => Oid::Sha256(raw),
    }
}

/// Independent cycle/depth/role oracle over an arbitrary parent array (`NO_PARENT` = root).
/// Does NOT share code with `rgit_kernel::pack::plan::validate_delta_forest`.
fn independent_verify_forest(
    label: &str,
    parent: &[u32],
    roles: &[ObjectRole],
    budgets: RoleDepthBudgets,
    emission: &[u32],
) -> Vec<u8> {
    let n = parent.len();
    assert_eq!(roles.len(), n, "{label}: role len mismatch");
    assert_eq!(emission.len(), n, "{label}: emission len mismatch");

    // 1. Emission must be a permutation of `0..n` with every base strictly before its child.
    let mut pos = vec![usize::MAX; n];
    for (idx, &u) in emission.iter().enumerate() {
        let uu = u as usize;
        assert!(uu < n, "{label}: emission index {uu} out of bounds");
        assert_eq!(pos[uu], usize::MAX, "{label}: duplicate emission node {uu}");
        pos[uu] = idx;
    }
    for (u, &p) in parent.iter().enumerate() {
        if p != NO_PARENT {
            let pu = p as usize;
            assert!(pu < n, "{label}: parent {pu} out of bounds for {u}");
            assert!(
                pos[pu] < pos[u],
                "{label}: parent {pu} (pos {}) emitted after child {u} (pos {})",
                pos[pu],
                pos[u]
            );
        }
    }

    // 2. Follow parent pointers from every node to verify exact depth and zero cycles.
    let mut depths = vec![0u8; n];
    for u in 0..n {
        let mut cur = u;
        let mut d = 0usize;
        while parent[cur] != NO_PARENT {
            cur = parent[cur] as usize;
            d += 1;
            assert!(d <= n, "{label}: cycle detected starting at {u}");
        }
        let d8 = u8::try_from(d).unwrap_or(u8::MAX);
        let role_cap = budgets.limit_for(roles[u]);
        assert!(
            d <= usize::from(role_cap) && d <= usize::from(budgets.max_depth),
            "{label}: node {u} ({:?}) depth {d} exceeded role_cap={role_cap} / max_depth={}",
            roles[u],
            budgets.max_depth
        );
        depths[u] = d8;
    }
    depths
}

fn gen_blob(rng: &mut SplitMix64, mode: usize, len: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(len);
    match mode % 5 {
        0 => {
            // Pure random binary (with NULs).
            for _ in 0..len {
                out.push(rng.next() as u8);
            }
        }
        1 => {
            // All-zero or near-zero repetitive bytes.
            out.resize(len, 0u8);
            if len > 0 {
                out[0] = (rng.next() as u8) | 1;
                let last = len - 1;
                out[last] = (rng.next() as u8) | 2;
            }
        }
        2 => {
            // Repeating 8-byte pattern with occasional mutations.
            let pat = rng.next().to_le_bytes();
            for i in 0..len {
                out.push(pat[i & 7]);
            }
            for _ in 0..(len / 64).min(8) {
                let idx = rng.range(len.max(1));
                if idx < out.len() {
                    out[idx] ^= 0x5A;
                }
            }
        }
        3 => {
            // Structured JSONL text lines (triggers Patience line anchoring when >= 32 KiB).
            let mut line_no = 0usize;
            while out.len() < len {
                let line = format!(
                    "{{\"k\":\"item-{line_no:05}\",\"v\":\"payload-{:08x}\"}}\n",
                    rng.next() as u32
                );
                out.extend_from_slice(line.as_bytes());
                line_no += 1;
            }
            out.truncate(len);
        }
        _ => {
            // Highly repetitive lines mixed with a few unique anchors.
            let mut line_no = 0usize;
            while out.len() < len {
                if line_no.is_multiple_of(37) {
                    let line = format!("anchor-unique-{line_no:06}-{:08x}\n", rng.next() as u32);
                    out.extend_from_slice(line.as_bytes());
                } else {
                    out.extend_from_slice(b"repeated-common-line-content-0123456789\n");
                }
                line_no += 1;
            }
            out.truncate(len);
        }
    }
    out
}

fn mutate_blob(rng: &mut SplitMix64, base: &[u8]) -> Vec<u8> {
    let mut target = base.to_vec();
    let edits = 1 + rng.range(6);
    for _ in 0..edits {
        match rng.range(5) {
            0 if !target.is_empty() => {
                // Overwrite small span.
                let start = rng.range(target.len());
                let span = (1 + rng.range(32)).min(target.len() - start);
                for b in &mut target[start..start + span] {
                    *b ^= (rng.next() as u8) | 1;
                }
            }
            1 => {
                // Insert bytes or line.
                let pos = if target.is_empty() {
                    0
                } else {
                    rng.range(target.len() + 1)
                };
                let add = format!("inserted-{:08x}\n", rng.next() as u32);
                target.splice(pos..pos, add.bytes());
            }
            2 if target.len() > 8 => {
                // Delete slice.
                let start = rng.range(target.len());
                let del = (1 + rng.range(64)).min(target.len() - start);
                target.drain(start..start + del);
            }
            3 if target.len() > 32 => {
                // Move/duplicate a chunk from elsewhere in `base` (tests non-monotonic COPY).
                let src_start = rng.range(target.len() - 16);
                let avail = target.len() - src_start;
                let chunk_len = (16 + rng.range(128)).min(avail);
                let chunk = target[src_start..src_start + chunk_len].to_vec();
                let dst = rng.range(target.len() + 1);
                target.splice(dst..dst, chunk);
            }
            _ => {
                // Edit first and last byte so common prefix & suffix are forced to 0.
                if let Some(first) = target.first_mut() {
                    *first = first.wrapping_add(1);
                }
                if let Some(last) = target.last_mut() {
                    *last = last.wrapping_add(1);
                }
            }
        }
    }
    target
}

fn gen_canonical_tree(
    rng: &mut SplitMix64,
    hash: HashKind,
    count: usize,
) -> Result<Vec<u8>, KernelError> {
    let mut chosen: BTreeMap<Vec<u8>, (TreeMode, Oid)> = BTreeMap::new();
    let modes = [
        TreeMode::File,
        TreeMode::Executable,
        TreeMode::Tree,
        TreeMode::Symlink,
        TreeMode::Gitlink,
    ];
    let special_names: [&[u8]; 8] = [
        b"alpha",
        b"alpha-1",
        b"alpha.txt",
        b"alpha0",
        b"README.md",
        b"z-\xff-raw",
        b"dir_a",
        b"file with spaces",
    ];
    for i in 0..count {
        let name = if i < special_names.len() && rng.range(2) == 0 {
            special_names[i].to_vec()
        } else {
            let mut n = format!("e-{:04}", rng.range(count.saturating_mul(2).max(4))).into_bytes();
            if rng.range(7) == 0 {
                n.push(0x80 | (rng.next() as u8));
            }
            n
        };
        let mode = modes[rng.range(modes.len())];
        let oid = make_oid(hash, rng.next());
        chosen.insert(name, (mode, oid));
    }

    let mut entries: Vec<TreeEntry<'_>> = chosen
        .iter()
        .map(|(name, &(mode, oid))| TreeEntry {
            mode,
            name: name.as_slice(),
            oid,
        })
        .collect();
    entries.sort_by(tree::compare);
    tree::encode(&entries, hash)
}

#[test]
fn seeded_mbt_blob_delta_round_trips_random_adversarial_and_large_inputs() -> Result<(), KernelError>
{
    let runs = mbt_runs(80);
    let mut rng = SplitMix64(0x50ac_d317_a000_0001);
    let mut scratch = DeltaScratch::new();
    let mut out = Vec::new();
    let mut emitted_count = 0usize;
    let mut large_two_pass_count = 0usize;

    for case in 0..runs {
        let base_len = match case % 8 {
            0 => rng.range(32),
            1 => 16 + rng.range(256),
            2 => 512 + rng.range(4096),
            3 => 16_384 + rng.range(4096),
            4 => 36_000 + rng.range(8192), // Exercises Patience line anchoring (>= 32 KiB)
            5 => 65_536,                   // Exact Git COPY shorthand length
            6 => 135_000,                  // Exercises two-pass apply_delta (> 128 KiB)
            _ => 64 + rng.range(2048),
        };
        let base = gen_blob(&mut rng, case, base_len);
        let target = if case.is_multiple_of(7) {
            base.clone()
        } else if case % 7 == 1 {
            let t_len = rng.range(base_len.max(64));
            gen_blob(&mut rng, case + 2, t_len)
        } else {
            mutate_blob(&mut rng, &base)
        };
        let limit = target.len().saturating_add(64);

        let mut prep =
            PreparedBase::for_planned_children(if case.is_multiple_of(2) { 2 } else { 1 });

        for use_bloom in [true, false] {
            let emitted = encode_blob_delta_with_options_into(
                &base,
                if use_bloom { Some(&mut prep) } else { None },
                &target,
                limit,
                use_bloom,
                &mut scratch,
                &mut out,
            )?;
            if emitted {
                emitted_count += 1;
                if target.len() > 128 * 1024 {
                    large_two_pass_count += 1;
                }
                assert!(
                    out.len() <= limit,
                    "case={case} bloom={use_bloom}: delta {} > limit {limit}",
                    out.len()
                );
                let decoded = apply_delta_bounded(&base, &out, target.len())?;
                assert_eq!(
                    decoded, target,
                    "case={case} bloom={use_bloom}: blob delta round-trip mismatch"
                );
            }
        }

        // Direct API check.
        if let Some(delta) = encode_blob_delta(&base, &target, limit)? {
            assert!(delta.len() <= limit);
            assert_eq!(apply_delta(&base, &delta)?, target, "case={case} direct");
        }
    }
    assert!(emitted_count > 0, "MBT blob suite must emit compact deltas");
    if runs >= 7 {
        assert!(
            large_two_pass_count > 0,
            "MBT blob suite must exercise >128 KiB two-pass apply_delta"
        );
    }
    Ok(())
}

#[test]
fn seeded_mbt_tree_delta_round_trips_sha1_sha256_and_malformed_inputs() -> Result<(), KernelError> {
    let runs = mbt_runs(80);
    let mut rng = SplitMix64(0x72ee_d317_a000_0002);
    let mut sha1_emitted = 0usize;
    let mut sha256_emitted = 0usize;

    for case in 0..runs {
        let hash = if case.is_multiple_of(2) {
            HashKind::Sha1
        } else {
            HashKind::Sha256
        };
        let base_n = 1 + rng.range(60);
        let base = gen_canonical_tree(&mut rng, hash, base_n)?;
        let target = if case.is_multiple_of(5) {
            base.clone()
        } else if case % 5 == 1 {
            // Mutate OIDs / modes / additions / deletions from base entries.
            let mut entries = tree::decode(&base, hash)?;
            let mut map: BTreeMap<Vec<u8>, (TreeMode, Oid)> = entries
                .drain(..)
                .map(|e| (e.name.to_vec(), (e.mode, e.oid)))
                .collect();
            // Flip some modes (including File <-> Tree same-name transitions) and OIDs.
            let keys: Vec<Vec<u8>> = map.keys().cloned().collect();
            for key in keys {
                match rng.range(5) {
                    0 => {
                        map.remove(&key);
                    }
                    1 => {
                        if let Some(entry) = map.get_mut(&key) {
                            entry.1 = make_oid(hash, rng.next());
                        }
                    }
                    2 => {
                        if let Some(entry) = map.get_mut(&key) {
                            entry.0 = match entry.0 {
                                TreeMode::File => TreeMode::Executable,
                                TreeMode::Executable => TreeMode::Tree,
                                TreeMode::Tree => TreeMode::File,
                                other => other,
                            };
                        }
                    }
                    _ => {}
                }
            }
            for k in 0..3 {
                map.insert(
                    format!("added-{case}-{k}").into_bytes(),
                    (TreeMode::File, make_oid(hash, rng.next())),
                );
            }
            let mut next: Vec<TreeEntry<'_>> = map
                .iter()
                .map(|(n, &(m, o))| TreeEntry {
                    mode: m,
                    name: n.as_slice(),
                    oid: o,
                })
                .collect();
            next.sort_by(tree::compare);
            tree::encode(&next, hash)?
        } else if case % 5 == 2 {
            // Adversarial non-canonical / truncated random bytes: must STILL round-trip cleanly!
            let rand_len = 1 + rng.range(256);
            gen_blob(&mut rng, 0, rand_len)
        } else {
            let tgt_n = 1 + rng.range(60);
            gen_canonical_tree(&mut rng, hash, tgt_n)?
        };

        let limit = target.len().saturating_add(128);
        if let Some(delta) = encode_tree_delta(&base, &target, hash, limit)? {
            match hash {
                HashKind::Sha1 => sha1_emitted += 1,
                HashKind::Sha256 => sha256_emitted += 1,
            }
            assert!(delta.len() <= limit);
            let decoded = apply_delta(&base, &delta)?;
            assert_eq!(
                decoded, target,
                "case={case} hash={hash:?}: tree delta mismatch"
            );
        }
        if let Some(delta) = encode_delta(ObjectKind::Tree, hash, &base, &target, limit)? {
            assert!(delta.len() <= limit);
            assert_eq!(
                apply_delta(&base, &delta)?,
                target,
                "case={case} hash={hash:?}: encode_delta(Tree) mismatch"
            );
        }
    }
    if runs >= 2 {
        assert!(sha1_emitted > 0, "MBT tree suite must emit SHA-1 deltas");
        assert!(
            sha256_emitted > 0,
            "MBT tree suite must emit SHA-256 deltas"
        );
    }
    Ok(())
}

#[test]
fn black_box_git_tree_fixtures_round_trip_sha1_and_sha256() -> Result<(), String> {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    for (fmt, hash) in [("sha1", HashKind::Sha1), ("sha256", HashKind::Sha256)] {
        let dir: PathBuf = std::env::temp_dir().join(format!(
            "rgit-kernel-pack-tree-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir(&dir).map_err(|e| e.to_string())?;
        let git = |args: &[&str], stdin: &[u8]| -> Result<Vec<u8>, String> {
            let mut child = Command::new("git")
                .arg("-C")
                .arg(&dir)
                .args(args)
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env(
                    "GIT_CONFIG_GLOBAL",
                    if cfg!(windows) { "NUL" } else { "/dev/null" },
                )
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .map_err(|e| format!("git {args:?}: {e}"))?;
            child
                .stdin
                .take()
                .ok_or("stdin")?
                .write_all(stdin)
                .map_err(|e| e.to_string())?;
            let out = child.wait_with_output().map_err(|e| e.to_string())?;
            if out.status.success() {
                Ok(out.stdout)
            } else {
                Err(String::from_utf8_lossy(&out.stderr).into_owned())
            }
        };

        let res = (|| -> Result<(), String> {
            git(&["init", "--quiet", "--object-format", fmt], b"")?;
            let b1 = String::from_utf8_lossy(&git(&["hash-object", "-w", "--stdin"], b"v1")?)
                .trim()
                .to_owned();
            let b2 = String::from_utf8_lossy(&git(&["hash-object", "-w", "--stdin"], b"v2")?)
                .trim()
                .to_owned();
            let empty = String::from_utf8_lossy(&git(&["mktree"], b"")?)
                .trim()
                .to_owned();

            let spec_base = format!(
                "100644 blob {b1}\ta.txt\040000 tree {empty}\ta\0100755 blob {b1}\ta0\0100644 blob {b1}\tz.rs\0"
            );
            let spec_tgt = format!(
                "100644 blob {b2}\ta.txt\040000 tree {empty}\ta\0100644 blob {b1}\ta-mid\0100644 blob {b2}\tz.rs\0"
            );
            let t_base_id = String::from_utf8_lossy(&git(&["mktree", "-z"], spec_base.as_bytes())?)
                .trim()
                .to_owned();
            let t_tgt_id = String::from_utf8_lossy(&git(&["mktree", "-z"], spec_tgt.as_bytes())?)
                .trim()
                .to_owned();
            let raw_base = git(&["cat-file", "tree", &t_base_id], b"")?;
            let raw_tgt = git(&["cat-file", "tree", &t_tgt_id], b"")?;

            let delta = encode_tree_delta(&raw_base, &raw_tgt, hash, raw_tgt.len())
                .map_err(|e| format!("{e:?}"))?
                .ok_or("expected compact tree delta")?;
            let rebuilt = apply_delta(&raw_base, &delta).map_err(|e| format!("{e:?}"))?;
            assert_eq!(rebuilt, raw_tgt, "black-box git {fmt} tree delta mismatch");
            Ok(())
        })();
        let _ = std::fs::remove_dir_all(&dir);
        res?;
    }
    Ok(())
}

/// Run a complete multi-group -> Stage-4 cross-path -> Stage-5 unified emission pipeline
/// and return canonical OID-keyed snapshots for exact permutation-invariance comparison.
struct PipelineSnapshot {
    parent_by_oid: BTreeMap<Oid, Option<Oid>>,
    depth_by_oid: BTreeMap<Oid, u8>,
    cands_by_oid: BTreeMap<Oid, Vec<Oid>>,
    emitted_oids: Vec<Oid>,
    within_group_deltas: usize,
    stage4_accepted: usize,
}

struct Stage4RootRecord {
    global_idx: usize,
    oid: Oid,
    kind: ObjectKind,
    sketch: rgit_kernel::pack::plan::HybridSketch,
    path: Vec<u8>,
    recency: u32,
    role: ObjectRole,
    subtree_height: u8,
    max_root_depth: u8,
}

fn kind_section_rank(kind: ObjectKind) -> u8 {
    match kind {
        ObjectKind::Commit => 0,
        ObjectKind::Tag => 1,
        ObjectKind::Tree => 2,
        ObjectKind::Blob => 3,
    }
}

fn run_full_pipeline_and_verify(
    seed: u64,
    hash: HashKind,
    budgets: RoleDepthBudgets,
    groups: &[Vec<(GroupMember, ObjectKind, Vec<u8>)>],
    group_hist: &[Vec<(u32, u32)>],
    permute: bool,
) -> Result<PipelineSnapshot, KernelError> {
    let mut local_rng = SplitMix64(seed ^ 0xA5A5_5A5A);

    let mut global_oids: Vec<Oid> = Vec::new();
    let mut global_kinds: Vec<ObjectKind> = Vec::new();
    let mut global_roles: Vec<ObjectRole> = Vec::new();
    let mut global_recency: Vec<u32> = Vec::new();
    let mut global_parent: Vec<u32> = Vec::new();
    let mut stage4_roots: Vec<Stage4RootRecord> = Vec::new();

    for (gi, (grp, hist)) in groups.iter().zip(group_hist.iter()).enumerate() {
        let gn = grp.len();
        let mut order: Vec<usize> = (0..gn).collect();
        let use_perm = permute;
        if use_perm {
            local_rng.shuffle(&mut order);
        }
        let mut inv = vec![0usize; gn];
        for (new_pos, &orig_pos) in order.iter().enumerate() {
            inv[orig_pos] = new_pos;
        }
        let members: Vec<GroupMember> = order.iter().map(|&orig| grp[orig].0).collect();
        let mut remapped_hist: Vec<(u32, u32)> = hist
            .iter()
            .map(|&(u, v)| {
                let nu = inv[u as usize] as u32;
                let nv = inv[v as usize] as u32;
                if use_perm && local_rng.range(2) == 0 {
                    (nv, nu)
                } else {
                    (nu, nv)
                }
            })
            .collect();
        if use_perm {
            local_rng.shuffle(&mut remapped_hist);
        }

        let plan = plan_group(&members, &remapped_hist, budgets)?;
        let roles: Vec<ObjectRole> = members.iter().map(|m| m.role).collect();
        let label = format!("seed={seed:#x} group={gi} perm={use_perm}");
        let oracle_depths =
            independent_verify_forest(&label, &plan.parent, &roles, budgets, &plan.dfs_order);
        assert_eq!(oracle_depths, plan.depth, "{label}: depth mismatch");

        let bounds = validate_delta_forest(&plan.parent, &roles, budgets)?;
        assert_eq!(bounds.subtree_height, plan.subtree_height);
        assert_eq!(bounds.max_root_depth, plan.max_root_depth);

        let base_offset = global_oids.len();
        for local_i in 0..gn {
            let orig_i = order[local_i];
            let m = members[local_i];
            global_oids.push(m.oid);
            global_kinds.push(grp[orig_i].1);
            global_roles.push(m.role);
            global_recency.push(m.recency);
            let p = if plan.parent[local_i] == NO_PARENT {
                NO_PARENT
            } else {
                (base_offset + plan.parent[local_i] as usize) as u32
            };
            global_parent.push(p);

            if plan.parent[local_i] == NO_PARENT {
                stage4_roots.push(Stage4RootRecord {
                    global_idx: base_offset + local_i,
                    oid: m.oid,
                    kind: grp[orig_i].1,
                    sketch: m.sketch,
                    path: grp[orig_i].2.clone(),
                    recency: m.recency,
                    role: m.role,
                    subtree_height: plan.subtree_height[local_i],
                    max_root_depth: plan.max_root_depth[local_i],
                });
            }
        }
    }

    let within_group_deltas = global_parent.iter().filter(|&&p| p != NO_PARENT).count();
    let mut cands_by_oid: BTreeMap<Oid, Vec<Oid>> = BTreeMap::new();
    let mut stage4_accepted = 0usize;

    // Run Stage 4 per ObjectKind (Git packfile v2 deltas must match their base's type),
    // shuffling roots and proposals under `permute` to prove permutation invariance.
    for kind in [
        ObjectKind::Commit,
        ObjectKind::Tag,
        ObjectKind::Tree,
        ObjectKind::Blob,
    ] {
        let mut root_order: Vec<usize> = stage4_roots
            .iter()
            .enumerate()
            .filter_map(|(ri, r)| (r.kind == kind).then_some(ri))
            .collect();
        if root_order.is_empty() {
            continue;
        }
        if permute {
            local_rng.shuffle(&mut root_order);
        }
        let root_views: Vec<CrossPathRoot<'_>> = root_order
            .iter()
            .map(|&ri| {
                let r = &stage4_roots[ri];
                CrossPathRoot {
                    oid: r.oid,
                    sketch: r.sketch,
                    path: r.path.as_slice(),
                    recency: r.recency,
                    role: r.role,
                    subtree_height: r.subtree_height,
                    max_root_depth: r.max_root_depth,
                }
            })
            .collect();

        let disc = discover_cross_path_candidates(&root_views, CrossPathConfig::default())?;
        let mut proposals: Vec<CrossPathProposal> = Vec::new();
        for (ci, cands) in disc.candidates.iter().enumerate() {
            let child_oid = root_views[ci].oid;
            let mapped: Vec<Oid> = cands
                .iter()
                .map(|&bi| root_views[bi as usize].oid)
                .collect();
            cands_by_oid.insert(child_oid, mapped);
            for (rank, &bi) in cands.iter().enumerate() {
                proposals.push(CrossPathProposal {
                    child: ci as u32,
                    base: bi,
                    score: 1000u64.saturating_sub(rank as u64 * 10),
                });
            }
        }
        if permute {
            local_rng.shuffle(&mut proposals);
        }

        let accepted = accept_cross_path_edges(&root_views, &proposals, budgets)?;
        for (ci, &p_root) in accepted.parent.iter().enumerate() {
            if p_root != NO_PARENT {
                stage4_accepted += 1;
                let child_global = stage4_roots[root_order[ci]].global_idx;
                let base_global = stage4_roots[root_order[p_root as usize]].global_idx;
                global_parent[child_global] = base_global as u32;
            }
        }
    }

    // Re-validate the ENTIRE unified multi-group + Stage-4 forest!
    let emission_nodes: Vec<EmissionNode> = (0..global_oids.len())
        .map(|i| EmissionNode {
            oid: global_oids[i],
            kind: global_kinds[i],
            recency: global_recency[i],
            role: global_roles[i],
        })
        .collect();
    let emit_order = compute_emission_order(&emission_nodes, &global_parent)?;

    let unified_label = format!("seed={seed:#x} hash={hash:?} unified");
    let final_depths = independent_verify_forest(
        &unified_label,
        &global_parent,
        &global_roles,
        budgets,
        &emit_order,
    );
    // Independent oracle: every delta edge preserves ObjectKind and emission keeps
    // `Commits -> Tags -> Trees -> Blobs` section ordering strictly non-decreasing.
    for (i, &p) in global_parent.iter().enumerate() {
        if p != NO_PARENT {
            assert_eq!(
                global_kinds[i], global_kinds[p as usize],
                "{unified_label}: cross-kind delta edge {i} -> {p}"
            );
        }
    }
    let mut last_section = 0u8;
    for &idx in &emit_order {
        let sec = kind_section_rank(global_kinds[idx as usize]);
        assert!(
            sec >= last_section,
            "{unified_label}: emission violated Commits->Tags->Trees->Blobs order"
        );
        last_section = sec;
    }
    let unified_bounds = validate_delta_forest(&global_parent, &global_roles, budgets)?;
    assert_eq!(unified_bounds.depth, final_depths);

    // Build canonical OID-keyed snapshot.
    let mut parent_by_oid = BTreeMap::new();
    let mut depth_by_oid = BTreeMap::new();
    for i in 0..global_oids.len() {
        let p_oid = if global_parent[i] == NO_PARENT {
            None
        } else {
            Some(global_oids[global_parent[i] as usize])
        };
        parent_by_oid.insert(global_oids[i], p_oid);
        depth_by_oid.insert(global_oids[i], final_depths[i]);
    }
    let emitted_oids: Vec<Oid> = emit_order
        .into_iter()
        .map(|idx| global_oids[idx as usize])
        .collect();
    // Verify unique OIDs emitted.
    let unique: BTreeSet<Oid> = emitted_oids.iter().copied().collect();
    assert_eq!(unique.len(), global_oids.len());

    Ok(PipelineSnapshot {
        parent_by_oid,
        depth_by_oid,
        cands_by_oid,
        emitted_oids,
        within_group_deltas,
        stage4_accepted,
    })
}

#[test]
fn seeded_mbt_multi_group_and_stage4_invariants_and_permutation_determinism()
-> Result<(), KernelError> {
    let runs = mbt_runs(36);
    let mut rng = SplitMix64(0x91a4_b3c2_0000_0003);
    let blob_roles = [
        ObjectRole::HeadBlob,
        ObjectRole::RecentBlob,
        ObjectRole::General,
        ObjectRole::General,
        ObjectRole::General,
    ];
    let tree_roles = [
        ObjectRole::HeadTree,
        ObjectRole::General,
        ObjectRole::General,
    ];

    let mut total_within_group_deltas = 0usize;
    let mut total_stage4_cands = 0usize;
    let mut total_stage4_accepted = 0usize;

    for case in 0..runs {
        let seed = rng.next();
        let hash = if case.is_multiple_of(2) {
            HashKind::Sha1
        } else {
            HashKind::Sha256
        };
        let max_depth = match case % 6 {
            0 => 0,
            1 => 1,
            2 => 3,
            3 => 6,
            4 => 12,
            _ => 40,
        };
        let budgets = RoleDepthBudgets::with_max_depth(max_depth);

        let num_groups = 4 + rng.range(4);
        let mut next_oid_id = 1u64;
        let mut groups = Vec::with_capacity(num_groups);
        let mut group_hist = Vec::with_capacity(num_groups);

        // Shared base content so cross-path blob roots have genuine similarity across groups!
        let shared_len = 1200 + rng.range(800);
        let shared_root = gen_blob(&mut rng, 3, shared_len);
        for g in 0..num_groups {
            // Keep every group strictly homogeneous by ObjectKind (Git packfile v2 rule):
            // even groups are Blobs (sharing `shared_root`), odd groups cover Trees & Commits.
            let kind = if g.is_multiple_of(2) {
                ObjectKind::Blob
            } else if g % 4 == 1 {
                ObjectKind::Tree
            } else {
                ObjectKind::Commit
            };
            let gn = 1 + rng.range(24);
            let mut grp = Vec::with_capacity(gn);
            let mut hist = Vec::new();
            let mut cur_blob = if kind == ObjectKind::Blob {
                mutate_blob(&mut rng, &shared_root)
            } else {
                let g_len = 600 + rng.range(600);
                gen_blob(&mut rng, g, g_len)
            };
            let path = format!("pkg/v{}/mod_{}/file.json", g % 3, g).into_bytes();
            for i in 0..gn {
                if i > 0 {
                    cur_blob = mutate_blob(&mut rng, &cur_blob);
                    if rng.range(3) != 0 {
                        hist.push((i as u32, (i - 1) as u32));
                    }
                }
                let role = match kind {
                    ObjectKind::Blob => blob_roles[rng.range(blob_roles.len())],
                    ObjectKind::Tree => tree_roles[rng.range(tree_roles.len())],
                    ObjectKind::Commit => ObjectRole::Commit,
                    ObjectKind::Tag => ObjectRole::General,
                };
                let sketch = sketch_object(kind, hash, &cur_blob);
                let oid = make_oid(hash, next_oid_id);
                next_oid_id += 1;
                grp.push((
                    GroupMember {
                        oid,
                        sketch,
                        recency: (rng.range(64)) as u32,
                        role,
                    },
                    kind,
                    path.clone(),
                ));
            }
            groups.push(grp);
            group_hist.push(hist);
        }

        // Run once in original order, then twice under independent random permutations.
        let baseline =
            run_full_pipeline_and_verify(seed, hash, budgets, &groups, &group_hist, false)?;
        let perm1 = run_full_pipeline_and_verify(
            seed.wrapping_add(11),
            hash,
            budgets,
            &groups,
            &group_hist,
            true,
        )?;
        let perm2 = run_full_pipeline_and_verify(
            seed.wrapping_add(29),
            hash,
            budgets,
            &groups,
            &group_hist,
            true,
        )?;

        for (tag, perm) in [("perm1", &perm1), ("perm2", &perm2)] {
            assert_eq!(
                baseline.parent_by_oid, perm.parent_by_oid,
                "case={case} {tag}: parent graph drifted under input permutation"
            );
            assert_eq!(
                baseline.depth_by_oid, perm.depth_by_oid,
                "case={case} {tag}: depth map drifted under input permutation"
            );
            assert_eq!(
                baseline.cands_by_oid, perm.cands_by_oid,
                "case={case} {tag}: cross-path candidates drifted under input permutation"
            );
            assert_eq!(
                baseline.emitted_oids, perm.emitted_oids,
                "case={case} {tag}: emission order drifted under input permutation"
            );
        }
        total_within_group_deltas += baseline.within_group_deltas;
        total_stage4_cands += baseline.cands_by_oid.values().map(Vec::len).sum::<usize>();
        total_stage4_accepted += baseline.stage4_accepted;
    }
    if runs >= 6 {
        assert!(
            total_within_group_deltas > 0,
            "MBT pipeline must exercise within-group deltas"
        );
        assert!(
            total_stage4_cands > 0,
            "MBT pipeline must exercise Stage-4 cross-path candidate discovery"
        );
        assert!(
            total_stage4_accepted > 0,
            "MBT pipeline must exercise Stage-4 cross-path edge acceptance"
        );
    }
    Ok(())
}

#[test]
fn seeded_mbt_sketch_symmetry_and_version_path_normalization_properties() -> Result<(), KernelError>
{
    let mut rng = SplitMix64(0x5ce7_c400_0000_0004);
    for case in 0usize..64 {
        let hash = if case.is_multiple_of(2) {
            HashKind::Sha1
        } else {
            HashKind::Sha256
        };
        let a_len = rng.range(2048);
        let a_data = gen_blob(&mut rng, case, a_len);
        let b_data = mutate_blob(&mut rng, &a_data);
        let sa = sketch_object(ObjectKind::Blob, hash, &a_data);
        let sb = sketch_object(ObjectKind::Blob, hash, &b_data);

        assert_eq!(
            sa.est_symmetric_diff_bytes(&sb),
            sb.est_symmetric_diff_bytes(&sa)
        );
        assert_eq!(sa.xor_hamming(&sb), sb.xor_hamming(&sa));
        assert_eq!(sa.jaccard_matches(&sb), sb.jaccard_matches(&sa));
        assert_eq!(sa.est_symmetric_diff_bytes(&sa), 0);
        assert_eq!(sa.xor_hamming(&sa), 0);
        assert_eq!(
            rgit_kernel::pack::plan::HybridSketch::bloom_missing_per_mille(&sa, &sa),
            0
        );
    }

    // Native bytes + version normalization exact expectations & idempotence:
    // normalizing an already-normalized path (with `\0V` placeholder) produces `None`
    // because `\0V` is not a version segment.
    type NormCase<'a> = (&'a [u8], Option<&'a [u8]>, Option<&'a [u8]>);
    let cases: [NormCase<'_>; 8] = [
        (
            b"manifests/m/Microsoft/Edge/131.0.6778.86/Edge.yaml",
            Some(b"manifests/m/Microsoft/Edge/\0V/Edge.yaml"),
            Some(b"manifests/m/Microsoft/Edge/\0V/Edge.yaml"),
        ),
        (
            b"releases/v2.10.0-beta.1/bin-\xff\xfe.dat",
            Some(b"releases/\0V/bin-\xff\xfe.dat"),
            Some(b"releases/\0V/bin-\xff\xfe.dat"),
        ),
        (
            b"snapshots/2025-12-25/pr-12345/out.json",
            Some(b"snapshots/\0V/\0V/out.json"),
            Some(b"snapshots/\0V/\0V/out.json"),
        ),
        (
            b"api/v2/users/index.rs",
            Some(b"api/\0V/users/index.rs"),
            Some(b"api/\0V/users/index.rs"),
        ),
        (
            b"tree/PR-99/1.0_rc1",
            Some(b"tree/\0V/1.0_rc1"),
            Some(b"tree/\0V/\0V"),
        ),
        (
            b"manifests/a/Pub/Pkg/v2.11.0-rc.2",
            None,
            Some(b"manifests/a/Pub/Pkg/\0V"),
        ),
        (b"src/v2_handler/v2.rs", None, None),
        (b"plain/src/lib.rs", None, None),
    ];
    for &(path, exp_blob, exp_tree) in &cases {
        for (include_last, expected) in [(false, exp_blob), (true, exp_tree)] {
            let norm = normalize_version_path(path, include_last)?;
            assert_eq!(
                norm.as_deref(),
                expected,
                "path={:?} include_last={include_last}",
                String::from_utf8_lossy(path)
            );
            if let Some(norm_bytes) = norm {
                assert!(norm_bytes.len() <= path.len());
                // Idempotence: a second pass sees no remaining version segments.
                assert_eq!(normalize_version_path(&norm_bytes, include_last)?, None);
            }
        }
    }

    // Ensure `compute_subtree_bounds` rejects mismatched lengths.
    assert_eq!(
        compute_subtree_bounds(&[NO_PARENT], &[], RoleDepthBudgets::default()),
        Err(KernelError::InvalidGraph)
    );
    Ok(())
}
