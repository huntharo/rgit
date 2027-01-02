# Development

- Read `docs/compatibility.md` and the relevant decision before changing behavior.
- Keep the public README short. The project is an experimental rewrite of Git using Rust.
- Keep repository operations in `rgit-core`; the CLI owns arguments, output and exit codes.
- Runtime code must not invoke C Git, hooks, helpers or a shell. Tests may use C Git as an independent fixture generator and comparison implementation.
- Preserve native path bytes. Refuse unsupported capabilities explicitly; do not silently fall back to another executable.
- Repository mutations follow `docs/decisions/0003-local-write-lifecycle.md`: refuse unsupported capabilities before the first write, write objects before names, publish only through lock-then-rename with compare-and-swap under the lock, and never remove another writer's lock. Process-crash ordering and locking invariants are always on, while power-loss fsync durability follows Git-compatible `core.fsync` (default `committed,-loose-object`) and `core.fsyncMethod` (default `fsync`, opt-in `all`/`batch`/`full`). Each new write workflow needs the independent lifecycle oracle, failpoint recovery tests and native live/final-unmap APFS gates (Linear PWR-174) before it merges.
- Library operations return errors, preserve their causes and never exit or change process-global cwd.
- Add meaningful independent conformance or regression coverage when changing repository semantics. Record platform skips honestly.
- Run `cargo fmt --all -- --check`, `cargo clippy --workspace --all-targets --locked -- -D warnings`, `RUST_MIN_STACK=2097152 cargo test -p rgit-cli --bin rgit --locked`, targeted tests for the crates/modules you touched (e.g. `cargo test -p rgit-cli --test cli_suite <module> --locked` and affected `rgit-core`/`rgit-kernel` tests), `python3 scripts/check-policy.py`, and `python3 formal/spec/check_spec.py` under the local CPU checkout and parallelism caps in [`docs/local-cpu-checkout.md`](docs/local-cpu-checkout.md). Leave the full cross-OS `cargo test --workspace --locked` matrix to GitHub Actions CI unless full local verification is explicitly requested — never run `cargo test --workspace --locked` concurrently across multiple worktrees on the same Mac (parallel `cli_suite` subprocess storms saturate `syspolicyd` and `fseventsd`).
- Keep PRs/MRs scoped. Record compatibility differences and decisions in `docs/`.

## First-version bar: 100% correctness and meet, beat, or CRUSH C Git

Do not treat any feature or bug fix as "make a naive version work now and optimize it later." Your **first version** must retain **100% correctness** and **meet or beat — ideally CRUSH — C Git** on wall time, syscalls, and peak RSS. We do not ship `O(n²)` or `O(repo)` first drafts and clean them up in follow-up waves.

- **Design for asymptotic efficiency up front.** Work must scale with the output or changed set (`O(output)`, `O(changed)`, `O(log n)`), never full-repo walks, full-file loads when bounded/indexed reads exist, repeated object/tree/ref decodes, unbatched per-entry syscalls or lock acquisitions, or unbounded heap buffers.
- **Wire into existing fast paths from day one.** New commands, flags, and bug fixes must use `rgit`'s commit-graph (generation numbers + changed-path Bloom filters), MIDX/bitmaps, sparse/bounded pack and reftable windows, `TREE` cache-tree, and parallel worktree walks instead of routing through a slow fallback path that silently bypasses them.
- **Verify full Git correctness up front, not just the happy path.** Test against black-box C Git across SHA-1 and SHA-256, `files` and `reftable`, shallow/partial/sparse/linked-worktree/alternates repositories, non-linear history, whitespace/encoding edge cases, and concurrent lock contention. Do not leave an "unsupported capability" refusal for a routine Git case unless an ADR explicitly scopes it out.
- **Prove scale and head-to-head speed before review.**
  - Pin the complexity class with deterministic `n`/`2n`/`4n` work-count, syscall, or byte-read tests so an `O(n²)` or `O(repo)` regression fails CI immediately.
  - Benchmark release `rgit` head-to-head against black-box C Git on realistic scale (large synthetic fixtures or real OSS repos such as `linux.git`) on Boat Linux. If `rgit` is slower than C Git (`> 1.00×`) or uses materially more RSS, profile (`perf`/`strace`) and fix the hot path before shipping; if a residual gap is genuinely unavoidable, report the measured numbers and exact root cause upfront.
  - Never ship a cross-component performance regression: when touching shared layers (`store/pack`, `store/odb`, `store/refs`, `graph`, `status`, `diff`, `write/`), check that existing fast paths stay fast before review and PR creation.

## Local CPU checkout, Rust parallelism & warm worktrees

