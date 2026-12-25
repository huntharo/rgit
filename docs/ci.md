# Continuous integration

Three workflows gate every pull request: `CI` (`.github/workflows/ci.yml`),
`Anneal` (`anneal.yml`) and `Formal specification` (`formal-spec.yml`).

## Required checks

Branch protection on `main` requires these stable, version- and
platform-independent checkpoint job names so Rust toolchain bumps, runner OS
upgrades, and shard changes never break required status checks. Never skip a
whole workflow with `paths`/`paths-ignore`: a required check that never reports
blocks the PR. Gate aggregate checkpoint jobs with `if: always() && !cancelled()` and inspect
each upstream job's `result` so a failed dependency cannot turn a required
check into a skip while superseded PR runs release their concurrency lock
immediately without queueing a dead checkpoint job.

- `Format and Clippy`
- `Test` (aggregates `Workspace policy and LOC`, `Format and Clippy`, Linux, macOS, and all Windows test shards)
- `Lean build and traceability audit`
- `Anneal` (aggregates `Verify kernel MIR (Profile v2)` and all kernel mutation shards)

## Concurrency

Each workflow uses one concurrency group per pull request and one single-flight
concurrency group for `push` runs on `main`, both with
`cancel-in-progress: true`, so superseded PR commits and back-to-back `main`
merges release GitHub-hosted runners immediately instead of piling up and
starving open PRs. Scheduled, manual (`workflow_dispatch`), and tagged release
runs are never cancelled by pushes or PRs.

## Ordering and path gates

- `Classify test paths`, `Workspace policy and LOC`, and `Format and Clippy`
  start immediately. Linux, macOS, and Windows test jobs all start in parallel
  as soon as `Classify test paths` completes (~5 s) instead of waiting serially
  on `Format and Clippy`. The `Test` checkpoint still requires `Workspace
  policy and LOC`, `Format and Clippy`, and every non-skipped platform suite.
