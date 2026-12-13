# Local CPU checkout, Rust parallelism, and warm worktrees

Rust builds, full workspace test suites, and C Git differential tests can each
saturate every core and consume gigabytes of RAM across parallel linkers and
test subprocesses. When several projects and agent threads share one machine,
uncapped builds cause severe thrashing and can trigger macOS OOM restarts.

PwrAgent Resources coordinates advisory machine-wide CPU checkouts so threads
queue cooperatively instead of overcommitting the host.

**If `resource_checkout_*` tools are unavailable**, skip the checkout calls and
still apply the conservative parallelism caps below (`CARGO_BUILD_JOBS=4
RUST_TEST_THREADS=4 RAYON_NUM_THREADS=4 TOKIO_WORKER_THREADS=4`).

## When to check out

Reserve CPUs before any local `cargo build`, `cargo check`, `cargo clippy`,
`cargo test`, `cargo mutants`, `cargo about generate`, or benchmark run, and
whenever the operator asks you to reserve capacity.

Lightweight inspection (`git`, `gh`, `rg`, `cargo fmt --check`,
`cargo metadata`, `python3 scripts/check-policy.py`, `loccount`, reading or
editing docs) needs no checkout. `cargo deny --locked check` averages ~1 core
but still embeds Rayon and ignores `CARGO_BUILD_JOBS`, so always pass
`RAYON_NUM_THREADS=$N` (for example `N=4`).

Run `resource_checkout_discover` on the host running the work. On a counted
resource, cap your request at the discovered `sharing.capacity` and set Cargo's
parallelism to match. On an exclusive resource, request a checkout for any run
above 33% of logical CPUs and for all benchmarks.

## Budgets

Direct `cargo` invocations do not read PwrAgent grant files automatically. You
must pass the granted CPU count `N` in the command environment. Outside CI,
`scripts/run-ci-shard.py` automatically defaults unset `CARGO_BUILD_JOBS`,
`RUST_TEST_THREADS`, `RAYON_NUM_THREADS`, and `TOKIO_WORKER_THREADS` from
`PWRAGENT_CPU_BUDGET` or active `<pwragentRoot>/runtime/machine-cpu-budgets/*.json`
(falling back to `4` CPUs capped at host logical CPUs while preserving explicit
overrides).

- **Focused tests and targeted checks (default for PR/feature branches): `4` CPUs**
  (`min(4, capacity)`). Covers single-crate or filtered test runs,
  `cargo clippy --workspace --all-targets --locked -- -D warnings` on a warm
  target directory, `cargo about generate`, and `cargo deny --locked check`
  (for example `cargo test --locked -p rgit-cli --test cli_suite diff::` and
  `RUST_MIN_STACK=2097152 cargo test -p rgit-cli --bin rgit --locked`). Never
  inflate a sequence of focused commands into a heavy checkout; keep the budget
  at `4` CPUs and run them sequentially. Let GitHub Actions CI run the full
  cross-OS `cargo test --workspace --locked` matrix on every PR rather than
  running full workspace suites concurrently across multiple worktrees on the
  same Mac (concurrent `cli_suite` runs saturate `syspolicyd` and `fseventsd`).
- **Heavy builds and full test suites: `min(8, max(1, capacity - 2))` CPUs**
  (**`8` CPUs** on an 18-core host; never above `sharing.capacity`). Covers
  full-workspace `cargo clippy --workspace --all-targets --locked -- -D warnings`,
  `cargo test --workspace --locked`,
  `cargo test --workspace --locked --features failpoints`, `cargo build
  --release`, and the first cold build in a fresh worktree or after a toolchain
  change.
  - *Why `min(8, max(1, capacity - 2))` instead of 12–16 on an 18-core M5 Max:*
    uncontested M5 Max (6 Super + 12 Perf cores) measurements show cold
    `cargo check` averages only 7.0 busy cores even at 18 jobs (12 → 18 jobs
    saves only 1.2s / 5% while spiking peak RSS +19% and sys time +14%);
    `cargo-about` (Rayon 1.12, ignores `CARGO_BUILD_JOBS`) regresses in wall
    time past 12 threads (14.7s → 15.0s at 18 threads, burning ~162 CPU-s and
    488 MB RSS), while capping to 8 → 4 threads cuts total CPU by 10.5%–16.6%
    and peak RSS by 33%–55%; and `cargo-deny` averages ~1 core (2 threads ties
    uncapped 1.05s wall time with 16% lower CPU time). Capping heavy runs at 8
    CPUs lets two heavy threads (or one heavy + two focused threads) coexist on
    an 18-core host (~36% faster aggregate throughput) with 2 spare cores left
    for linkers, test subprocesses, and the OS.
