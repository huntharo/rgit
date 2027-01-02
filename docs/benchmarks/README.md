# Benchmark snapshots

[Wave 23 ledger](d6e87b99-linux-x86_64.json) · [Clone shootout](d6e87b99-clone-shootout.json) · [Results and caveats](../benchmarks.md)

Each ledger identifies one release binary. Wave 23 used four matching 8-vCPU Boat VMs
(with `TMPDIR=/home/user/tmp` on the same mount as the clones across all four shards,
including `--reference` shootout clones).
The ledger records shard A's host details. The [run notes](../benchmarks.md#host-and-fixtures)
map workloads to machines. Prior snapshots remain available for
[Wave 22](a9eab4e4-linux-x86_64.json) ([shootout](a9eab4e4-clone-shootout.json)),
[Wave 21](bf237385-linux-x86_64.json) ([shootout](bf237385-clone-shootout.json)),
[Wave 20](4c718fb1-linux-x86_64.json) ([shootout](4c718fb1-clone-shootout.json)),
[Wave 19](414014e7-linux-x86_64.json) ([shootout](414014e7-clone-shootout.json))
and [Wave 18](b3b12cb0-linux-x86_64.json).
Append a file for each new baseline.
Keep published files immutable. Record a correction separately if a method changes.

## Reading a snapshot

- `rgit_sha` identifies the source, independent of the later documentation commit.
  `timestamp_utc` marks the earliest ledger shard start. Versions, executable SHA-256 digests and `host`
  identify the comparison. RAM is in KiB.
- `repos` records clone URLs, full HEAD IDs, HEAD-reachable commit counts, tracked
  index entries, total bytes of `.pack` files, the SHA-256 of `git show-ref`, the
  hot path and the latest two-parent merge selected by `rev-list`.
- A case key is `(category, repo, id)`. Categories are `daily`, `maintenance`,
  `linux` (the Linux matrix), `medium` and `wave18`. Matrix repo names identify
  generated fixtures or the Linux checkout. `command` omits the executable and
  may abbreviate generated argument lists, stdin and temporary paths. Resolve
  those using the case ID in the [matrix runner](../../scripts/bench_upstream_perf_matrix.py).
  `timestamp_utc` on the row is the last pair's completion time.
- Each element of `samples.git` or `samples.rgit` holds wall ms, peak RSS MiB,
  exit code, stdout digest index and state digest index, in that order.
  The last two fields index the case-local `sha256` array from zero. Null means
  no digest. The arrays align by trial. Failed checks can set a synthetic exit
  code of 125. Failure and difference rows retain diagnostic excerpts and stdout byte
  counts from the last trial.
- `git_ms`, `rgit_ms`, `git_rss_mib` and `rgit_rss_mib` are medians.
  `ratio` divides rgit wall time by Git wall time. `speedup` is its reciprocal.
  Null ratios indicate failed comparisons. `parity` distinguishes exact stdout
  and exit status (`exact`), additional matching state (`state`), differences
  and failed trials. See [methodology](../benchmarks.md) for the scope of each check.
- `summary` includes each category plus `oss` (daily and maintenance),
  `synthetic` (both synthetic scales) and `matrix` (all three matrix runs).
  `attempted` includes failures. `total` counts completed pairs of commands,
  including differences. `wins` counts strictly lower median wall times.
  `ratio` and `rss_ratio` are equal-weight geometric means of the case ratios.
  `rss_wins` counts strictly lower median peak RSS. Nested `verified` uses
  only matching rows. A ratio above one favors Git.

The separate shootout file stores each repository’s five raw runner
rows under `repos.<name>.cases`. It includes stderr excerpts, full digests,
`wall_ratio` and `rss_ratio`. Clone state checks compare HEAD after exit and stdout checks. The derived
checkout time subtracts independent clone medians and clips negative results
to zero. Compare the measured end-to-end cases directly.

## Repeating a baseline

