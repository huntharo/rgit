# Local repository and transport benchmarks

## Post-Wave-19 (`414014e7`) Real-World OSS & Common-Command Benchmark Ledger

[Snapshot](benchmarks/414014e7-linux-x86_64.json) · [Full-clone shootout](benchmarks/414014e7-clone-shootout.json) · [Prior Wave-18 snapshot](benchmarks/b3b12cb0-linux-x86_64.json) · [Schema and reproduction](benchmarks/README.md) · [Upstream coverage](upstream-perf-matrix.md) · [Compatibility](compatibility.md)

**All OSS combined favored rgit (`0.956×`, verified `0.962×`).** Across all 177 OSS comparisons, `rgit` won **81/177** (up from 69/177 at `b3b12cb0`), with **174/177 verified** (`150/150` daily, `24/27` maintenance) and **zero `rgit` failures** across all 451 OSS and matrix cases.

**Daily commands jumped to 100% verified parity (`150/150`) and `1.063×` wall** (down from `1.173×`; **60/150** wins vs 48/150 in Wave 18). Excluding a 4-repository `status -uno` regression (`rust` 76.7×, `vscode` 63.2×, `go` 30.4×, `gitoxide` 21.6×), the remaining 144 daily comparisons averaged **`0.960×`** (faster than Git). Wave 19 also closed the `vscode` `blame package.json` parity gap (`exact`), the `vscode`/`rust`/`linux` `commit-graph` byte-parity gaps (`state`), and the Linux full-history `clone --filter=tree:0` failure (`72/72` Linux matrix completed).

**Full-clone shootout favored rgit on 4 of 5 repositories and 5 of 5 `index-pack` runs.** Over localhost Smart HTTP v2 (`clone-shootout`), `rgit` ran `index-pack` in **0.43×–0.57×** Git's time on all five repositories, beat Git on full clone + initial checkout on `go` (**0.52×**), `gitoxide` (**0.58×**), `vscode` (**0.68×**) and `git` (**0.70×**), and beat Git **7.8×–11.7×** on `clone --filter=tree:0`. `rust` full HTTP clone (`2.46×` no-checkout / `1.71×` checkout) and `clone --reference` (`21×–691×` vs Git's 17–67 ms unverified hardlink path) remain Wave 20 targets.

### Executive summary

The first set of ratios includes every completed comparison, even when outputs differ. The last column counts only matching results. Wins require strictly less wall time. Ratios below 1 favor rgit. Each row in a suite has equal weight, regardless of elapsed time, sample count or presumed command frequency. RSS compares median peaks reported by `wait4`.

| Suite | Attempted | Wins/completed | Wall rgit/Git | RSS rgit/Git | Verified wins/total and wall |
| --- | ---: | ---: | ---: | ---: | ---: |
| Daily commands | 150 | 60/150 | 1.063× | 1.458× | 60/150 at 1.063× |
| Maintenance, transfer and plumbing | 27 | 21/27 | 0.529× | 0.239× | 18/24 at 0.513× |
| All OSS | 177 | 81/177 | 0.956× | 1.107× | 78/174 at 0.962× |
| Linux matrix | 72 | 28/72 | 0.954× | 0.322× | 26/68 at 0.982× |
| Synthetic medium | 101 | 33/100 | 1.166× | 3.561× | 32/97 at 1.165× |
| Synthetic wave18 | 101 | 34/101 | 1.168× | 2.938× | 33/98 at 1.168× |
| Synthetic combined | 202 | 67/201 | 1.167× | 3.233× | 65/195 at 1.167× |
| Full matrix | 274 | 95/273 | 1.106× | 1.760× | 91/263 at 1.116× |

### Full-clone and first-checkout shootout (5 OSS repositories)

Measured with `scripts/bench_oss_ledger.py clone-shootout` over localhost Smart HTTP v2 against Git 2.56.1 (25/25 `parity=state`; [JSON](benchmarks/414014e7-clone-shootout.json)). `torvalds/linux` (`6.38 GiB` pack) was omitted from the 5-case shootout to keep per-trial time under the 1,200 s budget; its full-history `--filter=tree:0` clone is covered in the Linux matrix (`139.3 s` vs `62.3 s`, `state`).

| Repository | `index-pack` | HTTP clone (no checkout) | HTTP clone + checkout | `clone --reference` | `clone --filter=tree:0` |
| --- | ---: | ---: | ---: | ---: | ---: |
| gitoxide | 0.48× (5.60s / 11.72s) | 0.52× (7.44s / 14.23s) | 0.58× (8.18s / 14.11s) | 21.25× (1.06s / 0.05s) | 0.09× (1.09s / 12.69s) |
| git | 0.43× (5.62s / 13.20s) | 0.67× (15.16s / 22.68s) | 0.70× (16.06s / 22.86s) | 72.64× (3.57s / 0.05s) | 0.13× (2.51s / 19.54s) |
| go | 0.46× (8.45s / 18.40s) | 0.51× (12.68s / 24.82s) | 0.52× (14.13s / 27.21s) | 93.16× (2.66s / 0.03s) | 0.09× (2.39s / 26.27s) |
| vscode | 0.57× (32.65s / 56.80s) | 0.66× (60.97s / 93.03s) | 0.68× (65.36s / 95.48s) | 162.71× (10.95s / 0.07s) | 0.09× (8.51s / 90.43s) |
| rust | 0.47× (31.04s / 66.19s) | 2.46× (202.49s / 82.43s) | 1.71× (176.25s / 103.05s) | 690.56× (11.98s / 0.02s) | 0.13× (9.95s / 78.08s) |

### Daily commands across six repositories

The mix assigns fixed weights without using telemetry. Clean and dirty states are separate observations. All 150/150 daily comparisons matched (`exact` or `state`). `M` is the most recent two-parent merge returned by Git.

| Operation | Wins/completed | Verified | Wall rgit/Git | RSS rgit/Git |
| --- | ---: | ---: | ---: | ---: |
| `status --porcelain=v1` (clean) | 3/6 | 6/6 | 1.013× | 2.054× |
| `status -uno` | 0/6 | 6/6 | 12.544× | 4.639× |
| `diff --stat` (clean) | 0/6 | 6/6 | 1.225× | 2.051× |
| `ls-files` | 2/6 | 6/6 | 1.095× | 1.681× |
| `log -n 50 --oneline` | 2/6 | 6/6 | 1.091× | 1.111× |
| `log -n 50 --oneline -- <path>` | 0/6 | 6/6 | 1.973× | 0.814× |
| `log --follow -n 20 --oneline -- <path>` | 4/6 | 6/6 | 0.750× | 0.630× |
| `show --stat HEAD` | 2/6 | 6/6 | 0.813× | 0.877× |
| `show --cc M` | 4/6 | 6/6 | 0.598× | 0.661× |
| `blame <path>` | 3/6 | 6/6 | 0.963× | 0.422× |
| `grep -F TODO` | 6/6 | 6/6 | 0.411× | 1.415× |
| `grep -E 'TODO\|FIXME'` | 6/6 | 6/6 | 0.308× | 1.426× |
| `branch -a` | 4/6 | 6/6 | 0.899× | 3.713× |
| `tag --sort=-v:refname` | 2/6 | 6/6 | 1.198× | 4.361× |
| `for-each-ref` | 2/6 | 6/6 | 1.110× | 0.479× |
| `rev-list --count HEAD` | 4/6 | 6/6 | 0.784× | 1.222× |
| `rev-list --first-parent HEAD~50..HEAD` | 0/6 | 6/6 | 1.444× | 1.770× |
| `merge-base M^1 M^2` | 1/6 | 6/6 | 1.621× | 1.902× |
| `merge-tree --write-tree M^1 M^2` | 0/6 | 6/6 | 1.406× | 1.621× |
| `status --porcelain=v1` (dirty) | 2/6 | 6/6 | 1.042× | 2.133× |
| `diff --stat` (dirty) | 2/6 | 6/6 | 1.142× | 2.091× |
| `diff --cached --stat` (staged) | 1/6 | 6/6 | 1.126× | 1.793× |
| `add -A` | 4/6 | 6/6 | 0.926× | 2.782× |
| `commit -qm ledger` | 6/6 | 6/6 | 0.621× | 1.439× |
| `checkout -q --detach HEAD~1` | 0/6 | 6/6 | 1.203× | 0.812× |

### Trailing cases, regressions and differences

- **Wave 19 `status -uno` regression (Wave 20 P0)**: On `rust` (3,669 ms vs 47.8 ms, `76.71×`), `vscode` (2,900 ms vs 45.9 ms, `63.17×`), `go` (828.5 ms vs 27.3 ms, `30.36×`) and `gitoxide` (269.5 ms vs 12.5 ms, `21.58×`), `status -uno` jumped in wall time and RSS (62–204 MiB), while `linux` (`1.06×`) and `git` (`1.15×`) stayed fast. Excluding those 6 `uno` rows, the other 144 daily comparisons average **0.960×** (faster than Git).
- **Maintenance & Linux matrix shifts**: All three `commit-graph write --reachable --changed-paths` runs now match Git 2.56.1 byte-for-byte (`state`; `vscode` `0.242×`, `rust` `0.589×`, `linux` `0.517×`). Linux `mega_p5601_clone_tree` now completes with matching state (`139.3 s` vs `62.3 s`, `2.236×`), and `mega_p1450_verify_pack_stat` dropped to `0.124×` (63.8 s vs 515.3 s). Regressions to address in Wave 20 include `mega_p4000_diff_histogram` (`0.635× → 2.148×`), `mega_p0003_cat_file_batch_check_{5k,10k}` (`1.93×`/`2.47×`), and `maintenance/{vscode,rust}/{fetch,push}` (still beating Git at `0.24×–0.62×`, but slower than `b3b12cb0`).
- **Remaining parity differences (13 unchanged from Wave 18) and 1 C Git error**: `fast-export` (3 OSS + Linux + 2 synthetic), Linux `diff --color-moved`, Linux `pack-objects` (2 range/filter streams), synthetic `scalar reconfigure` (2), and synthetic `multi_pack_reuse` (2) still differ bytewise. In `medium`, `syn_p1400_contention_reftable` is marked `skipped` because Git 2.56.1 failed 2/240 concurrent reference locks (`rgit` succeeded 240/240 in 527.6 ms vs 545.8 ms).

