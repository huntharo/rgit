# Replay a repository lifecycle

This POSIX benchmark compares a release build of `rgit` with the Git on PATH.
It needs Python 3.9+, Git, disk space for several copies of the repository,
and a filesystem that supports symlinks and executable bits. Use trusted,
complete SHA-1 repositories. Follow [local CPU checkout](local-cpu-checkout.md)
for the build, tests and benchmark. With the granted CPU count in `N`, run

```sh
export RUSTC_WRAPPER=sccache CARGO_BUILD_JOBS=$N RUST_TEST_THREADS=$N
export RAYON_NUM_THREADS=$N TOKIO_WORKER_THREADS=$N
cargo build --release --locked -p rgit-cli
python3 -m unittest discover -s scripts -p 'test_replay_lifecycle_bench.py' -v
bench=scripts/replay_lifecycle_bench.py
```

## Bound the run

Each command, including Git fixture setup and streaming helpers, has a
120-second deadline. Use `--command-timeout 60` to change it and
`--total-timeout 900` to limit the remaining time available to all commands.
On timeout the runner stops the process group on POSIX, exits nonzero and
records `timed_out`, the command, scope and allotted seconds in the report.
The portable fallback terminates the child and reports unavailable CPU and
RSS as null when the OS lacks per-child usage accounting.

Replay accepts `--max-wall-ratio 8` and `--max-cpu-ratio 6` independently.
Each completed pair is checked immediately against the requested multiple
of C Git's time. A budget failure preserves the triggering pair and exits
nonzero. CPU budgets require Unix `wait4`. For short commands on shared
runners, use the repeated release comparison in the offline test suite.

## Select the history

Each public run downloads a fresh mirror. The [manifest](../scripts/replay_corpus.json)
pins the checkpoint even if the branch advances. Use `--strict-ref` to also
require reachability from the recorded ref. A missing pin, invalid base or
failed ancestry check produces `HISTORY_REWRITTEN` and a nonzero exit.
Check the upstream history before updating a pin. A missing object alone
doesn't establish why it disappeared.

```sh
python3 "$bench" verify-corpus --corpus rgit --strict-ref
python3 "$bench" replay --corpus rgit --strict-ref
python3 "$bench" replay --corpus ripgrep --full --max-commits 25
python3 "$bench" replay --local-repo . --last-n 15 --checkpoint-every 5
repo=/path/to/large/repo
python3 "$bench" replay --local-repo "$repo" \
  --checkpoint "$(git -C "$repo" rev-parse HEAD)" \
  --base "$(git -C "$repo" rev-parse HEAD~50)" --out .local/replay-reports/window
```

A local run defaults to full history through HEAD. The source supplies
committed objects only. All writes to Git state happen in temporary repositories.
Keep reports private since paths, refs, IDs and diagnostics can identify a project.
Choose output paths outside source data.

For a large local window, use
`python3 "$bench" replay --local-repo "$repo" --last-n 10 --fast-local-mirror`.
The default remains `git clone --mirror --no-local`. The flag affects only
local windows. Full replay has no mirror to accelerate.

On the same POSIX filesystem, Git stages a local bare mirror with fresh
configuration and read-only use of hardlinked objects. Before checkout,
macOS clones the object directory with `cp -cR` for APFS copy-on-write.
Other POSIX hosts make a private byte copy. Neither replay nor maintenance
runs against shared inodes. This avoids repacking but can include unreachable
objects. Allow space for two private copies. Cross-device, non-POSIX,
alternate-backed or failed local copies use the default transport. Command
deadlines still stop the run. The JSON field `seed.mirror` records `local`
or `transport`.

The seed checkout and its ref count run once, before either tool has a
repository. An APFS clone shares extents with its source but not cached
pages. A fast local window on macOS therefore clones the seed for both
tools and removes it, so both start equally cold (`seed.copies` is `clone`).
Earlier reports ran the checkout and `for-each-ref` in Git's copy and cloned
only the other one. Their first read checkpoint compared a warm Git with a
cold candidate. Elsewhere the second copy is a byte copy, which caches both
(`seed.copies` is `bytes`).