- **Benchmarks: full discovered `sharing.capacity`** (or an exclusive
  checkout). Never run a benchmark alongside another build, test suite, or
  benchmark. Build release binaries inside the same checkout before timed runs
  begin, and do not cap the measured benchmark process itself.

## Capping Rust parallelism

Set `N` to your granted `units` (or `4` when checkout tools are unavailable)
and pass all four parallelism variables in the environment:

```sh
# Focused check on a warm target directory (N=4)
N=4
RUSTC_WRAPPER=sccache CARGO_BUILD_JOBS=$N RUST_TEST_THREADS=$N \
    RAYON_NUM_THREADS=$N TOKIO_WORKER_THREADS=$N \
    cargo test --locked -p rgit-cli --test cli_suite diff::

# Dependency / license checks (cargo-deny and cargo-about embed Rayon and ignore CARGO_BUILD_JOBS; N=4)
N=4
CARGO_BUILD_JOBS=$N RUST_TEST_THREADS=$N RAYON_NUM_THREADS=$N TOKIO_WORKER_THREADS=$N \
    cargo deny --locked check
CARGO_BUILD_JOBS=$N RUST_TEST_THREADS=$N RAYON_NUM_THREADS=$N TOKIO_WORKER_THREADS=$N \
    cargo about generate --locked --fail licenses/about.hbs > THIRD_PARTY_LICENSES

# Full workspace clippy / test / failpoints (N=8 on an 18-CPU shared host)
N=8
RUSTC_WRAPPER=sccache CARGO_BUILD_JOBS=$N RUST_TEST_THREADS=$N \
    RAYON_NUM_THREADS=$N TOKIO_WORKER_THREADS=$N \
    cargo clippy --workspace --all-targets --locked -- -D warnings
RUSTC_WRAPPER=sccache CARGO_BUILD_JOBS=$N RUST_TEST_THREADS=$N \
    RAYON_NUM_THREADS=$N TOKIO_WORKER_THREADS=$N \
    cargo test --workspace --locked
RUSTC_WRAPPER=sccache CARGO_BUILD_JOBS=$N RUST_TEST_THREADS=$N \
    RAYON_NUM_THREADS=$N TOKIO_WORKER_THREADS=$N \
    cargo test --workspace --locked --features failpoints
```

- **`CARGO_BUILD_JOBS=$N`** sets Cargo's jobserver token count. Each `rustc`
  draws LLVM codegen and ThinLTO workers from the same jobserver, and build
  scripts using `cc` share it too, keeping compilation within `N`.
- **`RUST_TEST_THREADS=$N`** caps concurrent test threads per test binary,
  including doctests and `rgit-cli` integration tests that spawn `rgit` and
  black-box `git` subprocesses. Under memory pressure, lower
  `RUST_TEST_THREADS` to `min(N, 4)` for subprocess-heavy suites.
- **`RAYON_NUM_THREADS=$N`** caps Rayon's global thread pool — critical for
  `cargo-about`, `cargo-deny`, and any Rayon-backed crate or tool, because
  Rayon ignores `CARGO_BUILD_JOBS` and otherwise spawns one worker per logical
  core.
- **`TOKIO_WORKER_THREADS=$N`** caps multi-threaded Tokio runtimes so async
  tests or tools do not multiply `N` test threads by all host cores.
- **Leave `codegen-units` and `RUSTFLAGS` alone.** Changing either alters every
  crate's Cargo fingerprint and forces full dependency recompilation, wasting
  CPU and disk. Do not use nightly `-Z threads`.
- **Use `RUSTC_WRAPPER=sccache`** whenever `sccache` is on `PATH` so shared
  dependency crates compile once across worktrees.
- Linkers briefly run outside the jobserver; leaving at least two spare CPUs on
  the host absorbs those bursts without starving the OS.

## Choosing a CLI test runner

Use `support::rgit` for local built-ins and `support::same` for comparisons
with C Git. They normally run the Rust CLI in the test thread. C Git still
runs as a separate process. For a fixture with piped input, pass its command
builder and bytes to `support::in_process`. It reads the explicit cwd,
arguments, and environment changes. It cannot infer `env_clear` or stdio
redirection. The runner treats both streams as pipes and scopes configuration,
input, diagnostics, pathspecs and quoting to the invocation.