### Host and fixtures

All rows use the same locked release build of `414014e730ec8a186f560eb0187f758ec03b0365` (rustc 1.100.1 (20ddd0171 2026-11-25), rgit version 0.1.0) and git version 2.56.1 from `1:2.56.1-0ppa1~ubuntu24.04.1`. The host was an 8-vCPU AMD EPYC x86_64 VM with 16 GiB nominal RAM, Ubuntu 24.04.4 LTS and kernel `7.0.0-44-generic`. All six repositories were pinned to the same HEAD commits as `b3b12cb0` with standard packs, indexes and changed-path commit graphs.

| Repository | HEAD | Hot path | Commits | Files | Pack MiB |
| --- | --- | --- | ---: | ---: | ---: |
| torvalds/linux | `f69035c81d74` | `init/main.c` | 1,533,532 | 98,464 | 6,375.96 |
| rust-lang/rust | `1ed841bfe850` | `Cargo.lock` | 353,147 | 65,773 | 1,067.02 |
| golang/go | `7e6bb52768a8` | `src/runtime/proc.go` | 69,666 | 16,828 | 474.02 |
| microsoft/vscode | `19d8695c7850` | `package.json` | 174,360 | 21,775 | 1,593.28 |
| git/git | `b8df996a24bc` | `Makefile` | 83,404 | 4,882 | 316.54 |
| GitoxideLabs/gitoxide | `9487bd04c07e` | `Cargo.toml` | 18,383 | 3,903 | 368.66 |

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

Times and memory are medians in Git then rgit order. The pairs column counts recorded trials, including an unsuccessful attempt if present.

#### torvalds/linux

Merge `M` is `f69035c81d74357401522b7e4275fa6d7f482a85`.

| Command | Parity | Pairs | Git ms | rgit ms | rgit/Git | Git MiB | rgit MiB |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: |
| `status --porcelain=v1` (clean) | exact | 5 | 229.530 | 217.525 | 0.948× | 30.680 | 34.550 |
| `status -uno` | exact | 5 | 85.674 | 91.213 | 1.065× | 30.680 | 30.840 |
| `diff --stat` (clean) | exact | 5 | 80.382 | 96.479 | 1.200× | 30.630 | 28.770 |
| `ls-files` | exact | 5 | 53.731 | 54.604 | 1.016× | 30.290 | 24.620 |
| `log -n 50 --oneline` | exact | 5 | 14.574 | 11.875 | 0.815× | 40.910 | 23.510 |
| `log -n 50 --oneline -- init/main.c` | exact | 5 | 86.239 | 166.665 | 1.933× | 266.910 | 115.890 |
| `log --follow -n 20 --oneline -- init/main.c` | exact | 3 | 719.628 | 239.376 | 0.333× | 569.950 | 117.860 |
| `show --stat HEAD` | exact | 5 | 109.865 | 11.381 | 0.104× | 445.750 | 25.510 |
| `show --cc M` | exact | 5 | 119.938 | 11.819 | 0.099× | 445.460 | 24.870 |
| `blame init/main.c` | exact | 3 | 735.022 | 604.439 | 0.822× | 835.650 | 191.080 |
| `grep -F TODO` | exact | 3 | 1,407.566 | 504.241 | 0.358× | 119.910 | 88.940 |
| `grep -E 'TODO\|FIXME'` | exact | 3 | 2,734.526 | 584.371 | 0.214× | 134.770 | 88.710 |
| `branch -a` | exact | 5 | 6.117 | 7.610 | 1.244× | 4.590 | 17.960 |
| `tag --sort=-v:refname` | exact | 5 | 5.883 | 8.750 | 1.487× | 4.590 | 18.840 |
| `for-each-ref` | exact | 5 | 18.052 | 15.255 | 0.845× | 213.210 | 21.070 |
| `rev-list --count HEAD` | exact | 3 | 1,639.795 | 946.176 | 0.577× | 265.210 | 130.030 |
| `rev-list --first-parent HEAD~50..HEAD` | exact | 5 | 11.285 | 12.773 | 1.132× | 19.300 | 21.180 |
| `merge-base M^1 M^2` | exact | 5 | 23.403 | 23.134 | 0.989× | 74.070 | 28.980 |
| `merge-tree --write-tree M^1 M^2` | exact | 5 | 28.280 | 28.724 | 1.016× | 84.230 | 29.740 |
| `status --porcelain=v1` (dirty) | exact | 5 | 383.538 | 349.661 | 0.912× | 30.580 | 34.950 |
| `diff --stat` (dirty) | exact | 5 | 194.498 | 212.202 | 1.091× | 30.580 | 30.410 |
| `diff --cached --stat` (staged) | exact | 5 | 60.427 | 68.297 | 1.130× | 32.410 | 29.380 |
| `add -A` | state | 5 | 535.278 | 382.691 | 0.715× | 30.000 | 49.460 |
| `commit -qm ledger` | state | 5 | 270.701 | 120.873 | 0.447× | 47.900 | 46.340 |
| `checkout -q --detach HEAD~1` | state | 5 | 274.096 | 307.865 | 1.123× | 302.070 | 74.300 |
| `fetch -q ../sender refs/heads/ledger:refs/heads/ledger` | state | 5 | 667.444 | 88.461 | 0.133× | 646.590 | 22.500 |
| `push -q ../remote.git refs/heads/ledger:refs/heads/ledger` | state | 5 | 625.679 | 109.600 | 0.175× | 646.910 | 22.860 |
| `count-objects -v` | exact | 5 | 4.993 | 11.549 | 2.313× | 4.050 | 10.670 |
| `cat-file --batch-check` | exact | 5 | 96.128 | 216.347 | 2.251× | 292.820 | 12.990 |
| `fast-export HEAD~100..HEAD` | output differs | 1 | 126,392.515 | 58,456.874 | 0.463× | 1,660.140 | 120.620 |
| `bundle create range.bundle HEAD~100..HEAD` | state | 3 | 8,878.713 | 5,545.293 | 0.625× | 1,392.900 | 712.550 |
| `cherry v6.1 v6.2` | exact | 3 | 1,320.574 | 333.441 | 0.252× | 810.480 | 116.530 |
| `commit-graph write --reachable --changed-paths` | state | 1 | 150,366.414 | 77,765.247 | 0.517× | 6,459.500 | 1,627.430 |
| `fsck --strict --no-dangling` | exact | 1 | 1,059,428.300 | 106,547.047 | 0.101× | 8,579.110 | 1,626.920 |

#### rust-lang/rust

Merge `M` is `1ed841bfe850a21e08e4daeba6f4d1da9d17f9cc`.

