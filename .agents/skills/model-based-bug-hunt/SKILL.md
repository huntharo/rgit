---
name: model-based-bug-hunt
description: Hunt rgit bugs with model-based testing (MBT) and independent state oracles. Use when fixing or investigating bugs in rule-heavy logic, index/tree/ref/reftable/merge state machines, caches, concurrency, or C Git interoperability, or when asked "did we MBT this?" or "find more wiggles".
---

# Model-Based Bug Hunting for `rgit`

Use model-based testing (MBT) to turn a reported bug or rule-heavy subsystem into a broad, deterministic search over real `rgit-kernel` and `rgit-core` entry points backed by an independent oracle. For proactive crash/interleaving simulation across write boundaries, pair with [dst-state-machine-audit](../dst-state-machine-audit/SKILL.md).

## Workflow

1. **State the broken promise in one sentence.** Write the smallest property that exercises the invariant (e.g., *"committed tree always equals stage-0 index entries"*, *"conflicting `stash pop` never drops `refs/stash`"*, *"merge-base matches brute-force DAG transitive closure regardless of commit timestamps"*). Watch it fail on pre-fix code before writing a fix.
2. **Drive real layers, not re-implemented stubs.** Call real `rgit-core` / `rgit-kernel` functions (or fresh `rgit` CLI processes for boundary tests) so lock acquisition, anchored `fsx` traversal, ref publication, and cache invalidation execute end-to-end.
3. **Keep generators deterministic and zero-bloat.** Prefer a tiny self-contained deterministic PRNG (`SplitMix64`) over adding heavy `Cargo.lock` dependencies, keeping MSRV `1.100.1` and `scripts/check-policy.py` green. Put every environment choice (hash format, ref backend, conflicting edits, clock skew) into the generated scenario so counterexamples replay deterministically.
4. **Take the oracle from the specification, not the implementation:**
   - **Independent in-memory state model** (e.g., `BTreeMap<Path, Blob>` for worktree/index/tree; transitive closure for DAG `merge-base`; map of ref -> OID/symref for files/reftable).
   - **Black-box C Git oracle** (`git fsck --strict`, `git status --porcelain`, `git ls-files -u`, `git rev-parse`, `git rev-list`) on independent disposable fixtures — never read C Git source.
   - **Assert as one labeled snapshot** so a mismatch names the exact step, seed, and first diverging layer.
5. **Search wide locally; keep CI fast.** Run hundreds or thousands of seeds locally (`RGIT_MBT_RUNS=1000 cargo test ...`) to uncover edge cases. Keep default CI counts bounded (< 2 s per integration test file) and **pin every shrunk counterexample as a named unit/integration regression test** calling the same replay helper.
6. **Prove each pinned case catches the bug.** Temporarily revert the fix (or disable the guard) in a scratch check, verify the pinned test fails with the expected invariant violation, restore, and re-verify green.
7. **Verify full repository gates.** Run `python3 scripts/check-policy.py`, `cargo fmt --all -- --check`, `cargo clippy --workspace --all-targets --locked -- -D warnings`, `cargo test --workspace --locked`, and `cargo test --workspace --locked --features failpoints`.

## High-Value `rgit` MBT Targets

- **Worktree / Index / Commit / Reset / Restore / Stash (`W-01`):** interleaved writes, stages, partial updates, `commit --amend`, `reset --soft/--mixed/--hard`, `restore --staged/--worktree`, `rm`, `mv`, `stash push/apply/pop`.
- **History Integration (`W-03`):** random small commit DAGs with `merge`, `cherry-pick`, `revert`, `rebase`, conflicts, `--continue`, `--skip`, and `--abort`.
- **Refs & Reftable:** batched updates, overwrites, deletions/tombstones, symrefs, prefix listings, and stack compaction under concurrent writers.
- **DAG Queries (`W-02`):** randomized DAGs with skewed/equal/backward commit timestamps verifying `merge-base` and `rev-list` against brute-force reachability.
