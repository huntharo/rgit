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
  - `anneal`: `Verify kernel MIR (Profile v2)` classifies pull requests and
    single-commit pushes to `main` (diffed against the push's `before`
    commit; forced, multi-commit or unreadable pushes run in full):
    - full (every root, all mutants): `formal/anneal/`, `.cargo/`,
      `.github/workflows/anneal.yml`, the workspace `Cargo.toml` or
      `Cargo.lock`, a root `rust-toolchain` file, the classifier itself,
      `crates/rgit-kernel/Cargo.toml` or `build.rs`, or the kernel crate root
      `src/lib.rs`;
    - scoped (every root, some mutants): only verified kernel sources
      (`formal/anneal/request.json` `compilation.source_files`) changed.
      `check_mutations.py --only-sources` runs the mutants in those sources
      and in the verified sources that import them. If no mutant covers a
      changed source or its importers, every mutant runs;
    - skipped: nothing above changed, including kernel tests and unverified
      kernel modules.
    A nightly schedule (07:17 UTC) and manual runs always verify in full.
- The `Workspace policy and LOC` job runs the classifier self-test.

## Test binaries

`rgit-cli` and `rgit-core` set `autotests = false` and each build one
integration-test binary, `cli_suite` and `core_suite`, whose root declares every
`tests/*.rs` file as a module. One binary runs all of a crate's tests on the
same thread pool, so slow modules no longer serialize the run, and Cargo links
two test executables instead of 88. `scripts/check-policy.py` fails when a test
file is not declared in its suite or when a test re-runs its suite binary with
an `--exact` filter that omits the module prefix (such a child would match no
test and pass vacuously). Scripts that tests execute are written by
`support::write_executable`, which keeps writable descriptors for executables
out of the shared test process and so avoids Linux `ETXTBSY` races with
children forked by sibling tests.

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

`cargo test` ran the 86 test binaries one after another, so the slowest
tests in each binary set the pace. `graph.rs` alone took 116 s on Linux and
195 s on macOS.

PWR-536 compiled the `rgit-cli` and `rgit-core` integration tests into two
binaries (see [Test binaries](#test-binaries)) and dropped the Rust 1.88.0
job. Measured locally on macOS with `CARGO_BUILD_JOBS=4 RUST_TEST_THREADS=4`:

| | 88 binaries | 2 binaries |
| --- | ---: | ---: |
| `cargo test --workspace --locked` wall time | 801 s | 632 s |
| Tests passed | 1010 | 1010 |
| Size of the cli/core test executables | 533 MB | 89 MB |

`opt-level = 2` for third-party dependencies cut test CPU time by about 15%
but wall time only from 632 s to 612 s, within run-to-run noise on a shared
host, while slowing every cold dev build. It is not enabled.