| Command | Parity | Pairs | Git ms | rgit ms | rgit/Git | Git MiB | rgit MiB |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: |
| `status --porcelain=v1` (clean) | exact | 5 | 142.430 | 118.093 | 0.829× | 23.570 | 31.150 |
| `status -uno` | exact | 3 | 47.835 | 3,669.315 | 76.708× | 39.010 | 203.990 |
| `diff --stat` (clean) | exact | 5 | 42.645 | 42.928 | 1.007× | 23.750 | 27.150 |
| `ls-files` | exact | 5 | 27.817 | 30.927 | 1.112× | 23.410 | 21.940 |
| `log -n 50 --oneline` | exact | 5 | 6.560 | 8.201 | 1.250× | 33.340 | 22.470 |
| `log -n 50 --oneline -- Cargo.lock` | exact | 5 | 10.224 | 29.670 | 2.902× | 92.790 | 48.020 |
| `log --follow -n 20 --oneline -- Cargo.lock` | exact | 5 | 30.812 | 32.160 | 1.044× | 122.330 | 52.480 |
| `show --stat HEAD` | exact | 5 | 12.053 | 18.247 | 1.514× | 36.550 | 29.480 |
| `show --cc M` | exact | 5 | 6.806 | 11.417 | 1.677× | 25.360 | 26.400 |
| `blame Cargo.lock` | exact | 3 | 1,813.234 | 1,713.428 | 0.945× | 591.130 | 248.970 |
| `grep -F TODO` | exact | 3 | 663.505 | 229.519 | 0.346× | 31.840 | 54.470 |
| `grep -E 'TODO\|FIXME'` | exact | 3 | 1,006.632 | 273.682 | 0.272× | 33.350 | 55.680 |
| `branch -a` | exact | 5 | 8.912 | 7.006 | 0.786× | 4.510 | 18.700 |
| `tag --sort=-v:refname` | exact | 5 | 9.784 | 8.864 | 0.906× | 4.350 | 19.010 |
| `for-each-ref` | exact | 5 | 7.715 | 8.308 | 1.077× | 43.110 | 20.290 |
| `rev-list --count HEAD` | exact | 5 | 300.481 | 203.014 | 0.676× | 65.850 | 48.680 |
| `rev-list --first-parent HEAD~50..HEAD` | exact | 5 | 4.542 | 8.598 | 1.893× | 20.040 | 21.710 |
| `merge-base M^1 M^2` | exact | 5 | 3.694 | 5.982 | 1.619× | 9.320 | 20.710 |
| `merge-tree --write-tree M^1 M^2` | exact | 5 | 4.399 | 7.308 | 1.661× | 11.620 | 22.110 |
| `status --porcelain=v1` (dirty) | exact | 5 | 241.966 | 204.991 | 0.847× | 23.710 | 32.250 |
| `diff --stat` (dirty) | exact | 5 | 82.666 | 100.109 | 1.211× | 23.760 | 28.590 |
| `diff --cached --stat` (staged) | exact | 5 | 21.282 | 28.652 | 1.346× | 25.650 | 28.150 |
| `add -A` | state | 5 | 225.832 | 238.952 | 1.058× | 23.340 | 42.150 |
| `commit -qm ledger` | state | 5 | 220.857 | 91.982 | 0.416× | 31.620 | 41.510 |
| `checkout -q --detach HEAD~1` | state | 5 | 167.549 | 188.046 | 1.122× | 119.410 | 63.920 |
| `fetch -q ../sender refs/heads/ledger:refs/heads/ledger` | state | 5 | 175.739 | 42.333 | 0.241× | 175.090 | 21.520 |
| `push -q ../remote.git refs/heads/ledger:refs/heads/ledger` | state | 5 | 274.213 | 113.895 | 0.415× | 176.730 | 21.100 |
| `count-objects -v` | exact | 5 | 8.658 | 11.661 | 1.347× | 3.930 | 10.520 |
| `cat-file --batch-check` | exact | 5 | 70.841 | 151.473 | 2.138× | 95.120 | 13.270 |
| `fast-export HEAD~100..HEAD` | output differs | 1 | 25,621.413 | 20,651.212 | 0.806× | 420.480 | 80.910 |
| `bundle create range.bundle HEAD~100..HEAD` | state | 3 | 2,489.784 | 1,450.649 | 0.583× | 478.110 | 380.020 |
| `cherry HEAD~100 HEAD` | exact | 5 | 310.143 | 129.447 | 0.417× | 224.810 | 41.060 |
| `commit-graph write --reachable --changed-paths` | state | 1 | 49,716.284 | 29,307.066 | 0.589× | 1,389.280 | 763.160 |
| `fsck --strict --no-dangling` | exact | 1 | 285,529.846 | 59,027.354 | 0.207× | 1,754.860 | 821.950 |

#### golang/go

Merge `M` is `42d178985de65fbaa31be70dec5b53cda834933e`.

| Command | Parity | Pairs | Git ms | rgit ms | rgit/Git | Git MiB | rgit MiB |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: |
| `status --porcelain=v1` (clean) | exact | 5 | 64.281 | 72.860 | 1.133× | 10.020 | 22.900 |
| `status -uno` | exact | 5 | 27.290 | 828.526 | 30.360× | 12.050 | 81.960 |
| `diff --stat` (clean) | exact | 5 | 20.283 | 22.981 | 1.133× | 9.040 | 19.840 |
| `ls-files` | exact | 5 | 10.152 | 14.956 | 1.473× | 8.620 | 15.990 |
| `log -n 50 --oneline` | exact | 5 | 6.752 | 6.542 | 0.969× | 15.440 | 22.610 |
| `log -n 50 --oneline -- src/runtime/proc.go` | exact | 5 | 27.844 | 46.054 | 1.654× | 41.710 | 37.130 |
| `log --follow -n 20 --oneline -- src/runtime/proc.go` | exact | 5 | 40.253 | 23.012 | 0.572× | 36.970 | 34.110 |
| `show --stat HEAD` | exact | 5 | 55.878 | 64.088 | 1.147× | 39.800 | 57.980 |
| `show --cc M` | exact | 5 | 21.525 | 6.362 | 0.296× | 41.390 | 23.780 |
| `blame src/runtime/proc.go` | exact | 5 | 699.363 | 526.063 | 0.752× | 260.020 | 117.300 |
| `grep -F TODO` | exact | 3 | 320.245 | 116.425 | 0.364× | 22.930 | 35.540 |
| `grep -E 'TODO\|FIXME'` | exact | 5 | 354.279 | 98.843 | 0.279× | 20.890 | 37.170 |
| `branch -a` | exact | 5 | 5.766 | 7.080 | 1.228× | 4.530 | 18.320 |
| `tag --sort=-v:refname` | exact | 5 | 5.333 | 4.239 | 0.795× | 4.440 | 18.950 |
| `for-each-ref` | exact | 5 | 7.407 | 11.049 | 1.492× | 35.230 | 21.370 |
| `rev-list --count HEAD` | exact | 5 | 35.801 | 38.627 | 1.079× | 18.730 | 29.120 |
| `rev-list --first-parent HEAD~50..HEAD` | exact | 5 | 4.846 | 7.632 | 1.575× | 10.210 | 21.460 |
| `merge-base M^1 M^2` | exact | 5 | 3.942 | 10.706 | 2.716× | 9.980 | 23.200 |
| `merge-tree --write-tree M^1 M^2` | exact | 5 | 7.074 | 13.336 | 1.885× | 13.500 | 25.430 |
| `status --porcelain=v1` (dirty) | exact | 5 | 59.696 | 66.865 | 1.120× | 10.110 | 24.110 |
| `diff --stat` (dirty) | exact | 5 | 26.088 | 24.952 | 0.956× | 9.450 | 22.570 |
| `diff --cached --stat` (staged) | exact | 5 | 10.021 | 12.428 | 1.240× | 11.600 | 23.420 |
| `add -A` | state | 5 | 71.129 | 71.461 | 1.005× | 8.710 | 26.280 |
| `commit -qm ledger` | state | 5 | 45.007 | 29.517 | 0.656× | 26.420 | 29.260 |
| `checkout -q --detach HEAD~1` | state | 5 | 80.171 | 115.986 | 1.447× | 34.920 | 46.250 |

#### microsoft/vscode

Merge `M` is `1cb6dce3936f875891252699a6be69debe3ae0f4`.

| Command | Parity | Pairs | Git ms | rgit ms | rgit/Git | Git MiB | rgit MiB |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: |
| `status --porcelain=v1` (clean) | exact | 5 | 106.856 | 96.329 | 0.901× | 12.390 | 25.040 |
| `status -uno` | exact | 3 | 45.911 | 2,900.195 | 63.170× | 14.330 | 158.520 |
| `diff --stat` (clean) | exact | 5 | 36.068 | 44.709 | 1.240× | 12.080 | 21.230 |
| `ls-files` | exact | 5 | 21.049 | 20.852 | 0.991× | 11.680 | 17.020 |
| `log -n 50 --oneline` | exact | 5 | 9.514 | 10.722 | 1.127× | 26.800 | 22.460 |
| `log -n 50 --oneline -- package.json` | exact | 5 | 15.455 | 34.277 | 2.218× | 67.110 | 42.240 |
| `log --follow -n 20 --oneline -- package.json` | exact | 5 | 17.993 | 30.461 | 1.693× | 83.420 | 38.460 |
| `show --stat HEAD` | exact | 5 | 22.553 | 30.941 | 1.372× | 27.260 | 33.290 |
| `show --cc M` | exact | 5 | 10.089 | 9.007 | 0.893× | 35.720 | 23.430 |
| `blame package.json` | exact | 5 | 393.551 | 496.734 | 1.262× | 458.070 | 186.570 |
| `grep -F TODO` | exact | 3 | 390.129 | 158.313 | 0.406× | 39.450 | 47.250 |
| `grep -E 'TODO\|FIXME'` | exact | 5 | 683.390 | 196.011 | 0.287× | 40.300 | 46.200 |
| `branch -a` | exact | 5 | 45.580 | 27.392 | 0.601× | 12.250 | 20.980 |
| `tag --sort=-v:refname` | exact | 5 | 3.904 | 7.611 | 1.950× | 4.550 | 19.520 |
| `for-each-ref` | exact | 5 | 40.425 | 35.543 | 0.879× | 130.470 | 25.830 |
| `rev-list --count HEAD` | exact | 5 | 144.733 | 96.733 | 0.668× | 37.200 | 38.130 |
| `rev-list --first-parent HEAD~50..HEAD` | exact | 5 | 4.110 | 6.339 | 1.542× | 15.250 | 21.820 |
| `merge-base M^1 M^2` | exact | 5 | 3.382 | 9.012 | 2.665× | 8.590 | 20.670 |
| `merge-tree --write-tree M^1 M^2` | exact | 5 | 7.250 | 8.973 | 1.238× | 12.120 | 24.680 |
| `status --porcelain=v1` (dirty) | exact | 5 | 89.251 | 89.438 | 1.002× | 12.140 | 26.580 |
| `diff --stat` (dirty) | exact | 5 | 25.770 | 33.069 | 1.283× | 12.050 | 23.180 |
| `diff --cached --stat` (staged) | exact | 5 | 9.750 | 10.579 | 1.085× | 13.710 | 22.250 |
| `add -A` | state | 5 | 100.740 | 98.192 | 0.975× | 11.640 | 30.730 |
| `commit -qm ledger` | state | 5 | 62.971 | 37.389 | 0.594× | 23.750 | 32.470 |
| `checkout -q --detach HEAD~1` | state | 5 | 62.265 | 78.966 | 1.268× | 77.590 | 42.450 |
| `fetch -q ../sender refs/heads/ledger:refs/heads/ledger` | state | 5 | 149.724 | 69.172 | 0.462× | 138.770 | 21.610 |
| `push -q ../remote.git refs/heads/ledger:refs/heads/ledger` | state | 5 | 188.441 | 117.120 | 0.622× | 139.020 | 22.100 |
| `count-objects -v` | exact | 5 | 4.154 | 6.618 | 1.593× | 4.100 | 10.640 |
| `cat-file --batch-check` | exact | 5 | 58.964 | 173.269 | 2.939× | 84.370 | 13.070 |
| `fast-export HEAD~100..HEAD` | output differs | 3 | 4,392.925 | 3,643.125 | 0.829× | 332.610 | 42.070 |
| `bundle create range.bundle HEAD~100..HEAD` | state | 5 | 543.320 | 354.022 | 0.652× | 256.290 | 205.650 |
| `cherry HEAD~100 HEAD` | exact | 5 | 28.598 | 10.244 | 0.358× | 102.220 | 15.390 |
| `commit-graph write --reachable --changed-paths` | state | 1 | 32,412.602 | 7,829.988 | 0.242× | 1,548.170 | 380.910 |
| `fsck --strict --no-dangling` | exact | 1 | 169,778.790 | 29,794.303 | 0.175× | 2,206.780 | 679.580 |

