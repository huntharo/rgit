---
name: boundary-mutation-policy-audit
description: Audit rgit security boundaries, parsers, and policy tables using exhaustive Rust combinatorial matrices (always-on CI), Anneal anti-vacuity mutations (`formal/anneal/check_mutations.py`), and diff-scoped `cargo-mutants` isolated in `.local/mutants-eval/`. Use when hardening execution-trust policies, URL/config/ref/path validators, 3-way merge tables, or verifying tests kill flipped-branch mutants.
---

# Boundary Policy Matrix & Scoped Mutation Audit for `rgit`

Verify that imperative guards, parsers, capability policies, and `rgit-kernel` functions have zero untested leak combinations or surviving flipped-branch mutants. Pair with [rgit-parity-audit](../rgit-parity-audit/SKILL.md) to eliminate wildcard `_ =>` catch-alls before mutating.

## 1. Pick the Right Tool for the Surface

| Surface | Primary Tool | Runs In |
| --- | --- | --- |
| **Finite policy & decision matrices** (URL schemes × `insteadOf`/`pushInsteadOf` × forbidden config keys; 3-way merge `base × ours × theirs` modes/states; refname & path byte classes; execution capabilities) | **100% Cartesian Rust enumeration tests** + exhaustive `match` without `_ =>` | Every PR via `cargo test --workspace --locked` (< 50 ms, zero new deps) |
| **Verified `rgit-kernel` roots** (`dag`, `oid`, `path`, `refname`, `reftable`, `pktline`, `transport`, `merge`, `commit_graph`) | **Anneal Profile v2 + anti-vacuity mutations** (`formal/anneal/check_mutations.py` + `formal/spec/check_spec.py`) | Every PR via `Anneal` & `Lean` workflows (untainted Schema v3 receipts) |
| **Imperative boundary parsers & guards in `rgit-core`** (`transport/mod.rs`, `transport/quarantine.rs`, `store/discover.rs`, `write/lock.rs`, `fsx/*`) | **Diff/file-scoped `cargo-mutants`** isolated in gitignored `.local/mutants-eval/` | On-demand local hardening audit (never add to `Cargo.toml`/`Cargo.lock`) |

## 2. Lock Down Finite Policies Exhaustively (First Choice)

1. **Enumerate 100% of finite combinations** directly against production functions instead of sampling:
   - Every URL scheme (`http`, `https`, `ssh`, `git`, `file`, `ext::`, `fd::`, malformed, control-char smuggling) × rewrite rule (`insteadOf`, `pushInsteadOf`, multi-hop) × forbidden repo config (hooks, clean/smudge/LFS filters, fsmonitor, credential helpers, `http.sslVerify=false`, `core.sshCommand`, `include.path`).
   - Every 3-way merge combination of `(base, ours, theirs)` across absent, file A, file B, executable bit, symlink, directory, and binary content.
   - Refname forbidden bytes, `..`, `@{`, `.lock`, trailing `/`, `.git` path components, NTFS/HFS+ case-folded collisions, and symlink/FIFO leaves.
2. **Assert fail-closed pre-mutation behavior:** verify rejected inputs return typed errors **before** any socket dial, disk write, lock creation, or process spawn.
3. **Eliminate silent catch-alls:** audit security/policy `match` arms for `_ =>` wildcards that could silently admit a newly added enum variant.

## 3. Run Scoped Mutation Testing Locally (`.local/mutants-eval/`)

Never run `cargo-mutants` unscoped across the entire workspace. Scope strictly to compact boundary files or branch diffs, and keep the tool out of `Cargo.toml`/`Cargo.lock`:

```bash
# Install into ignored .local/ if needed (never touch Cargo.toml)
cargo install --root .local/mutants-eval --locked cargo-mutants

# Mutate one boundary file or git diff against origin/main
.local/mutants-eval/bin/cargo-mutants --in-diff <(git diff origin/main) -o .local/mutants-eval/out -- --locked
.local/mutants-eval/bin/cargo-mutants --file crates/rgit-core/src/transport/quarantine.rs -o .local/mutants-eval/out -- --locked
```

Triage survivors deliberately:
- **Fix immediately:** surviving security/trust-policy flips, dropped validation checks, bypassed quarantine/fsck checks, skipped CAS/lock-identity comparisons, or uncovered error branches.
- **Ignore equivalent noise:** formatting/display strings or redundant defensive bounds already enforced by an outer layer.
- Re-run on the mutated file to confirm targeted survivors move from `MISSED` to `CAUGHT`.

## 4. Verification

1. `python3 scripts/check-policy.py` (zero `gix`, zero `unsafe` outside `rgit-fs-win`, zero runtime `Command::new`, zero `rgit-kernel` deps).
2. `cargo fmt --all -- --check` and `cargo clippy --workspace --all-targets --locked -- -D warnings`.
3. `cargo test --workspace --locked` and `cargo test --workspace --locked --features failpoints`.
4. `python3 formal/spec/check_spec.py` (and `formal/anneal/check_mutations.py` when kernel roots change).