Before local `cargo build`, `cargo check`, `cargo clippy`, `cargo test`, `cargo mutants`, `scripts/license_tools.py`, or benchmarks, reserve CPUs via PwrAgent Resources and cap Cargo parallelism as [`docs/local-cpu-checkout.md`](docs/local-cpu-checkout.md) specifies:
- Call `resource_checkout_discover`, request `units` (**4** for focused single-crate/single-test checks and license tools; **`min(8, max(1, capacity - 2))`** — 8 on an 18-core host — for heavy/full-workspace builds and tests so two heavy threads coexist with 2 spare cores for OS/linkers; full `capacity` only for exclusive benchmarks), wait via `resource_checkout_wait` if queued (never sleep/poll), and always `release` on exit (even on failure). In Code Mode, prefer `resource_checkout_acquire` with `try`/`finally` `releaseAction`.
- Enforce the granted count `N` directly in the command environment (falling back to `4` CPUs locally when checkout tools are unavailable):
  `RUSTC_WRAPPER=sccache CARGO_BUILD_JOBS=$N RUST_TEST_THREADS=$N RAYON_NUM_THREADS=$N TOKIO_WORKER_THREADS=$N cargo ...`
  Leave `codegen-units` and `RUSTFLAGS` untouched so Cargo fingerprints stay warm. Outside CI, `scripts/run-ci-shard.py` also defaults unset vars from `PWRAGENT_CPU_BUDGET` or active `<pwragentRoot>/runtime/machine-cpu-budgets/*.json` (fallback `4`).
- Reuse existing warm worktrees (via `move_thread_workspace`) instead of creating fresh worktrees that recompile all 149 packages from scratch. Squash-merge warm-worktree PRs **without `--delete-branch`**.
- After pushing or merging a PR, skip extra local build/test loops and delete the worktree’s `target/` and `.local/` caches once idle.

## Boat Linux sandboxes