#### git/git

Merge `M` is `79d7d7515703b66dab75600cf8e65bcd26b32a8b`.

| Command | Parity | Pairs | Git ms | rgit ms | rgit/Git | Git MiB | rgit MiB |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: |
| `status --porcelain=v1` (clean) | exact | 5 | 21.295 | 24.962 | 1.172× | 8.150 | 26.150 |
| `status -uno` | exact | 5 | 12.397 | 14.290 | 1.153× | 7.960 | 26.720 |
| `diff --stat` (clean) | exact | 5 | 11.081 | 15.429 | 1.392× | 5.680 | 23.880 |
| `ls-files` | exact | 5 | 8.194 | 6.459 | 0.788× | 5.250 | 17.290 |
| `log -n 50 --oneline` | exact | 5 | 8.441 | 9.321 | 1.104× | 17.260 | 27.470 |
| `log -n 50 --oneline -- Makefile` | exact | 5 | 21.413 | 39.541 | 1.847× | 32.320 | 42.270 |
| `log --follow -n 20 --oneline -- Makefile` | exact | 5 | 65.930 | 44.151 | 0.670× | 50.510 | 47.870 |
| `show --stat HEAD` | exact | 5 | 5.948 | 9.868 | 1.659× | 11.120 | 30.410 |
| `show --cc M` | exact | 5 | 11.518 | 8.523 | 0.740× | 15.620 | 29.590 |
| `blame Makefile` | exact | 5 | 788.144 | 836.568 | 1.061× | 260.930 | 126.490 |
| `grep -F TODO` | exact | 5 | 95.011 | 43.453 | 0.457× | 11.460 | 27.730 |
| `grep -E 'TODO\|FIXME'` | exact | 5 | 113.049 | 43.873 | 0.388× | 11.620 | 29.050 |
| `branch -a` | exact | 5 | 5.499 | 5.088 | 0.925× | 4.530 | 22.090 |
| `tag --sort=-v:refname` | exact | 5 | 4.824 | 5.644 | 1.170× | 4.710 | 23.130 |
| `for-each-ref` | exact | 5 | 7.849 | 11.649 | 1.484× | 15.480 | 24.900 |
| `rev-list --count HEAD` | exact | 5 | 60.114 | 44.948 | 0.748× | 19.610 | 33.770 |
| `rev-list --first-parent HEAD~50..HEAD` | exact | 5 | 7.548 | 9.201 | 1.219× | 11.320 | 26.610 |
| `merge-base M^1 M^2` | exact | 5 | 6.154 | 9.379 | 1.524× | 10.870 | 27.430 |
| `merge-tree --write-tree M^1 M^2` | exact | 5 | 11.886 | 15.578 | 1.311× | 15.980 | 31.540 |
| `status --porcelain=v1` (dirty) | exact | 5 | 25.676 | 32.323 | 1.259× | 8.220 | 26.930 |
| `diff --stat` (dirty) | exact | 5 | 17.526 | 17.459 | 0.996× | 7.460 | 27.010 |
| `diff --cached --stat` (staged) | exact | 5 | 10.850 | 10.156 | 0.936× | 9.610 | 28.230 |
| `add -A` | state | 5 | 29.537 | 27.859 | 0.943× | 6.710 | 28.470 |
| `commit -qm ledger` | state | 5 | 27.322 | 23.589 | 0.863× | 17.700 | 31.320 |
| `checkout -q --detach HEAD~1` | state | 5 | 36.494 | 47.131 | 1.291× | 19.230 | 27.430 |

#### GitoxideLabs/gitoxide

Merge `M` is `9487bd04c07e04100a7b0ba9641dc00c1be9a990`.

| Command | Parity | Pairs | Git ms | rgit ms | rgit/Git | Git MiB | rgit MiB |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: |
| `status --porcelain=v1` (clean) | exact | 5 | 26.264 | 30.073 | 1.145× | 7.530 | 25.640 |
| `status -uno` | exact | 5 | 12.486 | 269.491 | 21.583× | 8.210 | 61.650 |
| `diff --stat` (clean) | exact | 5 | 8.776 | 12.566 | 1.432× | 5.620 | 24.050 |
| `ls-files` | exact | 5 | 6.117 | 8.121 | 1.328× | 5.300 | 17.650 |
| `log -n 50 --oneline` | exact | 5 | 6.934 | 9.524 | 1.374× | 10.920 | 27.140 |
| `log -n 50 --oneline -- Cargo.toml` | exact | 5 | 14.534 | 22.543 | 1.551× | 19.340 | 34.200 |
| `log --follow -n 20 --oneline -- Cargo.toml` | exact | 5 | 15.064 | 11.904 | 0.790× | 17.960 | 31.400 |
| `show --stat HEAD` | exact | 5 | 11.337 | 8.010 | 0.707× | 14.660 | 29.740 |
| `show --cc M` | exact | 5 | 7.920 | 11.170 | 1.410× | 14.500 | 29.040 |
| `blame Cargo.toml` | exact | 5 | 96.709 | 98.644 | 1.020× | 78.500 | 51.610 |
| `grep -F TODO` | exact | 5 | 163.789 | 94.007 | 0.574× | 39.060 | 54.960 |
| `grep -E 'TODO\|FIXME'` | exact | 5 | 170.613 | 80.875 | 0.474× | 38.490 | 57.780 |
| `branch -a` | exact | 5 | 5.190 | 4.093 | 0.789× | 4.690 | 22.420 |
| `tag --sort=-v:refname` | exact | 5 | 7.330 | 8.869 | 1.210× | 5.380 | 22.940 |
| `for-each-ref` | exact | 5 | 11.880 | 12.573 | 1.058× | 19.240 | 26.020 |
| `rev-list --count HEAD` | exact | 5 | 14.088 | 15.551 | 1.104× | 8.530 | 28.520 |
| `rev-list --first-parent HEAD~50..HEAD` | exact | 5 | 4.460 | 6.377 | 1.430× | 7.130 | 26.110 |
| `merge-base M^1 M^2` | exact | 5 | 7.750 | 7.974 | 1.029× | 6.680 | 25.750 |
| `merge-tree --write-tree M^1 M^2` | exact | 5 | 6.068 | 9.092 | 1.498× | 8.120 | 28.990 |
| `status --porcelain=v1` (dirty) | exact | 5 | 22.335 | 26.163 | 1.171× | 7.510 | 26.590 |
| `diff --stat` (dirty) | exact | 5 | 11.301 | 15.520 | 1.373× | 6.470 | 27.160 |
| `diff --cached --stat` (staged) | exact | 5 | 8.220 | 8.721 | 1.061× | 7.790 | 27.020 |
| `add -A` | state | 5 | 23.084 | 20.793 | 0.901× | 6.070 | 27.940 |
| `commit -qm ledger` | state | 5 | 13.096 | 12.063 | 0.921× | 11.840 | 30.910 |
| `checkout -q --detach HEAD~1` | state | 5 | 15.714 | 15.982 | 1.017× | 13.290 | 27.950 |

### Upstream scorecard

Each ID resolves to the command, input generator and fixture in the runner. The [snapshot](benchmarks/414014e7-linux-x86_64.json) retains per-pair measurements. Both generated profiles include DAG, sparse, and Wave 19 Smart HTTP clone ladders.

#### Linux matrix (72 cases)

