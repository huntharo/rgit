---
name: rgit-scaling-audit
description: Find quadratic O(n²) or multiplicative O(n × m) work in rgit using deterministic operation/byte counters and controlled n/2n/4n scaling probes. Use when changing ODB/pack/MIDX lookups, index/tree/status/diff scans, DAG merge-base/rev-list, reftable stacks, 3-way merge, or streaming pkt-line/pack decoders.
---

# `rgit` Scaling Audit (`O(n²)` & Multiplicative Work Hunt)

Audit `rgit-kernel` and `rgit-core` hot paths from the real entry point through downstream work. Catch `O(n²)` and `O(n × m)` cliffs hidden behind small test fixtures before large repositories expose them.

## Where Scaling Cliffs Hide in a Git Engine

| Subsystem | Dimensions to Scale | Deterministic Counters to Measure |
| --- | --- | --- |
| **MIDX & Pack Index** | Number of packs `P`, objects per pack `O`, delta chain length `D` | Comparisons during pack-name dedup, OID binary searches, full-pack re-scans, repeated delta-base decodes |
| **Index & Tree Codecs** | Tracked entries `N`, nested directory depth `H`, path length `L` | Bytes scanned/copied, `Vec::remove(0)` or repeated full-slice sorts, tree rebuilds per entry |
| **`status` / `diff` / `ignore` / `attrs`** | Tracked files `N`, untracked files `U`, ignore/attr rule count `R` | Anchored `stat`/open calls, rule evaluations per path, repeated directory walks or buffer rescans |
| **DAG (`merge-base`, `rev-list`, `log`)** | Commit count `C`, merge density `M`, pathspec count | Commits visited/parsed per query, priority-queue pops, repeated ancestor walks without memoization |
| **Reftable Stacks** | Refs `N`, table count `T`, restart interval, prefix length | Block reads, key-prefix decodes, merge comparisons during compaction/lookup |
| **Streaming Transport & Quarantine** | Pkt-line count `K`, chunk fragmentation (1-byte / split headers), pack size | Cumulative bytes scanned across chunks (watch for rescanning growing buffers from byte 0!) |
| **3-Way Line Merge** | File lines `L`, hunk count `H` | Diff/LCS cell operations and line comparisons |

## Two-Probe Audit Method

1. **Controlled `n`, `2n`, `4n` (and `10` vs `100` / `100` vs `1000`) growth probes:**
   - Scale each dimension independently, then together (an `O(n × m)` bug looks linear when one dimension is fixed).
   - Prefer **deterministic operation/byte/lookup counters** over wall-clock timings so assertions never flake across slow CI runners.
   - Compute the growth ratio (`work(4n) / work(n)` or `work(100) / work(10)`):
     - Linear `O(n)` at 10× scales by `~10×`; `O(n log n)` scales by `~15–20×`; quadratic `O(n²)` explodes to `~100×`!
2. **Seeded MBT with per-operation work assertions:**
   - Drive realistic multi-step sequences (e.g., incremental `add` + `status`, streaming fragmented pkt-lines, repeated reftable appends) and assert total work stays within the expected bound.

## Fix & Lock In the Regression

- Fix repeated work at its source (e.g., `HashSet`/`BTreeSet` dedup instead of linear scan, binary search over sorted tables, cursor-based incremental parsing, memoized delta bases, single-pass tree walks).
- Verify the deterministic scaling probe **fails on pre-fix code** and **passes with subquadratic ratio** after the fix.
- Keep checked-in scaling regressions fast (< 500 ms in debug mode) and verify `scripts/check-policy.py`, `cargo fmt`, `cargo clippy`, and `cargo test --workspace --locked`.
