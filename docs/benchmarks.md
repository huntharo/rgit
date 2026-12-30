# Local repository and transport benchmarks

## Post-Wave-18 (`b3b12cb0`) Real-World OSS & Common-Command Benchmark Ledger

[Snapshot](benchmarks/b3b12cb0-linux-x86_64.json) · [Schema and reproduction](benchmarks/README.md) · [Upstream coverage](upstream-perf-matrix.md) · [Compatibility](compatibility.md)

**Git led the daily mix.** Across 25 operations on each of six public
repositories, rgit won **48/150 (32%)**. Its geometric mean wall time
was **17.3% higher** and its peak RSS **28.7% higher**. The 149 matching
comparisons gave a similar wall ratio of 1.172×. Both grep modes and
quiet commit were faster in all six checkouts.

**Local transfers and maintenance favored rgit.** It won 15 of 21 verified
comparisons in the maintenance, transfer and plumbing group, with a wall
ratio of 0.381×. That changes the overall picture. The 177 OSS comparisons
were close to even at 0.992×. Restricting that set to matching results
puts Git slightly ahead at 1.020× rgit/Git.

**Linux memory use fell on large operations.** Across its 71 completed
matrix cases, rgit used 66.4% less peak RSS by geometric mean.
For `repo structure`, peak RSS fell from 14,075.95 to 1,648.17 MiB,
and wall time from 210.45 to 37.27 seconds with matching output.
The synthetic profiles favored Git overall, including lower peak RSS
in every synthetic comparison.

### Executive summary

The first set of ratios includes every completed comparison, even when
outputs differ. The last column counts only matching results. Wins require
strictly less wall time. Ratios below 1 favor rgit. Each row in a suite
has equal weight, regardless of elapsed time, sample count or presumed
command frequency. RSS compares median peaks reported by `wait4`.
It does not sum memory consumption across simultaneous processes.

| Suite | Attempted | Wins/completed | Wall rgit/Git | RSS rgit/Git | Verified wins/total and wall |
| --- | ---: | ---: | ---: | ---: | ---: |
| Daily commands | 150 | 48/150 | 1.173× | 1.287× | 48/149 at 1.172× |
| Maintenance, transfer and plumbing | 27 | 21/27 | 0.390× | 0.230× | 15/21 at 0.381× |
| All OSS | 177 | 69/177 | 0.992× | 0.990× | 63/170 at 1.020× |
| Linux matrix | 72 | 36/71 | 0.843× | 0.336× | 33/67 at 0.883× |
| Synthetic medium | 98 | 25/98 | 1.183× | 3.273× | 24/95 at 1.179× |
| Synthetic wave18 | 98 | 31/98 | 1.185× | 2.776× | 30/95 at 1.177× |
| Synthetic combined | 196 | 56/196 | 1.184× | 3.014× | 54/190 at 1.178× |
| Full matrix | 268 | 92/267 | 1.082× | 1.682× | 87/257 at 1.093× |

### Daily commands across six repositories

The mix assigns fixed weights without using telemetry. Clean and dirty states are
separate observations. The final two columns give geometric means of
completed comparisons, including mismatches. `M` is the most recent
two-parent merge returned by Git. The path varies by repository.

| Operation | Wins/completed | Verified | Wall rgit/Git | RSS rgit/Git |
| --- | ---: | ---: | ---: | ---: |
| `status --porcelain=v1` (clean) | 0/6 | 6/6 | 1.378× | 2.121× |
| `status -uno` | 0/6 | 6/6 | 1.350× | 1.829× |
| `diff --stat` (clean) | 2/6 | 6/6 | 1.287× | 1.774× |
| `ls-files` | 0/6 | 6/6 | 1.832× | 1.957× |
| `log -n 50 --oneline` | 2/6 | 6/6 | 1.080× | 0.955× |
| `log -n 50 --oneline -- <path>` | 0/6 | 6/6 | 1.718× | 0.776× |
| `log --follow -n 20 --oneline -- <path>` | 3/6 | 6/6 | 1.000× | 0.659× |
| `show --stat HEAD` | 1/6 | 6/6 | 0.795× | 0.776× |
| `show --cc M` | 3/6 | 6/6 | 0.587× | 0.576× |
| `blame <path>` | 5/6 | 5/6 | 0.916× | 0.364× |
| `grep -F TODO` | 6/6 | 6/6 | 0.427× | 1.176× |
| `grep -E 'TODO\|FIXME'` | 6/6 | 6/6 | 0.418× | 1.167× |
| `branch -a` | 1/6 | 6/6 | 1.239× | 2.842× |
| `tag --sort=-v:refname` | 0/6 | 6/6 | 4.701× | 3.921× |
| `for-each-ref` | 4/6 | 6/6 | 0.810× | 0.399× |
| `rev-list --count HEAD` | 5/6 | 6/6 | 0.515× | 1.036× |
| `rev-list --first-parent HEAD~50..HEAD` | 0/6 | 6/6 | 1.394× | 1.487× |
| `merge-base M^1 M^2` | 1/6 | 6/6 | 1.542× | 1.625× |
| `merge-tree --write-tree M^1 M^2` | 0/6 | 6/6 | 1.953× | 1.360× |
| `status --porcelain=v1` (dirty) | 0/6 | 6/6 | 1.396× | 2.147× |
| `diff --stat` (dirty) | 1/6 | 6/6 | 1.219× | 1.811× |
| `diff --cached --stat` (staged) | 2/6 | 6/6 | 1.182× | 1.546× |
| `add -A` | 0/6 | 6/6 | 1.498× | 2.563× |
| `commit -qm ledger` | 6/6 | 6/6 | 0.743× | 1.285× |
| `checkout -q --detach HEAD~1` | 0/6 | 6/6 | 3.807× | 1.242× |

### Trailing cases and differences

- Git won every clean and dirty status comparison, all six `add -A`
  runs, every checkout to the first parent and every version-sorted tag
  listing. The VS Code `blame package.json` output differed on all five
  pairs (35,294 vs 35,297 bytes in the last pair, Git first).
- Linux one-commit local fetch took 449.963 ms for Git and 40.693 ms
  for rgit. Push took 513.466 and 59.940 ms. Both receiver checks
  matched. Git won all three `count-objects -v` and 10k-commit batch
  checks. Linux `cherry v6.1 v6.2` took 1,014.979 and 200.282 ms.
- All three OSS fast-exports, the Linux matrix export and both synthetic
  exports differed. The Linux export alone wrote 8,013,608,421 vs
  8,013,658,472 bytes. The Linux color-moved diff and two pack streams
  also differed. Both synthetic profiles showed different Scalar config
  output from the state check and different multi-pack reuse streams.
  Byte differences alone do not identify the semantic cause.
- Git verified all three pairs of commit graphs. Their SHA-256 digests
  differed on all three repositories, so graph times are excluded from
  the verified subset. Linux strict fsck took 530.36 s for Git and
  63.69 s for rgit in a single pair. A matching exit and stdout cannot establish
  equivalent detection of corruption or support for every Git lint.
- The Linux matrix `clone --filter=tree:0 --no-checkout` failed with
  `transfer pack exceeds object count limit` in rgit. The depth-one
  `blob:none` clone succeeded. Both used local file transport. Checkout
  to v5.4 took 4.616 s for Git and 13.252 s for rgit. The initial full
  GitHub clones were prepared by Git alone and have no paired timing.

### Host and fixtures

All rows use the same locked release build of `b3b12cb01186ea0cf97604bdb95cdfeb4b15600a`
(Rust 1.100.1, rgit 0.1.0) and Git 2.56.1 from `ppa:git-core/ppa`.
The source tree on Boat matched Git tree `52741997f3678ece9519e315444ca2e0603bf167`.
The host was an 8-vCPU AMD EPYC x86-64 VM with 16 GiB nominal RAM,
Ubuntu 24.04.4 and kernel `7.0.0-44-generic`. All six repositories were
full Git clones with standard packs, indexes and changed-path commit graphs.
The JSON includes full commit IDs, pack bytes, ref fingerprints and binary hashes.

| Repository | HEAD | Hot path | Commits | Files | Pack MiB |
| --- | --- | --- | ---: | ---: | ---: |
| torvalds/linux | `f69035c81d74` | `init/main.c` | 1,533,532 | 98,464 | 6,375.96 |
| rust-lang/rust | `1ed841bfe850` | `Cargo.lock` | 353,147 | 65,773 | 1,066.74 |
| golang/go | `7e6bb52768a8` | `src/runtime/proc.go` | 69,666 | 16,828 | 473.73 |
| microsoft/vscode | `19d8695c7850` | `package.json` | 174,360 | 21,775 | 1,762.43 |
| git/git | `b8df996a24bc` | `Makefile` | 83,404 | 4,882 | 316.54 |
| GitoxideLabs/gitoxide | `9487bd04c07e` | `Cargo.toml` | 18,383 | 3,903 | 395.59 |

### Sampling and parity

- The [ledger driver](../scripts/bench_oss_ledger.py) invokes the
  [upstream runner](../scripts/bench_upstream_perf_matrix.py) once per
  pair. Git runs first, then rgit, each in a fresh process. One priming pair
  precedes five measured pairs for a slower primer under one second, three
  for 1–30 seconds and one above 30 seconds. Whole-repository graph writes
  and fsck prime the pack files directly and use the first timed pair to
  choose the count. Failures stop the case. Single pairs show no variability.
- Wall time includes process launch, GNU time, and draining and hashing
  stdout. GNU time's `wait4` measures peak RSS from a small parent so short
  commands do not inherit the Python driver's RSS floor. Launch overhead,
  fixed order, background VM activity and cache state can affect small gaps.
  No cache flush or processor pinning was used. The matrix's cold bisect ID
  runs here as repeated warm pairs.
- Both tools use the runner's isolated environment, fixed author/committer
  and timestamp, C locale and optional locks disabled. For daily worktree trials, the runner
  advances the clean index timestamp past the checkout second and verifies
  clean status before edits. This avoids rechecking newly checked-out
  files with ambiguous timestamps. Dirty clones have a
  line appended to the selected path and a new `ledger-new.txt`. Cached diff
  and quiet commit use both staged changes. Add and commit start with a
  fresh private Git directory and index each time. Checkout moves from
  detached HEAD to its first parent in a disposable clone.
- Local fetch and push transfer a new commit adding one file between local
  bare clones. The receiver has the complete base history. No network cost
  is included. Batch input is the first 10,000 commits from `rev-list HEAD`.
  Graph writes start without a graph in a private bare clone. Range sizes
  count first-parent steps and can include many more merged commits.
- `exact` compares exit codes and SHA-256 of raw stdout, including empty
  output. Stderr is diagnostic. `state` also compares a C Git projection
  after each trial. This covers HEAD, index entries and porcelain status
  for worktree changes, refs on receivers, bundle heads after verification,
  verified graph bytes, clone tips, selected config or object listings as
  applicable. Matrix postconditions run separately. Merge-tree compares
  the emitted tree and conflict output. These checks do not establish
  identical storage layout, all semantic checks or full command compatibility.
  Noncanonical pack streams and unordered listings can differ bytewise.

### OSS scorecards

Times and memory are medians in Git then rgit order. The pairs column counts recorded
trials, including an unsuccessful attempt if present.

#### torvalds/linux

Merge `M` is `f69035c81d74357401522b7e4275fa6d7f482a85`.