Use `support::rgit_subprocess` or a real command builder for external
programs (including configured hooks, filters and editors), transport,
terminal handling, failpoints, process ancestry and executable smoke tests.
Choose the runner before invoking a command. Retrying after an error could
repeat a write.

The parser and command size tests live in the library target. With a focused
checkout and the caps above, run
`RUST_MIN_STACK=2097152 cargo test -p rgit-cli --lib --bin rgit --locked`.
Use `cargo test -p rgit-cli --test cli_suite in_process_runner --locked`
for differential and concurrency checks.

## Automatic budget enforcement in repo scripts

Outside CI (`CI` unset, `"0"`, or `"false"`), `scripts/run-ci-shard.py`
resolves the local CPU budget and populates any unset or blank variable among
`CARGO_BUILD_JOBS`, `RUST_TEST_THREADS`, `RAYON_NUM_THREADS`, and
`TOKIO_WORKER_THREADS` for every `cargo` process it spawns:

1. Explicit positive integer `PWRAGENT_CPU_BUDGET`.
2. Active PwrAgent grant in `<pwragentRoot>/runtime/machine-cpu-budgets/*.json`
   (where `<pwragentRoot>` is `$PWRAGENT_HOME` or `~/.pwragent`), matched by
   `PWRAGENT_THREAD_ID` (and optional `PWRAGENT_BACKEND`) or, when no thread ID
   is set, the deepest matching workspace path in `directories`, choosing the
   limiting grant by `(units, deadlineAt, allocationId)`.
3. Local fallback of **`4` CPUs** (capped at host logical CPUs).

Explicit caller overrides for any of the four environment variables are always
preserved, and CI runs are left uncapped.

## Reserving capacity

1. **Discover and request.** Call `resource_checkout_discover`, then send
   `resource_checkout_action` with `kind: "request"`, `resourceId`, a short
   `purpose`, an honest `expectedDurationMs` covering the run, explicit `units`
   on counted resources, and an `idempotencyKey`. On `backfill` pools, honest
   short estimates start sooner than inflated ones.
2. **Hold one checkout per resource at a time.** Never request additional slots
   while holding a partial grant (doing so can stall the queue); release first,
   then request the new total.
3. **Wait without polling.** Start work only after the request is granted. If
   it queues, call `resource_checkout_wait` with `resourceId`, the original
   `idempotencyKey`, and a concrete `continuation`, then end the turn. Never
   sleep, loop, or poll `resource_checkout_status`. Cancel an unneeded queued
   request with `kind: "cancel_request"` and its `queueEntryId`. In Code Mode
   or scripts, prefer `resource_checkout_acquire` and pass its returned
   `releaseAction` to `resource_checkout_action` in `finally`.
4. **Watch the deadline.** Check `deadlineAt` via `resource_checkout_status`
   before long steps. If more time is needed, send `kind: "extend"` with a new
   `idempotencyKey` while the grant is active and confirm the new deadline;
   otherwise stop the workload before `deadlineAt`.
5. **Always release, even on failure.** When the command exits (pass, fail, or
   stopped), send `kind: "release"` with `resourceId`, `allocationId`,
   `generation`, and a separate `idempotencyKey`, and confirm status `ended`.

## Warm worktree reuse and disk hygiene

Compiling all 149 workspace + dependency packages from scratch in a new
worktree burns CPU, RAM, and gigabytes of disk for unchanged crates.

- **Reuse existing warm worktrees** across consecutive tasks via
  `move_thread_workspace` instead of creating a brand-new worktree for every
  PR. Keep at most two active warm worktrees per checkout, and keep the primary
  checkout clean on `main`.
- **Preserve warm worktrees on merge:** Squash-merge PRs backed by a warm
  worktree **without `--delete-branch`** (`gh pr merge <num> --squash
  --match-head-commit <sha>`), then fetch `origin/main` and switch to a new
  feature branch inside that worktree so its `target/` directory stays warm.
- **Prune stale `target/` bloat periodically:** Debug test binaries and
  incremental artifacts accumulate across many waves (each warm `target/` can
  grow past 20+ GB). When a warm worktree is idle between tasks and its
  `target/` exceeds ~10–15 GB, prune old artifacts (or run `cargo clean` while
  keeping `RUSTC_WRAPPER=sccache` warm) so disk usage stays bounded.
