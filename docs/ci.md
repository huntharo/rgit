# Continuous integration

Three workflows gate every pull request: `CI` (`.github/workflows/ci.yml`),
`Anneal` (`anneal.yml`) and `Formal specification` (`formal-spec.yml`).

## Required checks

Branch protection on `main` requires these job names. Keep them unchanged,
and never skip a whole workflow with `paths`/`paths-ignore`: a required check
that never reports blocks the PR. Skip steps inside a job instead, so the job
still reports success.

- `Format and Clippy`
- `Test (ubuntu-latest, Rust 1.94.1)`
- `Test (ubuntu-latest, Rust 1.88.0)`
- `Test (macos-latest, Rust 1.94.1)`
- `Test (windows-latest, Rust 1.94.1)`

## Concurrency

Each workflow uses one concurrency group per pull request with
`cancel-in-progress`, so a rebase, force-push or follow-up commit cancels the
superseded run. Pushes to `main` and manual runs use a group keyed by commit
and are never cancelled or replaced.

## Ordering and path gates

- The Linux test matrix starts immediately. macOS (10x billing multiplier on
  private repositories) and Windows (2x) start only after `Workspace policy
  and LOC` and `Format and Clippy` pass. Clippy compiles every test target, so
  format, lint, compile, dependency-audit and notice failures never start
  those runners. If either gate fails, the cross-platform checks stay pending
  until a fixed commit passes.
- `scripts/ci-changed-paths.py` classifies pull requests against the base
  parent of GitHub's merge commit. It fails safe: any other event, history
  shape or Git error runs the full gate.
  - `rust-tests`: the four `Test (...)` jobs skip toolchain setup and
    `cargo test` only when every changed path is under `docs/` or is a
    top-level `*.md` file. No Rust test reads those files.
  - `anneal`: `Verify kernel MIR (Profile v2)` runs `cargo anneal verify`
    and `check_mutations.py` only when the PR changes `crates/rgit-kernel/`,
    `formal/anneal/`, `.github/workflows/anneal.yml`, the workspace
    `Cargo.toml` or `Cargo.lock`, a root `rust-toolchain` file, `.cargo/`, or
    the classifier itself. Pushes to `main` and manual runs always verify.
- The `Workspace policy and LOC` job runs the classifier self-test.

## Caching

- Rust jobs use `Swatinem/rust-cache`. Only `main` saves; pull requests
  restore the newest `main` cache, which keeps the repository cache budget
  stable. The cache holds the registry and external dependency artifacts;
  workspace crates always rebuild.
- CI sets `CARGO_INCREMENTAL=0` and `debug = "line-tables-only"` for the dev
  and test profiles. Backtraces keep file and line numbers; debug assertions
  and overflow checks are unchanged.
- The `loccount 2.29` binary is cached by its pinned commit and runner OS and
  architecture.
- Anneal caches only the pinned `cargo-anneal` binary. `cargo anneal setup`
  takes about 20 seconds, so caching `~/.anneal` would add a receipt
  provenance risk for no material gain.
- Lean is not cached. The whole `Formal specification` job takes about 30
  seconds.

## Where the time goes

Measured on PR #64 (`fcdffd0d`) before these changes:

| Job | Wall time | Compile | Test execution |
| --- | ---: | ---: | ---: |
| `Test (windows-latest, Rust 1.94.1)` | 23.9 min | 2.4 min | 21.0 min |
| `Test (macos-latest, Rust 1.94.1)` | 19.7 min | 2.8 min | 16.5 min |
| `Test (ubuntu-latest, Rust 1.88.0)` | 7.6 min | | |
| `Test (ubuntu-latest, Rust 1.94.1)` | 6.4 min | 1.4 min | 4.8 min |
| `Verify kernel MIR (Profile v2)` | 18.7 min | | 16.0 min mutations |

`cargo test` runs the 86 test binaries one after another, so the slowest
tests in each binary set the pace. `graph.rs` alone takes 116 s on Linux and
195 s on macOS. Running tests across binaries in parallel (for example with
`cargo nextest`) is the largest remaining lever for macOS and Windows.
