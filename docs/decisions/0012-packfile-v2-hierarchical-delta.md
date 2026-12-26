# ADR-0012: Backwards-Compatible Packfile v2 Hierarchical Delta Packing

- **Status**: Accepted and Implemented (Layer 1 kernel in PR #253; Layer 2 repack engine in `feat/pack-repack-engine`)
- **Date**: 2026-12-26
- **Format Compatibility**: 100% standard Git packfile v2 (`PACK` v2, `.idx` v2 with 64-bit large-offset table, `.rev` v1, standard RFC 1950/1951 DEFLATE streams, standard `OBJ_OFS_DELTA` / `OBJ_REF_DELTA`, SHA-1 and SHA-256). Zero format extensions; verified against stock Linux C Git `2.43.0` (`git verify-pack -s`, `git verify-pack -v`, `git fsck --strict --full --no-dangling`, and forced-overflow `git index-pack --index-version=2,4096`).

## Context & Problem Statement

Standard Git repacking can produce severe packfile bloat and slow full repacks on high-churn monorepos, deep historical repositories, and versioned package registries:

1. **Lossy 16-bit suffix `name_hash` collisions**: Mixing unrelated files sharing a trailing basename or suffix scatters true same-path revisions outside the delta window.
2. **Size-sorting within paths destroys chronological locality**: Consecutive revisions of the same path with identical or similar byte sizes get separated across the delta window.
3. **Greedy linear chains and the `depth=50` cliff**: Long-lived files and root trees saturate `depth=50` repeatedly, emitting redundant full bases or wide jumps that hurt both size and read latency.
4. **Versioned directory singletons**: Registries such as `winget-pkgs` place each release under a unique versioned path (`manifests/a/Pub/Pkg/1.2.3/Pub.Pkg.yaml`), producing millions of exact-path singletons that exact-path grouping alone cannot link.
5. **Legacy `rgit` pack-writer limits**: Prior `rgit-core` repacking capped delta inputs at `256 KiB`, used `WINDOW = 4` and `Deflate(1)`, ran single-threaded, lacked exact binary tree merge-diffing, and wrote uncompressed-only full objects for `--max-pack-size` split packs.
6. **Determinism, RSS, and read-path hazards**: Parallel tree-path walks that race on atomic claim bitsets yield schedule-dependent packs; unbounded per-worker `Vec<Vec<u8>>` path maps and Stage-4 candidate tables can spike RSS above `7–8 GiB` on multi-million-path repositories; and deep deltas on recent `HEAD` history regress `git log -p`.

## Decision

Split the hierarchical delta engine cleanly across `rgit-kernel` and `rgit-core` per [ADR-0005](0005-zero-gix-verified-architecture.md), keeping all pure planning and delta-encoding algorithms Sans-I/O, `#![no_std]` with `alloc`, zero-dependency, and `#![forbid(unsafe_code)]`, while `rgit-core` owns anchored I/O, parallel worker orchestration, bounded memory budgets, and ADR-0003 crash safety.

### 1. Pure Kernel Layer (`rgit-kernel::pack::{plan, delta}`, PR #253)

- **200-byte `HybridSketch` (`sketch_object`)**: 256-bit Feature-XOR parity signature, 32-lane OPH MinHash, and 256-bit Feature Bloom filter for asymmetric containment scoring.
- **Role-aware depth budgets (`RoleDepthBudgets`)**:
  - `ObjectRole::HeadTree`: `depth = 0` (immediate `HEAD` tree checkout/diff/archive locality)
  - `ObjectRole::HeadBlob`: `depth <= 1`
  - `ObjectRole::RecentBlob`: `depth <= 2` (regular-file blobs touched in first-parent `HEAD..HEAD~32`, preventing `log -p` regressions)
  - `ObjectRole::Commit`: `depth <= 4` gated by `CommitDeltaGate` (`>= 25%` and `>= 96 B` savings)
  - `ObjectRole::General`: `depth <= 40` (`DEFAULT_MAX_DEPTH = 40`)
- **Hierarchical intra-group tree planning (`plan_group`, `compute_subtree_bounds`)**: Near-linear MIH/LSH + history-edge + size-adjacent neighbor discovery, Kruskal MST, radius-bounded hierarchical tree contraction with tip-aware roots, and strict bottom-up `subtree_height` / `max_root_depth` enforcement.
- **Version-path normalization (`normalize_version_path`)**: Tier-2 consolidation strictly for exact-path singleton trees and blobs.
- **Cross-path root deduplication (`CrossPathIndex`, `accept_cross_path_edges`)**: 19-view parallel-scannable inverted index with strict `memory_budget_bytes` / `max_indexed_roots` caps and deterministic DAG edge acceptance preserving `RoleDepthBudgets`.
- **Canonical forest validation & emission (`validate_delta_forest`, `compute_emission_order`)**: Verifies acyclicity and role depth budgets and emits tip-locality light-child-first DFS order with deterministic OID tie-breaking.
- **Specialized delta encoders (`delta.rs`)**: Exact `O(|base| + |target|)` binary tree merge-diff (SHA-1 and SHA-256) and Patience + cache-local Bloom-accelerated 8-byte hash blob matcher (`PreparedBase`, `DeltaScratch`).

### 2. Deterministic, RSS-Bounded `rgit-core` Repack Engine (`store/pack/repack_plan.rs`, `store/pack.rs`, `store/odb.rs`, `store/pack/write.rs`, `maintenance/repack.rs`)

- **100% deterministic output across thread counts (`pack.threads=1` == `pack.threads=N` byte-identical `.pack`, `.idx`, and `.rev`)**:
  - Stage 1a sorts parsed commits in strict total order `(cid != head, committer_timestamp DESC, cid ASC)`.
  - Stage 1b uses `AtomicU32::fetch_min` over `best_rank` with identical iterative canonical DFS order per commit (and decoupled `diff_trees_history` in both sequential and parallel loops), followed by a deterministic `(commit_rank, path_bytes)` minimum reduction and canonical `0..n` interning into `global_arena`.
  - `HistCsr` sorts and deduplicates adjacency lists independently of worker arrival order.
  - Stage 3 uses thread-count-independent `group_lru_bytes` and associative top-K root compaction by `(size DESC, recency ASC, oid ASC)`.
  - Stage 4 scans all 19 views deterministically, evaluates candidate deltas statelessly (`planned_children = 0`), and merges winners in canonical index order.
  - Stage 5 relies on kernel `compute_emission_order` with canonical OID tie-breaking.
- **Bounded peak RSS (`repack.plannerMemoryLimit`, default `2 GiB`, plus `pack.windowMemory`)**:
  - 256 KiB 16-bit `OidFanout` lookup over sorted `remaining` (replacing multi-hundred-MiB `HashMap<Oid, u32>`).
  - Contiguous byte-slice `PathArena` with open-addressing dedup (replacing millions of per-path `Vec<u8>` allocations; hash table freed via `finish_interning()` immediately after Stage 1b).
  - Removed redundant `Inputs::packed_ids: BTreeSet<Oid>` (replaced by `Inputs::is_packed`), eliminating a full second copy of all packed OIDs during maintenance.
  - Flat CSR `HistCsr` and `GroupTable`, bounded 32-shard `SharedPackWindows`, bounded `CrossPathConfig`, and anchored `plan.tmp` payload spill inside `.rgit-pack-*` / `.rgit-plan-*` (default threshold `<= 64 MiB`, reopened `O_RDONLY` for Stage-5 emission, unlinked in `Drop`).
  - All output-affecting budgets derive strictly from `repack.plannerMemoryLimit` and `pack.windowMemory`, never from `pack.threads`.
- **Ordinary reuse preserved; `-f` / `--no-reuse-delta` & `--aggressive` opt into full recomputation**:
  - Ordinary `rgit repack -a -d` preserves verified delta reuse without automatic bloat promotion (deferred to a separate layer).
  - `rgit repack -f` / `--no-reuse-delta` and `rgit gc --aggressive` run the hierarchical planner across all selected objects using pure-Rust `zlib-rs` level 6, raising `MAX_DELTA_INPUT` to `16 MiB`.
  - Under `-f` without bitmaps, `Inputs::read_checked_trailers` skips upfront full-object inflation while verifying `.idx` and `.pack` trailer checksums; every inflated read AND every raw-copy bypass (`is_already_compressed_ext` media singletons and `>= 16 MiB` non-delta bases via `read_raw_base_zlib`) cryptographically verifies CRC + zlib + exact length + SHA-1/SHA-256 OID (`CompressedRecord::verify_object_id`) before bytes can enter the output pack.
  - `OidBloom` guards large packs (`> PACK_BLOOM_MAX_ITEMS = 524,288`) via `PackBloom::Bypass` rather than emitting an empty or saturated filter, preventing false negatives.
- **Hierarchical `--max-pack-size` split packs (`StagedPack::encode_split` / `PlannedPack::emit_split`)**:
  - Plans all selected objects under an anchored `TempPlanDir` (`.rgit-plan-*`, cleaned on `Drop`) and streams records across self-contained split packs; any delta whose base landed in an earlier split pack is promoted to a depth-0 full base in the new split pack, guaranteeing zero cross-pack `OFS_DELTA` references and passing C Git `verify-pack` and `fsck --strict`.
- **CLI & config wiring (`rgit-cli`)**:
  - Added `repack -f` / `--no-reuse-delta`.
  - Added `pack.threads` (`0`/unset = `available_parallelism().min(8)`, clamped `1..=32`), `repack.plannerMemoryLimit` (default `2 GiB`, `k`/`m`/`g` suffixes, `0` = unlimited), and `pack.windowMemory` (`0`/unset = unlimited), honoring CLI `-c` overrides via `Repository::config_cow` and failing closed before any write on invalid values.

## Empirical Verification (Linux Boat `8 vCPU / 16 GiB RAM`, Stock C Git `2.43.0`)

All runs used a clean Linux Ubuntu VM (`8 vCPU`, `16 GiB RAM`, stock C Git `2.43.0`, release `rgit` from `feat/pack-repack-engine`, `pack.threads=8`, default `repack.plannerMemoryLimit=2 GiB`). Every output pack passed `git verify-pack -s` (`max_depth <= 40`) and `git fsck --strict --full --no-dangling`.

### A. Full Repack (`repack -a -d -f`, `pack.threads=8`) vs. Stock Linux C Git `2.43.0`

| Repository | Objects | Original Pack | C Git `-a -d -f` (Size / Wall / Peak RSS) | **`rgit -a -d -f` (Size / Wall / Peak RSS)** | `rgit` vs. C Git `-f` |
| --- | ---: | ---: | --- | --- | --- |
| **`openssl`** | `596,627` | `381.16 MiB` | `182.89 MiB` / `25.53s` / `1.33 GiB` | **`141.93 MiB` / `13.07s` / `1.26 GiB`** | **`-22.40%` size**, **`1.95×` faster**, lower RSS (`3.27×` fewer syscalls: `294,287` vs `963,491`) |
| **`t3code`** | `1,080,708` | `2,469.91 MiB` | `878.25 MiB` / `206.76s` / `4.12 GiB` | **`681.60 MiB` / `61.83s` / `1.70 GiB`** | **`-22.39%` size (`-72.40%` vs orig)**, **`3.34×` faster**, **`2.42×` less RAM** |
| **`winget-pkgs`** (`--single-branch`) | `4,410,971` | `1,033.59 MiB` | `840.03 MiB` / `133.69s` / `3.35 GiB` | **`737.12 MiB` / `123.45s` / `4.40 GiB`** | **`-12.25%` size (`-102.9 MiB`)**, **`1.08×` faster**, **`~3.0 GiB` below Track B's `7.38 GiB` RSS cliff** |

### B. Byte-Identical Determinism Proof (`openssl`, `596,627` objects)

Running `rgit -c pack.threads=1 repack -a -d -f` (`61.64s`, `529 MiB` peak RSS) and `rgit -c pack.threads=8 repack -a -d -f` (`13.07s`, `1.26 GiB` peak RSS) on independent copies of `openssl` produced identical SHA-256 digests across every emitted file (`diff -rq` exit 0):

- `.pack`: `a67d75edd365b74b010fb4d9d5b078882b89b4813cff97ac8d34bf293d9e58b1` (`pack-6f4ba2260884366672f96c55cdf6cbe38a332892.pack`, `148,828,022` bytes)
- `.idx`: `0427fcfc5ef5fcb9206744781f2b274fd53583fb6d288f619a412c2c4808d1d6`
- `.rev`: `f35ea42dafab025e5bfc22b38ae363dbf77fe0dfd8b2522aabf0ded170403bcc`

### C. Paired Warm Daily Read Operations (Median of 3 Runs)

`HEAD` (`HeadTree = 0`, `HeadBlob <= 1`) and `HEAD~32` (`RecentBlob <= 2`) depth protection improves every stock C Git read benchmark over both original and C Git `-f` packs, eliminating Track B's `t3code` `log -p -n 200` slowdown:

| Repo & Operation | Original Pack | C Git `-a -d -f` Pack | **`rgit -a -d -f` Pack** | `rgit` Pack vs. C Git `-f` Pack |
| --- | ---: | ---: | ---: | --- |
| `openssl` `git log -p -n 200` | `0.339s` | `0.353s` | **`0.304s`** | **`-13.9%`** (`-10.3%` vs orig) |
| `openssl` `git diff HEAD~100..HEAD` | `0.126s` | `0.124s` | **`0.113s`** | **`-8.9%`** (`-10.3%` vs orig) |
| `openssl` `git archive HEAD` | `0.551s` | `0.614s` | **`0.481s`** | **`-21.7%`** (`-12.7%` vs orig) |
| `t3code` `git log -p -n 200` | `1.404s` | `2.425s` | **`1.148s`** | **`-52.7%` (`2.11×` faster)** (`-18.2%` vs orig) |
| `t3code` `rgit log -p -n 200` | `1.965s` | `2.271s` | **`1.456s`** | **`-35.9%`** (`-25.9%` vs orig) |
| `t3code` `git diff HEAD~100..HEAD` | `0.331s` | `0.394s` | **`0.299s`** | **`-24.1%`** (`-9.7%` vs orig) |
| `t3code` `git archive HEAD` | `1.509s` | `1.682s` | **`1.418s`** | **`-15.7%`** (`-6.0%` vs orig) |

## Consequences & Trade-Offs

- **Zero new dependencies**: `Cargo.lock` remains at 119 packages (`0` external crates in `rgit-kernel`, `0` `gix-*`, `0` new `unsafe` in pack modules).
- **Crash safety (ADR-0003)**: Anchored `plan.tmp` spill and split-pack `.rgit-plan-*` / `.rgit-pack-*` staging directories are tested under `--features failpoints` (`maintenance.plan-spill-created`, `maintenance.plan-spill-before-reopen`, `maintenance.temp-pack-synced`, `maintenance.split-pack-staged`, `maintenance.pack-before-index`) in both `:error` and `:abort` modes with zero leaked files on error and intact `git fsck --strict` state on abort.
- **Residual RSS headroom on 4M+ object repos**: Fixed ODB inventory (`Inputs::packs` `BTreeMap`, `selected` `BTreeSet`, and resident `.idx` tables) plus transient Stage 1b per-worker `PathArena` / `visited_diff_pairs` brought `winget-pkgs` (`4.41M` objects) to `4.40 GiB` peak RSS at 8 threads — down ~`3.0 GiB` from Track B's `7.38 GiB`, though still above C Git's `3.35 GiB`. Further reducing `Inputs::packs` and Stage-1b worker transient memory remains straightforward follow-up work.
- **Scoped follow-up layers**: Quality-gated auto-bloat promotion during ordinary `repack -a -d` / `gc`, daily-ops read-path optimizations, transport transfer improvements, and raised DoS/size caps for 100 MiB+ blobs and 500K+ refs remain intentionally separated into Layers 3–6 of the stack.
