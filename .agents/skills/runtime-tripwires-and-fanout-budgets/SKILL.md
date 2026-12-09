---
name: runtime-tripwires-and-fanout-budgets
description: Eliminate silent runtime degradations and lock in deterministic 10×/100× operation & fanout budgets for rgit (anchored fsx, corruption propagation, trust policy, ODB/pack/reftable/status work counts). Use during periodic hardening rounds or when auditing silent fallbacks and multiplicative I/O storms.
---

# Runtime Boundary Invariants & 10×/100× Work Budgets for `rgit`

Turn silent degradations into explicit, observable errors and lock deterministic 10×/100× operation counts into CI so regressions fail loudly instead of creeping in silently. Read [ADR-0004](../../../../docs/decisions/0004-anchored-filesystem-access.md), [ADR-0006](../../../../docs/decisions/0006-transport-execution-trust.md), and [docs/compatibility.md](../../../../docs/compatibility.md).

## 1. Silent Degradations Forbidden in `rgit`

Audit code paths for silent fallbacks that violate `rgit`'s contracts (PRD 05 `W-06` and ADR-0004/0006):
- **Never silently fall back from anchored `fsx` to ambient paths** after an `openat2`/`openat`/`rgit-fs-win` failure.
- **Never present a corrupt repository as clean, empty, or detached:** corrupt packs, `.idx`, MIDX, commit-graph, index checksums, reftable blocks, or refs must propagate typed errors with cause (never swallowed with `.ok()` or `unwrap_or_default()`).
- **Never silently ignore unsupported capabilities or trust-policy violations:** hooks, clean/smudge/LFS filters, `ext::`, credential helpers, unknown/changed SSH host keys, and untrusted TLS certs must fail closed before mutation.
- **Never collapse post-rename uncertainty into "unchanged" or "absent":** preserve `Unavailable` vs confirmed `Absent`/`NotRegular` evidence on Windows lock observation.
- **Never spawn external processes at runtime:** enforced mechanically by [scripts/check-policy.py](../../../../scripts/check-policy.py).

## 2. Deterministic 10× / 100× Operation Budgets

Use paired synthetic topologies at `N = 10` and `N = 100` (or `N = 100` and `N = 1000` for pure in-memory `rgit-kernel` codecs) with **deterministic integer counters** (never wall-clock latency assertions):

1. Measure real `rgit-kernel` and `rgit-core` paths:
   - Object reads / pack decodes / MIDX lookups per `status`, `diff`, `log`, or `merge-base`.
   - Reftable block reads & binary-search probes per point lookup and prefix scan.
   - Anchored directory opens / `stat` calls per `status` / `add` / `clean`.
   - Cumulative bytes scanned during fragmented pkt-line / pack-stream ingest.
2. Pair every `small_n` / `large_n` budget check with an explicit subquadratic scaling assertion:
   ```rust
   fn assert_subquadratic(name: &str, small_n: usize, large_n: usize, small_work: usize, large_work: usize, max_ratio: f64) {
       assert!(small_work > 0, "{name}: small_work must be non-zero");
       let ratio = large_work as f64 / small_work as f64;
       assert!(
           ratio <= max_ratio,
           "{name}: work grew {ratio:.2}x from N={small_n} ({small_work}) to N={large_n} ({large_work}), exceeding {max_ratio:.2}x"
       );
   }
   ```
3. Prove every invariant test catches a simulated silent fallback (e.g., swallowing an error or replacing a lookup with a linear scan) before committing.

## 3. Verification

1. Run targeted budget & invariant suites (`cargo test --workspace --locked` and `--features failpoints`), confirming tests stay fast in debug builds.
2. Run `python3 scripts/check-policy.py`, `cargo fmt --all -- --check`, and `cargo clippy --workspace --all-targets --locked -- -D warnings`.
3. Report audited boundaries, 10× vs 100× operation counts and ratios, any silent fallback eliminated, and follow-up Linear issues for out-of-scope findings.