* Full replay starts with two empty repositories. Windows start with a mirror
  checkout copied at the base, including advertised refs and identical packs.
  This keeps repository scale but can include later objects, so window measurements
  include existing-object reuse. The seed records ref and pack counts.
* `--last-n N` uses the Nth first-parent ancestor as the exclusive base, or
  full history if there are fewer ancestors. Merged branches can add more than
  N commits. `--max-commits` truncates the oldest-first topological walk.
* Each commit gets a ref under `refs/replay/`. Replay stages exact blob bytes,
  modes, deletions and symlinks. Gitlink changes stop with a diagnostic.
  Both implementations must reproduce the historical tree and the same commit.
  Replay uses the raw message and both original identities and timestamps.
  Extra headers such as signatures are omitted. The expected ID is recomputed
  with the replayed parents when headers or parent IDs change.
* A real no-commit merge precedes classification. A clean merge must reproduce
  the recorded tree. Conflicts and historical edits require manual resolution.
  The harness retains merge state, restores the first-parent files, applies the
  recorded changes and commits. Divergent merge exits stop the run.

## Refresh packed Orca branches

The public Orca fork advertised 21,620 branches and upstream advertised
26,424 when pinned. Use the dedicated fetch benchmark to measure the
cost of refreshing those namespaces. A lifecycle checkpoint only fetches
the branches pushed during replay.

```sh
python3 "$bench" fetch-all --corpus orca --upstream-corpus orca-upstream --strict-ref
python3 "$bench" fetch-all --local-repo /path/to/fork.git --upstream-repo /path/to/upstream.git
```

Allow space for both mirrors and two working copies. For repeat runs use
local bare mirrors with the desired branches under `refs/heads/`. A normal
clone may have only one local branch. The pins verify lineage. Branch tips
can change over time, so the report records each namespace's actual count
and SHA-256 digest.

Git seeds both wildcard refspecs, sets main to track the origin branch,
packs refs and copies the seed. The timed commands use local transport,
with no pending changes. Compare the tracked branch, all origin branches
and optionally both remotes in the packed branch refresh table. The harness
checks every tracking ref and compares the object IDs and multiplicities
in FETCH_HEAD. Add `--progress` to include the exact two-remote invocation
`fetch --prune --progress --multiple origin upstream`. The baseline rgit
build rejects that flag, so leave it off for comparable timings.

## Generate a synthetic workload

```sh
python3 "$bench" extract-shape --repo "$repo" --out .local/shape.json
python3 "$bench" synth --shape .local/shape.json --seed 42 --scale 0.05
```

Extraction reads HEAD blobs and history, retaining counts, directory depths,
allowlisted extension buckets, sizes rounded up through 4 MiB, NUL-based
binary fraction, branch and tag counts, merge frequency and average path
changes per commit. Unknown extensions collapse to `other`. No paths, object
IDs, messages or file contents enter the profile. Aggregate statistics can
still be identifying.

Synthetic runs sample these distributions independently and scale file,
commit, ref and touched-file counts. They use at least two files, four
commits and one merge, with up to one merge per three changes. Sibling
branches edit disjoint paths. The generator uses fixed timestamps and
seeded synthetic bytes. It approximates workload shape, including ref
growth, without reproducing directory names or exact correlations.

## Read the report

JSON and Markdown go to `.local/replay-reports/` by default. Re-rank saved
observations or select checkpoint families with

```sh
python3 "$bench" report .local/replay-reports/window.json --top 20 --out .local/replay-reports/top
python3 "$bench" replay --local-repo . --last-n 3 --ops status,log,grep,fsck
python3 "$bench" replay --local-repo . --last-n 3 --skip-ops repack,commit-graph
```

Check errors and mismatches first. A nonzero replay exit can leave a partial
report. Reads compare raw stdout digests. Writes check exit status and
resulting state where applicable, recording presentation differences separately.
Checkpoints run every K commits and at the last replayed commit. Blame prefers
a recently changed small text file. Push uses a new branch per checkpoint so
sibling tips cannot reject each other. Pull starts at the first parent or the
root itself. Omitted push or fetch prerequisites use untimed Git setup.
By default both integrity checks use C Git `fsck --strict --no-dangling`.
With `--native-fsck`, the timed pair compares Git and rgit. C Git also checks
the rgit repository separately. Its result appears under `git_oracle` in the
JSON and affects parity, while the totals cover only the pair. Dangling object
listings from provisional merges are excluded. Any stderr fails the check.