| Case | Parity | Pairs | Git ms | rgit ms | rgit/Git | Git MiB | rgit MiB |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: |
| `mega_p9300_fast_export_100` | output differs | 1 | 134,636.769 | 67,756.384 | 0.503× | 1,673.230 | 126.440 |
| `mega_p0001_rev_list_objects_500` | exact | 5 | 519.385 | 679.424 | 1.308× | 738.390 | 83.100 |
| `mega_p5600_bundle_create_100` | state | 3 | 8,059.569 | 5,054.677 | 0.627× | 1,365.500 | 738.550 |
| `mega_p0003_cat_file_batch_check_10k` | exact | 5 | 65.821 | 162.645 | 2.471× | 299.610 | 11.990 |
| `mega_p4200_cherry` | exact | 3 | 1,219.461 | 313.357 | 0.257× | 783.400 | 115.630 |
| `mega_p0001_alternates_walk` | exact | 5 | 157.842 | 163.857 | 1.038× | 98.420 | 117.460 |
| `mega_p4200_pickaxe_literal` | exact | 3 | 8,947.768 | 5,349.465 | 0.598× | 1,217.960 | 690.760 |
| `mega_p5601_clone_tree` | state | 1 | 62,290.454 | 139,290.446 | 2.236× | 3,382.040 | 762.460 |
| `mega_p5601_clone_blob_depth` | state | 5 | 433.148 | 420.423 | 0.971× | 445.360 | 47.430 |
| `mega_p0006_checkout_distant` | state | 1 | 10,923.292 | 28,175.098 | 2.579× | 1,420.500 | 265.480 |
| `mega_p1400_for_each_ref_merged` | exact | 5 | 323.428 | 302.413 | 0.935× | 319.940 | 110.320 |
| `mega_p1400_for_each_ref_no_merged` | exact | 5 | 221.155 | 290.085 | 1.312× | 318.410 | 110.330 |
| `mega_p6030_cold_bisect` | exact | 5 | 261.441 | 232.659 | 0.890× | 102.100 | 123.260 |
| `mega_p4205_combined_range` | exact | 3 | 356.341 | 999.198 | 2.804× | 586.940 | 120.560 |
| `mega_p7820_mac_ere_aws` | exact | 3 | 5,036.765 | 2,762.655 | 0.548× | 992.670 | 324.260 |
| `mega_p3400_mega_renames` | state | 5 | 873.122 | 645.117 | 0.739× | 465.440 | 88.460 |
| `mega_p0001_rev_list_count_head` | exact | 3 | 1,532.081 | 870.523 | 0.568× | 265.260 | 123.480 |
| `mega_p0001_rev_list_first_parent_50` | exact | 5 | 7.818 | 9.578 | 1.225× | 19.430 | 14.690 |
| `mega_p0001_rev_list_count_range` | exact | 5 | 65.903 | 86.385 | 1.311× | 102.420 | 77.440 |
| `mega_p1500_log_date_order_20` | exact | 5 | 40.859 | 8.856 | 0.217× | 103.970 | 16.540 |
| `mega_p1500_rev_list_topo_100` | exact | 5 | 50.741 | 82.885 | 1.633× | 96.590 | 79.410 |
| `mega_p1501_rev_parse_verify` | exact | 5 | 4.785 | 8.752 | 1.829× | 4.180 | 12.930 |
| `mega_p6100_describe_tags` | exact | 5 | 86.334 | 138.064 | 1.599× | 344.290 | 112.510 |
| `mega_p6030_rev_list_bisect` | exact | 5 | 275.956 | 286.452 | 1.038× | 102.020 | 123.790 |
| `mega_p0001_rev_list_objects_100` | exact | 5 | 463.211 | 556.902 | 1.202× | 599.650 | 53.920 |
| `mega_p0002_ls_tree_gpu` | exact | 5 | 74.907 | 91.044 | 1.215× | 332.570 | 20.190 |
| `mega_p1500_topo_tools` | exact | 5 | 218.386 | 191.527 | 0.877× | 547.550 | 104.930 |
| `mega_p6100_linux_describe` | exact | 5 | 153.216 | 190.641 | 1.244× | 183.750 | 81.550 |
| `mega_p6010_merge_base` | exact | 5 | 22.129 | 22.994 | 1.039× | 74.320 | 23.370 |
| `mega_p6010_merge_base_all` | exact | 5 | 23.431 | 20.276 | 0.865× | 74.400 | 23.660 |
| `mega_p6010_merge_tree_write_tree` | exact | 5 | 17.466 | 27.340 | 1.565× | 83.050 | 23.820 |
| `mega_p6011_rev_list_left_right_count` | exact | 5 | 75.538 | 113.614 | 1.504× | 102.020 | 78.910 |
| `mega_p6011_merge_base_independent` | exact | 5 | 24.547 | 27.864 | 1.135× | 83.540 | 26.780 |
| `mega_p6011_all_tags` | exact | 5 | 181.364 | 231.029 | 1.274× | 304.620 | 113.300 |
| `mega_p4205_log_pretty_1000` | exact | 5 | 55.949 | 68.913 | 1.232× | 272.760 | 33.780 |
| `mega_p4209_pickaxe_path` | exact | 5 | 36.692 | 67.563 | 1.841× | 173.790 | 60.300 |
| `mega_p4211_line_log` | exact | 3 | 1,765.730 | 392.752 | 0.222× | 788.750 | 160.950 |
| `mega_p4220_log_grep_ere` | exact | 5 | 30.655 | 38.253 | 1.248× | 143.710 | 22.640 |
| `mega_p4221_log_grep_fixed` | exact | 5 | 26.473 | 26.698 | 1.008× | 102.110 | 19.820 |
| `mega_p8020_log_path_50` | exact | 5 | 60.260 | 113.113 | 1.877× | 257.390 | 109.070 |
| `mega_p8020_blame_hot_path` | exact | 5 | 622.642 | 524.777 | 0.843× | 844.270 | 175.130 |
| `mega_p7821_grep_fixed_head` | exact | 5 | 9.478 | 9.432 | 0.995× | 14.590 | 15.600 |
| `mega_p7820_grep_ere_head` | exact | 5 | 9.098 | 11.246 | 1.236× | 14.070 | 15.960 |
| `mega_p7822_grep_perl_head` | exact | 5 | 8.423 | 13.083 | 1.553× | 14.550 | 15.570 |
| `mega_p4216_follow_linux` | exact | 3 | 14,833.739 | 2,845.759 | 0.192× | 2,707.990 | 167.130 |
| `mega_p4205_linux_numstat` | exact | 5 | 157.679 | 179.660 | 1.139× | 309.080 | 59.580 |
| `mega_p4205_ignore_missing` | exact | 5 | 9.229 | 14.918 | 1.616× | 25.800 | 17.200 |
| `mega_p4205_combined` | exact | 5 | 112.577 | 165.810 | 1.473× | 397.090 | 47.470 |
| `mega_p8020_zig_last` | exact | 5 | 144.846 | 237.615 | 1.640× | 582.500 | 149.340 |
| `mega_p7820_mac_ere` | exact | 5 | 12.664 | 13.325 | 1.052× | 14.400 | 15.790 |
| `mega_p4211_line_full` | exact | 5 | 314.277 | 202.560 | 0.645× | 285.540 | 145.660 |
| `mega_p0009_diff_pathspec` | exact | 5 | 20.519 | 10.648 | 0.519× | 30.290 | 15.400 |
| `mega_p4000_diff_histogram` | exact | 3 | 5,523.483 | 11,863.441 | 2.148× | 759.210 | 273.340 |
| `mega_p4002_diff_color_moved` | output differs | 1 | 184,173.000 | 32,122.206 | 0.174× | 1,016.530 | 400.440 |
| `mega_p0003_cat_file_batch_check_5k` | exact | 5 | 41.642 | 80.315 | 1.929× | 282.190 | 13.320 |
| `mega_p1006_cat_file_batch_all_unordered` | exact | 3 | 22,306.769 | 23,375.942 | 1.048× | 7,236.930 | 714.230 |
| `mega_p1006_cat_sorted` | exact | 3 | 2,963.533 | 1,390.005 | 0.469× | 922.730 | 12.610 |
| `mega_p1450_repo_structure` | exact | 1 | 239,758.760 | 32,633.510 | 0.136× | 14,743.790 | 1,648.790 |
| `mega_p5313_pack_objects_range_50` | output differs | 3 | 4,806.404 | 5,164.368 | 1.074× | 991.230 | 500.930 |
| `mega_p5315_pack_objects_blob_none` | output differs | 3 | 935.769 | 1,099.011 | 1.174× | 688.870 | 342.110 |
| `mega_p1450_verify_pack_stat` | exact | 1 | 515,337.129 | 63,819.909 | 0.124× | 8,037.680 | 1,180.550 |
| `mega_p6300_for_each_ref_all` | exact | 5 | 16.897 | 11.627 | 0.688× | 196.640 | 13.070 |
| `mega_p6300_for_each_ref_tags_top20` | exact | 5 | 24.653 | 19.025 | 0.772× | 197.380 | 14.470 |
| `mega_p0002_ls_files_stage` | exact | 5 | 61.014 | 49.879 | 0.818× | 29.910 | 19.560 |
| `mega_p0005_status_porcelain` | exact | 5 | 193.297 | 185.481 | 0.960× | 30.480 | 27.570 |
| `mega_p0005_status_uno` | exact | 5 | 92.888 | 94.540 | 1.018× | 30.450 | 23.910 |
| `mega_p3010_ls_files_others` | exact | 5 | 142.539 | 244.269 | 1.714× | 30.060 | 39.530 |
| `mega_p4000_diff_files_raw` | exact | 5 | 69.202 | 86.466 | 1.249× | 30.380 | 24.800 |
| `mega_p4000_diff_index_cached` | exact | 5 | 20.737 | 25.178 | 1.214× | 31.610 | 26.120 |
| `mega_p0007_apply_cached_index` | state | 5 | 74.349 | 50.936 | 0.685× | 30.310 | 40.320 |
| `mega_p0090_write_tree_after_apply` | state | 5 | 71.839 | 89.078 | 1.240× | 42.560 | 38.590 |
| `mega_p5300_count_objects_verbose` | exact | 5 | 4.437 | 6.631 | 1.494× | 3.910 | 10.320 |

#### Synthetic medium (101 cases)