| Command | Parity | Pairs | Git ms | rgit ms | rgit/Git | Git MiB | rgit MiB |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: |
| `status --porcelain=v1` (clean) | exact | 5 | 108.207 | 127.659 | 1.180× | 30.520 | 45.960 |
| `status -uno` | exact | 5 | 36.491 | 42.863 | 1.175× | 30.510 | 30.910 |
| `diff --stat` (clean) | exact | 5 | 36.308 | 32.345 | 0.891× | 30.660 | 27.990 |
| `ls-files` | exact | 5 | 22.393 | 40.011 | 1.787× | 30.310 | 37.200 |
| `log -n 50 --oneline` | exact | 5 | 5.265 | 4.977 | 0.945× | 37.300 | 18.770 |
| `log -n 50 --oneline -- init/main.c` | exact | 5 | 42.384 | 75.459 | 1.780× | 259.200 | 111.380 |
| `log --follow -n 20 --oneline -- init/main.c` | exact | 5 | 560.823 | 206.993 | 0.369× | 572.530 | 139.430 |
| `show --stat HEAD` | exact | 5 | 85.674 | 8.039 | 0.094× | 434.520 | 21.590 |
| `show --cc M` | exact | 5 | 112.024 | 9.111 | 0.081× | 434.350 | 20.950 |
| `blame init/main.c` | exact | 3 | 565.019 | 365.201 | 0.646× | 833.010 | 175.840 |
| `grep -F TODO` | exact | 3 | 498.598 | 251.202 | 0.504× | 133.850 | 90.030 |
| `grep -E 'TODO\|FIXME'` | exact | 5 | 561.556 | 224.940 | 0.401× | 139.620 | 88.490 |
| `branch -a` | exact | 5 | 1.763 | 3.032 | 1.720× | 4.520 | 14.750 |
| `tag --sort=-v:refname` | exact | 5 | 3.105 | 22.564 | 7.267× | 4.700 | 18.190 |
| `for-each-ref` | exact | 5 | 12.339 | 5.790 | 0.469× | 198.240 | 16.650 |
| `rev-list --count HEAD` | exact | 3 | 1,136.579 | 422.915 | 0.372× | 265.400 | 126.850 |
| `rev-list --first-parent HEAD~50..HEAD` | exact | 5 | 3.001 | 3.996 | 1.332× | 19.430 | 17.540 |
| `merge-base M^1 M^2` | exact | 5 | 8.595 | 8.455 | 0.984× | 74.030 | 26.560 |
| `merge-tree --write-tree M^1 M^2` | exact | 5 | 11.909 | 13.042 | 1.095× | 83.090 | 26.400 |
| `status --porcelain=v1` (dirty) | exact | 5 | 112.033 | 136.941 | 1.222× | 30.430 | 46.010 |
| `diff --stat` (dirty) | exact | 5 | 35.897 | 37.817 | 1.053× | 30.650 | 29.910 |
| `diff --cached --stat` (staged) | exact | 5 | 16.277 | 18.086 | 1.111× | 32.460 | 29.070 |
| `add -A` | state | 5 | 140.482 | 184.867 | 1.316× | 30.360 | 51.140 |
| `commit -qm ledger` | state | 5 | 60.948 | 31.311 | 0.514× | 45.600 | 43.900 |
| `checkout -q --detach HEAD~1` | state | 5 | 150.319 | 669.905 | 4.457× | 301.250 | 184.400 |
| `fetch -q ../sender refs/heads/ledger:refs/heads/ledger` | state | 5 | 449.963 | 40.693 | 0.090× | 645.280 | 17.730 |
| `push -q ../remote.git refs/heads/ledger:refs/heads/ledger` | state | 5 | 513.466 | 59.940 | 0.117× | 645.590 | 18.040 |
| `count-objects -v` | exact | 5 | 2.904 | 3.738 | 1.287× | 3.910 | 11.110 |
| `cat-file --batch-check` | exact | 5 | 83.668 | 96.980 | 1.159× | 292.110 | 13.440 |
| `fast-export HEAD~100..HEAD` | output differs | 1 | 92,051.193 | 35,800.273 | 0.389× | 1,656.820 | 121.890 |
| `bundle create range.bundle HEAD~100..HEAD` | state | 3 | 4,995.790 | 3,153.277 | 0.631× | 1,412.410 | 704.310 |
| `cherry v6.1 v6.2` | exact | 5 | 1,014.979 | 200.282 | 0.197× | 809.750 | 116.770 |
| `commit-graph write --reachable --changed-paths` | state differs | 1 | 124,245.475 | 39,207.067 | 0.316× | 6,460.550 | 1,635.630 |
| `fsck --strict --no-dangling` | exact | 1 | 530,360.378 | 63,685.435 | 0.120× | 8,580.680 | 1,626.770 |

#### rust-lang/rust

Merge `M` is `1ed841bfe850a21e08e4daeba6f4d1da9d17f9cc`.

| Command | Parity | Pairs | Git ms | rgit ms | rgit/Git | Git MiB | rgit MiB |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: |
| `status --porcelain=v1` (clean) | exact | 5 | 82.485 | 102.100 | 1.238× | 23.750 | 39.450 |
| `status -uno` | exact | 5 | 23.980 | 28.830 | 1.202× | 23.700 | 28.220 |
| `diff --stat` (clean) | exact | 5 | 19.748 | 20.757 | 1.051× | 23.730 | 25.800 |
| `ls-files` | exact | 5 | 12.603 | 27.911 | 2.215× | 23.430 | 32.530 |
| `log -n 50 --oneline` | exact | 5 | 5.079 | 5.100 | 1.004× | 23.880 | 18.770 |
| `log -n 50 --oneline -- Cargo.lock` | exact | 5 | 8.165 | 11.940 | 1.462× | 77.710 | 43.610 |
| `log --follow -n 20 --oneline -- Cargo.lock` | exact | 5 | 26.006 | 34.662 | 1.333× | 118.940 | 54.570 |
| `show --stat HEAD` | exact | 5 | 7.806 | 9.517 | 1.219× | 28.850 | 25.720 |
| `show --cc M` | exact | 5 | 5.378 | 5.812 | 1.081× | 19.630 | 22.450 |
| `blame Cargo.lock` | exact | 3 | 1,018.876 | 1,017.331 | 0.998× | 586.720 | 251.190 |
| `grep -F TODO` | exact | 5 | 272.034 | 66.339 | 0.244× | 31.870 | 49.730 |
| `grep -E 'TODO\|FIXME'` | exact | 5 | 296.804 | 70.324 | 0.237× | 32.410 | 50.540 |
| `branch -a` | exact | 5 | 1.696 | 1.835 | 1.082× | 4.520 | 14.650 |
| `tag --sort=-v:refname` | exact | 5 | 1.747 | 5.778 | 3.307× | 4.290 | 17.880 |
| `for-each-ref` | exact | 5 | 3.822 | 3.006 | 0.786× | 32.200 | 16.350 |
| `rev-list --count HEAD` | exact | 5 | 196.166 | 60.578 | 0.309× | 65.840 | 44.820 |
| `rev-list --first-parent HEAD~50..HEAD` | exact | 5 | 2.581 | 3.256 | 1.262× | 15.270 | 17.980 |
| `merge-base M^1 M^2` | exact | 5 | 1.821 | 2.097 | 1.152× | 7.520 | 17.430 |
| `merge-tree --write-tree M^1 M^2` | exact | 5 | 1.893 | 2.645 | 1.397× | 9.320 | 17.690 |
| `status --porcelain=v1` (dirty) | exact | 5 | 67.635 | 93.376 | 1.381× | 23.790 | 39.260 |
| `diff --stat` (dirty) | exact | 5 | 21.980 | 19.724 | 0.897× | 23.770 | 27.220 |
| `diff --cached --stat` (staged) | exact | 5 | 8.766 | 7.423 | 0.847× | 25.290 | 26.160 |
| `add -A` | state | 5 | 90.072 | 129.253 | 1.435× | 23.350 | 43.100 |
| `commit -qm ledger` | state | 5 | 46.287 | 23.424 | 0.506× | 26.770 | 38.180 |
| `checkout -q --detach HEAD~1` | state | 5 | 85.525 | 309.316 | 3.617× | 118.860 | 140.000 |
| `fetch -q ../sender refs/heads/ledger:refs/heads/ledger` | state | 5 | 188.686 | 41.643 | 0.221× | 174.900 | 17.430 |
| `push -q ../remote.git refs/heads/ledger:refs/heads/ledger` | state | 5 | 196.642 | 36.543 | 0.186× | 175.020 | 17.530 |
| `count-objects -v` | exact | 5 | 2.787 | 3.720 | 1.335× | 4.020 | 11.090 |
| `cat-file --batch-check` | exact | 5 | 56.306 | 91.381 | 1.623× | 95.000 | 13.320 |
| `fast-export HEAD~100..HEAD` | output differs | 3 | 26,218.400 | 13,124.693 | 0.501× | 436.530 | 78.280 |
| `bundle create range.bundle HEAD~100..HEAD` | state | 3 | 1,389.568 | 663.245 | 0.477× | 493.430 | 380.420 |
| `cherry HEAD~100 HEAD` | exact | 5 | 133.790 | 38.692 | 0.289× | 232.640 | 41.510 |
| `commit-graph write --reachable --changed-paths` | state differs | 1 | 33,571.763 | 11,895.030 | 0.354× | 1,384.940 | 775.070 |
| `fsck --strict --no-dangling` | exact | 1 | 230,587.481 | 29,285.602 | 0.127× | 1,755.970 | 830.090 |

#### golang/go

Merge `M` is `42d178985de65fbaa31be70dec5b53cda834933e`.

| Command | Parity | Pairs | Git ms | rgit ms | rgit/Git | Git MiB | rgit MiB |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: |
| `status --porcelain=v1` (clean) | exact | 5 | 27.213 | 36.371 | 1.337× | 9.930 | 23.910 |
| `status -uno` | exact | 5 | 12.585 | 13.944 | 1.108× | 9.290 | 21.360 |
| `diff --stat` (clean) | exact | 5 | 11.992 | 11.584 | 0.966× | 9.120 | 18.790 |
| `ls-files` | exact | 5 | 7.019 | 11.393 | 1.623× | 8.770 | 19.210 |
| `log -n 50 --oneline` | exact | 5 | 3.704 | 4.118 | 1.112× | 16.980 | 18.320 |
| `log -n 50 --oneline -- src/runtime/proc.go` | exact | 5 | 15.547 | 24.876 | 1.600× | 42.180 | 38.530 |
| `log --follow -n 20 --oneline -- src/runtime/proc.go` | exact | 5 | 18.726 | 14.044 | 0.750× | 36.730 | 29.530 |
| `show --stat HEAD` | exact | 5 | 30.306 | 36.946 | 1.219× | 41.470 | 50.410 |
| `show --cc M` | exact | 5 | 11.727 | 3.771 | 0.322× | 42.800 | 20.050 |
| `blame src/runtime/proc.go` | exact | 5 | 514.774 | 407.778 | 0.792× | 262.010 | 102.770 |
| `grep -F TODO` | exact | 5 | 88.950 | 33.132 | 0.372× | 21.270 | 31.250 |
| `grep -E 'TODO\|FIXME'` | exact | 5 | 90.442 | 31.716 | 0.351× | 22.290 | 31.600 |
| `branch -a` | exact | 5 | 2.054 | 2.913 | 1.418× | 4.570 | 14.880 |
| `tag --sort=-v:refname` | exact | 5 | 2.550 | 9.597 | 3.764× | 4.540 | 17.760 |
| `for-each-ref` | exact | 5 | 4.917 | 4.156 | 0.845× | 32.410 | 16.770 |
| `rev-list --count HEAD` | exact | 5 | 39.227 | 20.004 | 0.510× | 18.590 | 24.880 |
| `rev-list --first-parent HEAD~50..HEAD` | exact | 5 | 2.921 | 3.753 | 1.285× | 9.720 | 17.680 |
| `merge-base M^1 M^2` | exact | 5 | 3.603 | 5.810 | 1.613× | 9.990 | 19.750 |
| `merge-tree --write-tree M^1 M^2` | exact | 5 | 4.055 | 9.163 | 2.260× | 15.020 | 21.050 |
| `status --porcelain=v1` (dirty) | exact | 5 | 23.309 | 36.872 | 1.582× | 9.910 | 23.580 |
| `diff --stat` (dirty) | exact | 5 | 8.900 | 10.098 | 1.135× | 9.610 | 20.420 |
| `diff --cached --stat` (staged) | exact | 5 | 7.015 | 6.544 | 0.933× | 11.640 | 20.640 |
| `add -A` | state | 5 | 32.343 | 50.535 | 1.562× | 8.940 | 26.300 |
| `commit -qm ledger` | state | 5 | 18.209 | 17.098 | 0.939× | 26.110 | 25.450 |
| `checkout -q --detach HEAD~1` | state | 5 | 27.560 | 97.216 | 3.527× | 34.440 | 57.160 |

#### microsoft/vscode

Merge `M` is `1cb6dce3936f875891252699a6be69debe3ae0f4`.

