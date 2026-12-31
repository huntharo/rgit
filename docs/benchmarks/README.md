# Benchmark snapshots

Each `<short-sha>-<os>-<arch>.json` records one release binary on one host.
[The latest snapshot](4c718fb1-linux-x86_64.json) and [clone shootout](4c718fb1-clone-shootout.json) back the
[post-Wave-20 tables](../benchmarks.md); [414014e7-linux-x86_64.json](414014e7-linux-x86_64.json) and [b3b12cb0-linux-x86_64.json](b3b12cb0-linux-x86_64.json) are immutable prior baselines. Append a file for each new baseline.
Keep published files immutable. Record a correction separately if a method changes.

## Reading a snapshot

- `rgit_sha` identifies the source, independent of the later documentation commit.
  `timestamp_utc` marks the start. Versions, executable SHA-256 digests and `host`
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

## Repeating a baseline

Use a fresh 8-vCPU x86-64 Ubuntu 24.04 Boat VM with Rust 1.100.1, Python 3.12,
GNU time and Git 2.56.1 from `ppa:git-core/ppa`. Run from the repository root.
Keep the ledger runner and snapshot from this documentation revision alongside
the measured source. The command below uses an archive of the pinned tree.

```sh
set -eu
sha=b3b12cb01186ea0cf97604bdb95cdfeb4b15600a
snapshot=docs/benchmarks/b3b12cb0-linux-x86_64.json
git rev-parse "$sha^{tree}"
mkdir source oss results
git archive "$sha" | tar -x -C source
cp scripts/bench_oss_ledger.py source/scripts/
(cd source && cargo build --release --locked -p rgit-cli --bin rgit)
git --version | grep -Fx 'git version 2.56.1'
python3 - "$snapshot" <<'PY'
import json, subprocess, sys
for name, repo in json.load(open(sys.argv[1]))["repos"].items():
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
python3 "$runner" --root "$root" --out "$out" --rgit "$bin" gitoxide git go vscode rust linux
for scale in medium wave18; do
  python3 "$runner" matrix --git /usr/bin/git --rgit "$bin" --cmd-timeout 600 \
    --synthetic-suite --scale "$scale" --out-dir "$out/$scale"
done
python3 "$runner" matrix --git /usr/bin/git --rgit "$bin" --cmd-timeout 600 \
  --linux-repo "$root/linux" --worktree-dir "$root/linux" --out-dir "$out/linux"
python3 "$runner" --root "$root" --out "$out" --rgit "$bin" --maintenance vscode rust linux
sha256sum -c "$out/sha"
python3 "$runner" snapshot "$out" "$sha" "$bin" > "$out/snapshot.json"
```

The original run cloned the default branches at the recorded tips. A reset
pins the worktree and history walk. Later clones can have different tags,
remote branches, pack layouts and abbreviation lengths. Compare `refs_sha256`
and pack sizes. Reuse saved full clones for controlled wave comparisons.
Use a fresh output directory per binary. Compare case keys, commands, fixture
sizes and parity before computing deltas. Report added, missing and failed
cases separately. When changing the reference Git, host or sampling method,
rerun both revisions under the new conditions.
