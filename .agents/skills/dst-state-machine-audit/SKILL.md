---
name: dst-state-machine-audit
description: Proactively audit rgit stateful engines, crash recovery boundaries, and transport/lock seams using single-process Deterministic Simulation Testing (DST), `--features failpoints`, virtual clocks, and fault-injecting in-memory transports. Use when hardening write lifecycles, merge/rebase/stash recovery, reftable compaction, pack quarantine, or transport framing before bugs hit.
---

# Proactive DST & Crash-Recovery Audit for `rgit`

Proactively harden `rgit`'s stateful engines and write/network seams against crashes, partial writes, competing writers, and hostile network streams before regressions ship. Read [ADR-0003](../../../../docs/decisions/0003-local-write-lifecycle.md), [ADR-0004](../../../../docs/decisions/0004-anchored-filesystem-access.md), and [ADR-0006](../../../../docs/decisions/0006-transport-execution-trust.md) before auditing.

## 1. Highest-Leverage Target Engines

Prioritize stateful surfaces with multi-phase writes or external I/O seams:
- **Write lifecycle & locks:** `crates/rgit-core/src/write/{lock,index,object,refs,commit,branch,switch,reset,worktree}.rs`
- **History & conflict recovery (`W-03`):** `crates/rgit-core/src/write/{merge,rebase,stash}.rs`
- **Reftable stack & compaction:** `crates/rgit-core/src/reftable/`
- **Transport quarantine & wire framing:** `crates/rgit-core/src/transport/{wire,quarantine,transfer,push,client}.rs`
- **Maintenance & pack/graph writers:** `crates/rgit-core/src/maintenance/`

## 2. Deterministic Simulation Patterns

1. **Exercise every crash cut with `--features failpoints`:**
   - Run `cargo test --workspace --locked --features failpoints` and add failpoint cuts at every phase boundary (after object write, after temp pack write, before `.idx` publication, before lock rename, after reflog append, mid-rebase step, between `stash apply` and `stash drop`).
   - Confirm release builds remain inert (`release_build_ignores_failpoint_environment`).
   - After every simulated crash, open the repository from a **fresh process / fresh handle** and assert:
     - Objects-before-names holds (`git fsck --strict` passes, zero dangling ref targets).
     - Foreign locks are never removed or clobbered.
     - Persisted recovery metadata (`MERGE_HEAD`, `CHERRY_PICK_HEAD`, `REVERT_HEAD`, `rebase-merge/`, `refs/stash`) survives intact so `--abort` or `--continue` succeeds cleanly.
2. **Fault-inject in-memory transports (zero live network required):**
   - Feed real `rgit-core::transport` decoders/quarantine logic with deterministic faulted streams: truncated pkt-lines, invalid length headers, corrupt pack CRC/checksum, cyclic or over-deep `REF_DELTA`/`OFS_DELTA`, missing tree/blob connectivity breaks, mid-stream cancellation, HTTP redirect downgrades, and partial per-ref push acknowledgments.
   - Assert **zero objects and zero refs leak out of quarantine** on any fault and pre-existing repository bytes remain byte-identical.
3. **Simulate concurrent writers & parent-directory swaps:**
   - Interleave competing CAS ref updates, lock contention, and anchored parent-directory swaps (`fsx`), verifying explicit refusal or truthful uncertain-outcome classification (never silent clobber or ambient path fallback).
4. **Deterministic clocks:** Inject fixed timestamps (`GIT_AUTHOR_DATE` / `GIT_COMMITTER_DATE` or explicit clock parameters) — never rely on wall-clock `sleep` calls or racy timestamps.

## 3. Prove Non-Vacuity & Keep CI Fast

- Run wide seeded sweeps locally; commit shrunk failing cases as named tests.
- Verify every new DST assertion **fails** when the corresponding guard (lock check, quarantine validation, CAS compare, or pre-drop check) is temporarily disabled.
- Verify `python3 scripts/check-policy.py`, `cargo fmt --all -- --check`, `cargo clippy --workspace --all-targets --locked -- -D warnings`, `cargo test --workspace --locked`, and `cargo test --workspace --locked --features failpoints`.