| Command | Parity | Pairs | Git ms | rgit ms | rgit/Git | Git MiB | rgit MiB |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: |
| `status --porcelain=v1` (clean) | exact | 5 | 38.992 | 57.469 | 1.474× | 12.250 | 26.890 |
| `status -uno` | exact | 5 | 10.173 | 16.328 | 1.605× | 12.310 | 22.860 |
| `diff --stat` (clean) | exact | 5 | 8.962 | 16.433 | 1.834× | 12.060 | 19.990 |
| `ls-files` | exact | 5 | 5.157 | 11.085 | 2.150× | 11.820 | 20.430 |
| `log -n 50 --oneline` | exact | 5 | 4.272 | 4.259 | 0.997× | 20.670 | 18.350 |
| `log -n 50 --oneline -- package.json` | exact | 5 | 7.691 | 13.831 | 1.798× | 60.380 | 37.590 |
| `log --follow -n 20 --oneline -- package.json` | exact | 5 | 9.319 | 11.324 | 1.215× | 78.200 | 33.650 |
| `show --stat HEAD` | exact | 5 | 11.235 | 13.518 | 1.203× | 22.850 | 29.360 |
| `show --cc M` | exact | 5 | 3.441 | 4.051 | 1.177× | 29.070 | 20.340 |
| `blame package.json` | output differs | 5 | 307.923 | 419.832 | 1.363× | 534.040 | 169.840 |
| `grep -F TODO` | exact | 5 | 142.449 | 51.776 | 0.363× | 41.490 | 40.940 |
| `grep -E 'TODO\|FIXME'` | exact | 5 | 160.418 | 70.024 | 0.437× | 41.060 | 39.980 |
| `branch -a` | exact | 5 | 20.232 | 11.437 | 0.565× | 12.160 | 18.610 |
| `tag --sort=-v:refname` | exact | 5 | 3.092 | 13.617 | 4.404× | 4.610 | 18.770 |
| `for-each-ref` | exact | 5 | 23.192 | 12.691 | 0.547× | 122.490 | 21.760 |
| `rev-list --count HEAD` | exact | 5 | 91.660 | 46.236 | 0.504× | 37.290 | 33.780 |
| `rev-list --first-parent HEAD~50..HEAD` | exact | 5 | 3.288 | 4.813 | 1.464× | 12.300 | 17.570 |
| `merge-base M^1 M^2` | exact | 5 | 2.369 | 4.040 | 1.705× | 7.500 | 17.590 |
| `merge-tree --write-tree M^1 M^2` | exact | 5 | 3.282 | 5.832 | 1.777× | 9.870 | 20.240 |
| `status --porcelain=v1` (dirty) | exact | 5 | 47.846 | 66.070 | 1.381× | 12.030 | 27.120 |
| `diff --stat` (dirty) | exact | 5 | 13.296 | 19.640 | 1.477× | 12.060 | 21.700 |
| `diff --cached --stat` (staged) | exact | 5 | 6.356 | 11.077 | 1.743× | 13.540 | 21.020 |
| `add -A` | state | 5 | 53.357 | 75.342 | 1.412× | 11.680 | 30.360 |
| `commit -qm ledger` | state | 5 | 17.913 | 13.260 | 0.740× | 19.570 | 28.580 |
| `checkout -q --detach HEAD~1` | state | 5 | 50.070 | 335.356 | 6.698× | 77.010 | 72.430 |
| `fetch -q ../sender refs/heads/ledger:refs/heads/ledger` | state | 5 | 156.784 | 31.413 | 0.200× | 138.880 | 17.340 |
| `push -q ../remote.git refs/heads/ledger:refs/heads/ledger` | state | 5 | 146.590 | 28.344 | 0.193× | 138.970 | 18.840 |
| `count-objects -v` | exact | 5 | 3.065 | 4.185 | 1.365× | 4.050 | 11.430 |
| `cat-file --batch-check` | exact | 5 | 46.945 | 90.000 | 1.917× | 83.900 | 13.930 |
| `fast-export HEAD~100..HEAD` | output differs | 3 | 2,350.647 | 1,549.372 | 0.659× | 325.050 | 42.780 |
| `bundle create range.bundle HEAD~100..HEAD` | state | 5 | 469.876 | 314.356 | 0.669× | 248.510 | 213.330 |
| `cherry HEAD~100 HEAD` | exact | 5 | 32.008 | 11.458 | 0.358× | 102.620 | 16.110 |
| `commit-graph write --reachable --changed-paths` | state differs | 1 | 34,993.720 | 14,079.285 | 0.402× | 1,698.310 | 384.000 |
| `fsck --strict --no-dangling` | exact | 1 | 127,869.935 | 22,176.823 | 0.173× | 2,337.000 | 682.110 |

#### git/git

Merge `M` is `79d7d7515703b66dab75600cf8e65bcd26b32a8b`.

| Command | Parity | Pairs | Git ms | rgit ms | rgit/Git | Git MiB | rgit MiB |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: |
| `status --porcelain=v1` (clean) | exact | 5 | 6.405 | 9.408 | 1.469× | 7.840 | 20.770 |
| `status -uno` | exact | 5 | 3.546 | 4.926 | 1.389× | 7.560 | 20.800 |
| `diff --stat` (clean) | exact | 5 | 3.326 | 5.367 | 1.614× | 5.720 | 17.740 |
| `ls-files` | exact | 5 | 2.582 | 4.249 | 1.646× | 5.210 | 15.430 |
| `log -n 50 --oneline` | exact | 5 | 2.234 | 3.040 | 1.361× | 16.500 | 18.520 |
| `log -n 50 --oneline -- Makefile` | exact | 5 | 7.543 | 16.500 | 2.187× | 32.330 | 38.690 |
| `log --follow -n 20 --oneline -- Makefile` | exact | 5 | 25.559 | 60.855 | 2.381× | 50.800 | 78.630 |
| `show --stat HEAD` | exact | 5 | 2.072 | 3.021 | 1.458× | 10.180 | 21.800 |
| `show --cc M` | exact | 5 | 4.216 | 5.347 | 1.268× | 14.600 | 20.490 |
| `blame Makefile` | exact | 5 | 497.323 | 477.284 | 0.960× | 262.450 | 102.730 |
| `grep -F TODO` | exact | 5 | 23.722 | 13.255 | 0.559× | 12.470 | 18.730 |
| `grep -E 'TODO\|FIXME'` | exact | 5 | 23.243 | 11.428 | 0.492× | 12.850 | 19.470 |
| `branch -a` | exact | 5 | 1.519 | 2.301 | 1.515× | 4.600 | 14.820 |
| `tag --sort=-v:refname` | exact | 5 | 2.533 | 16.857 | 6.655× | 4.700 | 18.650 |
| `for-each-ref` | exact | 5 | 2.510 | 3.943 | 1.571× | 15.660 | 17.150 |
| `rev-list --count HEAD` | exact | 5 | 38.498 | 16.119 | 0.419× | 19.690 | 25.510 |
| `rev-list --first-parent HEAD~50..HEAD` | exact | 5 | 2.580 | 3.698 | 1.433× | 10.610 | 17.230 |
| `merge-base M^1 M^2` | exact | 5 | 2.601 | 5.169 | 1.987× | 10.620 | 19.520 |
| `merge-tree --write-tree M^1 M^2` | exact | 5 | 4.935 | 18.240 | 3.696× | 15.480 | 23.130 |
| `status --porcelain=v1` (dirty) | exact | 5 | 6.442 | 10.173 | 1.579× | 7.790 | 21.390 |
| `diff --stat` (dirty) | exact | 5 | 5.764 | 7.311 | 1.268× | 7.400 | 20.500 |
| `diff --cached --stat` (staged) | exact | 5 | 4.177 | 6.257 | 1.498× | 9.140 | 20.300 |
| `add -A` | state | 5 | 9.403 | 15.246 | 1.621× | 6.440 | 21.900 |
| `commit -qm ledger` | state | 5 | 10.210 | 9.711 | 0.951× | 17.180 | 22.120 |
| `checkout -q --detach HEAD~1` | state | 5 | 11.100 | 24.221 | 2.182× | 18.710 | 29.040 |

#### GitoxideLabs/gitoxide

Merge `M` is `9487bd04c07e04100a7b0ba9641dc00c1be9a990`.

| Command | Parity | Pairs | Git ms | rgit ms | rgit/Git | Git MiB | rgit MiB |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: |
| `status --porcelain=v1` (clean) | exact | 5 | 6.086 | 9.848 | 1.618× | 7.820 | 20.310 |
| `status -uno` | exact | 5 | 4.823 | 8.379 | 1.737× | 7.630 | 20.170 |
| `diff --stat` (clean) | exact | 5 | 2.700 | 4.590 | 1.700× | 5.740 | 17.040 |
| `ls-files` | exact | 5 | 1.904 | 3.166 | 1.663× | 5.230 | 15.360 |
| `log -n 50 --oneline` | exact | 5 | 2.299 | 2.550 | 1.109× | 10.450 | 18.590 |
| `log -n 50 --oneline -- Cargo.toml` | exact | 5 | 4.885 | 7.661 | 1.568× | 19.610 | 26.000 |
| `log --follow -n 20 --oneline -- Cargo.toml` | exact | 5 | 6.130 | 5.739 | 0.936× | 18.160 | 24.820 |
| `show --stat HEAD` | exact | 5 | 2.952 | 3.052 | 1.034× | 14.180 | 20.950 |
| `show --cc M` | exact | 5 | 2.682 | 2.601 | 0.970× | 14.110 | 20.210 |
| `blame Cargo.toml` | exact | 5 | 53.071 | 46.888 | 0.883× | 80.130 | 42.350 |
| `grep -F TODO` | exact | 5 | 38.052 | 24.887 | 0.654× | 43.690 | 50.440 |
| `grep -E 'TODO\|FIXME'` | exact | 5 | 44.072 | 33.073 | 0.750× | 41.610 | 50.950 |
| `branch -a` | exact | 5 | 1.893 | 3.024 | 1.597× | 4.810 | 14.940 |
| `tag --sort=-v:refname` | exact | 5 | 4.400 | 17.907 | 4.070× | 5.450 | 19.430 |
| `for-each-ref` | exact | 5 | 7.701 | 8.126 | 1.055× | 19.020 | 17.850 |
| `rev-list --count HEAD` | exact | 5 | 4.785 | 7.198 | 1.504× | 8.580 | 20.760 |
| `rev-list --first-parent HEAD~50..HEAD` | exact | 5 | 1.746 | 2.824 | 1.617× | 7.200 | 17.370 |
| `merge-base M^1 M^2` | exact | 5 | 1.683 | 3.653 | 2.171× | 6.670 | 17.310 |
| `merge-tree --write-tree M^1 M^2` | exact | 5 | 3.011 | 7.355 | 2.443× | 8.240 | 20.110 |
| `status --porcelain=v1` (dirty) | exact | 5 | 11.408 | 14.474 | 1.269× | 7.900 | 21.040 |
| `diff --stat` (dirty) | exact | 5 | 2.864 | 4.674 | 1.632× | 6.470 | 19.300 |
| `diff --cached --stat` (staged) | exact | 5 | 2.619 | 3.114 | 1.189× | 7.940 | 19.160 |
| `add -A` | state | 5 | 10.775 | 18.039 | 1.674× | 6.210 | 21.750 |
| `commit -qm ledger` | state | 5 | 8.240 | 8.086 | 0.981× | 12.370 | 22.140 |
| `checkout -q --detach HEAD~1` | state | 5 | 8.546 | 31.334 | 3.667× | 13.510 | 28.390 |

### Upstream scorecard

Each ID resolves to the command, input generator and fixture in the runner.
The [snapshot](benchmarks/b3b12cb0-linux-x86_64.json) retains per-pair
measurements. Both generated profiles include DAG and sparse ladders.
The medium profile uses 5,000 worktree files and 5,000 refs. The wave18
profile uses 40,000 files, 20,000 refs and deletes one ref from 100,000 packed refs.
The Linux run includes its worktree. Optional probes depend on the clone's
available tags, merge history and indexes.

#### Linux matrix (72 cases)

