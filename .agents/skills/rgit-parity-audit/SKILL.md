---
name: rgit-parity-audit
description: Audit rgit for dual-path parity drift, silent field/error drops, and wildcard catch-alls across SHA-1 vs. SHA-256, files-ref vs. reftable, loose vs. pack vs. MIDX, Smart HTTP/HTTPS vs. SSH, Linux/macOS/Windows fsx backends, and rgit vs. C Git, converting findings into exhaustive Rust contracts and differential parity tests.
---

# `rgit` Multi-Axis Parity & Exhaustive Contract Audit

Audit boundaries where two storage, protocol, hash, or OS paths must produce identical repository semantics. Convert ad-hoc checks and wildcard matches into compile-time exhaustive Rust contracts and cheap differential parity tests.

## `rgit`'s Six Parity Axes

| Parity Axis | Surfaces to Compare | Classic Drift Failure Modes |
| --- | --- | --- |
| **1. SHA-1 vs. SHA-256** | Object hashing, pack/idx/MIDX/commit-graph codecs, reftable v1/v2, transport capability negotiation, CLI `init`/`commit`/`merge`/`stash`/`tag` | Hardcoded 20-byte slice, wrong zero-OID length, SHA-1-only fanout/header version |
| **2. Files-ref vs. Reftable** | `branch`, `switch`, `reset`, `tag`, `merge`, `rebase`, `fetch`, `push`, `gc`, reflogs, `HEAD` symref | Command works on files-ref but refuses reftable, skips reflog, or leaves stale packed-refs |
| **3. Loose vs. Pack vs. MIDX** | `cat-file`, `status`, `diff`, `log`, `show`, `merge-base`, `fsck`, `repack` | Object readable loose but fails via MIDX-only pack (no `.idx`), or delta depth/base mismatch |
| **4. Smart HTTP/HTTPS vs. SSH** | `ls-remote`, `clone`, `fetch`, `push`, `pull`, capability policy, cancellation | Scheme-specific rewrite bypass, missing tag-difference report, or divergent partial-ack handling |
| **5. Linux vs. macOS APFS vs. Windows NTFS** | `crates/rgit-core/src/fsx/{unix,windows,portable}.rs`, `crates/rgit-fs-win`, APFS live/final-unmap mmap gates | Ambient path fallback on error, path-spelling mismatch in lock errors, Darwin `x86_64` vs `arm64` ABI mismatch (`statfs$INODE64`), case/reparse-point bypass |
| **6. `rgit` vs. C Git** | Independent black-box C Git fixtures (`git fsck --strict`, `status --porcelain`, `ls-files -u`, `rev-list`, `verify-pack`, `commit-graph verify`) | Subtle index stage ordering, tree sort order, conflict markers, stash parent ordering, or exit code drift |

## Audit Procedure

1. **Inventory drift hot spots with bounded searches:**
   - Search `crates/` for hardcoded `20` / `40` OID lengths, `RefStorage` / `ObjectFormat` branches, `#[cfg(unix)]` / `#[cfg(windows)]` divergences, and catch-all `_ =>` arms on policy/error/format enums.
2. **Enforce compile-time exhaustiveness:**
   - Replace `_ =>` wildcards over internal policy, capability, object-format, ref-backend, and conflict-classification enums with exhaustive `match` arms so adding a new variant forces an explicit decision at compile time.
   - Keep shared byte/wire/policy validation in `rgit-kernel` so `rgit-core` callers never maintain duplicate prefix or allowlist tables.
3. **Write parameterized differential parity tests:**
   - Factor scenario helpers over `(ObjectFormat, RefBackend)` (and `(Loose, Packed, MidxOnly)` where applicable) so every workflow runs identically across the full matrix and asserts zero semantic diff against C Git (`git fsck --strict`).
   - Prove every new parity test catches a real discrepancy (or fails when one axis is broken) and stays fast in CI.
4. **Verify all gates:** `python3 scripts/check-policy.py`, `cargo fmt --all -- --check`, `cargo clippy --workspace --all-targets --locked -- -D warnings`, `cargo test --workspace --locked`, and `cargo +1.88.0 test --workspace --locked` (when Rust 1.88 is installed).
