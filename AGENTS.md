# Development

- Read `docs/compatibility.md` and the relevant decision before changing behavior.
- Keep the public README short. The project is an experimental rewrite of Git using Rust.
- Keep repository operations in `rgit-core`; the CLI owns arguments, output and exit codes.
- Runtime code must not invoke C Git, hooks, helpers or a shell. Tests may use C Git as an independent fixture generator and comparison implementation.
- Preserve native path bytes. Refuse unsupported capabilities explicitly; do not silently fall back to another executable.
- Repository mutations follow `docs/decisions/0003-local-write-lifecycle.md`: refuse unsupported capabilities before the first write, write objects before names, publish only through lock-then-rename with compare-and-swap under the lock, and never remove another writer's lock. Each new write workflow needs the independent lifecycle oracle, failpoint recovery tests and native live/final-unmap APFS gates (Linear PWR-174) before it merges.
- Library operations return errors, preserve their causes and never exit or change process-global cwd.
- Add meaningful independent conformance or regression coverage when changing repository semantics. Record platform skips honestly.
- Run `cargo fmt --all -- --check`, `cargo clippy --workspace --all-targets --locked -- -D warnings`, `RUST_MIN_STACK=2097152 cargo test -p rgit-cli --bin rgit --locked`, targeted tests for the crates/modules you touched (e.g. `cargo test -p rgit-cli --test cli_suite <module> --locked` and affected `rgit-core`/`rgit-kernel` tests), `python3 scripts/check-policy.py`, and `python3 formal/spec/check_spec.py` under the local CPU checkout and parallelism caps in [`docs/local-cpu-checkout.md`](docs/local-cpu-checkout.md). Leave the full cross-OS `cargo test --workspace --locked` matrix to GitHub Actions CI unless full local verification is explicitly requested — never run `cargo test --workspace --locked` concurrently across multiple worktrees on the same Mac (parallel `cli_suite` subprocess storms saturate `syspolicyd` and `fseventsd`).
- Keep PRs/MRs scoped. Record compatibility differences and decisions in `docs/`.

## Local CPU checkout, Rust parallelism & warm worktrees

Before local `cargo build`, `cargo check`, `cargo clippy`, `cargo test`, `cargo mutants`, or benchmarks, reserve CPUs via PwrAgent Resources and cap Cargo parallelism as [`docs/local-cpu-checkout.md`](docs/local-cpu-checkout.md) specifies:
- Call `resource_checkout_discover`, request `units` (**4** for focused single-crate/single-test checks; up to **`min(8, capacity - 2)`** for full-workspace builds/tests on a shared multi-project host; full `capacity` only for exclusive benchmarks), wait via `resource_checkout_wait` if queued (never sleep/poll), and always `release` on exit (even on failure). In Code Mode, prefer `resource_checkout_acquire` with `try`/`finally` `releaseAction`.
- Enforce the granted count `N` directly in the command environment: `RUSTC_WRAPPER=sccache CARGO_BUILD_JOBS=$N RUST_TEST_THREADS=$N cargo ...` (or `4` if checkout tools are unavailable). Leave `codegen-units` and `RUSTFLAGS` untouched so Cargo fingerprints stay warm.
- Reuse existing warm worktrees (via `move_thread_workspace`) instead of creating fresh worktrees that recompile all 149 packages from scratch. Squash-merge warm-worktree PRs **without `--delete-branch`**.
- After pushing or merging a PR, skip extra local build/test loops and delete the worktree’s `target/` and `.local/` caches once idle.

## Dependency changes

- Preserve Rust 1.94.1 support (the pinned toolchain and MSRV) and use the locked workspace graph in checks.
- Use cargo-deny 0.20.2 and cargo-about 0.9.2, matching CI. After updating
  dependencies, run `cargo deny --locked check` and regenerate the release
  notice with `cargo about generate --locked --fail licenses/about.hbs > THIRD_PARTY_LICENSES`.
  Commit the notice with the lockfile changes. Keep `deny.toml` and `about.toml`
  aligned on the target list and approved licenses.

## Clean-room development and verification

- Never read C Git source files (GPL-2.0). Use public Git specifications and black-box C Git on independent test fixtures. Access `~/github/git` only through `git ls-files`, `git log --numstat`, `git rev-parse` and `loccount` for LOC and history metadata. Never copy or translate C Git code. Gitoxide (MIT OR Apache-2.0) metadata and concepts may inform a design. Never copy or translate Gitoxide code.
- Follow [ADR-0005](docs/decisions/0005-zero-gix-verified-architecture.md). Keep `rgit-kernel` Sans-I/O, free of external dependencies, `#![no_std]` with `alloc`, and `#![forbid(unsafe_code)]`. Use Anneal Profile v2-admitted MIR and typed errors. Keep repository orchestration in `rgit-core`, filesystem effects handle-anchored in `rgit-core/src/fsx/`, and CLI presentation in `rgit-cli`.
- Apply the [formal verification SOP](docs/formal-verification.md) to affected requirements. Update Lean traceability, inspect untainted v3 receipts, run Rust anti-vacuity mutations for changed proofs, and keep native boundary oracles current.

## Engineering audit & accounting skills

Use the project skills under `.agents/skills/` (symlinked at `.claude/skills`) to keep quality high as features land:
- `loc-accounting`: clean-room `loccount 2.29` snapshots for `rgit`, `gitoxide`, and `git` (saved under ignored `.local/loc-accounting/`).
- `model-based-bug-hunt` & `dst-state-machine-audit`: seeded MBT/oracles and deterministic crash/interleaving simulation (`--features failpoints`).
- `boundary-mutation-policy-audit`: exhaustive policy matrices, `formal/anneal/check_mutations.py`, and scoped `cargo-mutants` in `.local/`.
- `rgit-parity-audit`, `rgit-scaling-audit`, & `runtime-tripwires-and-fanout-budgets`: multi-axis parity (SHA-1/SHA-256, files/reftable, loose/pack/MIDX, Linux/macOS/Windows, C Git), `O(n²)` cliff detection, and 10×/100× deterministic work budgets.

When drafting or editing PR titles and descriptions for huntharo, apply `~/.codex/pr-style.md` when available and the repository PR template. Use GitHub attachments for screenshots/videos; do not create commits solely to host media.