Totals cover paired commands, including integrity checks. Source inspection,
generation, setup, ref bookkeeping, resolution and independent Git probes
are outside the timers. Each pair runs Git first. The JSON records wait4 CPU,
peak RSS, block I/O counts and wall time. Linux `--syscalls` adds strace
summaries and tracing overhead. Avoid comparing traced with untraced runs.
Family ratios divide total rgit wall time by Git time. Percentiles use nearest
rank. Inspect both ratio and absolute delta rankings since short operations
can have large ratios with little lifetime cost. Use the operation index to
find the arguments, step, diagnostics and parity fields in JSON.

## Audit history and continue after divergences

Use `scripts/history_torture_audit.py` with a trusted, complete local SHA-1
repository. Put each run in a separate directory outside the source. The
runner copies the object store into scratch space and builds fresh refs and
configuration. Each sweep worker needs two more private copies. macOS tries
APFS clone copies first. Use the CPU checkout described above.

```sh
audit=scripts/history_torture_audit.py
repo=/path/to/source
out=/path/to/new-audit
python3 "$audit" merge-sweep --repo "$repo" --state-dir "$out/merges" --workers 4
python3 "$audit" diff-apply-sweep --repo "$repo" --state-dir "$out/diffs" --include-3way
python3 "$audit" walk --repo "$repo" --state-dir "$out/walk" --max-commits 500
python3 "$audit" walk --repo "$repo" --state-dir "$out/walk" --resume
python3 "$audit" report "$out"/*/events.jsonl --out "$out/summary"
```

Pin `--tip` to keep the history stable. Sweeps take a zero-based
`--start-index` and a `--limit` before skipping completed commits on
`--resume`. Worker output can interleave. Use the one-based `step_index` to
recover traversal order. Diff modes default to
`default,renames-binary,histogram,patience`. Cross-application always uses
full-index binary patches. Gitlink edits appear as explicit skips in this
sweep and receive Git index assistance during the walk.

Resume with the same tip, binary and operation settings. Sweep logs retain
each completed operation and mode, including failures. A missing cross-apply
can regenerate its input patch without recording a second measurement of
the producer. If the regenerated bytes differ from the recorded SHA-256,
the audit logs `patch_mismatch` with both digests, skips that application
and continues. Only an unterminated final line is discarded. For example,
increase `--limit` from 100 to 200 with `--resume` to extend a sweep.

Walk restores the last atomic checkpoint and reconstructs later edits with
Git up to the last complete JSONL row. It copies that state to the candidate
before continuing. Recovery follows recorded tree and commit fallbacks
even if a failed Git command would now succeed. Recorded candidate operations,
reads and maintenance are skipped. Keep the log and both private repositories together.
`--max-commits` bounds the total prefix. The source-to-replay mapping
accounts for omitted headers such as signatures. `--edit-source patch`
applies the first-parent patch
before staging, using tree edits for gitlinks. The comma-separated `--ops`
list selects reads and fsck at `--checkpoint-every` intervals and maintenance
at `--repack-every` intervals. See `walk --help` for available operations.

Findings appear in flushed JSONL even when the command exits successfully.
A nonzero exit means the audit itself could not finish. Strict Git fsck
runs on the candidate for each divergence and can dominate runtime. For
independent merge and diff sweeps, `--skip-failure-fsck` records that this
check was skipped. The walk always checks failures before recovery.
Reports split failures by operation, mismatch, exit pair and first error
line, with up to five distinct base/commit examples and all merge parents.
When both a sweep and a walk report the same failing merge, the example
retains the walk step and replay parents alongside the source parents.
Report timings exclude verification and recovery. Cross-apply rows measure the
consumer only. Depth ratios include paired operations and use the traversal
index within each input. Generate separate reports to isolate each workload.
