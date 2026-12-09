# Development

- Read `docs/compatibility.md` and the relevant decision before changing behavior.
- Keep the public README short. The project is an experimental rewrite of Git using Rust.
- Keep repository operations in `rgit-core`; the CLI owns arguments, output and exit codes.
- Runtime code must not invoke C Git, hooks, helpers or a shell. Tests may use C Git as an independent fixture generator and comparison implementation.
- Preserve native path bytes. Refuse unsupported capabilities explicitly; do not silently fall back to another executable.
- Repository mutations follow `docs/decisions/0003-local-write-lifecycle.md`: refuse unsupported capabilities before the first write, write objects before names, publish only through lock-then-rename with compare-and-swap under the lock, and never remove another writer's lock. Each new write workflow needs the independent lifecycle oracle, failpoint recovery tests and native live/final-unmap APFS gates (Linear PWR-174) before it merges.
- Library operations return errors, preserve their causes and never exit or change process-global cwd.
- Add meaningful independent conformance or regression coverage when changing repository semantics. Record platform skips honestly.
- Run `cargo fmt --all -- --check`, `cargo clippy --workspace --all-targets --locked -- -D warnings` and `cargo test --workspace --locked`.
- Keep PRs/MRs scoped. Record compatibility differences and decisions in `docs/`.

## Clean-room development and verification

- Never read C Git source files (GPL-2.0). Use public Git specifications and black-box C Git on independent test fixtures. Access `~/github/git` only through `git ls-files`, `git log --numstat`, `git rev-parse` and `/Users/huntharo/.local/bin/loccount` for LOC and history metadata. Never copy or translate C Git code. Gitoxide (MIT OR Apache-2.0) metadata and concepts may inform a design. Never copy or translate Gitoxide code.
- Follow [ADR-0005](docs/decisions/0005-zero-gix-verified-architecture.md). Keep `rgit-kernel` Sans-I/O, free of external dependencies, `#![no_std]` with `alloc`, and `#![forbid(unsafe_code)]`. Use Anneal Profile v2-admitted MIR and typed errors. Keep repository orchestration in `rgit-core`, filesystem effects handle-anchored in `rgit-core/src/fsx/`, and CLI presentation in `rgit-cli`.
- Apply the [formal verification SOP](docs/formal-verification.md) to affected requirements. Update Lean traceability, inspect untainted v3 receipts, run Rust anti-vacuity mutations for changed proofs, and keep native boundary oracles current.

When drafting or editing PR titles and descriptions for huntharo, apply `~/.codex/pr-style.md` when available and the repository PR template. Use GitHub attachments for screenshots/videos; do not create commits solely to host media.