Use four fresh 8-vCPU x86-64 Ubuntu 24.04 Boat VMs with Rust 1.100.1, Python 3.12,
GNU time and Git 2.56.1 from `ppa:git-core/ppa`. Run from the repository root.
Keep the ledger runner and snapshot from this documentation revision alongside
the measured source. Prepare the same archive on each VM. Set `shard` to A, B, C or D.
Compare both executable digests across all four before combining results.

```sh
set -eu
sha=d6e87b999c7bafe7d4dcba9a0957854261c75c9b
snapshot=docs/benchmarks/a9eab4e4-linux-x86_64.json
git rev-parse "$sha^{tree}"
mkdir source oss results tmp
export TMPDIR=$PWD/tmp
git archive "$sha" | tar -x -C source
cp scripts/bench_oss_ledger.py source/scripts/
(cd source && cargo build --release --locked -p rgit-cli --bin rgit)
git --version | grep -Fx 'git version 2.56.1'
python3 - "$snapshot" "$shard" <<'PY'
import json, subprocess, sys
for name, repo in json.load(open(sys.argv[1]))["repos"].items():
    if sys.argv[2] == "C" or (name == "linux") != (sys.argv[2] == "A"):
        continue
    path = "oss/" + name
    subprocess.run(["git", "clone", "-q", repo["url"], path], check=True)
    git = ["git", "-C", path]
    subprocess.run(git + ["reset", "--hard", repo["head"]], check=True)
    subprocess.run(git + ["commit-graph", "write", "--reachable", "--changed-paths"], check=True)
PY
cd source
bin=$PWD/target/release/rgit
runner=scripts/bench_oss_ledger.py
root=$(cd ../oss && pwd)
out=$(cd ../results && pwd)
sha256sum "$bin" /usr/bin/git > "$out/sha"
date -u +%FT%TZ > "$out/start"
case "$shard" in
  A)
    python3 "$runner" --root "$root" --out "$out" --rgit "$bin" linux
    python3 "$runner" --root "$root" --out "$out" --rgit "$bin" --maintenance linux
    python3 "$runner" matrix --git /usr/bin/git --rgit "$bin" --cmd-timeout 600 \
      --linux-repo "$root/linux" --worktree-dir "$root/linux" --out-dir "$out/linux" ;;
  B)
    python3 "$runner" --root "$root" --out "$out" --rgit "$bin" gitoxide git go vscode rust
    python3 "$runner" --root "$root" --out "$out" --rgit "$bin" --maintenance vscode rust ;;
  C)
    for scale in medium wave18; do
      python3 "$runner" matrix --git /usr/bin/git --rgit "$bin" --cmd-timeout 600 \
        --synthetic-suite --scale "$scale" --out-dir "$out/$scale"
    done ;;
  D)
    for repo in gitoxide git go vscode rust; do
      python3 "$runner" clone-shootout --repo "$root/$repo" --out "$out/shootout_$repo" --rgit "$bin"
    done ;;
esac
sha256sum -c "$out/sha"
```

Copy B’s five JSON and JSONL pairs and C’s `medium` and `wave18` directories
into A’s results directory. Set A’s `start` to the earliest A–C start.
On A, run `python3 "$runner" snapshot "$out" "$sha" "$bin" > "$out/snapshot.json"`.
On D, combine each `shootout_<repo>/clone_shootout_summary.json` under
`repos.<repo>` alongside top-level `rgit_sha`.

Wave 18 cloned the default branches at the recorded tips. A reset
pins the worktree and history walk. Later clones can have different tags,
remote branches, pack layouts and abbreviation lengths. Compare `refs_sha256`
and pack sizes. Reuse saved full clones for controlled wave comparisons.
Use a fresh output directory per binary. Compare case keys, commands, fixture
sizes and parity before computing deltas. Report added, missing and failed
cases separately. When changing the reference Git, host or sampling method,
rerun both revisions under the new conditions.
