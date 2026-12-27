# Pack planner and delta verification audit

This audit covers the kernel modules introduced by PR #253, using the
requirements-ledger conventions from PR #260. It changes private scalar
guards and adds verification; it introduces no format or CLI compatibility
change. `rgit-kernel` remains dependency-free, `no_std` with `alloc`, and
forbids unsafe code.

## Proof boundary

`formal/spec/RgitSpec/Pack.lean` models forest validation, attachment slack,
descendant role caps, acyclicity, emission ordering, header accumulation,
copy/insert framing and exact delta application. The forest theorems expose
their certificate premises: the Rust traversal produces the ordering,
height and residual-cap certificates checked by independent exhaustive and
seeded tests. They do not claim a machine-checked refinement of the entire
allocator-backed traversal.

Anneal adds seven selected roots for copy spans, insert opcodes, version
characters, commit savings, cross-path slack, window clamping and emission
slots. Header decoding reuses the existing checked size-digit and shift
roots. The commit proof covers the savings subtraction; the ratio threshold
and window-pair product remain Rust oracle obligations. See the
`REQ-PACK-PLAN-*` and `REQ-PACK-DELTA-*` ledger rows for exact evidence.

## Tier 3 mutation audit

The audit ran on macOS arm64 with Rust 1.100.1 and cargo-mutants 27.1.0,
installed only under ignored `.local/mutants-eval/`. Every run used isolated
source copies, a four-CPU checkout, two mutation workers and a four-task
jobserver. Cargo, Rayon, Tokio and test parallelism were capped at four.
No dependency or lockfile changes were needed.

The initial scope was the eleven requested functions in `pack/delta.rs`
and `pack/plan.rs`. Follow-up runs added the extracted scalar guards and
reran surviving validation and framing mutations against stronger tests.
These are overlapping runs, not additive mutation-score denominators.

| Run | Mutants | Caught | Missed | Timeout | Unviable |
| --- | ---: | ---: | ---: | ---: | ---: |
| Initial eleven-function audit | 220 | 135 | 60 | 13 | 12 |
| Planner plus extracted guards, unit and DST tests | 199 | 165 | 21 | 5 | 8 |
| Forest validation, cross-path acceptance and emission-slot confirmation | 54 | 46 | 2 | 4 | 2 |
| Tree-entry parser direct framing matrix | 34 | 34 | 0 | 0 | 0 |
| Delta copy/insert guards | 9 | 9 | 0 | 0 | 0 |
| Discovery-statistic field confirmation | 3 | 3 | 0 | 0 | 0 |

The two missed mutations in the planner confirmation deleted discovery
statistics emitted by cargo-mutants despite the function filter. Assertions
on indexed roots and estimated memory killed both in the last run. New
regressions also killed dropped role-cap checks, invalid-endpoint checks,
proposal counters, version-segment decisions and emission-kind decisions.
The direct parser matrix killed all 34 parser mutations, including mutants
that had only timed out when reached through callers.

Remaining planner misses are equivalent for the tested contract:

- Six `|` to `^` changes combine disjoint ASCII character classes. All 256
  inputs are checked against an independently expressed predicate.
- Equality changes in savings, window clamp and subtree min/max updates
  select the same value at equality.
- Emission sorting guard changes sort an additional empty or singleton
  slice, preserving its order.
- Deleting the former explicit Commit slot arm was equivalent to its
  default. The final implementation uses the scalar if-chain admitted by
  Anneal; its functional mutations were caught in the confirmation run.

Three delta misses change the threshold for the optional validation pass
before allocation. Both paths validate the same framing and return the same
bytes/errors; allocation timing and work differ. They are excluded from the
functional mutation claim, not described as performance-equivalent.

Five planner mutations remove traversal progress: four corrupt cross-path
child-cursor advancement and one corrupts emission adjacency construction.
They are detected by the bounded test timeout, not by an assertion failure.
The clean baseline takes less than one second to execute these tests; the
planner follow-ups allowed ten seconds per mutated test run. Unviable
mutations are compiler rejections and are not counted as test kills.

To reproduce a focused run after reserving CPUs:

```sh
RUSTC_WRAPPER=sccache CARGO_BUILD_JOBS=4 RUST_TEST_THREADS=4 \
  RAYON_NUM_THREADS=4 TOKIO_WORKER_THREADS=4 \
  .local/mutants-eval/bin/cargo-mutants mutants \
  --package rgit-kernel --file 'crates/rgit-kernel/src/pack/plan.rs' \
  --re 'validate_delta_forest|accept_cross_path_edges|emit_kind_slot' \
  --jobs 2 --jobserver-tasks 4 --timeout 10 \
  --output .local/mutants-eval/confirmation \
  -- --locked --lib --test pack_planner_dst
```

Raw mutation outcomes and logs are temporary local evidence, not repository
dependencies. The retained regressions run in the ordinary kernel suite.

## Local gates

The workspace formatting and all-target Clippy gates passed. The complete
kernel suite passed 156 tests with no ignored tests, including the existing
MBT, DST and C Git oracles. The required CLI binary test target passed and
contains zero tests. Policy checking, the Lean specification/axiom audit,
the ledger evidence tests and all 121 mutation recipe dry-runs passed.
The full cross-OS workspace test matrix remains a CI gate.