- `scripts/ci-changed-paths.py` classifies pull requests against the base
  parent of GitHub's merge commit and verified fast-forward pushes to `main`
  against `before..after`. It fails safe: `schedule`, `workflow_dispatch`,
  `ci:full` PR labels, any unexpected history shape, or any Git error runs
  every platform in full.
  - `style`: skips `Format and Clippy` Rust/Clippy/audit steps on docs-only
    pull requests (`docs/**` or top-level `*.md`) so the required check reports
    `SUCCESS` in <30 s. Any non-documentation path (including `Cargo.*`,
    `crates/**`, `scripts/**`, `.github/**`, `formal/**`, `rust-toolchain*`,
    `deny.toml`, `about.toml`, `licenses/**`, `THIRD_PARTY_LICENSES`,
    `.cargo/**`), `ci:full`, `push` to `main`, `schedule`, and
    `workflow_dispatch` run in full.
  - `formal-spec`: skips the Lean/Lake build and traceability steps on pull
    requests that do not touch `formal/**`, `crates/**`, `scripts/**`,
    `docs/decisions/**`, or `.github/workflows/formal-spec.yml`, keeping the
    required `Lean build and traceability audit` check `SUCCESS` in <30 s.
    `ci:full`, `push` to `main`, and `workflow_dispatch` run in full.
  - `rust-tests` emits per-platform scopes (`linux_scope`, `macos_scope`,
    `windows_scope`) plus dynamic shard lists (`macos_shards`, `windows_shards`)
    and `extra_cli_modules`:
    - **docs-only PRs** (`docs/**` or top-level `*.md`): skip all three test
      platforms (`scope=skip`). The `Test` checkpoint accepts skipped Linux,
      macOS, or Windows jobs only when `paths` succeeded with `scope=skip`.
    - **ordinary portable PRs and verified fast-forward portable `main`
      pushes**: Linux runs the full workspace suite (`linux_scope=full`); macOS
      runs one focused native lane (`macos_scope=native`, 1 shard) and Windows
      runs two balanced native shards (`windows_scope=native`, 2 shards) via
      `scripts/run-ci-shard.py`:
      - macOS native lane (1 shard): `--lib --bins --doc`, `core_suite`,
        Darwin/APFS/COW/mmap/hardening/lock/fsmonitor/smoke `cli_suite` tests
        (plus every test matching APFS/unmap/mapped/COW tokens so PWR-174 gates
        are always included automatically, plus any directly edited `cli_suite`
        modules), and `rgit-fs-macos` FFI Clippy.
      - Windows native shards (2 balanced shards): Shard 1 runs `--lib --bins
        --doc`, half of the Windows/NTFS/CRLF/symlink/hardening/lock/fsmonitor/
        trust/smoke `cli_suite` tests (plus any directly edited `cli_suite`
        modules), and `rgit-fs-win` FFI Clippy; Shard 2 runs non-perf
        `core_suite` (all NTFS/lock/hardening/reftable/lifecycle tests,
        omitting the pure `*_perf` modules) and the other half of the native
        `cli_suite` tests.
    - **platform-native changes**: `crates/rgit-fs-macos/**`,
      `crates/rgit-core/src/fsx/unix.rs`, and `crates/rgit-core/src/fsmonitor.rs`
      escalate macOS to `full` (2 shards); `crates/rgit-fs-win/**`,
      `crates/rgit-core/src/fsx/windows.rs`, and
      `crates/rgit-core/src/fsmonitor.rs` escalate Windows to `full` (4 balanced
      shards). PRs confined exclusively to `crates/rgit-fs-macos/**` (or
      APFS/COW tests) skip Windows and run targeted Linux; PRs confined to
      `crates/rgit-fs-win/**` skip macOS and run targeted Linux.
    - **standalone CLI test-only PRs**: PRs confined to standalone
      `crates/rgit-cli/tests/<mod>.rs` files (not `cli_suite.rs` or shared test
      harnesses) run `linux_scope=targeted` (`--lib --bins --doc`, `core_suite`,
      and the edited `cli_suite` modules) plus `native` macOS/Windows.
    - **full cross-platform matrices**: shared build/CI/fsx-core changes
      (`Cargo.toml`, `Cargo.lock`, `rust-toolchain*`, `.cargo/**`,
      `.github/workflows/ci.yml`, `scripts/ci-changed-paths.py`,
      `scripts/run-ci-shard.py`, `crates/rgit-core/src/fsx/mod.rs`,
      `crates/rgit-core/src/fsx/portable.rs`), applying the `ci:full` PR label
      (which triggers a `labeled` pull-request run), `workflow_dispatch`, and
      the daily scheduled run (09:23 UTC) run full Linux, 2-shard full macOS,
      and 4-shard balanced full Windows.
  - `anneal`: `Verify kernel MIR (Profile v2)` classifies pull requests and
    verified fast-forward pushes to `main`.
    - full (every root, all mutants): `formal/anneal/`, `.cargo/`,
      `.github/workflows/anneal.yml`, the workspace `Cargo.toml` or
      `Cargo.lock`, a root `rust-toolchain` file, the classifier itself,
      `crates/rgit-kernel/Cargo.toml` or `build.rs`, the kernel crate root
      `src/lib.rs`, or any Anneal-input change on a `push` to `main`;
    - scoped (pull requests only — every root, some mutants): only verified
      kernel sources (`formal/anneal/request.json` `compilation.source_files`)
      changed. `check_mutations.py --only-sources` runs the mutants in those
      sources and in the verified sources that import them. If no mutant covers
      a changed source or its importers, every mutant runs;
    - skipped: nothing above changed, including kernel tests, unverified
      kernel modules, `rgit-core`, `rgit-cli`, and documentation.
    Unverifiable `main` pushes, the nightly schedule (07:17 UTC), `ci:full`,
    and manual runs verify in full.
- The `Workspace policy and LOC` job runs both the path-classifier and
  shard-runner self-tests.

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
