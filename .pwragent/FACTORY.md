---
autopilot:
  mode: semi_auto
  preferred_backend: codex
  max_concurrent_runs: 2

intake:
  trackers:
    - local
    - linear
  red_main: true
  # Linear project scoping note:
  # All PwrDrvr repositories share Linear team `PWR` (`PwrDrvr`); `rgit` is
  # Linear project `P-PWR-11` (`77206b6b-2e85-4333-9603-6207199b17c5`).
  # Leave `linear_team` commented out here until PwrAgent supports
  # `intake.linear_project` in `.pwragent/FACTORY.md` (or set both
  # `linearTeamKey: "PWR"` and `linearProjectId: "77206b6b-2e85-4333-9603-6207199b17c5"`
  # in profile settings) so team-wide `PWR` intake does not pull unrelated
  # projects (Dormer, Riser, PwrAgent, PwrTrader, etc.) into `rgit`.
  # linear_team: PWR
  # linear_project: P-PWR-11

triage:
  spec_needed_threshold: 0.6
  sensitive_forces_human: true

verify:
  commands:
    - cargo fmt --all -- --check
    - cargo clippy --workspace --all-targets --locked -- -D warnings
    - python3 scripts/check-policy.py
    - cargo test --workspace --locked
    - cargo test --workspace --locked --features rgit-core/failpoints

risk_routing:
  allow_github_approved_ready: true
  allow_low_risk_fast_path: true
  low_risk_max_lines: 80
  low_risk_max_files: 5

review:
  max_rounds: 3
  later_rounds: new_diff
  coverage: exact_head
  two_tier_enabled: true
  max_agent_batches: 2
  tier1_provider: auto

seats:
  by_band:
    low: 0
    medium: 1
    high: 1
  always_human:
    - crates/rgit-fs-win/**
    - crates/rgit-kernel/**
    - formal/anneal/**
    - Cargo.lock
    - scripts/check-policy.py

workflow:
  name: Verified PR
  steps:
    - id: commit
      kind: commit
      label: Commit
      gate: auto
    - id: audit
      kind: prompt
      label: Engineering audit
      badge: Audited
      gate: auto
      when: logic
      text: "Run the applicable repository verification skills under .agents/skills/ (model-based-bug-hunt, dst-state-machine-audit, rgit-parity-audit, rgit-scaling-audit, boundary-mutation-policy-audit, runtime-tripwires-and-fanout-budgets). Confirm SHA-1/SHA-256 x files/reftable C Git parity, --features failpoints recovery, native macOS APFS live/final-unmap gates, 512 KiB/1 MiB CLI parser stack compliance, Cargo.lock stability, and python3 formal/spec/check_spec.py."
    - id: review
      kind: review
      label: /review
      badge: Reviewed
      gate: auto
      resolve_findings: true
      fix_rounds: 2
    - id: rebase
      kind: rebase
      label: Rebase
      badge: Rebased
      gate: auto
    - id: open_pr
      kind: open_pr
      label: Open PR
      gate: auto
      draft: false
---

# rgit Factory Engineering Contract

Follow `AGENTS.md`, `docs/compatibility.md`, `docs/formal-verification.md`, and `docs/decisions/0003-local-write-lifecycle.md` + `docs/decisions/0005-zero-gix-verified-architecture.md` on every task.

## Non-Negotiable Architecture & Clean-Room Rules

1. **Clean-room boundary:** Never read C Git source files (`~/github/git`, GPL-2.0) or copy/translate C Git or Gitoxide code. Use public Git specifications and black-box `git` CLI invocations on independent test fixtures.
2. **Zero external Git / zero `gix-*` / zero runtime subprocesses:** Runtime code must never spawn C Git, hooks, helpers, `ssh-keygen`, `gpg`, or a shell. `scripts/check-policy.py` must pass cleanly.
3. **Crate boundaries:**
   - `rgit-kernel`: Sans-I/O, zero external dependencies, `#![no_std]` with `alloc`, `#![forbid(unsafe_code)]`, Anneal Profile v2-admitted MIR.
   - `rgit-core`: Repository orchestration and handle-anchored filesystem access (`src/fsx/`), no `unsafe`.
   - `rgit-fs-win`: The only crate permitted `unsafe` (every block requires an explicit `// SAFETY:` invariant comment).
   - `rgit-cli`: Argument parsing, output formatting, and exit codes. Keep new CLI subcommands flattened/boxed so both the 512 KiB and 1 MiB parser stack tests pass on Windows.
4. **Dependency discipline:** Do not add crates to `Cargo.lock` unless explicitly authorized by the issue; prefer reusing existing locked crates.
5. **Write lifecycle & recovery (ADR-0003):** Refuse unsupported capabilities before the first write, write objects before names, publish only through lock-then-rename with compare-and-swap under the lock, and never remove another writer's lock. Every mutating workflow requires `--features failpoints` recovery tests and native macOS APFS live/final-unmap gates across `SHA-1`/`SHA-256` × `files`/`reftable`.
6. **Bug-fix proof rule:** Every bug fix, parity fix, or scaling cliff fix must first be proven failing with a pre-fix test/oracle, then pinned as a permanent regression test.
7. **Formal verification & MSRV:** Keep Rust MSRV `1.88.0` green. When changing `rgit-kernel`, `formal/anneal/`, or `formal/spec/`, update Lean traceability (`python3 formal/spec/check_spec.py`), keep Anneal v3 receipts untainted, and verify anti-vacuity mutations (`formal/anneal/check_mutations.py`).
8. **Build hygiene & CPU checkouts:** Follow `docs/local-cpu-checkout.md` before local Cargo builds, Clippy, or tests: discover the local CPU pool via `resource_checkout_discover`, reserve **4 units** for focused checks or up to **`min(8, capacity - 2)` units** for full-workspace suites (releasing on exit, even on failure), and pass `RUSTC_WRAPPER=sccache CARGO_BUILD_JOBS=$N RUST_TEST_THREADS=$N` without changing `codegen-units` or `RUSTFLAGS`. Reuse existing warm worktrees when available. Run local verification commands synchronously and report exact commands and pass/fail counts in the PR description. Required GitHub CI checks on `main` are:
   - `Workspace policy and LOC`
   - `Format and Clippy`
   - `Test (ubuntu-latest, Rust 1.94.1)`
   - `Test (ubuntu-latest, Rust 1.88.0)`
   - `Test (macos-latest, Rust 1.94.1)`
   - `Test (windows-latest, Rust 1.94.1)`
   - `Lean build and traceability audit`
   - `Verify kernel MIR (Profile v2)`