| Case | Parity | Pairs | Git ms | rgit ms | rgit/Git | Git MiB | rgit MiB |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: |
| `mega_p9300_fast_export_100` | output differs | 1 | 86,985.281 | 28,794.036 | 0.331× | 1,709.320 | 124.130 |
| `mega_p0001_rev_list_objects_500` | exact | 5 | 392.822 | 494.180 | 1.258× | 750.640 | 127.820 |
| `mega_p5600_bundle_create_100` | state | 3 | 4,125.123 | 2,223.382 | 0.539× | 1,443.740 | 737.380 |
| `mega_p0003_cat_file_batch_check_10k` | exact | 5 | 46.204 | 48.744 | 1.055× | 299.020 | 12.770 |
| `mega_p4200_cherry` | exact | 5 | 715.032 | 132.472 | 0.185× | 859.200 | 115.840 |
| `mega_p0001_alternates_walk` | exact | 5 | 83.521 | 98.292 | 1.177× | 98.470 | 117.500 |
| `mega_p4200_pickaxe_literal` | exact | 3 | 5,999.507 | 2,801.186 | 0.467× | 1,269.120 | 669.100 |
| `mega_p5601_clone_tree` | rgit_error | 1 | 40,777.565 | 6,584.420 | — | 3,566.100 | 156.340 |
| `mega_p5601_clone_blob_depth` | state | 5 | 194.003 | 114.558 | 0.590× | 443.760 | 38.260 |
| `mega_p0006_checkout_distant` | state | 3 | 4,616.030 | 13,251.572 | 2.871× | 1,444.780 | 296.380 |
| `mega_p1400_for_each_ref_merged` | exact | 5 | 164.157 | 164.956 | 1.005× | 302.710 | 109.880 |
| `mega_p1400_for_each_ref_no_merged` | exact | 5 | 132.088 | 127.217 | 0.963× | 301.160 | 109.740 |
| `mega_p6030_cold_bisect` | exact | 5 | 159.464 | 101.945 | 0.639× | 101.940 | 123.420 |
| `mega_p4205_combined_range` | exact | 5 | 186.530 | 375.096 | 2.011× | 594.540 | 120.230 |
| `mega_p7820_mac_ere_aws` | exact | 3 | 943.581 | 892.413 | 0.946× | 1,019.350 | 335.140 |
| `mega_p3400_mega_renames` | state | 5 | 274.749 | 179.260 | 0.652× | 473.280 | 88.620 |
| `mega_p0001_rev_list_count_head` | exact | 5 | 838.787 | 315.447 | 0.376× | 265.280 | 124.310 |
| `mega_p0001_rev_list_first_parent_50` | exact | 5 | 3.198 | 4.069 | 1.272× | 19.310 | 14.860 |
| `mega_p0001_rev_list_count_range` | exact | 5 | 37.985 | 40.564 | 1.068× | 102.300 | 77.070 |
| `mega_p1500_log_date_order_20` | exact | 5 | 24.663 | 5.503 | 0.223× | 105.500 | 16.490 |
| `mega_p1500_rev_list_topo_100` | exact | 5 | 28.903 | 42.431 | 1.468× | 96.590 | 79.310 |
| `mega_p1501_rev_parse_verify` | exact | 5 | 1.336 | 2.515 | 1.882× | 4.220 | 13.310 |
| `mega_p6100_describe_tags` | exact | 5 | 50.109 | 80.224 | 1.601× | 325.220 | 112.420 |
| `mega_p6030_rev_list_bisect` | exact | 5 | 178.354 | 161.346 | 0.905× | 102.090 | 123.680 |
| `mega_p0001_rev_list_objects_100` | exact | 5 | 334.834 | 312.658 | 0.934× | 606.810 | 83.390 |
| `mega_p0002_ls_tree_gpu` | exact | 5 | 53.035 | 44.338 | 0.836× | 332.210 | 21.070 |
| `mega_p1500_topo_tools` | exact | 5 | 139.409 | 106.827 | 0.766× | 549.400 | 122.910 |
| `mega_p6100_linux_describe` | exact | 5 | 112.089 | 100.892 | 0.900× | 178.790 | 81.350 |
| `mega_p6010_merge_base` | exact | 5 | 6.149 | 7.956 | 1.294× | 74.860 | 23.660 |
| `mega_p6010_merge_base_all` | exact | 5 | 6.890 | 6.918 | 1.004× | 74.930 | 23.810 |
| `mega_p6010_merge_tree_write_tree` | exact | 5 | 9.997 | 11.996 | 1.200× | 83.740 | 23.820 |
| `mega_p6011_rev_list_left_right_count` | exact | 5 | 37.142 | 47.177 | 1.270× | 102.530 | 78.950 |
| `mega_p6011_merge_base_independent` | exact | 5 | 11.566 | 10.536 | 0.911× | 82.390 | 26.450 |
| `mega_p6011_all_tags` | exact | 5 | 122.949 | 81.330 | 0.661× | 282.680 | 113.090 |
| `mega_p4205_log_pretty_1000` | exact | 5 | 29.434 | 26.226 | 0.891× | 251.580 | 33.780 |
| `mega_p4209_pickaxe_path` | exact | 5 | 10.717 | 17.171 | 1.602× | 173.620 | 60.450 |
| `mega_p4211_line_log` | exact | 5 | 858.150 | 130.027 | 0.152× | 785.680 | 160.730 |
| `mega_p4220_log_grep_ere` | exact | 5 | 13.510 | 13.739 | 1.017× | 133.750 | 22.850 |
| `mega_p4221_log_grep_fixed` | exact | 5 | 8.742 | 7.253 | 0.830× | 95.010 | 19.890 |
| `mega_p8020_log_path_50` | exact | 5 | 23.154 | 39.648 | 1.712× | 246.380 | 108.880 |
| `mega_p8020_blame_hot_path` | exact | 5 | 339.561 | 186.580 | 0.549× | 836.800 | 172.450 |
| `mega_p7821_grep_fixed_head` | exact | 5 | 2.458 | 3.017 | 1.227× | 15.330 | 15.120 |
| `mega_p7820_grep_ere_head` | exact | 5 | 2.351 | 2.576 | 1.096× | 15.050 | 15.450 |
| `mega_p7822_grep_perl_head` | exact | 5 | 2.372 | 3.626 | 1.529× | 15.430 | 15.560 |
| `mega_p4216_follow_linux` | exact | 3 | 7,015.700 | 1,452.884 | 0.207× | 2,749.510 | 166.640 |
| `mega_p4205_linux_numstat` | exact | 5 | 77.517 | 82.755 | 1.068× | 292.170 | 59.570 |
| `mega_p4205_ignore_missing` | exact | 5 | 2.356 | 4.096 | 1.739× | 25.800 | 17.560 |
| `mega_p4205_combined` | exact | 5 | 49.288 | 65.896 | 1.337× | 387.450 | 47.130 |
| `mega_p8020_zig_last` | exact | 5 | 84.920 | 108.852 | 1.282× | 574.170 | 149.180 |
| `mega_p7820_mac_ere` | exact | 5 | 3.005 | 3.559 | 1.184× | 15.230 | 15.540 |
| `mega_p4211_line_full` | exact | 5 | 178.711 | 94.201 | 0.527× | 275.070 | 145.210 |
| `mega_p0009_diff_pathspec` | exact | 5 | 7.406 | 3.565 | 0.481× | 30.280 | 15.460 |
| `mega_p4000_diff_histogram` | exact | 3 | 2,951.284 | 1,875.099 | 0.635× | 759.200 | 275.290 |
| `mega_p4002_diff_color_moved` | output differs | 1 | 191,609.217 | 12,407.274 | 0.065× | 1,016.700 | 401.620 |
| `mega_p0003_cat_file_batch_check_5k` | exact | 5 | 36.294 | 29.010 | 0.799× | 277.710 | 13.570 |
| `mega_p1006_cat_file_batch_all_unordered` | exact | 3 | 13,492.437 | 14,713.656 | 1.091× | 7,253.420 | 714.370 |
| `mega_p1006_cat_sorted` | exact | 3 | 1,589.624 | 775.232 | 0.488× | 922.770 | 12.760 |
| `mega_p1450_repo_structure` | exact | 1 | 210,453.372 | 37,268.907 | 0.177× | 14,075.950 | 1,648.170 |
| `mega_p5313_pack_objects_range_50` | output differs | 3 | 3,722.106 | 3,483.046 | 0.936× | 1,007.890 | 502.480 |
| `mega_p5315_pack_objects_blob_none` | output differs | 5 | 625.369 | 662.294 | 1.059× | 692.190 | 342.710 |
| `mega_p1450_verify_pack_stat` | exact | 1 | 311,673.054 | 258,822.244 | 0.830× | 8,046.510 | 1,181.220 |
| `mega_p6300_for_each_ref_all` | exact | 5 | 33.148 | 18.087 | 0.546× | 174.900 | 13.050 |
| `mega_p6300_for_each_ref_tags_top20` | exact | 5 | 35.067 | 18.609 | 0.531× | 175.480 | 14.820 |
| `mega_p0002_ls_files_stage` | exact | 5 | 49.174 | 166.240 | 3.381× | 29.930 | 34.470 |
| `mega_p0005_status_porcelain` | exact | 3 | 155.381 | 159.207 | 1.025× | 30.480 | 42.770 |
| `mega_p0005_status_uno` | exact | 5 | 62.326 | 60.337 | 0.968× | 30.540 | 27.230 |
| `mega_p3010_ls_files_others` | exact | 5 | 139.586 | 198.870 | 1.425× | 29.950 | 41.910 |
| `mega_p4000_diff_files_raw` | exact | 5 | 54.280 | 64.202 | 1.183× | 30.410 | 25.340 |
| `mega_p4000_diff_index_cached` | exact | 5 | 25.460 | 26.961 | 1.059× | 31.570 | 26.250 |
| `mega_p0007_apply_cached_index` | state | 5 | 72.466 | 65.080 | 0.898× | 30.270 | 39.860 |
| `mega_p0090_write_tree_after_apply` | state | 3 | 77.965 | 95.800 | 1.229× | 42.180 | 38.780 |
| `mega_p5300_count_objects_verbose` | exact | 5 | 4.967 | 8.372 | 1.686× | 4.140 | 10.770 |

#### Synthetic medium (98 cases)