| Case | Parity | Pairs | Git ms | rgit ms | rgit/Git | Git MiB | rgit MiB |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: |
| `syn_p0001_first_parent_n1000` | exact | 5 | 12.691 | 9.725 | 0.766× | 5.590 | 20.800 |
| `syn_p1500_date_order_20_n1000` | exact | 5 | 9.394 | 13.289 | 1.415× | 5.800 | 21.620 |
| `syn_p6100_describe_n1000` | exact | 5 | 10.662 | 19.327 | 1.813× | 5.400 | 20.970 |
| `syn_p8020_log_path_10_n1000` | exact | 5 | 8.446 | 17.252 | 2.043× | 6.010 | 22.070 |
| `syn_p8020_last_modified_n1000` | exact | 5 | 13.085 | 24.320 | 1.859× | 5.930 | 20.220 |
| `syn_p8020_go_two_n1000` | exact | 5 | 9.500 | 24.731 | 2.603× | 5.610 | 21.780 |
| `syn_p8020_zig_last_n1000` | exact | 5 | 21.797 | 21.672 | 0.994× | 6.410 | 21.850 |
| `syn_p6010_merge_base_n1000` | exact | 5 | 10.097 | 10.685 | 1.058× | 5.300 | 20.180 |
| `syn_p0001_first_parent_n2000` | exact | 5 | 6.907 | 23.315 | 3.376× | 5.720 | 21.470 |
| `syn_p1500_date_order_20_n2000` | exact | 5 | 10.289 | 19.458 | 1.891× | 6.110 | 21.870 |
| `syn_p6100_describe_n2000` | exact | 5 | 8.304 | 11.828 | 1.424× | 5.540 | 21.110 |
| `syn_p8020_log_path_10_n2000` | exact | 5 | 9.522 | 13.626 | 1.431× | 6.310 | 22.530 |
| `syn_p8020_last_modified_n2000` | exact | 5 | 12.191 | 12.205 | 1.001× | 6.210 | 20.110 |
| `syn_p8020_go_two_n2000` | exact | 5 | 6.810 | 14.388 | 2.113× | 6.020 | 22.800 |
| `syn_p8020_zig_last_n2000` | exact | 5 | 16.847 | 25.203 | 1.496× | 7.260 | 23.030 |
| `syn_p6010_merge_base_n2000` | exact | 5 | 13.569 | 17.551 | 1.293× | 5.440 | 20.360 |
| `syn_p0001_first_parent_n4000` | exact | 5 | 7.597 | 18.358 | 2.416× | 6.020 | 22.180 |
| `syn_p1500_date_order_20_n4000` | exact | 5 | 8.903 | 19.906 | 2.236× | 6.360 | 23.230 |
| `syn_p6100_describe_n4000` | exact | 5 | 8.842 | 23.620 | 2.671× | 5.850 | 22.570 |
| `syn_p8020_log_path_10_n4000` | exact | 5 | 13.845 | 30.154 | 2.178× | 6.680 | 23.910 |
| `syn_p8020_last_modified_n4000` | exact | 5 | 7.739 | 16.310 | 2.108× | 6.390 | 21.360 |
| `syn_p8020_go_two_n4000` | exact | 5 | 9.485 | 23.915 | 2.521× | 6.380 | 23.570 |
| `syn_p8020_zig_last_n4000` | exact | 5 | 31.940 | 50.190 | 1.571× | 8.980 | 25.270 |
| `syn_p6010_merge_base_n4000` | exact | 5 | 6.312 | 14.742 | 2.336× | 5.690 | 21.610 |
| `syn_p0002_ls_files_stage` | exact | 5 | 13.888 | 11.045 | 0.795× | 5.190 | 13.240 |
| `syn_p0005_status` | exact | 5 | 114.820 | 79.056 | 0.689× | 6.880 | 20.890 |
| `syn_p0005_status_uno` | exact | 5 | 88.486 | 50.587 | 0.572× | 6.840 | 20.240 |
| `syn_p0004_status_ignorecase` | exact | 5 | 115.448 | 96.505 | 0.836× | 6.990 | 21.360 |
| `syn_p0100_check_ignore_glob` | exact | 5 | 509.275 | 148.261 | 0.291× | 5.240 | 18.190 |
| `syn_p3010_ls_files_others` | exact | 5 | 22.723 | 46.725 | 2.056× | 5.450 | 16.120 |
| `syn_p7300_clean_dry_run` | exact | 5 | 29.415 | 39.349 | 1.338× | 5.410 | 18.340 |
| `syn_p7810_grep_worktree` | exact | 5 | 144.964 | 40.416 | 0.279× | 6.070 | 18.860 |
| `syn_p7821_grep_fixed` | exact | 5 | 132.556 | 42.370 | 0.320× | 5.980 | 18.440 |
| `syn_p7820_grep_ere` | exact | 5 | 137.015 | 52.267 | 0.381× | 5.770 | 19.700 |
| `syn_p7822_grep_perl` | exact | 5 | 154.862 | 45.970 | 0.297× | 5.990 | 19.320 |
| `syn_p7820_mac_ere` | exact | 5 | 106.772 | 25.699 | 0.241× | 5.710 | 18.380 |
| `syn_p4001_diff_no_index` | exact | 5 | 52.261 | 28.547 | 0.546× | 4.900 | 18.520 |
| `syn_p0007_add_narrow` | state | 5 | 39.235 | 44.245 | 1.128× | 5.910 | 19.500 |
| `syn_p0007_apply_index` | state | 5 | 12.166 | 17.155 | 1.410× | 6.050 | 23.960 |
| `syn_p0090_write_tree` | state | 5 | 15.418 | 27.430 | 1.779× | 5.440 | 22.260 |
| `syn_p0006_checkout_switch` | state | 5 | 515.779 | 405.668 | 0.787× | 7.380 | 36.660 |
| `syn_p7102_reset_hard` | state | 5 | 240.144 | 341.555 | 1.422× | 7.270 | 36.230 |
| `syn_p3400_rebase_linear` | state | 5 | 470.407 | 201.820 | 0.429× | 8.520 | 34.620 |
| `syn_p0008_odb_fsync_add` | state | 5 | 65.685 | 50.882 | 0.775× | 5.900 | 20.550 |
| `syn_p1400_reflog_raw` | exact | 5 | 7.517 | 9.046 | 1.203× | 5.310 | 18.500 |
| `syn_p7300_clean_ignored_target` | exact | 5 | 15.622 | 21.810 | 1.396× | 5.370 | 17.630 |
| `syn_p0002_ls_files` | exact | 5 | 6.413 | 8.733 | 1.362× | 5.170 | 13.260 |
| `syn_p0090_write_tree_cold` | state | 5 | 22.684 | 36.239 | 1.598× | 5.370 | 22.820 |
| `syn_p0005_status_ignored_dirs` | exact | 5 | 78.121 | 51.369 | 0.658× | 7.400 | 20.910 |
| `syn_p0006_vscode_attributes_checkout` | state | 5 | 274.611 | 200.638 | 0.731× | 6.650 | 34.020 |
| `syn_p7810_grep_bre_alternation` | exact | 5 | 87.101 | 34.675 | 0.398× | 5.750 | 19.210 |
| `syn_p4200_log_bre_alternation` | exact | 5 | 4.669 | 10.834 | 2.320× | 5.570 | 21.560 |
| `syn_p5413_push_one_file` | state | 5 | 58.438 | 43.377 | 0.742× | 5.960 | 23.930 |
| `syn_p0002_status_flat_10k` | exact | 5 | 23.406 | 32.895 | 1.405× | 6.720 | 17.250 |
| `syn_p3400_mega_renames` | state | 5 | 71.692 | 94.657 | 1.320× | 6.750 | 29.010 |
| `syn_p2000_set_sparse_index` | state | 5 | 158.274 | 311.688 | 1.969× | 7.770 | 34.250 |
| `syn_p2000_set_non_cone` | state | 5 | 231.699 | 334.542 | 1.444× | 5.580 | 34.450 |
| `syn_p2000_sparse_status_n2000` | exact | 5 | 15.704 | 13.375 | 0.852× | 5.190 | 18.420 |
| `syn_p2000_sparse_diff_n2000` | exact | 5 | 6.090 | 12.928 | 2.123× | 4.850 | 16.060 |
| `syn_p2000_sparse_status_n4000` | exact | 5 | 16.331 | 11.827 | 0.724× | 5.380 | 18.570 |
| `syn_p2000_sparse_diff_n4000` | exact | 5 | 12.144 | 12.933 | 1.065× | 4.880 | 16.080 |
| `syn_p2000_sparse_status_n8000` | exact | 5 | 12.036 | 10.686 | 0.888× | 5.530 | 18.890 |
| `syn_p2000_sparse_diff_n8000` | exact | 5 | 4.057 | 8.125 | 2.003× | 4.820 | 16.260 |
| `syn_p9210_scalar_reconfigure` | state differs | 5 | 17.212 | 8.352 | 0.485× | 2.680 | 14.980 |
| `syn_p6300_count_files` | exact | 5 | 4.932 | 9.491 | 1.924× | 4.700 | 18.340 |
| `syn_p1400_contention_files` | state | 5 | 404.921 | 547.750 | 1.353× | 12.450 | 20.880 |
| `syn_p6300_count_reftable` | exact | 5 | 6.291 | 10.344 | 1.644× | 4.680 | 18.940 |
| `syn_p1400_contention_reftable` | skipped | 1 | 545.758 | 527.571 | — | 12.460 | 24.320 |
| `syn_p0001_reftable_rev_list_all_count` | exact | 5 | 8.400 | 13.266 | 1.579× | 5.830 | 20.090 |
| `syn_p1400_reftable_batch` | state | 5 | 11.568 | 19.688 | 1.702× | 6.210 | 23.560 |
| `syn_p1400_reftable_delete` | state | 5 | 4.472 | 10.788 | 2.412× | 4.520 | 19.140 |
| `syn_p6300_for_each_ref_all` | exact | 5 | 10.448 | 11.424 | 1.093× | 4.740 | 18.900 |
| `syn_p6300_for_each_ref_prefix` | exact | 5 | 6.164 | 9.516 | 1.544× | 4.740 | 18.560 |
| `syn_p1501_rev_parse_ref` | exact | 5 | 5.593 | 8.966 | 1.603× | 4.430 | 17.720 |
| `syn_p1400_update_ref_stdin_files` | state | 5 | 27.426 | 27.473 | 1.002× | 5.410 | 19.550 |
| `syn_p5413_connectivity_push` | state | 5 | 80.136 | 40.493 | 0.505× | 7.140 | 24.410 |
| `syn_p5552_push_hidden_refs` | state | 5 | 60.790 | 41.972 | 0.690× | 6.860 | 24.220 |
| `syn_p5516_push_delete_refspecs` | state | 5 | 374.263 | 42.028 | 0.112× | 6.730 | 22.420 |
| `syn_p5550_fetch_tags` | state | 5 | 60.531 | 15.309 | 0.253× | 8.320 | 20.860 |
| `syn_p1401_reftable_tombstone_scan` | exact | 5 | 4.964 | 12.528 | 2.524× | 4.660 | 19.240 |
| `syn_p1400_update_ref_stdin_reftable` | state | 5 | 6.708 | 11.072 | 1.651× | 5.480 | 20.550 |
| `syn_p1400_packed_delete` | state | 5 | 10.909 | 7.844 | 0.719× | 4.660 | 17.960 |
| `syn_p5310_bitmap_count_objects` | exact | 5 | 5.246 | 8.956 | 1.707× | 5.840 | 19.390 |
| `syn_p5313_pack_objects_bitmap` | exact | 5 | 9.219 | 25.783 | 2.797× | 6.020 | 23.270 |
| `syn_p5315_pack_objects_filter_blob_none` | exact | 5 | 10.550 | 22.957 | 2.176× | 6.040 | 22.480 |
| `syn_p5314_repack_adf` | state | 5 | 113.495 | 167.074 | 1.472× | 8.610 | 36.940 |
| `syn_p5302_index_pack_stdin` | state | 5 | 40.298 | 39.729 | 0.986× | 4.700 | 18.120 |
| `syn_p5601_clone_reference` | state | 5 | 18.172 | 19.331 | 1.064× | 5.780 | 21.810 |
| `syn_p5600_clone_filter_tree0` | state | 5 | 62.637 | 52.754 | 0.842× | 6.020 | 22.690 |
| `syn_p9300_fast_export` | output differs | 5 | 21.690 | 41.912 | 1.932× | 6.820 | 20.180 |
| `syn_p9300_fast_import` | state | 5 | 260.550 | 536.049 | 2.057× | 6.110 | 20.610 |
| `syn_p1006_cat_sorted` | exact | 5 | 9.002 | 11.906 | 1.323× | 4.510 | 16.620 |
| `syn_p1450_repo_structure` | exact | 5 | 19.261 | 28.217 | 1.465× | 7.050 | 18.450 |
| `syn_p5600_clone_http_no_checkout` | state | 5 | 156.508 | 230.140 | 1.470× | 9.020 | 25.500 |
| `syn_p5600_clone_http_checkout` | state | 5 | 154.394 | 228.496 | 1.480× | 8.960 | 26.820 |
| `syn_p5300_count_objects_verbose` | exact | 5 | 11.013 | 10.243 | 0.930× | 4.390 | 15.140 |
| `syn_p5303_many_packs_cat_file` | exact | 5 | 11.657 | 17.478 | 1.499× | 5.050 | 18.230 |
| `syn_p5326_midx_bitmap_count` | exact | 5 | 14.322 | 11.671 | 0.815× | 5.480 | 17.530 |
| `syn_p5326_midx_write_bitmap` | state | 5 | 8.401 | 16.309 | 1.941× | 4.510 | 18.860 |
| `syn_p5332_multi_pack_reuse` | output differs | 5 | 15.760 | 27.541 | 1.748× | 5.780 | 23.150 |
| `syn_p1006_alternate_batch` | exact | 5 | 6.904 | 10.726 | 1.554× | 4.740 | 17.750 |