When running Linux builds, tests, audits, or benchmarks on Boat:
- **Prefer `small`** (2 vCPU / 4 GiB RAM) as the default sandbox size.
- **Use `default` (4 vCPU / 8 GiB RAM) only in a pinch** when a workload genuinely needs >4 GiB RAM (e.g., Chromium's ~4.3–5.3 GiB RSS peak) or 4 vCPUs for a heavy workspace build/audit.
- **Stop using `large`** (8 vCPU / 16 GiB RAM). Do not create `large` sandboxes unless the operator explicitly authorizes `large` for that run.
- **Never disable auto-stop** on a sandbox or fork (never leave a sandbox set to `Never on its own`).
- **Delete every sandbox you create as soon as it finishes** — including stopped parent/golden base sandboxes — and verify with `boat list --all --json` that none of your sandboxes remain before completing a task.

## Branch workflow

Follow this order for every PR, including drafts, unless the operator overrides it: commit, audit, fix, review with auto-fix, settle findings, open the PR. Mark progress on the work thread with `manage_thread_reactions`. Use only `add` and `remove`, because `set` and `clear` drop unrelated reactions.

1. **Commit and audit.** Commit the branch, fetch, and read its full diff from the merge base (`git diff origin/main...HEAD`). Add 👀 when starting all three audits on that commit:

   | Audit | What it must exercise in rgit |
   | --- | --- |
   | [`model-based-bug-hunt`](.agents/skills/model-based-bug-hunt/SKILL.md) | Rules and state the branch touches, compared with an independent model or black-box C Git through real `rgit-core`, `rgit-kernel` or CLI entry points. |
   | [`rgit-scaling-audit`](.agents/skills/rgit-scaling-audit/SKILL.md) | Deterministic operation and byte counts at `n`, `2n` and `4n` for each dimension the branch affects. |
   | `ge-deterministic-simulation-testing` | Replayable schedules, crashes or faults against real write, lock, recovery and transport entry points. [`dst-state-machine-audit`](.agents/skills/dst-state-machine-audit/SKILL.md) lists rgit's seams and failpoints. |

   - `ge-deterministic-simulation-testing` is installed with the agent, not stored in this repository.
   - Record for each audit who ran it, the tested SHA, seeds or commands, measured sizes, results and limits, including audits that found nothing.
   - Report an audit, or any part of one, that is unavailable or does not apply, with the reason. Never count it as run. Reading a skill, passing the ordinary suites, or timings alone do not complete an audit.
   - The clean-room, CPU checkout and targeted-test rules in this file still apply, including where a skill suggests `cargo test --workspace`.
2. **Fix.** Fix confirmed issues, pin each one with a named regression test, rerun the affected checks, and commit.
3. **Review.** Before opening the PR, run a managed review of the committed branch against `main`: call `start_review` with `afterReview: "auto-fix"`, `reviewBackend: "codex"`, `model: "gpt-6.3-astra"` and `reasoningEffort: "high"`. Never use Fable for this workflow. The review starts after the turn ends, so pass the remaining steps as `continuation` and end the turn.
   - If the managed launcher or model is unavailable, report the blocker and wait for an explicit operator override. Do not silently substitute a static review or another model.
   - Commit the fixes, rerun the affected checks, and settle every finding as described in [Deferred work and reviews](#deferred-work-and-reviews).
   - Add 🚀 only once the review with auto-fix has run.
4. **Open the PR.** Include the audit records and review outcome in the PR description.

After substantial new development, remove only the affected markers, rerun those steps, and restore each marker on its rerun. CI-only repairs and conflict-only rebases do not require a full restart.

After merge, remove 👀 and 🚀 and leave other reactions alone. After a direct push to `main`, remove those markers and add ✅ once a fresh fetch shows that `origin/main` contains the intended commits.

## Deferred work and reviews

- Settle every tracked finding (`list_reviews`) with `update_review_item`: `addressed` with the fix evidence, after committing the fix; `declined` with the reason; or `deferred` with the `todoId` of a linked `add_todo` card.
- Raise an `add_todo` card for other work worth doing outside the change. A note in a PR description, commit message or code comment does not replace the card.
- Give the card a `send_message` action when an existing thread owns the work, otherwise `start_thread`. Its prompt must stand alone, because the destination cannot see the card.
- A finding not worth doing needs no card. Explain that decision in your reply.

## Dependency changes

- Preserve Rust 1.100.1 support (the pinned toolchain and MSRV) and use the locked workspace graph in checks.
- Use `scripts/license_tools.py` for the same pinned cargo-deny and cargo-about forks as CI. It installs them under `.local/license-tools` and checks their provenance before use. Both use Rayon, so keep `RAYON_NUM_THREADS=$N` alongside Cargo's job limit. After updating dependencies, run these commands with a focused CPU checkout.
  ```sh
  N=4
  RUSTC_WRAPPER=sccache CARGO_BUILD_JOBS=$N RUST_TEST_THREADS=$N RAYON_NUM_THREADS=$N TOKIO_WORKER_THREADS=$N \
      python3 scripts/license_tools.py deny
  RUSTC_WRAPPER=sccache CARGO_BUILD_JOBS=$N RUST_TEST_THREADS=$N RAYON_NUM_THREADS=$N TOKIO_WORKER_THREADS=$N \
      python3 scripts/license_tools.py update-notices
  ```
  Commit the notice with the lockfile changes. Keep `deny.toml` and `about.toml` aligned on the target list and approved licenses.

## Clean-room development and verification

- Never read C Git source files (GPL-2.0). Use public Git specifications and black-box C Git on independent test fixtures. Access `~/github/git` only through `git ls-files`, `git log --numstat`, `git rev-parse` and `loccount` for LOC and history metadata. Never copy or translate C Git code. Gitoxide (MIT OR Apache-2.0) metadata and concepts may inform a design. Never copy or translate Gitoxide code.
- For Ubuntu 24.04 (`noble`) Boat sandboxes and PwrSuiteLab AWS EC2 (`SSM`) hosts, follow [`docs/black-box-git-oracle.md`](docs/black-box-git-oracle.md) to install `git 2.56.1` or build `git 2.98.0` into `/opt/git-2.98.0` as a black-box oracle without reading C Git source files.
- Follow [ADR-0005](docs/decisions/0005-zero-gix-verified-architecture.md). Keep `rgit-kernel` Sans-I/O, free of external dependencies, `#![no_std]` with `alloc`, and `#![forbid(unsafe_code)]`. Use Anneal Profile v2-admitted MIR and typed errors. Keep repository orchestration in `rgit-core`, filesystem effects handle-anchored in `rgit-core/src/fsx/`, and CLI presentation in `rgit-cli`.
- Apply the [formal verification SOP](docs/formal-verification.md) to affected requirements. Update Lean traceability, inspect untainted v3 receipts, run Rust anti-vacuity mutations for changed proofs, and keep native boundary oracles current.

## Engineering audit & accounting skills

Use the project skills under `.agents/skills/` (symlinked at `.claude/skills`) to keep quality high as features land:
- `loc-accounting`: clean-room `loccount 2.29` snapshots for `rgit`, `gitoxide`, and `git` (saved under ignored `.local/loc-accounting/`).
- `model-based-bug-hunt` & `dst-state-machine-audit`: seeded MBT/oracles and deterministic crash/interleaving simulation (`--features failpoints`).
- `rgit-crash-fuzz-audit`: seeded real-process SIGKILL storms and disk-byte corruption comparisons against C Git, with replayable scorecards; run for explicit crash/fsck parity audits rather than routine CI.
- `rgit-corpus-audit`: Boat-powered 82-repo real-world differential audit of release `rgit` against `git 2.56.1` (`ppa:git-core/ppa`) covering read/storage checks, commit replay, and 2-parent `merge-tree` (outputs saved under ignored `.local/corpus-audit/results/`).
- `boundary-mutation-policy-audit`: exhaustive policy matrices, `formal/anneal/check_mutations.py`, and scoped `cargo-mutants` in `.local/`.
- `rgit-parity-audit`, `rgit-scaling-audit`, & `runtime-tripwires-and-fanout-budgets`: multi-axis parity (SHA-1/SHA-256, files/reftable, loose/pack/MIDX, Linux/macOS/Windows, C Git), `O(n²)` cliff detection, and 10×/100× deterministic work budgets.

When drafting or editing PR titles and descriptions for huntharo, apply `~/.codex/pr-style.md` when available and the repository PR template. Use GitHub attachments for screenshots/videos; do not create commits solely to host media.