| Case | Parity | Pairs | Git ms | rgit ms | rgit/Git | Git MiB | rgit MiB |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: |
| `syn_p0001_first_parent_n1000` | exact | 5 | 3.095 | 3.669 | 1.185× | 5.490 | 17.820 |
| `syn_p1500_date_order_20_n1000` | exact | 5 | 3.534 | 4.499 | 1.273× | 5.660 | 18.770 |
| `syn_p6100_describe_n1000` | exact | 5 | 1.867 | 3.543 | 1.898× | 5.210 | 17.950 |
| `syn_p8020_log_path_10_n1000` | exact | 5 | 2.697 | 3.627 | 1.345× | 5.750 | 19.390 |
| `syn_p8020_last_modified_n1000` | exact | 5 | 3.775 | 5.398 | 1.430× | 5.780 | 17.690 |
| `syn_p8020_go_two_n1000` | exact | 5 | 2.923 | 5.122 | 1.752× | 5.540 | 18.810 |
| `syn_p8020_zig_last_n1000` | exact | 5 | 5.724 | 8.333 | 1.456× | 6.090 | 18.880 |
| `syn_p6010_merge_base_n1000` | exact | 5 | 3.686 | 6.222 | 1.688× | 5.110 | 17.390 |
| `syn_p0001_first_parent_n2000` | exact | 5 | 2.073 | 4.195 | 2.024× | 5.570 | 17.640 |
| `syn_p1500_date_order_20_n2000` | exact | 5 | 3.060 | 5.365 | 1.753× | 5.920 | 19.110 |
| `syn_p6100_describe_n2000` | exact | 5 | 3.089 | 7.003 | 2.267× | 5.480 | 18.670 |
| `syn_p8020_log_path_10_n2000` | exact | 5 | 3.853 | 6.494 | 1.685× | 6.110 | 19.540 |
| `syn_p8020_last_modified_n2000` | exact | 5 | 3.016 | 4.997 | 1.657× | 6.000 | 17.580 |
| `syn_p8020_go_two_n2000` | exact | 5 | 2.948 | 6.992 | 2.372× | 5.860 | 19.430 |
| `syn_p8020_zig_last_n2000` | exact | 5 | 6.600 | 14.420 | 2.185× | 7.120 | 20.050 |
| `syn_p6010_merge_base_n2000` | exact | 5 | 3.359 | 5.813 | 1.731× | 5.230 | 17.630 |
| `syn_p0001_first_parent_n4000` | exact | 5 | 2.689 | 5.384 | 2.002× | 5.870 | 19.040 |
| `syn_p1500_date_order_20_n4000` | exact | 5 | 3.973 | 7.910 | 1.991× | 6.230 | 20.340 |
| `syn_p6100_describe_n4000` | exact | 5 | 3.157 | 7.179 | 2.274× | 5.720 | 19.980 |
| `syn_p8020_log_path_10_n4000` | exact | 5 | 3.639 | 9.266 | 2.546× | 6.380 | 20.990 |
| `syn_p8020_last_modified_n4000` | exact | 5 | 2.663 | 3.943 | 1.481× | 6.240 | 18.630 |
| `syn_p8020_go_two_n4000` | exact | 5 | 2.447 | 8.287 | 3.387× | 6.280 | 20.490 |
| `syn_p8020_zig_last_n4000` | exact | 5 | 13.464 | 22.509 | 1.672× | 8.810 | 22.340 |
| `syn_p6010_merge_base_n4000` | exact | 5 | 3.079 | 5.245 | 1.703× | 5.430 | 18.940 |
| `syn_p0002_ls_files_stage` | exact | 5 | 4.227 | 5.085 | 1.203× | 5.130 | 15.140 |
| `syn_p0005_status` | exact | 5 | 11.751 | 16.724 | 1.423× | 6.730 | 21.140 |
| `syn_p0005_status_uno` | exact | 5 | 6.698 | 7.826 | 1.168× | 6.580 | 20.730 |
| `syn_p0004_status_ignorecase` | exact | 5 | 9.587 | 14.479 | 1.510× | 6.760 | 21.300 |
| `syn_p0100_check_ignore_glob` | exact | 5 | 190.815 | 31.970 | 0.168× | 5.270 | 15.180 |
| `syn_p3010_ls_files_others` | exact | 5 | 8.134 | 10.954 | 1.347× | 5.290 | 16.110 |
| `syn_p7300_clean_dry_run` | exact | 5 | 8.466 | 10.639 | 1.257× | 5.220 | 15.750 |
| `syn_p7810_grep_worktree` | exact | 5 | 23.655 | 11.906 | 0.503× | 5.820 | 16.170 |
| `syn_p7821_grep_fixed` | exact | 5 | 21.748 | 11.771 | 0.541× | 5.940 | 15.710 |
| `syn_p7820_grep_ere` | exact | 5 | 41.584 | 10.336 | 0.249× | 5.600 | 16.240 |
| `syn_p7822_grep_perl` | exact | 5 | 37.494 | 9.969 | 0.266× | 5.900 | 16.210 |
| `syn_p7820_mac_ere` | exact | 5 | 22.702 | 8.803 | 0.388× | 5.550 | 15.690 |
| `syn_p4001_diff_no_index` | exact | 5 | 9.422 | 6.055 | 0.643× | 4.770 | 16.550 |
| `syn_p0007_add_narrow` | state | 5 | 4.961 | 5.620 | 1.133× | 5.860 | 19.840 |
| `syn_p0007_apply_index` | state | 5 | 3.992 | 5.936 | 1.487× | 5.950 | 21.010 |
| `syn_p0090_write_tree` | state | 5 | 3.071 | 5.489 | 1.787× | 5.520 | 19.120 |
| `syn_p0006_checkout_switch` | state | 5 | 99.445 | 81.095 | 0.815× | 7.410 | 38.750 |
| `syn_p7102_reset_hard` | state | 5 | 96.933 | 148.818 | 1.535× | 7.340 | 31.790 |
| `syn_p3400_rebase_linear` | state | 5 | 201.897 | 91.784 | 0.455× | 8.590 | 33.680 |
| `syn_p0008_odb_fsync_add` | state | 5 | 16.425 | 16.756 | 1.020× | 6.000 | 20.430 |
| `syn_p1400_reflog_raw` | exact | 5 | 1.972 | 2.583 | 1.310× | 5.230 | 16.280 |
| `syn_p7300_clean_ignored_target` | exact | 5 | 5.936 | 7.656 | 1.290× | 5.300 | 15.540 |
| `syn_p0002_ls_files` | exact | 5 | 1.797 | 2.890 | 1.608× | 5.130 | 14.840 |
| `syn_p0090_write_tree_cold` | state | 5 | 4.300 | 6.890 | 1.602× | 5.520 | 21.400 |
| `syn_p0005_status_ignored_dirs` | exact | 5 | 19.820 | 14.226 | 0.718× | 7.450 | 20.810 |
| `syn_p0006_vscode_attributes_checkout` | state | 5 | 91.067 | 60.172 | 0.661× | 6.580 | 32.520 |
| `syn_p7810_grep_bre_alternation` | exact | 5 | 21.880 | 6.617 | 0.302× | 5.620 | 16.530 |
| `syn_p4200_log_bre_alternation` | exact | 5 | 1.709 | 3.097 | 1.812× | 5.530 | 18.590 |
| `syn_p5413_push_one_file` | state | 5 | 14.177 | 10.405 | 0.734× | 6.020 | 20.660 |
| `syn_p0002_status_flat_10k` | exact | 5 | 28.153 | 17.763 | 0.631× | 6.900 | 19.830 |
| `syn_p3400_mega_renames` | state | 5 | 21.275 | 25.182 | 1.184× | 7.180 | 26.670 |
| `syn_p2000_set_sparse_index` | state | 5 | 67.177 | 82.785 | 1.232× | 7.960 | 29.690 |
| `syn_p2000_set_non_cone` | state | 5 | 60.579 | 79.602 | 1.314× | 5.600 | 31.410 |
| `syn_p2000_sparse_status_n2000` | exact | 5 | 1.968 | 2.291 | 1.164× | 5.190 | 18.800 |
| `syn_p2000_sparse_diff_n2000` | exact | 5 | 1.406 | 1.921 | 1.366× | 4.860 | 15.460 |
| `syn_p2000_sparse_status_n4000` | exact | 5 | 2.612 | 2.364 | 0.905× | 5.300 | 18.800 |
| `syn_p2000_sparse_diff_n4000` | exact | 5 | 1.329 | 2.019 | 1.519× | 4.800 | 15.520 |
| `syn_p2000_sparse_status_n8000` | exact | 5 | 3.830 | 3.244 | 0.847× | 5.540 | 18.860 |
| `syn_p2000_sparse_diff_n8000` | exact | 5 | 1.713 | 2.483 | 1.450× | 4.840 | 15.460 |
| `syn_p9210_scalar_reconfigure` | state differs | 5 | 2.812 | 2.195 | 0.781× | 2.710 | 12.750 |
| `syn_p6300_count_files` | exact | 5 | 1.318 | 1.823 | 1.383× | 4.690 | 16.760 |
| `syn_p1400_contention_files` | state | 5 | 98.820 | 112.566 | 1.139× | 12.500 | 18.270 |
| `syn_p6300_count_reftable` | exact | 5 | 1.690 | 1.951 | 1.154× | 4.520 | 17.280 |
| `syn_p1400_contention_reftable` | state | 5 | 214.056 | 195.129 | 0.912× | 12.380 | 21.410 |
| `syn_p0001_reftable_rev_list_all_count` | exact | 5 | 2.668 | 5.589 | 2.095× | 5.800 | 18.440 |
| `syn_p1400_reftable_batch` | state | 5 | 4.594 | 7.241 | 1.576× | 6.210 | 21.740 |
| `syn_p1400_reftable_delete` | state | 5 | 2.213 | 3.132 | 1.415× | 4.550 | 16.850 |
| `syn_p6300_for_each_ref_all` | exact | 5 | 3.279 | 3.081 | 0.940× | 4.680 | 17.510 |
| `syn_p6300_for_each_ref_prefix` | exact | 5 | 2.217 | 2.414 | 1.089× | 4.570 | 17.240 |
| `syn_p1501_rev_parse_ref` | exact | 5 | 1.386 | 2.719 | 1.962× | 4.210 | 16.070 |
| `syn_p1400_update_ref_stdin_files` | state | 5 | 9.230 | 10.872 | 1.178× | 5.530 | 17.550 |
| `syn_p5413_connectivity_push` | state | 5 | 22.549 | 11.084 | 0.492× | 7.190 | 22.020 |
| `syn_p5552_push_hidden_refs` | state | 5 | 18.973 | 9.626 | 0.507× | 6.890 | 21.890 |
| `syn_p5516_push_delete_refspecs` | state | 5 | 145.566 | 12.563 | 0.086× | 6.760 | 21.580 |
| `syn_p5550_fetch_tags` | state | 5 | 18.738 | 6.201 | 0.331× | 8.450 | 19.630 |
| `syn_p1401_reftable_tombstone_scan` | exact | 5 | 2.223 | 3.101 | 1.395× | 4.580 | 16.960 |
| `syn_p1400_update_ref_stdin_reftable` | state | 5 | 3.395 | 4.040 | 1.190× | 5.380 | 18.790 |
| `syn_p1400_packed_delete` | state | 5 | 5.870 | 4.112 | 0.701× | 4.420 | 14.770 |
| `syn_p5310_bitmap_count_objects` | exact | 5 | 2.170 | 4.081 | 1.881× | 5.620 | 17.630 |
| `syn_p5313_pack_objects_bitmap` | exact | 5 | 3.796 | 8.443 | 2.224× | 6.050 | 21.450 |
| `syn_p5315_pack_objects_filter_blob_none` | exact | 5 | 3.737 | 6.803 | 1.820× | 6.170 | 20.920 |
| `syn_p5314_repack_adf` | state | 5 | 35.782 | 46.162 | 1.290× | 8.470 | 36.840 |
| `syn_p5302_index_pack_stdin` | state | 5 | 12.506 | 11.787 | 0.943× | 4.710 | 16.100 |
| `syn_p5601_clone_reference` | state | 5 | 5.246 | 17.692 | 3.372× | 5.620 | 21.140 |
| `syn_p9300_fast_export` | output differs | 5 | 8.438 | 15.113 | 1.791× | 6.820 | 18.090 |
| `syn_p9300_fast_import` | state | 5 | 83.158 | 177.758 | 2.138× | 6.370 | 18.340 |
| `syn_p1006_cat_sorted` | exact | 5 | 2.564 | 2.918 | 1.138× | 4.470 | 14.670 |
| `syn_p1450_repo_structure` | exact | 5 | 6.864 | 7.893 | 1.150× | 7.090 | 16.800 |
| `syn_p5300_count_objects_verbose` | exact | 5 | 1.248 | 2.003 | 1.605× | 4.410 | 13.040 |
| `syn_p5303_many_packs_cat_file` | exact | 5 | 2.048 | 3.330 | 1.626× | 5.030 | 16.930 |
| `syn_p5326_midx_bitmap_count` | exact | 5 | 1.681 | 1.804 | 1.073× | 5.400 | 15.320 |
| `syn_p5326_midx_write_bitmap` | state | 5 | 1.549 | 6.182 | 3.991× | 4.360 | 20.610 |
| `syn_p5332_multi_pack_reuse` | output differs | 5 | 3.153 | 5.046 | 1.600× | 5.890 | 20.770 |
| `syn_p1006_alternate_batch` | exact | 5 | 2.044 | 3.100 | 1.517× | 4.690 | 16.490 |

#### Synthetic wave18 (98 cases)