#### Synthetic wave18 (101 cases)

| Case | Parity | Pairs | Git ms | rgit ms | rgit/Git | Git MiB | rgit MiB |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: |
| `syn_p0001_first_parent_n4000` | exact | 5 | 5.301 | 15.982 | 3.015× | 5.940 | 20.950 |
| `syn_p1500_date_order_20_n4000` | exact | 5 | 8.141 | 23.337 | 2.867× | 6.400 | 22.440 |
| `syn_p6100_describe_n4000` | exact | 5 | 11.358 | 27.786 | 2.446× | 5.850 | 21.740 |
| `syn_p8020_log_path_10_n4000` | exact | 5 | 10.889 | 20.854 | 1.915× | 6.710 | 23.130 |
| `syn_p8020_last_modified_n4000` | exact | 5 | 7.538 | 18.204 | 2.415× | 6.550 | 20.660 |
| `syn_p8020_go_two_n4000` | exact | 5 | 10.239 | 26.394 | 2.578× | 6.440 | 22.790 |
| `syn_p8020_zig_last_n4000` | exact | 5 | 24.003 | 46.490 | 1.937× | 9.060 | 24.610 |
| `syn_p6010_merge_base_n4000` | exact | 5 | 6.195 | 12.591 | 2.032× | 5.730 | 20.460 |
| `syn_p0001_first_parent_n8000` | exact | 5 | 7.704 | 17.670 | 2.294× | 6.190 | 23.220 |
| `syn_p1500_date_order_20_n8000` | exact | 5 | 5.810 | 21.665 | 3.729× | 6.970 | 25.390 |
| `syn_p6100_describe_n8000` | exact | 5 | 4.468 | 14.880 | 3.330× | 6.780 | 24.300 |
| `syn_p8020_log_path_10_n8000` | exact | 5 | 5.520 | 17.204 | 3.117× | 7.350 | 26.250 |
| `syn_p8020_last_modified_n8000` | exact | 5 | 5.025 | 15.588 | 3.102× | 7.090 | 22.160 |
| `syn_p8020_go_two_n8000` | exact | 5 | 4.934 | 23.695 | 4.802× | 7.020 | 24.830 |
| `syn_p8020_zig_last_n8000` | exact | 5 | 29.538 | 54.365 | 1.841× | 12.450 | 29.790 |
| `syn_p6010_merge_base_n8000` | exact | 5 | 3.941 | 12.830 | 3.256× | 6.220 | 22.500 |
| `syn_p0001_first_parent_n16000` | exact | 5 | 7.684 | 14.945 | 1.945× | 6.970 | 23.600 |
| `syn_p1500_date_order_20_n16000` | exact | 5 | 7.773 | 18.753 | 2.413× | 8.270 | 24.910 |
| `syn_p6100_describe_n16000` | exact | 5 | 8.492 | 18.174 | 2.140× | 7.780 | 24.760 |
| `syn_p8020_log_path_10_n16000` | exact | 5 | 7.953 | 15.069 | 1.895× | 8.740 | 26.410 |
| `syn_p8020_last_modified_n16000` | exact | 5 | 7.035 | 15.732 | 2.236× | 8.460 | 24.120 |
| `syn_p8020_go_two_n16000` | exact | 5 | 5.219 | 18.150 | 3.478× | 8.090 | 26.340 |
| `syn_p8020_zig_last_n16000` | exact | 5 | 53.606 | 142.145 | 2.652× | 19.680 | 37.920 |
| `syn_p6010_merge_base_n16000` | exact | 5 | 4.026 | 12.555 | 3.118× | 6.680 | 23.650 |
| `syn_p0002_ls_files_stage` | exact | 5 | 31.779 | 24.262 | 0.763× | 13.220 | 15.950 |
| `syn_p0005_status` | exact | 5 | 112.136 | 102.772 | 0.916× | 13.530 | 27.370 |
| `syn_p0005_status_uno` | exact | 5 | 41.771 | 48.438 | 1.160× | 13.550 | 25.930 |
| `syn_p0004_status_ignorecase` | exact | 5 | 118.790 | 201.529 | 1.697× | 13.530 | 31.030 |
| `syn_p0100_check_ignore_glob` | exact | 3 | 23,265.445 | 808.937 | 0.035× | 13.270 | 22.890 |
| `syn_p3010_ls_files_others` | exact | 5 | 58.179 | 85.464 | 1.469× | 13.250 | 24.440 |
| `syn_p7300_clean_dry_run` | exact | 5 | 55.384 | 75.358 | 1.361× | 13.270 | 22.820 |
| `syn_p7810_grep_worktree` | exact | 5 | 222.304 | 59.166 | 0.266× | 14.080 | 23.710 |
| `syn_p7821_grep_fixed` | exact | 5 | 206.332 | 56.716 | 0.275× | 13.960 | 23.700 |
| `syn_p7820_grep_ere` | exact | 5 | 355.247 | 79.305 | 0.223× | 13.540 | 25.100 |
| `syn_p7822_grep_perl` | exact | 5 | 298.938 | 71.622 | 0.240× | 14.040 | 24.880 |
| `syn_p7820_mac_ere` | exact | 5 | 224.144 | 63.898 | 0.285× | 13.680 | 23.510 |
| `syn_p4001_diff_no_index` | exact | 5 | 19.606 | 11.781 | 0.601× | 4.850 | 17.380 |
| `syn_p0007_add_narrow` | state | 5 | 37.287 | 33.207 | 0.891× | 13.120 | 22.230 |
| `syn_p0007_apply_index` | state | 5 | 29.982 | 35.470 | 1.183× | 13.350 | 32.850 |
| `syn_p0090_write_tree` | state | 5 | 25.708 | 35.539 | 1.382× | 13.180 | 31.840 |
| `syn_p0006_checkout_switch` | state | 3 | 1,742.695 | 1,487.180 | 0.853× | 19.930 | 130.440 |
| `syn_p7102_reset_hard` | state | 3 | 2,299.088 | 1,953.225 | 0.850× | 19.770 | 120.010 |
| `syn_p3400_rebase_linear` | state | 3 | 1,571.489 | 607.846 | 0.387× | 23.920 | 85.660 |
| `syn_p0008_odb_fsync_add` | state | 5 | 76.294 | 62.178 | 0.815× | 13.200 | 26.130 |
| `syn_p1400_reflog_raw` | exact | 5 | 7.668 | 6.899 | 0.900× | 5.370 | 17.510 |
| `syn_p7300_clean_ignored_target` | exact | 5 | 61.744 | 94.716 | 1.534× | 13.320 | 22.910 |
| `syn_p0002_ls_files` | exact | 5 | 16.628 | 17.348 | 1.043× | 13.240 | 15.960 |
| `syn_p0090_write_tree_cold` | state | 5 | 54.123 | 78.362 | 1.448× | 12.380 | 50.180 |
| `syn_p0005_status_ignored_dirs` | exact | 5 | 417.662 | 274.972 | 0.658× | 17.120 | 27.380 |
| `syn_p0006_vscode_attributes_checkout` | state | 3 | 2,445.565 | 2,217.487 | 0.907× | 16.950 | 100.550 |
| `syn_p7810_grep_bre_alternation` | exact | 5 | 507.926 | 129.728 | 0.255× | 13.540 | 24.450 |
| `syn_p4200_log_bre_alternation` | exact | 5 | 5.222 | 13.439 | 2.574× | 6.490 | 22.850 |
| `syn_p5413_push_one_file` | state | 5 | 142.536 | 92.271 | 0.647× | 10.760 | 25.990 |
| `syn_p0002_status_flat_10k` | exact | 5 | 33.238 | 37.648 | 1.133× | 6.710 | 17.130 |
| `syn_p3400_mega_renames` | state | 5 | 311.901 | 290.206 | 0.930× | 9.390 | 35.740 |
| `syn_p2000_set_sparse_index` | state | 5 | 610.754 | 797.061 | 1.305× | 18.960 | 82.270 |
| `syn_p2000_set_non_cone` | state | 5 | 786.858 | 968.446 | 1.231× | 10.520 | 87.840 |
| `syn_p2000_sparse_status_n10000` | exact | 5 | 8.938 | 7.921 | 0.886× | 5.710 | 17.940 |
| `syn_p2000_sparse_diff_n10000` | exact | 5 | 4.891 | 7.381 | 1.509× | 4.850 | 15.760 |
| `syn_p2000_sparse_status_n20000` | exact | 5 | 13.132 | 12.880 | 0.981× | 6.370 | 18.550 |
| `syn_p2000_sparse_diff_n20000` | exact | 5 | 4.119 | 5.546 | 1.346× | 4.940 | 15.540 |
| `syn_p2000_sparse_status_n40000` | exact | 5 | 21.610 | 10.615 | 0.491× | 7.380 | 18.760 |
| `syn_p2000_sparse_diff_n40000` | exact | 5 | 6.886 | 8.261 | 1.200× | 5.010 | 15.930 |
| `syn_p9210_scalar_reconfigure` | state differs | 5 | 19.613 | 7.688 | 0.392× | 2.630 | 14.630 |
| `syn_p6300_count_files` | exact | 5 | 2.942 | 3.581 | 1.217× | 4.850 | 18.350 |
| `syn_p1400_contention_files` | state | 5 | 275.649 | 462.248 | 1.677× | 12.420 | 21.750 |
| `syn_p6300_count_reftable` | exact | 5 | 3.615 | 5.709 | 1.579× | 4.700 | 19.000 |
| `syn_p1400_contention_reftable` | state | 5 | 486.847 | 1,017.750 | 2.090× | 12.460 | 33.940 |
| `syn_p0001_reftable_rev_list_all_count` | exact | 5 | 16.705 | 33.463 | 2.003× | 7.780 | 25.050 |
| `syn_p1400_reftable_batch` | state | 5 | 18.996 | 27.154 | 1.429× | 6.630 | 23.940 |
| `syn_p1400_reftable_delete` | state | 5 | 5.809 | 13.093 | 2.254× | 4.630 | 18.980 |
| `syn_p6300_for_each_ref_all` | exact | 5 | 46.421 | 28.108 | 0.606× | 5.530 | 24.140 |
| `syn_p6300_for_each_ref_prefix` | exact | 5 | 16.876 | 13.554 | 0.803× | 4.840 | 19.210 |
| `syn_p1501_rev_parse_ref` | exact | 5 | 4.676 | 6.719 | 1.437× | 4.730 | 17.840 |
| `syn_p1400_update_ref_stdin_files` | state | 5 | 33.994 | 47.546 | 1.399× | 6.060 | 20.440 |
| `syn_p5413_connectivity_push` | state | 5 | 157.858 | 61.643 | 0.390× | 13.520 | 32.220 |
| `syn_p5552_push_hidden_refs` | state | 5 | 139.977 | 64.581 | 0.461× | 12.450 | 32.120 |
| `syn_p5516_push_delete_refspecs` | state | 3 | 1,152.336 | 56.438 | 0.049× | 12.820 | 32.690 |
| `syn_p5550_fetch_tags` | state | 5 | 147.443 | 33.610 | 0.228× | 17.400 | 30.250 |
| `syn_p1401_reftable_tombstone_scan` | exact | 5 | 6.717 | 8.237 | 1.226× | 4.900 | 19.140 |
| `syn_p1400_update_ref_stdin_reftable` | state | 5 | 7.545 | 11.055 | 1.465× | 5.580 | 21.030 |
| `syn_p1400_packed_delete` | state | 5 | 33.578 | 12.238 | 0.364× | 9.890 | 17.600 |
| `syn_p5310_bitmap_count_objects` | exact | 5 | 8.723 | 20.026 | 2.296× | 7.340 | 24.520 |
| `syn_p5313_pack_objects_bitmap` | exact | 5 | 37.277 | 89.409 | 2.399× | 10.340 | 47.470 |
| `syn_p5315_pack_objects_filter_blob_none` | exact | 5 | 36.972 | 83.187 | 2.250× | 10.330 | 45.180 |
| `syn_p5314_repack_adf` | state | 5 | 365.904 | 546.535 | 1.494× | 24.470 | 145.530 |
| `syn_p5302_index_pack_stdin` | state | 5 | 141.936 | 100.693 | 0.709× | 7.200 | 24.840 |
| `syn_p5601_clone_reference` | state | 5 | 12.256 | 32.714 | 2.669× | 7.340 | 26.880 |
| `syn_p5600_clone_filter_tree0` | state | 5 | 196.351 | 157.072 | 0.800× | 10.940 | 43.890 |
| `syn_p9300_fast_export` | output differs | 5 | 130.803 | 228.965 | 1.750× | 17.160 | 23.930 |
| `syn_p9300_fast_import` | state | 3 | 1,616.237 | 2,977.569 | 1.842× | 15.050 | 26.950 |
| `syn_p1006_cat_sorted` | exact | 5 | 11.206 | 7.070 | 0.631× | 6.610 | 16.800 |
| `syn_p1450_repo_structure` | exact | 5 | 81.470 | 110.774 | 1.360× | 20.230 | 22.940 |
| `syn_p5600_clone_http_no_checkout` | state | 5 | 208.957 | 247.310 | 1.184× | 9.830 | 47.040 |
| `syn_p5600_clone_http_checkout` | state | 5 | 229.351 | 273.330 | 1.192× | 9.810 | 47.580 |
| `syn_p5300_count_objects_verbose` | exact | 5 | 3.374 | 3.705 | 1.098× | 5.260 | 15.480 |
| `syn_p5303_many_packs_cat_file` | exact | 5 | 22.976 | 38.489 | 1.675× | 8.440 | 21.460 |
| `syn_p5326_midx_bitmap_count` | exact | 5 | 6.470 | 7.759 | 1.199× | 7.550 | 18.600 |
| `syn_p5326_midx_write_bitmap` | state | 5 | 10.489 | 10.835 | 1.033× | 5.390 | 20.750 |
| `syn_p5332_multi_pack_reuse` | output differs | 5 | 26.026 | 60.310 | 2.317× | 9.870 | 35.910 |
| `syn_p1006_alternate_batch` | exact | 5 | 4.254 | 11.322 | 2.661× | 5.400 | 21.070 |

### Reproduction

Follow the [full setup and commands](benchmarks/README.md#repeating-a-baseline). With the pinned sources, clones and variables from that setup, the two OSS groups, three matrix profiles and 5-repo full-clone shootout run as follows.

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
for repo in gitoxide git go vscode rust; do
  python3 "$runner" clone-shootout --repo "$root/$repo" --out "$out/shootout_$repo" --rgit "$bin" --git /usr/bin/git
done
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