| Case | Parity | Pairs | Git ms | rgit ms | rgit/Git | Git MiB | rgit MiB |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: |
| `syn_p0001_first_parent_n4000` | exact | 5 | 2.087 | 4.148 | 1.988× | 5.890 | 19.080 |
| `syn_p1500_date_order_20_n4000` | exact | 5 | 1.526 | 5.417 | 3.550× | 6.320 | 20.340 |
| `syn_p6100_describe_n4000` | exact | 5 | 1.465 | 4.390 | 2.997× | 5.870 | 19.990 |
| `syn_p8020_log_path_10_n4000` | exact | 5 | 2.689 | 5.320 | 1.978× | 6.520 | 21.040 |
| `syn_p8020_last_modified_n4000` | exact | 5 | 1.388 | 2.943 | 2.120× | 6.260 | 18.740 |
| `syn_p8020_go_two_n4000` | exact | 5 | 2.165 | 6.687 | 3.089× | 6.460 | 20.340 |
| `syn_p8020_zig_last_n4000` | exact | 5 | 7.053 | 12.829 | 1.819× | 8.890 | 22.260 |
| `syn_p6010_merge_base_n4000` | exact | 5 | 1.678 | 3.516 | 2.095× | 5.680 | 18.770 |
| `syn_p0001_first_parent_n8000` | exact | 5 | 2.213 | 4.730 | 2.137× | 6.330 | 21.120 |
| `syn_p1500_date_order_20_n8000` | exact | 5 | 1.943 | 7.358 | 3.787× | 6.970 | 23.250 |
| `syn_p6100_describe_n8000` | exact | 5 | 1.973 | 6.141 | 3.113× | 6.700 | 22.570 |
| `syn_p8020_log_path_10_n8000` | exact | 5 | 2.638 | 7.376 | 2.796× | 7.330 | 24.020 |
| `syn_p8020_last_modified_n8000` | exact | 5 | 2.062 | 4.754 | 2.306× | 7.090 | 20.440 |
| `syn_p8020_go_two_n8000` | exact | 5 | 2.324 | 8.974 | 3.861× | 7.020 | 22.230 |
| `syn_p8020_zig_last_n8000` | exact | 5 | 11.254 | 24.797 | 2.203× | 12.530 | 27.700 |
| `syn_p6010_merge_base_n8000` | exact | 5 | 1.722 | 5.714 | 3.318× | 6.160 | 20.570 |
| `syn_p0001_first_parent_n16000` | exact | 5 | 1.938 | 4.649 | 2.399× | 7.030 | 21.880 |
| `syn_p1500_date_order_20_n16000` | exact | 5 | 1.948 | 4.591 | 2.357× | 8.230 | 22.830 |
| `syn_p6100_describe_n16000` | exact | 5 | 2.086 | 4.413 | 2.116× | 7.790 | 22.800 |
| `syn_p8020_log_path_10_n16000` | exact | 5 | 2.171 | 4.131 | 1.903× | 8.720 | 24.080 |
| `syn_p8020_last_modified_n16000` | exact | 5 | 1.421 | 4.428 | 3.116× | 8.610 | 22.190 |
| `syn_p8020_go_two_n16000` | exact | 5 | 2.509 | 7.409 | 2.953× | 8.150 | 23.450 |
| `syn_p8020_zig_last_n16000` | exact | 5 | 19.664 | 56.518 | 2.874× | 19.710 | 35.240 |
| `syn_p6010_merge_base_n16000` | exact | 5 | 1.507 | 3.900 | 2.588× | 6.630 | 21.810 |
| `syn_p0002_ls_files_stage` | exact | 5 | 8.814 | 12.542 | 1.423× | 13.120 | 23.950 |
| `syn_p0005_status` | exact | 5 | 134.705 | 69.281 | 0.514× | 13.360 | 30.490 |
| `syn_p0005_status_uno` | exact | 5 | 111.374 | 57.592 | 0.517× | 13.500 | 27.480 |
| `syn_p0004_status_ignorecase` | exact | 5 | 140.490 | 92.134 | 0.656× | 13.580 | 31.840 |
| `syn_p0100_check_ignore_glob` | exact | 3 | 9,659.431 | 210.895 | 0.022× | 13.050 | 21.080 |
| `syn_p3010_ls_files_others` | exact | 5 | 27.974 | 46.946 | 1.678× | 13.120 | 25.400 |
| `syn_p7300_clean_dry_run` | exact | 5 | 28.384 | 41.332 | 1.456× | 13.370 | 20.910 |
| `syn_p7810_grep_worktree` | exact | 5 | 196.950 | 41.086 | 0.209× | 13.940 | 20.790 |
| `syn_p7821_grep_fixed` | exact | 5 | 191.150 | 37.478 | 0.196× | 14.000 | 20.570 |
| `syn_p7820_grep_ere` | exact | 5 | 288.095 | 37.989 | 0.132× | 13.560 | 22.800 |
| `syn_p7822_grep_perl` | exact | 5 | 268.314 | 39.767 | 0.148× | 13.970 | 22.990 |
| `syn_p7820_mac_ere` | exact | 5 | 148.910 | 37.170 | 0.250× | 13.540 | 21.260 |
| `syn_p4001_diff_no_index` | exact | 5 | 9.134 | 5.432 | 0.595× | 4.830 | 16.080 |
| `syn_p0007_add_narrow` | state | 5 | 49.290 | 77.918 | 1.581× | 13.180 | 25.700 |
| `syn_p0007_apply_index` | state | 5 | 12.548 | 13.537 | 1.079× | 13.420 | 30.170 |
| `syn_p0090_write_tree` | state | 5 | 10.800 | 12.391 | 1.147× | 13.120 | 29.330 |
| `syn_p0006_checkout_switch` | state | 5 | 851.483 | 637.625 | 0.749× | 19.930 | 150.690 |
| `syn_p7102_reset_hard` | state | 5 | 879.165 | 915.908 | 1.042× | 19.820 | 107.190 |
| `syn_p3400_rebase_linear` | state | 5 | 1,165.214 | 261.335 | 0.224× | 24.030 | 84.390 |
| `syn_p0008_odb_fsync_add` | state | 5 | 64.882 | 87.226 | 1.344× | 13.200 | 26.380 |
| `syn_p1400_reflog_raw` | exact | 5 | 1.612 | 2.407 | 1.493× | 5.300 | 15.750 |
| `syn_p7300_clean_ignored_target` | exact | 5 | 35.651 | 49.925 | 1.400× | 13.220 | 20.910 |
| `syn_p0002_ls_files` | exact | 5 | 6.068 | 11.521 | 1.899× | 13.110 | 23.820 |
| `syn_p0090_write_tree_cold` | state | 5 | 24.022 | 32.925 | 1.371× | 12.200 | 51.970 |
| `syn_p0005_status_ignored_dirs` | exact | 5 | 166.137 | 86.563 | 0.521× | 17.240 | 30.600 |
| `syn_p0006_vscode_attributes_checkout` | state | 5 | 790.343 | 675.578 | 0.855× | 16.940 | 102.350 |
| `syn_p7810_grep_bre_alternation` | exact | 5 | 190.510 | 38.026 | 0.200× | 13.630 | 21.930 |
| `syn_p4200_log_bre_alternation` | exact | 5 | 2.144 | 3.999 | 1.865× | 6.610 | 20.440 |
| `syn_p5413_push_one_file` | state | 5 | 47.088 | 21.573 | 0.458× | 10.730 | 23.410 |
| `syn_p0002_status_flat_10k` | exact | 5 | 31.270 | 20.580 | 0.658× | 6.900 | 19.550 |
| `syn_p3400_mega_renames` | state | 5 | 100.011 | 77.153 | 0.771× | 9.450 | 34.290 |
| `syn_p2000_set_sparse_index` | state | 5 | 342.926 | 461.166 | 1.345× | 19.000 | 69.890 |
| `syn_p2000_set_non_cone` | state | 5 | 335.560 | 391.492 | 1.167× | 10.600 | 76.130 |
| `syn_p2000_sparse_status_n10000` | exact | 5 | 4.467 | 3.902 | 0.874× | 5.820 | 18.910 |
| `syn_p2000_sparse_diff_n10000` | exact | 5 | 2.228 | 2.961 | 1.329× | 4.880 | 15.500 |
| `syn_p2000_sparse_status_n20000` | exact | 5 | 7.717 | 4.433 | 0.574× | 6.350 | 19.880 |
| `syn_p2000_sparse_diff_n20000` | exact | 5 | 1.810 | 2.423 | 1.339× | 4.930 | 15.550 |
| `syn_p2000_sparse_status_n40000` | exact | 5 | 12.840 | 5.148 | 0.401× | 7.380 | 19.820 |
| `syn_p2000_sparse_diff_n40000` | exact | 5 | 3.201 | 2.763 | 0.863× | 5.010 | 15.400 |
| `syn_p9210_scalar_reconfigure` | state differs | 5 | 3.876 | 2.900 | 0.748× | 2.720 | 12.710 |
| `syn_p6300_count_files` | exact | 5 | 1.454 | 2.062 | 1.418× | 4.760 | 16.920 |
| `syn_p1400_contention_files` | state | 5 | 91.707 | 167.138 | 1.823× | 12.550 | 19.380 |
| `syn_p6300_count_reftable` | exact | 5 | 1.969 | 2.967 | 1.507× | 4.740 | 17.350 |
| `syn_p1400_contention_reftable` | state | 5 | 214.778 | 254.617 | 1.185× | 12.480 | 31.050 |
| `syn_p0001_reftable_rev_list_all_count` | exact | 5 | 4.968 | 15.380 | 3.096× | 7.700 | 22.090 |
| `syn_p1400_reftable_batch` | state | 5 | 5.354 | 10.496 | 1.960× | 6.610 | 22.080 |
| `syn_p1400_reftable_delete` | state | 5 | 2.118 | 5.080 | 2.398× | 4.530 | 16.980 |
| `syn_p6300_for_each_ref_all` | exact | 5 | 10.741 | 8.899 | 0.829× | 5.500 | 22.430 |
| `syn_p6300_for_each_ref_prefix` | exact | 5 | 6.297 | 6.340 | 1.007× | 4.770 | 17.700 |
| `syn_p1501_rev_parse_ref` | exact | 5 | 2.292 | 4.385 | 1.913× | 4.680 | 16.110 |
| `syn_p1400_update_ref_stdin_files` | state | 5 | 10.619 | 11.723 | 1.104× | 6.030 | 18.620 |
| `syn_p5413_connectivity_push` | state | 5 | 58.883 | 23.704 | 0.403× | 13.450 | 29.280 |
| `syn_p5552_push_hidden_refs` | state | 5 | 44.188 | 21.713 | 0.491× | 12.410 | 28.730 |
| `syn_p5516_push_delete_refspecs` | state | 5 | 553.111 | 22.739 | 0.041× | 12.740 | 30.430 |
| `syn_p5550_fetch_tags` | state | 5 | 60.737 | 17.840 | 0.294× | 17.430 | 26.820 |
| `syn_p1401_reftable_tombstone_scan` | exact | 5 | 3.172 | 3.187 | 1.005× | 4.780 | 18.020 |
| `syn_p1400_update_ref_stdin_reftable` | state | 5 | 2.283 | 3.241 | 1.420× | 5.500 | 18.710 |
| `syn_p1400_packed_delete` | state | 5 | 14.191 | 5.351 | 0.377× | 9.850 | 15.010 |
| `syn_p5310_bitmap_count_objects` | exact | 5 | 3.122 | 10.475 | 3.355× | 7.150 | 23.420 |
| `syn_p5313_pack_objects_bitmap` | exact | 5 | 13.390 | 33.607 | 2.510× | 10.480 | 47.280 |
| `syn_p5315_pack_objects_filter_blob_none` | exact | 5 | 15.103 | 33.888 | 2.244× | 10.460 | 46.170 |
| `syn_p5314_repack_adf` | state | 5 | 316.248 | 465.365 | 1.472× | 24.490 | 148.840 |
| `syn_p5302_index_pack_stdin` | state | 5 | 75.823 | 58.569 | 0.772× | 7.210 | 21.630 |
| `syn_p5601_clone_reference` | state | 5 | 9.838 | 201.947 | 20.527× | 7.270 | 36.090 |
| `syn_p9300_fast_export` | output differs | 5 | 65.182 | 117.158 | 1.797× | 17.280 | 22.600 |
| `syn_p9300_fast_import` | state | 3 | 819.097 | 1,502.880 | 1.835× | 14.970 | 25.000 |
| `syn_p1006_cat_sorted` | exact | 5 | 4.284 | 3.777 | 0.882× | 6.570 | 14.560 |
| `syn_p1450_repo_structure` | exact | 5 | 41.736 | 53.041 | 1.271× | 20.400 | 21.140 |
| `syn_p5300_count_objects_verbose` | exact | 5 | 1.399 | 1.697 | 1.213× | 5.180 | 13.090 |
| `syn_p5303_many_packs_cat_file` | exact | 5 | 8.966 | 16.781 | 1.872× | 8.600 | 20.600 |
| `syn_p5326_midx_bitmap_count` | exact | 5 | 2.486 | 3.889 | 1.564× | 7.380 | 17.250 |
| `syn_p5326_midx_write_bitmap` | state | 5 | 4.636 | 38.442 | 8.292× | 5.340 | 31.650 |
| `syn_p5332_multi_pack_reuse` | output differs | 5 | 12.944 | 29.616 | 2.288× | 10.000 | 33.490 |
| `syn_p1006_alternate_batch` | exact | 5 | 1.693 | 4.185 | 2.472× | 5.380 | 19.800 |

### Reproduction

Follow the [full setup and commands](benchmarks/README.md#repeating-a-baseline).
With the pinned sources, clones and variables from that setup, the two OSS
groups and three matrix profiles run as follows.

```sh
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

---

## Historical measurements

The following sections retain their original revisions, hosts and methods.
They do not contribute to the snapshot above.

[PWR-403](https://linear.app/pwrdrvr/issue/PWR-403) records the repository
and transport baseline. Reserve a local CPU checkout before building or
running the benchmark. [Local CPU checkout](local-cpu-checkout.md)

```sh
RUSTC_WRAPPER=sccache CARGO_BUILD_JOBS=4 RUST_TEST_THREADS=4 cargo build --release --locked -p rgit-cli
python3 scripts/bench_rgit_vs_git.py --repo . --json .local/benchmarks/rgit-release.json
python3 scripts/bench_rgit_vs_git.py --repo /path/to/large/repository --blame-path README.md
```

Every spawned command has a 120-second timeout. Set `--command-timeout`
and optionally `--total-timeout` in seconds. Pass `--json` to keep the
timeout details in JSON and a sibling Markdown file on failure.

The harness requires Python 3.11 or later on Unix. Use
`--rgit target/debug/rgit --quick` to smoke-test the harness with one
sample per phase. The default takes three samples. `--operations` selects
a subset. Save JSON to retain individual observations, source HEAD,
platform, paths and transport settings.
Pass `--revision <commit>` to fetch only that commit and its history into
the packed fixture even after the benchmark checkout advances.

The harness clones the selected repository’s committed default branch
into a temporary checkout with isolated Git configuration. It measures
clean status and diff, log of 100 commits, revision count, blame of one
text file, repack, GC, local clone and partial clone. The clone measurements
use `--no-checkout`. Each
measured command starts a fresh process. Repack and GC receive separate
copies. Clone writes each destination once. First samples have no
immediate workload-specific primer. Warm read samples follow a primer
run, and warm mutating samples follow earlier independent copies or
clones. Both phases share filesystem caches. The harness uses
`wait4` for peak RSS of each command and the monotonic clock for elapsed
time. It treats nonzero exit status as a failed sample. Timed commands
discard stdout except for the file and byte counts from `worktree reshare`.

The partial clone and bundle residual fetch use a loopback Smart HTTP
fixture backed by C Git. A second loopback server offers the same
bundle over HTTPS with and without byte ranges. The benchmark trusts only
the existing test CA for the HTTPS fixture. For a repo with a small
bundle, the harness adds one generated transport-only commit containing
deterministic, incompressible data to cross the 4 MiB Range threshold.
JSON records the payload size and whether padding occurred. The fixture
records full GETs, Range requests, successful TLS handshakes and
aggregate response-body MB/s. rgit also reports its TLS connector
initializations with `RGIT_TRANSPORT_TELEMETRY=1`. C Git initialization
counts are unavailable.

Use the following settings to introduce per-response latency and a
per-stream throughput cap. These controls simulate a limited stream on
loopback. Use external network shaping when measuring a particular link.

```sh
python3 scripts/bench_rgit_vs_git.py --repo . --operations bundle-single bundle-range \
  --latency-ms 40 --stream-mbps 20 --json .local/benchmarks/rgit-bdp.json
```

## Release smoke baseline

Apple M5 Max, arm64 macOS, fixture HEAD `58a361b`, C Git
`2.56.1-dev-pwrgit.2`. The optimized rgit build ran every operation
with one sample per phase and blamed `README.md`. Times below are
warm observations in seconds. RSS is MiB.

| Operation | rgit seconds / RSS | C Git seconds / RSS |
| --- | ---: | ---: |
| Status | 0.063 / 11.9 | 0.019 / 8.7 |
| Diff | 0.060 / 10.7 | 0.017 / 8.1 |
| Log | 0.011 / 11.4 | 0.006 / 8.0 |
| Revision count | 0.009 / 10.1 | 0.006 / 7.7 |
| Blame | 0.010 / 10.6 | 0.006 / 8.5 |
| Repack | 1.154 / 18.1 | 0.017 / 11.0 |
| GC | 1.491 / 18.5 | 0.051 / 11.1 |
| Local clone | 0.535 / 55.2 | 0.020 / 8.1 |
| Partial clone | 0.111 / 13.4 | 0.076 / 9.1 |
| Bundle clone, single | 5.378 / 82.4 | 5.147 / 21.0 |
| Bundle clone, Range offered | 2.027 / 84.5 | 5.220 / 21.2 |

The 10,165,196-byte bundle used a 40 ms response delay and a 20 Mb/s
per-stream cap. Warm rgit throughput rose from 2.0 MB/s on one HTTPS
connection to 6.0 MB/s across three byte ranges. Both runs counted one
TLS connector initialization. C Git issued one full GET and measured
2.0 MB/s in both cases. The overall command times include validating
and installing the bundle and running Git discovery.

## PWR-455 maintenance and inspection comparison

Apple M5 Max, arm64 macOS 27.2.1, APFS, and C Git
`2.56.1-dev-pwrgit.2`. The before and after release binaries ran on
committed fixture `4dbb678` under an exclusive CPU checkout. Each reported
value is the median of three warm samples. For comparison, the historical
`58a361b` column records the single warm sample from the earlier fixture.
Wall time is in seconds and peak RSS is in MiB.

| Operation | Historical rgit (`58a361b`) | Before, same fixture | After ([PWR-455](https://linear.app/pwrdrvr/issue/PWR-455)) | C Git, same fixture | Speedup, same fixture |
| --- | ---: | ---: | ---: | ---: | ---: |
| Repack | 1.154 / 18.1 | 1.213 / 17.2 | 0.120 / 16.3 | 0.018 / 11.1 | 10.1× |
| GC | 1.491 / 18.5 | 1.598 / 19.2 | 0.175 / 18.9 | 0.050 / 11.2 | 9.1× |
| Local clone | 0.535 / 55.2 | 0.564 / 55.6 | 0.165 / 18.2 | 0.019 / 8.2 | 3.4× |
| Status | 0.063 / 11.9 | 0.071 / 11.6 | 0.039 / 11.7 | 0.020 / 8.7 | 1.8× |
| Diff | 0.060 / 10.7 | 0.061 / 10.6 | 0.031 / 10.7 | 0.018 / 8.2 | 1.9× |

Repack and GC start from separately cloned packed repositories. The local
clone measurement is a complete plain-path clone with `--no-checkout` from
a single packed source. Local-clone peak RSS fell from 55.6 to 18.2 MiB.
Status and diff still read tracked file content. Profiles of the unmodified binary found
repeated directory opens in inspection and delta search and compression in
repack and clone.

Run the comparison from a checkout at `4dbb678` or pass a separate checkout
at that revision to `--repo` to reproduce the fixture.

```sh
python3 scripts/bench_rgit_vs_git.py --repo . --quick
python3 scripts/bench_rgit_vs_git.py --repo . --rgit /path/to/before-release \
  --operations repack gc clone status diff --samples 3 --json .local/benchmarks/before.json
python3 scripts/bench_rgit_vs_git.py --repo . --rgit /path/to/after-release \
  --operations repack gc clone status diff --samples 3 --json .local/benchmarks/after.json
```

## PWR-457 maintenance and inspection comparison

Apple M5 Max, arm64 macOS 27.2.1, APFS, C Git `2.56.1-dev-pwrgit.2`.
The baseline binary is `27f0bc1`. The changed binary is from `4fa4411`,
before rebasing PWR-457 onto PR #60. Both ran against the same `4dbb678`
fixture under a 4-slot reservation on the shared 18-slot host.
The comparison uses the same three-sample harness commands as above, with
`--repo` pointing to the pinned fixture. Values are the median of three warm
samples in seconds and MiB of peak RSS. The C Git column uses the same run as
the changed binary.

| Operation | rgit baseline | rgit after | C Git | rgit wall time change |
| --- | ---: | ---: | ---: | ---: |
| Repack | 0.1416 / 18.6 | 0.1374 / 18.9 | 0.0236 / 11.2 | -2.9% |
| GC | 0.1936 / 20.8 | 0.1927 / 21.3 | 0.0732 / 11.2 | -0.5% |
| Local clone | 0.1909 / 20.0 | 0.1961 / 22.0 | 0.0298 / 8.2 | +2.7% |
| Status | 0.0477 / 12.0 | 0.3802 / 11.7 | 0.0321 / 8.7 | +696.7% |
| Diff | 0.0394 / 10.9 | 0.0533 / 10.6 | 0.0346 / 8.2 | +35.4% |

Sampled repack, GC and local-clone stacks showed SHA-1 collision detection,
zlib inflation, delta reconstruction and filesystem syncs. The fixture has
one 1.8 MiB pack with 2,116 objects. Whole-pack and index checksums establish
the encoded bytes and index structure. Repack and clone still verify record
CRCs, zlib boundaries, delta chains and reconstructed object IDs. Clone
also checks connectivity in quarantine before publishing refs.

Indexed reads reuse inflater state and bounded compressed and decode buffers.
Small records inflate directly into an exactly bounded output buffer.
Maintenance skips syncing the pack directory's parent on a verified no-op and
skips reopening the pack inventory when there are no loose files to prune.
Worktree inspection still reads every selected tracked file, including live
APFS shared-map edits that stat metadata can miss. It reuses the clean-file
buffer and checks the identity of the cached parent directory before reusing
its handle. The five operations still take longer than C Git. In the shared
run, the changed `status` samples were 0.4598, 0.3802, and 0.0524 seconds. Its
baseline samples were 0.0458, 0.0486, and 0.0477 seconds. The run shows high
variance for `status` and leaves the cause of its slowdown unresolved. C Git's
warm `diff` median also rose from 0.0224 to 0.0346 seconds between runs.

## Mega-repo murder test case (`winget-pkgs`)

[PWR-471](https://linear.app/pwrdrvr/issue/PWR-471) measures `status` in place
on a shallow `winget-pkgs` checkout at `581da306419`: 824,191 tracked files,
235,693 directories and a 124 MB v2 index. The run used Apple M2 Max (12
cores), 32 GB, macOS 27.2.1 APFS and C Git `2.56.1-dev-pwrgit.2`.
[Mega-repo testing](mega-repo-testing.md) gives the preparation steps and
configurations. Each value is the median of fresh-process samples with
`GIT_OPTIONAL_LOCKS=0`, with three samples without a monitor and
five for the monitor rows. Wall time and CPU time (user plus system) are in
seconds, and peak RSS is in MiB. "Before" is a build of `main` at `27f0bc1`,
and "after" is this change on `5b11a1a`.

| Configuration | Command | C Git wall / CPU / RSS | rgit before | rgit after wall / CPU / RSS |
| --- | --- | ---: | ---: | ---: |
| Historical full scan | `status --porcelain=v1` | 15.46 / 33.51 / 307 | refused after 41.5 s, 36.4 CPU-s, 909 MiB | 160.09 / 121.69 / 840 |
| Historical full scan | `status --porcelain=v1 -uno` | 3.39 / 26.06 / 307 | refused after 47.3 s, 37.8 CPU-s, 909 MiB | 128.97 / 96.38 / 623 |
| Git stat checks | `status --porcelain=v1` | 15.49 / 33.75 / 307 | refused | 53.45 / 38.74 / 840 |
| Git stat checks | `status --porcelain=v1 -uno` | 3.46 / 27.99 / 307 | refused | 23.52 / 12.48 / 558 |
| `core.fsmonitor` + `core.untrackedCache` | `status --porcelain=v1` | 0.183 / 0.176 / 353 | refused | 0.959 / 0.942 / 624 |
| `core.fsmonitor` + `core.untrackedCache` | `status --porcelain=v1 -uno` | 0.116 / 0.111 / 353 | refused | 0.751 / 0.736 / 568 |

Before this change, rgit refused the checkout at its 1,000,000-entry walk
limit, even with `-uno`. The historical full scan read and hashed every
file. Current builds use Git stat checks with the additional
[APFS generation guard](decisions/0010-apfs-mmap-detection.md).

C Git's builtin monitor daemon watches the worktree. C Git maintains the
`FSMN` token and the `UNTR` cache. rgit reads both without modifying the
index. In this historical comparison, rgit status used 97.2% less CPU
than stock C Git status (0.94 against
33.51 CPU-s), and its wall time was 0.96 s against 15.5 s. C Git in the same
configuration was about 5.2 times faster. rgit's remaining costs were
decoding and validating the 124 MB index, checking the whole 282 MB pack's checksum when it opens the
pack to read the HEAD commit, and validating the 10.9 MB untracked cache.
Status output was identical to C Git in every stat and monitor row
(`--require-same-output`).

Without a monitor, the measured rgit build checked directories and files
on one thread. C Git's `-uno` refresh spread `lstat` calls over threads,
reducing wall time at the cost of higher CPU use.

```sh
python3 scripts/bench_rgit_vs_git.py --existing-repo ~/github/winget-pkgs --status-only \
  --rgit target/release/rgit --samples 5 --require-same-output \
  --json .local/benchmarks/winget-status.json
```

## Slab index reader (PWR-497)

[PWR-497](https://linear.app/pwrdrvr/issue/PWR-497) reads the index through a
zero-copy slab view and hashes it on a helper thread
([ADR-0009](decisions/0009-slab-index-reader.md)). The runs used the same
host, `winget-pkgs` checkout and C Git as PWR-471 above: Apple M2 Max (12
cores), 32 GB, macOS 27.2.1 APFS and C Git `2.56.1-dev-pwrgit.2`.

"Before" is PR #67 (PWR-471) at `18fedd0`. "After" is this change, built
with `--release`. Each value is the median of five fresh-process samples
with `GIT_OPTIONAL_LOCKS=0`. Wall time and CPU time (user plus system) are in
seconds, and peak RSS is in MiB from `wait4`. Status output was identical to
C Git in every row (`--require-same-output`).

### `winget-pkgs`, `core.fsmonitor` + `core.untrackedCache`

824,191 tracked files, a 134.6 MB v2 index and a 282 MB pack.

| Command | C Git | rgit before | rgit after | Change |
| --- | ---: | ---: | ---: | --- |
| `status --porcelain=v1` | 0.176 / 0.172 / 353 | 0.967 / 0.952 / 624 | 0.286 / 0.522 / 244 | 3.4× faster, −61% RSS |
| `status --porcelain=v1 -uno` | 0.111 / 0.107 / 353 | 0.754 / 0.738 / 568 | 0.274 / 0.426 / 211 | 2.7× faster, −63% RSS |
| `status --porcelain=v2 --branch` | 0.178 / 0.173 / 353 | 0.958 / 0.944 / 624 | 0.279 / 0.513 / 242 | 3.4× faster, −61% RSS |
| `ls-files --stage` | 0.30 / – / 353 | 2.52 / 2.49 / 469 | 0.46 / 0.41 / 269 | 5.5× faster, −43% RSS |

`ls-files` was timed with `/usr/bin/time -l` over three runs, and its output
was compared with `cmp`. It also gains from writing listings in 64 KiB
blocks instead of one system call per line.

rgit now uses less memory than C Git. Its wall time is 1.6 times C Git's.
The critical path is opening the pack to resolve `HEAD`: about 150 ms of
collision-detecting checksum of the whole pack, run on the main thread
alongside the index checksum. The cache-tree and the untracked cache are
prepared on the decode thread meanwhile. CPU time exceeds wall time because
the checksums overlap.

### Synthetic 150,000-file worktree

`--synthetic-files` builds a reproducible worktree with C Git: eight small
files per leaf directory under a three-level fanout, one packed commit,
and a modified, a staged and two untracked paths. It is measured in place
like `winget-pkgs`. The repository lives under `/tmp`, because rgit
declines a monitor socket path over the platform limit (see
[compatibility](compatibility.md#index-status-and-diffs)). The historical full scan
read every file. Its before and after runs
used a longer temporary path, which does not affect that configuration.

| Configuration | Command | C Git | rgit before | rgit after |
| --- | --- | ---: | ---: | ---: |
| Historical full scan | `status --porcelain=v1` | 0.756 / 2.10 / 43 | 9.14 / 9.09 / 112 | 9.08 / 9.07 / 67.5 |
| Historical full scan | `status --porcelain=v1 -uno` | 0.162 / 1.43 / 43 | 8.28 / 8.28 / 84.0 | 8.33 / 8.30 / 44.9 |
| Git stat checks | `status --porcelain=v1` | 0.637 / 2.75 / 47 | 1.33 / 1.33 / 114 | 1.25 / 1.26 / 70.0 |
| Git stat checks | `status --porcelain=v1 -uno` | 0.173 / 1.63 / 47 | 0.571 / 0.568 / 82.3 | 0.523 / 0.535 / 43.6 |
| Monitor + untracked cache | `status --porcelain=v1` | 0.464 / 0.473 / 47 | 0.767 / 0.752 / 113 | 0.808 / 0.813 / 70.0 |
| Monitor + untracked cache | `status --porcelain=v1 -uno` | 0.030 / 0.018 / 47 | 0.081 / 0.067 / 82.3 | 0.039 / 0.041 / 42.5 |

Peak RSS fell by 38% to 48% in every configuration. With the monitor, `-uno`
is 2.1 times faster and within 9 ms of C Git. Elsewhere, wall time at this
size is dominated by per-file `lstat` or full content reads,
which this change does not alter. The full monitor row walks untracked
directories because the generated untracked paths invalidate the cache.

```sh
python3 scripts/bench_rgit_vs_git.py --existing-repo ~/github/winget-pkgs --status-only \
  --rgit target/release/rgit --samples 5 --require-same-output \
  --status-variants status status-uno status-v2-branch \
  --json .local/benchmarks/winget-status.json
python3 scripts/bench_rgit_vs_git.py --synthetic-files 150000 --rgit target/release/rgit \
  --samples 5 --require-same-output --status-variants status status-uno \
  --json .local/benchmarks/synthetic-150k.json
```

## PWR-552 synthetic slab diff

The CLI oracle generates one clean commit with equally sized files at each
index size. It times one fresh debug process per command on the Apple M5 Max
and compares edited output with C Git, including a split-index fixture.
Fixture creation is outside the timed interval.

| Index rows | `diff --name-only` (ms) | `diff --cached --name-only` (ms) |
| ---: | ---: | ---: |
| 2,048 | 86.459 | 21.329 |
| 4,096 | 155.294 | 37.886 |
| 8,192 | 315.887 | 68.032 |

The core work probe consumes each slab row once at 4,096, 8,192 and 16,384
rows and checks that stat prefetch reuses storage for at most 8,192 rows.

## PWR-552 release comparison, round 3

Apple M5 Max, arm64 macOS 27.2.1 on APFS, C Git
`2.56.1-dev-pwrgit.2`. The baseline binary is `cec4a23` and the changed
binary is `a413245`. Both used the same pinned `cec4a23` fixture, with
one 2,650,579-byte pack, under an exclusive 18-slot CPU checkout.
Repack and GC each receive independent copies of that fixture's packed
store. The table reports the median of three warm samples in seconds and
MiB of peak RSS.

| Operation | rgit before | rgit after | C Git |
| --- | ---: | ---: | ---: |
| Status | 0.0298 / 11.7 | 0.0298 / 11.8 | 0.0253 / 8.8 |
| Diff | 0.0345 / 10.8 | 0.0344 / 10.6 | 0.0231 / 8.2 |
| Repack | 0.2700 / 18.4 | 0.2633 / 16.2 | 0.0196 / 12.4 |
| GC | 0.3240 / 21.2 | 0.3190 / 20.7 | 0.0561 / 12.4 |
| Local clone | 0.3105 / 20.2 | 0.1330 / 25.1 | 0.0209 / 8.2 |

The local clone was 2.33× faster on `cec4a23`. On the historical PWR-455
fixture `4dbb678` with a 1,849,739-byte pack, warm medians were 0.1432 s
before, 0.0750 s after, and 0.0216 s for C Git. The changed binary exceeded
the 0.035 s target on both fixtures. It verifies the pack checksum, each
record CRC, reconstructed object identities and connectivity before
publication. Its parallel pack validation raised peak RSS.

The repack and GC trials start with one pack before bitmap creation. The
object-set oracle covers bitmap selection with pack and MIDX bitmaps,
reintroduced blobs, annotated tags and octopus merges.

```sh
python3 scripts/bench_rgit_vs_git.py --repo . --revision cec4a23 \
  --rgit target/release/rgit --baseline-rgit /path/to/baseline-rgit \
  --operations status diff repack gc local-clone --json .local/benchmarks/pwr552-paired.json
python3 scripts/bench_rgit_vs_git.py --repo . --revision 4dbb678 \
  --rgit target/release/rgit --baseline-rgit /path/to/baseline-rgit \
  --operations local-clone --json .local/benchmarks/pwr552-historical-paired.json
```

## Round 4 — APFS inspection, packing and worktrees (PWR-609)

Release rgit at `baf3791` (Rust 1.94.1) and C Git
`2.56.1-dev-pwrgit.2` ran on an Apple M5 Max, arm64 macOS 27.2.1, APFS,
with eight CPU slots reserved on a shared host. Values are medians of three
warm, fresh-process samples in **milliseconds / MiB of peak RSS**. The
fixture at the same revision has 467 tracked paths and one 2,891,091-byte
pack. Host load and fixture changes limit comparisons with round 3.

| Operation | rgit | C Git |
| --- | ---: | ---: |
| Clean `status --porcelain` | 34.5 / 12.2 | 21.4 / 8.7 |
| Clean `diff` | 43.0 / 11.2 | 19.9 / 7.9 |
| Local `clone --no-checkout` | 203.8 / 29.8 | 36.3 / 8.2 |
| `pack-objects` with bitmap | 601.5 / 37.8 | 8.1 / 10.8 |
| `pack-objects` with full walk | 1,071.5 / 39.3 | 14.7 / 12.4 |
| `worktree add --detach` | 4,320.9 / 23.6 | 718.3 / 12.9 |
| Live `worktree reshare` | 3,543.9 / 14.2 | No equivalent |

Bitmap selection reduced rgit wall time by 44%. Both modes ran
`pack-objects --stdout --revs --all` against the same copy repacked with
`git repack -adbq`. The timings include pack generation. C Git was faster
on every shared operation. Worktree creation varied most, ranging from
3.52 to 4.93 s for rgit with `rgit.cowCheckout=always` and 0.15 to 0.73 s
for C Git. Each reshare replaced 465 files (8,795,070 logical bytes) in
a fresh pair of worktrees created by C Git. C Git checked the linked
worktree for changes after each add and reshare.

### Warm inspection with 50,000 tracked files

The synthetic worktree had staged, modified and untracked paths. Its
4,578,089-byte index crosses the [slab reader](decisions/0009-slab-index-reader.md)
threshold for concurrent checksum verification. Both rgit configurations
use that reader. The build measured here primed a 4,949,939-byte APFS generation
sidecar and checked directory entries with `getattrlistbulk`. The second
run set `rgit.apfsGenCache=never`, leaving the sidecar unused. Primer
output matched C Git byte for byte in both configurations.

| Operation (ms / MiB) | rgit default | rgit cache disabled | C Git alongside default | C Git alongside disabled |
| --- | ---: | ---: | ---: | ---: |
| `status --porcelain=v1` | 935.4 / 61.3 | 2,874.3 / 30.5 | 261.6 / 19.1 | 286.6 / 19.1 |
| `diff --name-only` | 1,783.0 / 48.7 | 3,578.7 / 17.4 | 43.1 / 19.2 | 42.6 / 19.2 |

The warm generation cache sped up status by 3.1× and diff by 2.0× at a
cost of about 31 MiB additional peak RSS per command. C Git uses its stat
cache in both runs. The two C Git columns show run-to-run variation.

```sh
python3 scripts/bench_rgit_vs_git.py --repo . --revision baf3791 \
  --operations status diff local-clone pack-bitmap pack-walk worktree-add reshare \
  --samples 3 --json .local/benchmarks/pwr609-round4.json
python3 scripts/bench_rgit_vs_git.py --synthetic-files 50000 \
  --synthetic-configs stock no-gen --status-variants status diff \
  --require-same-output --samples 3 --json .local/benchmarks/pwr609-slab.json
```

## Round 4b — verified pack reuse and APFS diff (PWR-614)

Release builds of `18c6912` and the PWR-614 changes ran against the same
fixtures on an Apple M5 Max using arm64 macOS 27.2.1, APFS, Rust 1.94.1
and C Git `2.56.1-dev-pwrgit.2`. Eight CPU slots were reserved on the
shared host. Each cell is the median of five warm, fresh-process samples
in **milliseconds / MiB of peak RSS**. The change column compares elapsed
time with the paired baseline.

| Operation | Before | After | C Git | Elapsed change |
| --- | ---: | ---: | ---: | ---: |
| Pack with bitmap | 686.4 / 38.8 | 469.8 / 26.6 | 8.9 / 10.9 | −31.6% |
| Pack with full walk | 1,176.7 / 39.9 | 968.4 / 26.8 | 16.1 / 12.4 | −17.7% |
| 50,000-file status | 871.5 / 62.7 | 909.6 / 53.5 | 228.0 / 19.1 | +4.4% |
| 50,000-file diff | 1,428.3 / 49.0 | 617.4 / 41.2 | 39.9 / 19.2 | −56.8% |

Both pack modes ran `pack-objects --stdout --revs --all` on a copy of
`18c6912` repacked by C Git with `repack -adbq`. Reuse avoids recompression.
The reader still inflates records, reconstructs deltas and verifies each
object ID in addition to checking the pack digest and record CRCs.
Full traversal also pays for revision enumeration. C Git remained faster
in both modes. The CLI tests check emitted streams with C Git's strict
indexer and full fsck and compare complete pack bytes when the original
encoding and order can be retained.

The synthetic fixture had a 4,578,089-byte index and a 4,949,939-byte
generation cache. For both builds, the primer output of
`status --porcelain=v1` and `diff --name-only` matched C Git byte for byte.
Diff was 2.31× faster after switching directory metadata reads to the
held-parent walk used by status. Both commands now borrow cached paths
from the sidecar image. Status used 9.2 MiB less peak RSS and had a slower
median. Its samples ranged from 858 to 1,017 ms before and 672 to 1,091 ms
after on this shared host.

With the baseline binary saved as `.local/pwr614/before`, the commands were

```sh
python3 scripts/bench_rgit_vs_git.py --repo . --revision 18c6912 \
  --operations pack-bitmap pack-walk --baseline-rgit .local/pwr614/before \
  --samples 5 --require-same-output --json .local/pwr614/pack.json
python3 scripts/bench_rgit_vs_git.py --synthetic-files 50000 \
  --synthetic-configs stock --status-variants status diff \
  --baseline-rgit .local/pwr614/before --samples 5 --require-same-output \
  --json .local/pwr614/slab.json
```

## Clean-room upstream performance matrix (`p0000`–`p9999`)

For broad head-to-head coverage across all 68 C Git `t/perf/` benchmark
families on standard C Git on-disk formats — including `linux.git` mega-repo
workloads (Wave 11 `W11-P1`–`W11-P4`), cone `sparse-checkout`, 50k+ refs /
reftable tombstones, multi-pack MIDX/bitmaps, and controlled `n / 2n / 4n`
scaling ladders — see [upstream-perf-matrix.md](upstream-perf-matrix.md),
[`scripts/bench_upstream_perf_matrix.py`](../scripts/bench_upstream_perf_matrix.py),
and Option E of
[`.agents/skills/rgit-corpus-audit/SKILL.md`](../.agents/skills/rgit-corpus-audit/SKILL.md).
