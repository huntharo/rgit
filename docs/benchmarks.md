# Local repository and transport benchmarks

## Post-Wave-20 (`4c718fb1`) Real-World OSS & Common-Command Benchmark Ledger

[Snapshot](benchmarks/4c718fb1-linux-x86_64.json) · [Full-clone shootout](benchmarks/4c718fb1-clone-shootout.json) · [Prior Wave-19 snapshot](benchmarks/414014e7-linux-x86_64.json) · [Prior Wave-18 snapshot](benchmarks/b3b12cb0-linux-x86_64.json) · [Schema and reproduction](benchmarks/README.md) · [Upstream coverage](upstream-perf-matrix.md) · [Compatibility](compatibility.md)

**Every major suite now favors rgit (< 1.0× wall time).** Across all 177 OSS comparisons, `rgit` averaged **`0.845×`** wall time (down from `0.956×` in Wave 19 and `0.992×` in Wave 18; verified **`0.847×`**), with **zero `rgit` failures** across all 476 OSS, matrix and clone-shootout comparisons.

**Daily commands crossed below 1.00× (`0.985×` wall, 150/150 verified).** Fixing the Wave 19 `ahead_behind` full-history walk collapsed `status -uno` from `12.544×` to **`1.379×`** (`rust` `76.71× → 1.91×` = 85× faster, `vscode` `63.17× → 1.73×` = 117× faster, `go` `30.36× → 0.92×`). Maintenance dropped from `0.529×` to **`0.360×`** (`24/27` wins, **`0.239×` RSS**), the 72-case `torvalds/linux` matrix dropped from `0.954×` to **`0.853×`** (`33/72` wins, **`0.349×` RSS**), and the full 274-case matrix crossed below 1.00× at **`0.970×`** (`110/273` wins).

**Smart HTTP full-clone shootout swept 23 of 25 cases (`0.335×` wall, `0.642×` RSS, 25/25 `state`).** `rgit` won **5/5** `index-pack` (`0.39×–0.51×`), **5/5** Smart HTTP no-checkout clones (`0.45×–0.71×`; `rust` flipped from `2.46×` to **`0.71×`**), **5/5** Smart HTTP full clones + initial checkout (`0.50×–0.66×`; `rust` `1.71× → 0.62×`), **5/5** `clone --filter=tree:0` (`0.03×–0.05×`, 20×–33× faster), and collapsed `clone --reference` from `21×–691×` down to **`0.68×–1.04×`** (winning `go`, `vscode`, and `rust`).

### Executive summary

The first set of ratios includes every completed comparison, even when outputs differ. The last column counts only matching results. Wins require strictly less wall time. Ratios below 1 favor rgit. Each row in a suite has equal weight, regardless of elapsed time, sample count or presumed command frequency. RSS compares median peaks reported by `wait4`.

| Suite | Attempted | Wins/completed | Wall rgit/Git | RSS rgit/Git | Verified wins/total and wall |
| --- | ---: | ---: | ---: | ---: | ---: |
| Daily commands | 150 | 52/150 | 0.985× | 1.348× | 52/150 at 0.985× |
| Maintenance, transfer and plumbing | 27 | 24/27 | 0.360× | 0.239× | 21/24 at 0.328× |
| All OSS | 177 | 76/177 | 0.845× | 1.035× | 73/174 at 0.847× |
| Linux matrix | 72 | 33/72 | 0.853× | 0.349× | 31/68 at 0.883× |
| Synthetic medium | 101 | 32/100 | 1.085× | 3.161× | 31/97 at 1.082× |
| Synthetic wave18 | 101 | 45/101 | 0.950× | 2.450× | 44/98 at 0.939× |
| Synthetic combined | 202 | 77/201 | 1.015× | 2.781× | 75/195 at 1.008× |
| Full matrix | 274 | 110/273 | 0.970× | 1.609× | 106/263 at 0.974× |
| Smart HTTP clone shootout | 25 | 23/25 | 0.335× | 0.642× | 23/25 at 0.335× |

### Full-clone and first-checkout shootout (5 OSS repositories)

Measured with `scripts/bench_oss_ledger.py clone-shootout` over localhost Smart HTTP v2 against Git 2.56.1 (25/25 `parity=state`; [JSON](benchmarks/4c718fb1-clone-shootout.json)). `torvalds/linux` (`6.38 GiB` pack) was omitted from the 5-case shootout to keep per-trial time under the 1,200 s budget; its full-history `--filter=tree:0` clone is covered in the Linux matrix (`15.5 s` vs `46.7 s`, **`0.332×`**, `state`).

| Repository | `index-pack` | HTTP clone (no checkout) | HTTP clone + checkout | `clone --reference` | `clone --filter=tree:0` |
| --- | ---: | ---: | ---: | ---: | ---: |
| gitoxide | 0.51× (4.97s / 9.73s) | 0.51× (5.71s / 11.12s) | 0.50× (5.34s / 10.65s) | 1.01× (23.5ms / 23.2ms) | 0.04× (0.39s / 9.27s) |
| git | 0.45× (4.76s / 10.68s) | 0.57× (11.28s / 19.62s) | 0.59× (12.07s / 20.39s) | 1.04× (41.5ms / 40.0ms) | 0.05× (0.73s / 16.09s) |
| go | 0.50× (8.51s / 16.93s) | 0.47× (10.23s / 21.94s) | 0.52× (12.07s / 23.15s) | 0.68× (9.4ms / 13.7ms) | 0.04× (0.76s / 19.91s) |
| vscode | 0.46× (23.44s / 51.08s) | 0.45× (30.31s / 68.01s) | 0.66× (43.00s / 65.20s) | 0.72× (40.0ms / 55.9ms) | 0.03× (2.42s / 73.14s) |
| rust | 0.39× (18.27s / 46.35s) | 0.71× (61.77s / 87.33s) | 0.62× (67.10s / 107.49s) | 0.68× (24.7ms / 36.4ms) | 0.03× (2.63s / 96.63s) |

### Daily commands across six repositories

The mix assigns fixed weights without using telemetry. Clean and dirty states are separate observations. All 150/150 daily comparisons matched (`exact` or `state`). `M` is the most recent two-parent merge returned by Git.

| Operation | Wins/completed | Verified | Wall rgit/Git | RSS rgit/Git |
| --- | ---: | ---: | ---: | ---: |
| `status --porcelain=v1` (clean) | 1/6 | 6/6 | 1.372× | 2.018× |
| `status -uno` | 1/6 | 6/6 | 1.379× | 1.860× |
| `diff --stat` (clean) | 0/6 | 6/6 | 1.180× | 2.027× |
| `ls-files` | 0/6 | 6/6 | 1.138× | 1.877× |
| `log -n 50 --oneline` | 3/6 | 6/6 | 1.075× | 0.976× |
| `log -n 50 --oneline -- <path>` | 0/6 | 6/6 | 1.793× | 0.819× |
| `log --follow -n 20 --oneline -- <path>` | 4/6 | 6/6 | 0.705× | 0.601× |
| `show --stat HEAD` | 3/6 | 6/6 | 0.705× | 0.751× |
| `show --cc M` | 3/6 | 6/6 | 0.604× | 0.569× |
| `blame <path>` | 2/6 | 6/6 | 0.967× | 0.480× |
| `grep -F TODO` | 6/6 | 6/6 | 0.386× | 1.339× |
| `grep -E 'TODO\|FIXME'` | 6/6 | 6/6 | 0.277× | 1.306× |
| `branch -a` | 1/6 | 6/6 | 1.021× | 3.345× |
| `tag --sort=-v:refname` | 1/6 | 6/6 | 1.121× | 3.789× |
| `for-each-ref` | 2/6 | 6/6 | 1.501× | 0.616× |
| `rev-list --count HEAD` | 5/6 | 6/6 | 0.651× | 1.140× |
| `rev-list --first-parent HEAD~50..HEAD` | 0/6 | 6/6 | 1.263× | 1.677× |
| `merge-base M^1 M^2` | 0/6 | 6/6 | 1.528× | 1.775× |
| `merge-tree --write-tree M^1 M^2` | 0/6 | 6/6 | 1.398× | 1.371× |
| `status --porcelain=v1` (dirty) | 2/6 | 6/6 | 1.300× | 2.093× |
| `diff --stat` (dirty) | 3/6 | 6/6 | 1.165× | 1.971× |
| `diff --cached --stat` (staged) | 0/6 | 6/6 | 1.186× | 1.701× |
| `add -A` | 1/6 | 6/6 | 1.096× | 2.654× |
| `commit -qm ledger` | 6/6 | 6/6 | 0.711× | 1.306× |
| `checkout -q --detach HEAD~1` | 2/6 | 6/6 | 1.074× | 0.800× |

### Trailing cases, regressions and differences

- **`for-each-ref` regression on `vscode` and `go` (Wave 21 P0)**: `vscode` regressed `0.88× → 3.84×` (`35.5 → 86.6 ms`) and `go` regressed `1.49× → 2.68×` (`11.0 → 12.7 ms`), while `linux` improved (`0.85× → 0.50×`) and `rust` improved (`1.08× → 0.89×`).
- **Small/medium worktree & short-command losses (Wave 21 P0)**: `gitoxide` `status`/`dirty` (`2.33×`/`2.35×`), `diff --stat` (0/6 wins at `1.18×`), `log -n 50 -- <path>` (`1.79×`, 0/6), `merge-base` (`1.53×`, 0/6), `merge-tree` (`1.40×`, 0/6), and `mega_p0006_checkout_distant` (`2.86×`, `18.23 s` vs `6.38 s`) remain the largest daily/Linux losses.
- **Matrix & synthetic regressions to fix in Wave 21**: `linux/mega_p0002_ls_tree_gpu` (`1.22× → 2.48×`), `linux/mega_p1006_cat_file_batch_all_unordered` (`1.05× → 1.34×`), `wave18/syn_p1006_cat_sorted` (`0.63× → 1.54×`), `syn_p5326_midx_bitmap_count` (`1.87×`), `wave18/syn_p1400_reftable_batch` (`1.43× → 2.20×`), and `wave18/syn_p8020_zig_last_*` (`2.34×–2.56×`).
- **Small-repo RSS floor**: `[profile.release]` (`lto = "thin"`, `strip = "symbols"`) shrank the release binary by 41% (`48 → 28.8 MiB`) and lowered daily RSS geomean (`1.458× → 1.348×`), but small-repo min RSS (`15–18 MiB`) still sits above Git (`4–5 MiB`).
- **Remaining parity differences (13 unchanged from Wave 18) and 1 C Git error**: `fast-export` (6), Linux `diff --color-moved` (1), Linux `pack-objects` (2), synthetic `scalar reconfigure` (2), and synthetic `multi_pack_reuse` (2) still differ bytewise. In `medium`, `syn_p1400_contention_reftable` is `skipped` because Git 2.56.1 failed 2/240 concurrent reference locks (`rgit` succeeded 240/240).

### Host and fixtures

All rows use the same locked release build of `4c718fb1e3f8f3ab9fb7b9efd8d719e69fcd64c2` (`rustc 1.100.1 (20ddd0171 2026-11-25)`, `rgit version 0.1.0`, `28,782,912` bytes) and `git version 2.56.1` from `1:2.56.1-0ppa1~ubuntu24.04.1`. The host was an 8-vCPU AMD EPYC x86_64 VM with 16 GiB nominal RAM, Ubuntu 24.04.4 LTS and kernel `7.0.0-44-generic`. All six repositories were pinned to the same HEAD commits as `b3b12cb0` and `414014e7` with standard packs, indexes and changed-path commit graphs.

| Repository | HEAD | Hot path | Commits | Files | Pack MiB |
| --- | --- | --- | ---: | ---: | ---: |
| torvalds/linux | `f69035c81d74` | `init/main.c` | 1,533,532 | 98,464 | 6,376.05 |
| rust-lang/rust | `1ed841bfe850` | `Cargo.lock` | 353,147 | 65,773 | 1,067.61 |
| golang/go | `7e6bb52768a8` | `src/runtime/proc.go` | 69,666 | 16,828 | 474.01 |
| microsoft/vscode | `19d8695c7850` | `package.json` | 174,360 | 21,775 | 1,763.24 |
| git/git | `b8df996a24bc` | `Makefile` | 83,404 | 4,882 | 316.77 |
| GitoxideLabs/gitoxide | `9487bd04c07e` | `Cargo.toml` | 18,383 | 3,903 | 369.09 |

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
| `status --porcelain=v1` | exact | 5 | 146.880 | 158.591 | 1.080× | 30.700 | 33.670 |
| `status -uno` | exact | 5 | 47.626 | 58.037 | 1.219× | 30.710 | 29.880 |
| `diff --stat` | exact | 5 | 47.443 | 50.124 | 1.057× | 30.680 | 27.770 |
| `ls-files` | exact | 5 | 34.005 | 35.081 | 1.032× | 30.300 | 25.510 |
| `log -n 50 --oneline` | exact | 5 | 8.256 | 7.869 | 0.953× | 40.200 | 18.760 |
| `log -n 50 --oneline -- init/main.c` | exact | 5 | 41.683 | 79.497 | 1.907× | 265.610 | 121.960 |
| `log --follow -n 20 --oneline -- init/main.c` | exact | 5 | 588.982 | 152.095 | 0.258× | 571.110 | 123.880 |
| `show --stat HEAD` | exact | 5 | 97.473 | 7.967 | 0.082× | 433.050 | 20.260 |
| `show --cc f69035c81d74357401522b7e4275fa6d7f482a85` | exact | 5 | 107.203 | 9.407 | 0.088× | 432.790 | 19.550 |
| `blame init/main.c` | exact | 3 | 503.156 | 444.395 | 0.883× | 833.200 | 248.770 |
| `grep -F TODO` | exact | 3 | 1,228.448 | 456.092 | 0.371× | 113.840 | 85.200 |
| `grep -E 'TODO\|FIXME'` | exact | 3 | 1,635.925 | 351.248 | 0.215× | 136.960 | 91.480 |
| `branch -a` | exact | 5 | 3.028 | 3.745 | 1.237× | 4.620 | 15.330 |
| `tag --sort=-v:refname` | exact | 5 | 5.691 | 6.791 | 1.193× | 4.730 | 15.600 |
| `for-each-ref` | exact | 5 | 13.932 | 7.023 | 0.504× | 211.040 | 17.350 |
| `rev-list --count HEAD` | exact | 3 | 1,193.839 | 575.621 | 0.482× | 265.360 | 126.380 |
| `rev-list --first-parent HEAD~50..HEAD` | exact | 5 | 4.614 | 6.942 | 1.505× | 19.450 | 17.760 |
| `merge-base f69035c81d74357401522b7e4275fa6d7f482a85^1 f69035c81d74357401522b7e4275fa6d7f482a85^2` | exact | 5 | 7.594 | 10.352 | 1.363× | 74.080 | 25.770 |
| `merge-tree --write-tree f69035c81d74357401522b7e4275fa6d7f482a85^1 f69035c81d74357401522b7e4275fa6d7f482a85^2` | exact | 5 | 15.901 | 16.884 | 1.062× | 84.450 | 26.210 |
| `status --porcelain=v1` | exact | 5 | 133.238 | 98.307 | 0.738× | 30.600 | 33.940 |
| `diff --stat` | exact | 5 | 38.400 | 37.884 | 0.987× | 30.640 | 29.600 |
| `diff --cached --stat` | exact | 5 | 15.578 | 19.397 | 1.245× | 32.410 | 29.670 |
| `add -A` | state | 5 | 180.829 | 185.993 | 1.029× | 30.190 | 48.120 |
| `commit -qm ledger` | state | 5 | 102.285 | 63.075 | 0.617× | 48.540 | 44.050 |
| `checkout -q --detach HEAD~1` | state | 5 | 173.362 | 157.657 | 0.909× | 302.630 | 74.120 |
| `fetch -q ../sender refs/heads/ledger:refs/heads/ledger` | state | 5 | 387.874 | 20.531 | 0.053× | 655.580 | 17.620 |
| `push -q ../remote.git refs/heads/ledger:refs/heads/ledger` | state | 5 | 340.198 | 36.565 | 0.107× | 655.630 | 18.320 |
| `count-objects -v` | exact | 5 | 3.410 | 4.182 | 1.226× | 4.100 | 10.530 |
| `cat-file --batch-check` | exact | 5 | 45.289 | 38.404 | 0.848× | 293.270 | 18.090 |
| `fast-export HEAD~100..HEAD` | output differs | 1 | 149,312.492 | 73,478.706 | 0.492× | 1,561.890 | 119.550 |
| `bundle create range.bundle HEAD~100..HEAD` | state | 3 | 7,030.568 | 4,293.474 | 0.611× | 1,378.780 | 708.190 |
| `cherry v6.1 v6.2` | exact | 3 | 1,196.782 | 266.847 | 0.223× | 812.900 | 117.630 |
| `commit-graph write --reachable --changed-paths` | state | 1 | 162,615.554 | 56,829.873 | 0.349× | 6,574.340 | 1,727.230 |
| `fsck --strict --no-dangling` | exact | 1 | 840,088.400 | 137,564.287 | 0.164× | 8,583.230 | 1,642.390 |

#### rust-lang/rust

Merge `M` is `1ed841bfe850a21e08e4daeba6f4d1da9d17f9cc`.

| Command | Parity | Pairs | Git ms | rgit ms | rgit/Git | Git MiB | rgit MiB |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: |
| `status --porcelain=v1` | exact | 5 | 76.647 | 66.646 | 0.870× | 23.730 | 30.560 |
| `status -uno` | exact | 5 | 22.623 | 43.309 | 1.914× | 38.980 | 50.040 |
| `diff --stat` | exact | 5 | 19.898 | 20.165 | 1.013× | 23.710 | 26.310 |
| `ls-files` | exact | 5 | 16.075 | 16.566 | 1.031× | 23.430 | 23.520 |
| `log -n 50 --oneline` | exact | 5 | 3.508 | 3.555 | 1.013× | 28.380 | 18.950 |
| `log -n 50 --oneline -- Cargo.lock` | exact | 5 | 7.804 | 17.760 | 2.276× | 90.670 | 46.520 |
| `log --follow -n 20 --oneline -- Cargo.lock` | exact | 5 | 21.207 | 21.403 | 1.009× | 121.650 | 52.150 |
| `show --stat HEAD` | exact | 5 | 8.593 | 11.455 | 1.333× | 36.120 | 25.680 |
| `show --cc 1ed841bfe850a21e08e4daeba6f4d1da9d17f9cc` | exact | 5 | 3.862 | 6.792 | 1.759× | 24.990 | 22.080 |
| `blame Cargo.lock` | exact | 3 | 1,468.305 | 1,535.949 | 1.046× | 595.910 | 265.030 |
| `grep -F TODO` | exact | 3 | 335.528 | 90.896 | 0.271× | 31.330 | 47.520 |
| `grep -E 'TODO\|FIXME'` | exact | 5 | 548.850 | 128.815 | 0.235× | 33.600 | 46.980 |
| `branch -a` | exact | 5 | 3.299 | 3.337 | 1.012× | 4.450 | 15.400 |
| `tag --sort=-v:refname` | exact | 5 | 2.849 | 3.754 | 1.318× | 4.400 | 15.550 |
| `for-each-ref` | exact | 5 | 5.555 | 4.930 | 0.887× | 41.240 | 17.600 |
| `rev-list --count HEAD` | exact | 5 | 232.383 | 98.730 | 0.425× | 65.950 | 44.830 |
| `rev-list --first-parent HEAD~50..HEAD` | exact | 5 | 3.874 | 4.816 | 1.243× | 15.520 | 18.160 |
| `merge-base 1ed841bfe850a21e08e4daeba6f4d1da9d17f9cc^1 1ed841bfe850a21e08e4daeba6f4d1da9d17f9cc^2` | exact | 5 | 3.965 | 6.006 | 1.515× | 7.750 | 17.340 |
| `merge-tree --write-tree 1ed841bfe850a21e08e4daeba6f4d1da9d17f9cc^1 1ed841bfe850a21e08e4daeba6f4d1da9d17f9cc^2` | exact | 5 | 3.079 | 4.067 | 1.321× | 9.960 | 17.640 |
| `status --porcelain=v1` | exact | 5 | 137.426 | 131.393 | 0.956× | 23.730 | 31.860 |
| `diff --stat` | exact | 5 | 45.597 | 55.600 | 1.219× | 23.820 | 28.120 |
| `diff --cached --stat` | exact | 5 | 16.141 | 17.881 | 1.108× | 25.540 | 27.030 |
| `add -A` | state | 5 | 170.908 | 160.475 | 0.939× | 23.400 | 41.200 |
| `commit -qm ledger` | state | 5 | 98.146 | 51.279 | 0.522× | 29.850 | 38.330 |
| `checkout -q --detach HEAD~1` | state | 5 | 132.010 | 140.929 | 1.068× | 119.280 | 63.750 |
| `fetch -q ../sender refs/heads/ledger:refs/heads/ledger` | state | 5 | 112.684 | 8.782 | 0.078× | 175.030 | 17.610 |
| `push -q ../remote.git refs/heads/ledger:refs/heads/ledger` | state | 5 | 122.175 | 12.512 | 0.102× | 175.020 | 18.260 |
| `count-objects -v` | exact | 5 | 1.747 | 2.040 | 1.168× | 4.120 | 10.610 |
| `cat-file --batch-check` | exact | 5 | 36.676 | 32.129 | 0.876× | 94.650 | 17.590 |
| `fast-export HEAD~100..HEAD` | output differs | 3 | 22,205.821 | 20,758.361 | 0.935× | 415.310 | 78.030 |
| `bundle create range.bundle HEAD~100..HEAD` | state | 3 | 2,118.909 | 1,293.069 | 0.610× | 481.040 | 381.170 |
| `cherry HEAD~100 HEAD` | exact | 5 | 177.781 | 61.747 | 0.347× | 219.250 | 40.750 |
| `commit-graph write --reachable --changed-paths` | state | 1 | 33,931.780 | 19,562.442 | 0.577× | 1,411.770 | 834.570 |
| `fsck --strict --no-dangling` | exact | 1 | 202,621.903 | 34,861.504 | 0.172× | 1,755.970 | 823.760 |

#### golang/go

Merge `M` is `42d178985de65fbaa31be70dec5b53cda834933e`.

| Command | Parity | Pairs | Git ms | rgit ms | rgit/Git | Git MiB | rgit MiB |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: |
| `status --porcelain=v1` | exact | 5 | 35.179 | 47.878 | 1.361× | 10.140 | 25.020 |
| `status -uno` | exact | 5 | 14.584 | 13.422 | 0.920× | 11.330 | 24.610 |
| `diff --stat` | exact | 5 | 10.819 | 10.957 | 1.013× | 9.070 | 22.280 |
| `ls-files` | exact | 5 | 6.066 | 7.551 | 1.245× | 8.690 | 20.460 |
| `log -n 50 --oneline` | exact | 5 | 4.217 | 4.213 | 0.999× | 16.830 | 21.500 |
| `log -n 50 --oneline -- src/runtime/proc.go` | exact | 5 | 17.434 | 27.701 | 1.589× | 42.990 | 43.410 |
| `log --follow -n 20 --oneline -- src/runtime/proc.go` | exact | 5 | 22.463 | 14.200 | 0.632× | 36.890 | 33.350 |
| `show --stat HEAD` | exact | 5 | 33.589 | 38.286 | 1.140× | 41.440 | 55.100 |
| `show --cc 42d178985de65fbaa31be70dec5b53cda834933e` | exact | 5 | 12.795 | 3.775 | 0.295× | 40.590 | 22.490 |
| `blame src/runtime/proc.go` | exact | 5 | 594.316 | 462.242 | 0.778× | 261.860 | 156.560 |
| `grep -F TODO` | exact | 5 | 166.064 | 52.625 | 0.317× | 21.180 | 36.300 |
| `grep -E 'TODO\|FIXME'` | exact | 5 | 185.559 | 42.687 | 0.230× | 21.300 | 36.210 |
| `branch -a` | exact | 5 | 2.501 | 2.548 | 1.019× | 4.550 | 19.100 |
| `tag --sort=-v:refname` | exact | 5 | 2.521 | 2.640 | 1.047× | 4.430 | 18.690 |
| `for-each-ref` | exact | 5 | 4.734 | 12.691 | 2.681× | 36.060 | 35.550 |
| `rev-list --count HEAD` | exact | 5 | 21.482 | 19.168 | 0.892× | 18.650 | 29.450 |
| `rev-list --first-parent HEAD~50..HEAD` | exact | 5 | 2.767 | 2.935 | 1.061× | 9.800 | 20.950 |
| `merge-base 42d178985de65fbaa31be70dec5b53cda834933e^1 42d178985de65fbaa31be70dec5b53cda834933e^2` | exact | 5 | 2.513 | 4.542 | 1.807× | 10.040 | 23.030 |
| `merge-tree --write-tree 42d178985de65fbaa31be70dec5b53cda834933e^1 42d178985de65fbaa31be70dec5b53cda834933e^2` | exact | 5 | 3.590 | 7.140 | 1.989× | 15.000 | 23.520 |
| `status --porcelain=v1` | exact | 5 | 31.122 | 43.677 | 1.403× | 10.040 | 26.010 |
| `diff --stat` | exact | 5 | 10.327 | 10.256 | 0.993× | 9.630 | 23.520 |
| `diff --cached --stat` | exact | 5 | 6.643 | 6.698 | 1.008× | 11.660 | 24.070 |
| `add -A` | state | 5 | 34.635 | 44.393 | 1.282× | 8.870 | 28.530 |
| `commit -qm ledger` | state | 5 | 20.034 | 15.195 | 0.758× | 26.190 | 28.380 |
| `checkout -q --detach HEAD~1` | state | 5 | 47.427 | 59.892 | 1.263× | 34.450 | 48.180 |

#### microsoft/vscode

Merge `M` is `1cb6dce3936f875891252699a6be69debe3ae0f4`.

| Command | Parity | Pairs | Git ms | rgit ms | rgit/Git | Git MiB | rgit MiB |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: |
| `status --porcelain=v1` | exact | 5 | 52.312 | 68.002 | 1.300× | 12.250 | 27.340 |
| `status -uno` | exact | 5 | 14.293 | 24.699 | 1.728× | 13.660 | 25.950 |
| `diff --stat` | exact | 5 | 11.655 | 15.421 | 1.323× | 12.090 | 24.000 |
| `ls-files` | exact | 5 | 7.181 | 7.544 | 1.051× | 11.770 | 21.730 |
| `log -n 50 --oneline` | exact | 5 | 3.392 | 3.700 | 1.091× | 24.750 | 22.040 |
| `log -n 50 --oneline -- package.json` | exact | 5 | 9.471 | 18.228 | 1.925× | 68.060 | 44.520 |
| `log --follow -n 20 --oneline -- package.json` | exact | 5 | 11.384 | 14.835 | 1.303× | 83.720 | 38.320 |
| `show --stat HEAD` | exact | 5 | 15.132 | 16.533 | 1.093× | 27.210 | 31.720 |
| `show --cc 1cb6dce3936f875891252699a6be69debe3ae0f4` | exact | 5 | 3.214 | 3.015 | 0.938× | 35.520 | 22.890 |
| `blame package.json` | exact | 5 | 305.742 | 332.692 | 1.088× | 480.310 | 196.520 |
| `grep -F TODO` | exact | 5 | 162.827 | 51.875 | 0.319× | 41.000 | 48.580 |
| `grep -E 'TODO\|FIXME'` | exact | 5 | 228.743 | 61.391 | 0.268× | 41.380 | 47.230 |
| `branch -a` | exact | 5 | 26.191 | 11.637 | 0.444× | 12.250 | 22.160 |
| `tag --sort=-v:refname` | exact | 5 | 2.050 | 2.501 | 1.220× | 4.600 | 18.590 |
| `for-each-ref` | exact | 5 | 22.556 | 86.643 | 3.841× | 130.960 | 94.140 |
| `rev-list --count HEAD` | exact | 5 | 93.355 | 48.115 | 0.515× | 37.300 | 37.700 |
| `rev-list --first-parent HEAD~50..HEAD` | exact | 5 | 2.318 | 3.157 | 1.362× | 12.460 | 21.550 |
| `merge-base 1cb6dce3936f875891252699a6be69debe3ae0f4^1 1cb6dce3936f875891252699a6be69debe3ae0f4^2` | exact | 5 | 1.980 | 3.280 | 1.657× | 7.680 | 20.820 |
| `merge-tree --write-tree 1cb6dce3936f875891252699a6be69debe3ae0f4^1 1cb6dce3936f875891252699a6be69debe3ae0f4^2` | exact | 5 | 2.121 | 3.259 | 1.537× | 11.130 | 22.360 |
| `status --porcelain=v1` | exact | 5 | 55.243 | 68.572 | 1.241× | 12.040 | 28.620 |
| `diff --stat` | exact | 5 | 16.907 | 22.360 | 1.323× | 12.120 | 24.780 |
| `diff --cached --stat` | exact | 5 | 5.673 | 7.561 | 1.333× | 13.650 | 25.120 |
| `add -A` | state | 5 | 67.189 | 78.779 | 1.172× | 11.750 | 32.190 |
| `commit -qm ledger` | state | 5 | 23.907 | 16.575 | 0.693× | 23.980 | 31.930 |
| `checkout -q --detach HEAD~1` | state | 5 | 40.795 | 55.824 | 1.368× | 77.130 | 41.540 |
| `fetch -q ../sender refs/heads/ledger:refs/heads/ledger` | state | 5 | 163.684 | 35.084 | 0.214× | 138.710 | 17.260 |
| `push -q ../remote.git refs/heads/ledger:refs/heads/ledger` | state | 5 | 165.652 | 39.322 | 0.237× | 138.810 | 18.340 |
| `count-objects -v` | exact | 5 | 7.681 | 4.676 | 0.609× | 4.020 | 10.620 |
| `cat-file --batch-check` | exact | 5 | 40.874 | 56.740 | 1.388× | 83.890 | 18.350 |
| `fast-export HEAD~100..HEAD` | output differs | 3 | 4,211.157 | 3,875.196 | 0.920× | 327.540 | 40.560 |
| `bundle create range.bundle HEAD~100..HEAD` | state | 5 | 623.775 | 437.309 | 0.701× | 245.810 | 213.770 |
| `cherry HEAD~100 HEAD` | exact | 5 | 51.653 | 21.031 | 0.407× | 102.100 | 16.140 |
| `commit-graph write --reachable --changed-paths` | state | 1 | 35,675.361 | 7,471.704 | 0.209× | 1,723.660 | 448.160 |
| `fsck --strict --no-dangling` | exact | 1 | 141,337.862 | 16,787.808 | 0.119× | 2,339.520 | 675.000 |

#### git/git

Merge `M` is `79d7d7515703b66dab75600cf8e65bcd26b32a8b`.

| Command | Parity | Pairs | Git ms | rgit ms | rgit/Git | Git MiB | rgit MiB |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: |
| `status --porcelain=v1` | exact | 5 | 14.944 | 25.764 | 1.724× | 7.760 | 23.570 |
| `status -uno` | exact | 5 | 10.035 | 12.144 | 1.210× | 7.530 | 23.140 |
| `diff --stat` | exact | 5 | 10.116 | 11.458 | 1.133× | 5.650 | 21.840 |
| `ls-files` | exact | 5 | 4.677 | 7.102 | 1.518× | 5.310 | 18.050 |
| `log -n 50 --oneline` | exact | 5 | 5.329 | 7.997 | 1.501× | 17.090 | 22.070 |
| `log -n 50 --oneline -- Makefile` | exact | 5 | 16.745 | 28.478 | 1.701× | 32.810 | 40.660 |
| `log --follow -n 20 --oneline -- Makefile` | exact | 5 | 41.011 | 31.875 | 0.777× | 51.500 | 44.350 |
| `show --stat HEAD` | exact | 5 | 6.502 | 6.483 | 0.997× | 10.360 | 23.160 |
| `show --cc 79d7d7515703b66dab75600cf8e65bcd26b32a8b` | exact | 5 | 6.948 | 7.637 | 1.099× | 15.670 | 23.410 |
| `blame Makefile` | exact | 5 | 674.481 | 678.938 | 1.007× | 261.210 | 136.160 |
| `grep -F TODO` | exact | 5 | 87.720 | 46.591 | 0.531× | 12.700 | 23.290 |
| `grep -E 'TODO\|FIXME'` | exact | 5 | 97.152 | 27.530 | 0.283× | 11.420 | 23.670 |
| `branch -a` | exact | 5 | 5.349 | 9.630 | 1.800× | 4.660 | 18.980 |
| `tag --sort=-v:refname` | exact | 5 | 4.375 | 4.803 | 1.098× | 4.610 | 19.010 |
| `for-each-ref` | exact | 5 | 4.918 | 8.075 | 1.642× | 15.560 | 21.590 |
| `rev-list --count HEAD` | exact | 5 | 32.390 | 23.821 | 0.735× | 19.760 | 29.060 |
| `rev-list --first-parent HEAD~50..HEAD` | exact | 5 | 4.352 | 5.418 | 1.245× | 10.700 | 21.290 |
| `merge-base 79d7d7515703b66dab75600cf8e65bcd26b32a8b^1 79d7d7515703b66dab75600cf8e65bcd26b32a8b^2` | exact | 5 | 6.677 | 11.681 | 1.749× | 10.820 | 23.250 |
| `merge-tree --write-tree 79d7d7515703b66dab75600cf8e65bcd26b32a8b^1 79d7d7515703b66dab75600cf8e65bcd26b32a8b^2` | exact | 5 | 8.019 | 13.006 | 1.622× | 16.000 | 24.920 |
| `status --porcelain=v1` | exact | 5 | 16.240 | 27.084 | 1.668× | 7.790 | 24.440 |
| `diff --stat` | exact | 5 | 14.706 | 13.585 | 0.924× | 7.510 | 23.030 |
| `diff --cached --stat` | exact | 5 | 8.139 | 8.819 | 1.084× | 9.130 | 22.850 |
| `add -A` | state | 5 | 21.910 | 23.779 | 1.085× | 6.730 | 24.470 |
| `commit -qm ledger` | state | 5 | 17.892 | 16.122 | 0.901× | 17.240 | 25.400 |
| `checkout -q --detach HEAD~1` | state | 5 | 18.478 | 16.412 | 0.888× | 18.510 | 26.150 |

#### GitoxideLabs/gitoxide

Merge `M` is `9487bd04c07e04100a7b0ba9641dc00c1be9a990`.

| Command | Parity | Pairs | Git ms | rgit ms | rgit/Git | Git MiB | rgit MiB |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: |
| `status --porcelain=v1` | exact | 5 | 11.500 | 26.774 | 2.328× | 7.960 | 22.750 |
| `status -uno` | exact | 5 | 6.064 | 9.274 | 1.529× | 8.860 | 23.130 |
| `diff --stat` | exact | 5 | 4.370 | 7.262 | 1.662× | 5.670 | 20.770 |
| `ls-files` | exact | 5 | 3.511 | 3.613 | 1.029× | 5.250 | 18.360 |
| `log -n 50 --oneline` | exact | 5 | 4.302 | 4.201 | 0.977× | 11.820 | 22.340 |
| `log -n 50 --oneline -- Cargo.toml` | exact | 5 | 8.631 | 12.699 | 1.471× | 19.490 | 30.400 |
| `log --follow -n 20 --oneline -- Cargo.toml` | exact | 5 | 11.037 | 8.129 | 0.737× | 18.160 | 25.840 |
| `show --stat HEAD` | exact | 5 | 4.729 | 4.284 | 0.906× | 14.370 | 22.430 |
| `show --cc 9487bd04c07e04100a7b0ba9641dc00c1be9a990` | exact | 5 | 4.415 | 4.563 | 1.034× | 14.120 | 22.500 |
| `blame Cargo.toml` | exact | 5 | 77.290 | 80.457 | 1.041× | 78.420 | 56.900 |
| `grep -F TODO` | exact | 5 | 83.373 | 50.771 | 0.609× | 40.590 | 55.240 |
| `grep -E 'TODO\|FIXME'` | exact | 5 | 95.110 | 48.505 | 0.510× | 41.970 | 55.500 |
| `branch -a` | exact | 5 | 4.399 | 4.879 | 1.109× | 4.770 | 18.800 |
| `tag --sort=-v:refname` | exact | 5 | 7.641 | 6.860 | 0.898× | 5.370 | 19.390 |
| `for-each-ref` | exact | 5 | 9.174 | 13.892 | 1.514× | 19.460 | 30.850 |
| `rev-list --count HEAD` | exact | 5 | 10.941 | 12.051 | 1.101× | 8.450 | 24.360 |
| `rev-list --first-parent HEAD~50..HEAD` | exact | 5 | 3.601 | 4.337 | 1.204× | 7.580 | 21.470 |
| `merge-base 9487bd04c07e04100a7b0ba9641dc00c1be9a990^1 9487bd04c07e04100a7b0ba9641dc00c1be9a990^2` | exact | 5 | 3.471 | 4.087 | 1.177× | 6.890 | 20.700 |
| `merge-tree --write-tree 9487bd04c07e04100a7b0ba9641dc00c1be9a990^1 9487bd04c07e04100a7b0ba9641dc00c1be9a990^2` | exact | 5 | 4.292 | 4.601 | 1.072× | 9.050 | 22.240 |
| `status --porcelain=v1` | exact | 5 | 17.157 | 40.341 | 2.351× | 7.950 | 23.230 |
| `diff --stat` | exact | 5 | 6.360 | 10.905 | 1.715× | 6.580 | 22.090 |
| `diff --cached --stat` | exact | 5 | 4.976 | 6.909 | 1.388× | 8.350 | 21.960 |
| `add -A` | state | 5 | 16.378 | 18.002 | 1.099× | 6.340 | 24.630 |
| `commit -qm ledger` | state | 5 | 14.411 | 12.204 | 0.847× | 12.660 | 25.370 |
| `checkout -q --detach HEAD~1` | state | 5 | 19.024 | 19.623 | 1.031× | 13.820 | 25.960 |

### Upstream scorecard

Each ID resolves to the command, input generator and fixture in the runner. The [snapshot](benchmarks/4c718fb1-linux-x86_64.json) retains per-pair measurements. Both generated profiles include DAG, sparse, and Smart HTTP clone ladders.

#### Linux matrix (72 cases)

| Case | Parity | Pairs | Git ms | rgit ms | rgit/Git | Git MiB | rgit MiB |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: |
| `mega_p9300_fast_export_100` | output differs | 1 | 107,801.299 | 44,871.627 | 0.416× | 1,554.660 | 122.540 |
| `mega_p0001_rev_list_objects_500` | exact | 5 | 369.336 | 472.085 | 1.278× | 728.610 | 79.380 |
| `mega_p5600_bundle_create_100` | state | 3 | 6,553.995 | 3,624.847 | 0.553× | 1,394.630 | 704.560 |
| `mega_p0003_cat_file_batch_check_10k` | exact | 5 | 53.971 | 67.303 | 1.247× | 299.440 | 18.110 |
| `mega_p4200_cherry` | exact | 3 | 1,078.069 | 202.619 | 0.188× | 817.330 | 117.270 |
| `mega_p0001_alternates_walk` | exact | 5 | 96.721 | 136.267 | 1.409× | 98.410 | 117.390 |
| `mega_p4200_pickaxe_literal` | exact | 3 | 8,151.487 | 3,608.616 | 0.443× | 1,208.040 | 719.850 |
| `mega_p5601_clone_tree` | state | 1 | 46,660.949 | 15,513.341 | 0.332× | 3,528.200 | 919.940 |
| `mega_p5601_clone_blob_depth` | state | 5 | 377.442 | 311.478 | 0.825× | 448.230 | 38.370 |
| `mega_p0006_checkout_distant` | state | 3 | 6,377.210 | 18,229.410 | 2.859× | 1,516.110 | 727.380 |
| `mega_p1400_for_each_ref_merged` | exact | 5 | 193.135 | 214.306 | 1.110× | 317.190 | 127.000 |
| `mega_p1400_for_each_ref_no_merged` | exact | 5 | 183.806 | 172.788 | 0.940× | 315.660 | 126.690 |
| `mega_p6030_cold_bisect` | exact | 5 | 219.420 | 186.838 | 0.852× | 103.020 | 124.020 |
| `mega_p4205_combined_range` | exact | 5 | 252.523 | 708.024 | 2.804× | 591.880 | 172.760 |
| `mega_p7820_mac_ere_aws` | exact | 3 | 3,619.290 | 1,905.711 | 0.527× | 1,036.350 | 461.420 |
| `mega_p3400_mega_renames` | state | 5 | 408.263 | 288.049 | 0.706× | 467.400 | 87.000 |
| `mega_p0001_rev_list_count_head` | exact | 5 | 1,108.298 | 434.678 | 0.392× | 265.250 | 124.190 |
| `mega_p0001_rev_list_first_parent_50` | exact | 5 | 2.885 | 3.934 | 1.364× | 19.480 | 14.610 |
| `mega_p0001_rev_list_count_range` | exact | 5 | 36.057 | 41.640 | 1.155× | 102.530 | 77.210 |
| `mega_p1500_log_date_order_20` | exact | 5 | 13.636 | 3.710 | 0.272× | 104.390 | 15.680 |
| `mega_p1500_rev_list_topo_100` | exact | 5 | 24.514 | 38.886 | 1.586× | 96.680 | 79.310 |
| `mega_p1501_rev_parse_verify` | exact | 5 | 1.673 | 2.671 | 1.597× | 4.310 | 12.980 |
| `mega_p6100_describe_tags` | exact | 5 | 44.462 | 74.289 | 1.671× | 370.050 | 113.390 |
| `mega_p6030_rev_list_bisect` | exact | 5 | 198.948 | 139.552 | 0.701× | 103.030 | 124.110 |
| `mega_p0001_rev_list_objects_100` | exact | 5 | 282.615 | 304.517 | 1.077× | 585.320 | 53.800 |
| `mega_p0002_ls_tree_gpu` | exact | 5 | 40.122 | 99.423 | 2.478× | 334.510 | 114.770 |
| `mega_p1500_topo_tools` | exact | 5 | 154.112 | 108.593 | 0.705× | 549.280 | 104.740 |
| `mega_p6100_linux_describe` | exact | 5 | 110.985 | 115.147 | 1.038× | 190.620 | 82.200 |
| `mega_p6010_merge_base` | exact | 5 | 5.301 | 7.032 | 1.327× | 74.360 | 22.650 |
| `mega_p6010_merge_base_all` | exact | 5 | 4.698 | 6.310 | 1.343× | 74.340 | 22.460 |
| `mega_p6010_merge_tree_write_tree` | exact | 5 | 5.928 | 8.359 | 1.410× | 83.220 | 23.280 |
| `mega_p6011_rev_list_left_right_count` | exact | 5 | 35.584 | 50.752 | 1.426× | 101.860 | 78.910 |
| `mega_p6011_merge_base_independent` | exact | 5 | 7.458 | 11.131 | 1.492× | 83.790 | 26.580 |
| `mega_p6011_all_tags` | exact | 5 | 92.960 | 106.486 | 1.146× | 307.980 | 113.430 |
| `mega_p4205_log_pretty_1000` | exact | 5 | 30.591 | 35.212 | 1.151× | 275.070 | 33.030 |
| `mega_p4209_pickaxe_path` | exact | 5 | 22.267 | 34.975 | 1.571× | 175.730 | 62.210 |
| `mega_p4211_line_log` | exact | 3 | 1,055.245 | 204.471 | 0.194× | 791.840 | 172.600 |
| `mega_p4220_log_grep_ere` | exact | 5 | 18.158 | 21.370 | 1.177× | 145.750 | 22.470 |
| `mega_p4221_log_grep_fixed` | exact | 5 | 13.531 | 11.414 | 0.844× | 103.390 | 19.870 |
| `mega_p8020_log_path_50` | exact | 5 | 28.557 | 60.176 | 2.107× | 256.410 | 119.280 |
| `mega_p8020_blame_hot_path` | exact | 5 | 490.176 | 466.051 | 0.951× | 822.660 | 231.820 |
| `mega_p7821_grep_fixed_head` | exact | 5 | 7.782 | 11.074 | 1.423× | 14.450 | 15.590 |
| `mega_p7820_grep_ere_head` | exact | 5 | 5.123 | 4.550 | 0.888× | 13.970 | 15.610 |
| `mega_p7822_grep_perl_head` | exact | 5 | 10.661 | 7.516 | 0.705× | 14.430 | 15.670 |
| `mega_p4216_follow_linux` | exact | 3 | 11,765.128 | 1,802.950 | 0.153× | 2,715.450 | 177.830 |
| `mega_p4205_linux_numstat` | exact | 5 | 123.692 | 134.861 | 1.090× | 310.480 | 71.510 |
| `mega_p4205_ignore_missing` | exact | 5 | 9.277 | 10.603 | 1.143× | 25.920 | 17.760 |
| `mega_p4205_combined` | exact | 5 | 79.285 | 110.105 | 1.389× | 393.270 | 60.080 |
| `mega_p8020_zig_last` | exact | 5 | 115.351 | 160.262 | 1.389× | 582.950 | 150.530 |
| `mega_p7820_mac_ere` | exact | 5 | 10.129 | 9.212 | 0.909× | 14.100 | 15.970 |
| `mega_p4211_line_full` | exact | 5 | 236.447 | 147.100 | 0.622× | 284.340 | 153.380 |
| `mega_p0009_diff_pathspec` | exact | 5 | 11.565 | 4.740 | 0.410× | 30.250 | 15.260 |
| `mega_p4000_diff_histogram` | exact | 3 | 5,060.839 | 1,744.006 | 0.345× | 766.460 | 353.110 |
| `mega_p4002_diff_color_moved` | output differs | 1 | 155,608.051 | 14,928.312 | 0.096× | 1,024.320 | 505.110 |
| `mega_p0003_cat_file_batch_check_5k` | exact | 5 | 29.322 | 19.699 | 0.672× | 283.590 | 18.300 |
| `mega_p1006_cat_file_batch_all_unordered` | exact | 3 | 21,096.373 | 28,236.831 | 1.338× | 7,240.950 | 713.620 |
| `mega_p1006_cat_sorted` | exact | 3 | 3,527.717 | 2,753.806 | 0.781× | 922.850 | 11.790 |
| `mega_p1450_repo_structure` | exact | 1 | 232,774.027 | 31,847.770 | 0.137× | 15,108.910 | 1,650.310 |
| `mega_p5313_pack_objects_range_50` | output differs | 3 | 4,720.034 | 5,000.749 | 1.059× | 1,016.280 | 519.500 |
| `mega_p5315_pack_objects_blob_none` | output differs | 3 | 760.131 | 873.199 | 1.149× | 685.810 | 343.190 |
| `mega_p1450_verify_pack_stat` | exact | 1 | 432,240.765 | 65,977.159 | 0.153× | 8,046.520 | 1,197.970 |
| `mega_p6300_for_each_ref_all` | exact | 5 | 23.360 | 12.360 | 0.529× | 199.810 | 13.770 |
| `mega_p6300_for_each_ref_tags_top20` | exact | 5 | 23.403 | 21.035 | 0.899× | 200.610 | 15.020 |
| `mega_p0002_ls_files_stage` | exact | 5 | 80.852 | 59.212 | 0.732× | 30.000 | 22.260 |
| `mega_p0005_status_porcelain` | exact | 5 | 171.682 | 196.376 | 1.144× | 30.290 | 30.200 |
| `mega_p0005_status_uno` | exact | 5 | 68.782 | 76.321 | 1.110× | 30.370 | 26.070 |
| `mega_p3010_ls_files_others` | exact | 5 | 109.200 | 202.389 | 1.853× | 30.110 | 42.050 |
| `mega_p4000_diff_files_raw` | exact | 5 | 49.864 | 63.714 | 1.278× | 30.460 | 25.280 |
| `mega_p4000_diff_index_cached` | exact | 5 | 13.804 | 19.482 | 1.411× | 31.480 | 26.520 |
| `mega_p0007_apply_cached_index` | state | 5 | 74.987 | 69.473 | 0.926× | 30.290 | 39.770 |
| `mega_p0090_write_tree_after_apply` | state | 5 | 69.733 | 73.060 | 1.048× | 42.730 | 39.080 |
| `mega_p5300_count_objects_verbose` | exact | 5 | 4.107 | 5.247 | 1.278× | 4.050 | 10.510 |

#### Synthetic medium (101 cases)

| Case | Parity | Pairs | Git ms | rgit ms | rgit/Git | Git MiB | rgit MiB |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: |
| `syn_p0001_first_parent_n1000` | exact | 5 | 5.565 | 8.309 | 1.493× | 5.670 | 17.120 |
| `syn_p1500_date_order_20_n1000` | exact | 5 | 4.941 | 8.075 | 1.634× | 5.800 | 18.150 |
| `syn_p6100_describe_n1000` | exact | 5 | 4.259 | 4.868 | 1.143× | 5.400 | 18.080 |
| `syn_p8020_log_path_10_n1000` | exact | 5 | 7.717 | 8.691 | 1.126× | 6.010 | 18.280 |
| `syn_p8020_last_modified_n1000` | exact | 5 | 3.385 | 6.563 | 1.939× | 5.860 | 17.560 |
| `syn_p8020_go_two_n1000` | exact | 5 | 4.142 | 7.762 | 1.874× | 5.690 | 17.650 |
| `syn_p8020_zig_last_n1000` | exact | 5 | 7.907 | 14.504 | 1.834× | 6.380 | 19.020 |
| `syn_p6010_merge_base_n1000` | exact | 5 | 4.493 | 5.434 | 1.209× | 5.390 | 16.570 |
| `syn_p0001_first_parent_n2000` | exact | 5 | 3.510 | 3.624 | 1.032× | 5.820 | 17.640 |
| `syn_p1500_date_order_20_n2000` | exact | 5 | 3.851 | 6.145 | 1.596× | 6.160 | 17.980 |
| `syn_p6100_describe_n2000` | exact | 5 | 3.893 | 4.869 | 1.251× | 5.640 | 18.220 |
| `syn_p8020_log_path_10_n2000` | exact | 5 | 4.670 | 5.358 | 1.147× | 6.310 | 17.960 |
| `syn_p8020_last_modified_n2000` | exact | 5 | 3.568 | 5.058 | 1.418× | 6.240 | 17.660 |
| `syn_p8020_go_two_n2000` | exact | 5 | 2.523 | 3.341 | 1.324× | 6.070 | 17.960 |
| `syn_p8020_zig_last_n2000` | exact | 5 | 9.147 | 17.382 | 1.900× | 7.320 | 19.250 |
| `syn_p6010_merge_base_n2000` | exact | 5 | 5.311 | 5.450 | 1.026× | 5.510 | 16.620 |
| `syn_p0001_first_parent_n4000` | exact | 5 | 2.181 | 3.475 | 1.593× | 6.150 | 17.300 |
| `syn_p1500_date_order_20_n4000` | exact | 5 | 3.005 | 3.167 | 1.054× | 6.340 | 18.030 |
| `syn_p6100_describe_n4000` | exact | 5 | 3.711 | 6.755 | 1.820× | 6.020 | 18.470 |
| `syn_p8020_log_path_10_n4000` | exact | 5 | 3.519 | 5.208 | 1.480× | 6.730 | 18.210 |
| `syn_p8020_last_modified_n4000` | exact | 5 | 4.918 | 4.909 | 0.998× | 6.530 | 17.840 |
| `syn_p8020_go_two_n4000` | exact | 5 | 4.400 | 5.930 | 1.348× | 6.440 | 17.700 |
| `syn_p8020_zig_last_n4000` | exact | 5 | 11.458 | 23.429 | 2.045× | 9.050 | 20.920 |
| `syn_p6010_merge_base_n4000` | exact | 5 | 3.009 | 5.065 | 1.683× | 5.620 | 16.490 |
| `syn_p0002_ls_files_stage` | exact | 5 | 5.448 | 4.492 | 0.825× | 5.240 | 14.020 |
| `syn_p0005_status` | exact | 5 | 37.713 | 38.938 | 1.032× | 6.990 | 18.470 |
| `syn_p0005_status_uno` | exact | 5 | 24.955 | 27.279 | 1.093× | 6.800 | 18.870 |
| `syn_p0004_status_ignorecase` | exact | 5 | 40.149 | 34.462 | 0.858× | 7.090 | 18.960 |
| `syn_p0100_check_ignore_glob` | exact | 5 | 270.507 | 48.666 | 0.180× | 5.340 | 16.590 |
| `syn_p3010_ls_files_others` | exact | 5 | 9.494 | 14.167 | 1.492× | 5.520 | 16.610 |
| `syn_p7300_clean_dry_run` | exact | 5 | 6.842 | 10.168 | 1.486× | 5.450 | 16.520 |
| `syn_p7810_grep_worktree` | exact | 5 | 70.240 | 21.875 | 0.311× | 6.060 | 16.780 |
| `syn_p7821_grep_fixed` | exact | 5 | 37.489 | 17.917 | 0.478× | 5.960 | 16.950 |
| `syn_p7820_grep_ere` | exact | 5 | 68.227 | 23.758 | 0.348× | 5.790 | 17.330 |
| `syn_p7822_grep_perl` | exact | 5 | 75.721 | 22.266 | 0.294× | 6.000 | 17.130 |
| `syn_p7820_mac_ere` | exact | 5 | 35.922 | 21.675 | 0.603× | 5.880 | 16.530 |
| `syn_p4001_diff_no_index` | exact | 5 | 14.949 | 9.694 | 0.648× | 4.770 | 16.200 |
| `syn_p0007_add_narrow` | state | 5 | 16.335 | 19.916 | 1.219× | 6.020 | 18.840 |
| `syn_p0007_apply_index` | state | 5 | 5.649 | 7.712 | 1.365× | 5.990 | 20.490 |
| `syn_p0090_write_tree` | state | 5 | 5.300 | 7.535 | 1.422× | 5.490 | 19.700 |
| `syn_p0006_checkout_switch` | state | 5 | 144.212 | 168.200 | 1.166× | 7.480 | 34.540 |
| `syn_p7102_reset_hard` | state | 5 | 187.560 | 105.602 | 0.563× | 7.250 | 32.600 |
| `syn_p3400_rebase_linear` | state | 5 | 279.490 | 86.234 | 0.309× | 8.640 | 28.170 |
| `syn_p0008_odb_fsync_add` | state | 5 | 31.497 | 25.399 | 0.806× | 5.990 | 19.200 |
| `syn_p1400_reflog_raw` | exact | 5 | 2.727 | 3.569 | 1.309× | 5.310 | 16.270 |
| `syn_p7300_clean_ignored_target` | exact | 5 | 7.317 | 11.007 | 1.504× | 5.370 | 16.080 |
| `syn_p0002_ls_files` | exact | 5 | 3.906 | 3.542 | 0.907× | 5.300 | 14.000 |
| `syn_p0090_write_tree_cold` | state | 5 | 6.756 | 11.876 | 1.758× | 5.460 | 20.420 |
| `syn_p0005_status_ignored_dirs` | exact | 5 | 32.813 | 27.202 | 0.829× | 7.550 | 18.890 |
| `syn_p0006_vscode_attributes_checkout` | state | 5 | 146.548 | 142.484 | 0.972× | 6.610 | 30.100 |
| `syn_p7810_grep_bre_alternation` | exact | 5 | 48.240 | 16.598 | 0.344× | 5.720 | 17.340 |
| `syn_p4200_log_bre_alternation` | exact | 5 | 3.730 | 4.503 | 1.207× | 5.750 | 18.300 |
| `syn_p5413_push_one_file` | state | 5 | 33.856 | 30.803 | 0.910× | 6.110 | 20.260 |
| `syn_p0002_status_flat_10k` | exact | 5 | 14.936 | 13.323 | 0.892× | 6.770 | 17.820 |
| `syn_p3400_mega_renames` | state | 5 | 44.580 | 62.618 | 1.405× | 7.160 | 24.530 |
| `syn_p2000_set_sparse_index` | state | 5 | 100.056 | 184.554 | 1.845× | 8.070 | 30.020 |
| `syn_p2000_set_non_cone` | state | 5 | 131.115 | 182.858 | 1.395× | 5.560 | 30.750 |
| `syn_p2000_sparse_status_n2000` | exact | 5 | 5.301 | 7.505 | 1.416× | 5.380 | 17.390 |
| `syn_p2000_sparse_diff_n2000` | exact | 5 | 4.677 | 7.053 | 1.508× | 4.880 | 15.620 |
| `syn_p2000_sparse_status_n4000` | exact | 5 | 3.995 | 4.006 | 1.003× | 5.420 | 17.270 |
| `syn_p2000_sparse_diff_n4000` | exact | 5 | 2.891 | 3.515 | 1.216× | 4.890 | 15.670 |
| `syn_p2000_sparse_status_n8000` | exact | 5 | 7.083 | 5.156 | 0.728× | 5.560 | 16.840 |
| `syn_p2000_sparse_diff_n8000` | exact | 5 | 3.519 | 4.066 | 1.155× | 4.890 | 15.650 |
| `syn_p9210_scalar_reconfigure` | state differs | 5 | 6.997 | 3.978 | 0.569× | 2.680 | 14.350 |
| `syn_p6300_count_files` | exact | 5 | 3.371 | 4.330 | 1.284× | 4.780 | 16.360 |
| `syn_p1400_contention_files` | state | 5 | 287.637 | 399.641 | 1.389× | 12.480 | 19.770 |
| `syn_p6300_count_reftable` | exact | 5 | 5.052 | 5.813 | 1.151× | 4.700 | 17.520 |
| `syn_p1400_contention_reftable` | skipped | 2 | 507.591 | 684.219 | — | 12.495 | 22.645 |
| `syn_p0001_reftable_rev_list_all_count` | exact | 5 | 9.861 | 16.269 | 1.650× | 5.910 | 19.250 |
| `syn_p1400_reftable_batch` | state | 5 | 13.790 | 27.253 | 1.976× | 6.200 | 21.710 |
| `syn_p1400_reftable_delete` | state | 5 | 4.256 | 6.302 | 1.481× | 4.650 | 17.990 |
| `syn_p6300_for_each_ref_all` | exact | 5 | 10.276 | 10.693 | 1.041× | 4.810 | 17.350 |
| `syn_p6300_for_each_ref_prefix` | exact | 5 | 6.011 | 5.363 | 0.892× | 4.720 | 16.640 |
| `syn_p1501_rev_parse_ref` | exact | 5 | 3.789 | 3.017 | 0.796× | 4.410 | 16.680 |
| `syn_p1400_update_ref_stdin_files` | state | 5 | 22.773 | 20.496 | 0.900× | 5.550 | 19.050 |
| `syn_p5413_connectivity_push` | state | 5 | 56.366 | 30.236 | 0.536× | 7.170 | 22.710 |
| `syn_p5552_push_hidden_refs` | state | 5 | 52.523 | 36.722 | 0.699× | 6.980 | 22.500 |
| `syn_p5516_push_delete_refspecs` | state | 5 | 296.836 | 32.088 | 0.108× | 6.720 | 21.950 |
| `syn_p5550_fetch_tags` | state | 5 | 47.274 | 15.579 | 0.330× | 8.480 | 20.260 |
| `syn_p1401_reftable_tombstone_scan` | exact | 5 | 4.194 | 4.012 | 0.957× | 4.790 | 17.380 |
| `syn_p1400_update_ref_stdin_reftable` | state | 5 | 7.568 | 11.674 | 1.543× | 5.400 | 19.290 |
| `syn_p1400_packed_delete` | state | 5 | 11.376 | 10.100 | 0.888× | 4.710 | 16.850 |
| `syn_p5310_bitmap_count_objects` | exact | 5 | 5.214 | 6.198 | 1.189× | 5.710 | 17.460 |
| `syn_p5313_pack_objects_bitmap` | exact | 5 | 14.692 | 30.451 | 2.073× | 6.180 | 21.090 |
| `syn_p5315_pack_objects_filter_blob_none` | exact | 5 | 8.640 | 25.998 | 3.009× | 6.290 | 21.300 |
| `syn_p5314_repack_adf` | state | 5 | 111.492 | 117.508 | 1.054× | 8.500 | 35.030 |
| `syn_p5302_index_pack_stdin` | state | 5 | 25.837 | 33.694 | 1.304× | 4.790 | 17.880 |
| `syn_p5601_clone_reference` | state | 5 | 22.203 | 15.052 | 0.678× | 5.780 | 20.490 |
| `syn_p5600_clone_filter_tree0` | state | 5 | 54.832 | 46.667 | 0.851× | 6.050 | 21.030 |
| `syn_p9300_fast_export` | output differs | 5 | 25.514 | 42.804 | 1.678× | 6.900 | 18.400 |
| `syn_p9300_fast_import` | state | 5 | 152.995 | 350.301 | 2.290× | 6.340 | 18.500 |
| `syn_p1006_cat_sorted` | exact | 5 | 3.165 | 5.284 | 1.670× | 4.550 | 14.250 |
| `syn_p1450_repo_structure` | exact | 5 | 12.741 | 25.703 | 2.017× | 7.120 | 18.190 |
| `syn_p5600_clone_http_no_checkout` | state | 5 | 131.886 | 192.259 | 1.458× | 8.920 | 23.240 |
| `syn_p5600_clone_http_checkout` | state | 5 | 127.080 | 187.212 | 1.473× | 9.070 | 24.760 |
| `syn_p5300_count_objects_verbose` | exact | 5 | 8.336 | 13.706 | 1.644× | 4.280 | 14.190 |
| `syn_p5303_many_packs_cat_file` | exact | 5 | 4.484 | 5.897 | 1.315× | 5.190 | 16.970 |
| `syn_p5326_midx_bitmap_count` | exact | 5 | 4.161 | 7.793 | 1.873× | 5.410 | 16.040 |
| `syn_p5326_midx_write_bitmap` | state | 5 | 5.715 | 10.680 | 1.869× | 4.560 | 17.920 |
| `syn_p5332_multi_pack_reuse` | output differs | 5 | 13.205 | 23.117 | 1.751× | 5.990 | 20.500 |
| `syn_p1006_alternate_batch` | exact | 5 | 5.251 | 5.878 | 1.119× | 4.770 | 16.560 |

#### Synthetic wave18 (101 cases)

| Case | Parity | Pairs | Git ms | rgit ms | rgit/Git | Git MiB | rgit MiB |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: |
| `syn_p0001_first_parent_n4000` | exact | 5 | 7.889 | 10.904 | 1.382× | 6.070 | 17.140 |
| `syn_p1500_date_order_20_n4000` | exact | 5 | 5.463 | 10.895 | 1.994× | 6.340 | 17.830 |
| `syn_p6100_describe_n4000` | exact | 5 | 10.581 | 10.083 | 0.953× | 6.000 | 18.180 |
| `syn_p8020_log_path_10_n4000` | exact | 5 | 7.590 | 9.795 | 1.291× | 6.700 | 18.210 |
| `syn_p8020_last_modified_n4000` | exact | 5 | 5.506 | 10.136 | 1.841× | 6.420 | 17.830 |
| `syn_p8020_go_two_n4000` | exact | 5 | 3.918 | 8.284 | 2.114× | 6.550 | 17.710 |
| `syn_p8020_zig_last_n4000` | exact | 5 | 18.735 | 47.961 | 2.560× | 8.980 | 21.530 |
| `syn_p6010_merge_base_n4000` | exact | 5 | 6.154 | 8.362 | 1.359× | 5.860 | 16.630 |
| `syn_p0001_first_parent_n8000` | exact | 5 | 10.574 | 9.397 | 0.889× | 6.460 | 17.450 |
| `syn_p1500_date_order_20_n8000` | exact | 5 | 5.377 | 10.298 | 1.915× | 7.010 | 17.870 |
| `syn_p6100_describe_n8000` | exact | 5 | 8.286 | 11.402 | 1.376× | 6.730 | 18.420 |
| `syn_p8020_log_path_10_n8000` | exact | 5 | 10.777 | 9.696 | 0.900× | 7.320 | 18.540 |
| `syn_p8020_last_modified_n8000` | exact | 5 | 8.147 | 10.226 | 1.255× | 7.180 | 17.170 |
| `syn_p8020_go_two_n8000` | exact | 5 | 4.940 | 8.236 | 1.667× | 7.070 | 18.150 |
| `syn_p8020_zig_last_n8000` | exact | 5 | 25.628 | 59.979 | 2.340× | 12.490 | 24.870 |
| `syn_p6010_merge_base_n8000` | exact | 5 | 7.086 | 5.855 | 0.826× | 6.180 | 16.710 |
| `syn_p0001_first_parent_n16000` | exact | 5 | 7.823 | 6.512 | 0.832× | 6.890 | 17.450 |
| `syn_p1500_date_order_20_n16000` | exact | 5 | 2.706 | 5.188 | 1.917× | 8.340 | 17.770 |
| `syn_p6100_describe_n16000` | exact | 5 | 3.507 | 6.993 | 1.994× | 7.960 | 18.340 |
| `syn_p8020_log_path_10_n16000` | exact | 5 | 7.367 | 6.892 | 0.936× | 8.780 | 18.760 |
| `syn_p8020_last_modified_n16000` | exact | 5 | 6.619 | 6.338 | 0.958× | 8.550 | 17.970 |
| `syn_p8020_go_two_n16000` | exact | 5 | 7.628 | 10.929 | 1.433× | 8.250 | 18.380 |
| `syn_p8020_zig_last_n16000` | exact | 5 | 46.806 | 101.172 | 2.162× | 19.620 | 31.190 |
| `syn_p6010_merge_base_n16000` | exact | 5 | 5.190 | 5.406 | 1.042× | 6.690 | 16.760 |
| `syn_p0002_ls_files_stage` | exact | 5 | 25.992 | 23.197 | 0.892× | 13.380 | 17.710 |
| `syn_p0005_status` | exact | 5 | 90.793 | 73.141 | 0.806× | 13.490 | 22.620 |
| `syn_p0005_status_uno` | exact | 5 | 39.342 | 35.306 | 0.897× | 13.500 | 22.710 |
| `syn_p0004_status_ignorecase` | exact | 5 | 135.691 | 84.173 | 0.620× | 13.650 | 22.850 |
| `syn_p0100_check_ignore_glob` | exact | 3 | 15,953.317 | 325.831 | 0.020× | 13.350 | 22.540 |
| `syn_p3010_ls_files_others` | exact | 5 | 41.448 | 78.395 | 1.891× | 13.380 | 25.790 |
| `syn_p7300_clean_dry_run` | exact | 5 | 34.764 | 51.694 | 1.487× | 13.470 | 21.410 |
| `syn_p7810_grep_worktree` | exact | 5 | 354.058 | 70.758 | 0.200× | 14.120 | 22.400 |
| `syn_p7821_grep_fixed` | exact | 5 | 261.186 | 56.533 | 0.216× | 14.000 | 22.410 |
| `syn_p7820_grep_ere` | exact | 5 | 427.814 | 72.396 | 0.169× | 13.660 | 23.820 |
| `syn_p7822_grep_perl` | exact | 5 | 444.432 | 90.351 | 0.203× | 14.050 | 23.390 |
| `syn_p7820_mac_ere` | exact | 5 | 293.365 | 75.861 | 0.259× | 13.680 | 22.140 |
| `syn_p4001_diff_no_index` | exact | 5 | 20.167 | 14.350 | 0.712× | 4.770 | 16.180 |
| `syn_p0007_add_narrow` | state | 5 | 35.546 | 29.176 | 0.821× | 13.180 | 25.070 |
| `syn_p0007_apply_index` | state | 5 | 22.664 | 22.124 | 0.976× | 13.500 | 27.110 |
| `syn_p0090_write_tree` | state | 5 | 24.966 | 25.999 | 1.041× | 13.250 | 27.020 |
| `syn_p0006_checkout_switch` | state | 3 | 1,541.773 | 1,278.976 | 0.830× | 19.970 | 116.530 |
| `syn_p7102_reset_hard` | state | 3 | 1,455.141 | 841.340 | 0.578× | 19.740 | 108.940 |
| `syn_p3400_rebase_linear` | state | 3 | 1,245.686 | 442.408 | 0.355× | 23.950 | 61.560 |
| `syn_p0008_odb_fsync_add` | state | 5 | 63.919 | 47.196 | 0.738× | 13.310 | 25.710 |
| `syn_p1400_reflog_raw` | exact | 5 | 3.595 | 4.003 | 1.113× | 5.460 | 16.170 |
| `syn_p7300_clean_ignored_target` | exact | 5 | 40.972 | 67.486 | 1.647× | 13.370 | 21.230 |
| `syn_p0002_ls_files` | exact | 5 | 20.262 | 16.824 | 0.830× | 13.390 | 15.670 |
| `syn_p0090_write_tree_cold` | state | 5 | 40.930 | 77.988 | 1.905× | 12.480 | 38.700 |
| `syn_p0005_status_ignored_dirs` | exact | 5 | 224.075 | 178.252 | 0.796× | 17.350 | 20.910 |
| `syn_p0006_vscode_attributes_checkout` | state | 5 | 1,005.548 | 721.463 | 0.717× | 16.810 | 88.090 |
| `syn_p7810_grep_bre_alternation` | exact | 5 | 176.932 | 46.208 | 0.261× | 13.660 | 20.940 |
| `syn_p4200_log_bre_alternation` | exact | 5 | 2.314 | 3.618 | 1.564× | 6.570 | 16.290 |
| `syn_p5413_push_one_file` | state | 5 | 55.770 | 13.575 | 0.243× | 10.740 | 18.320 |
| `syn_p0002_status_flat_10k` | exact | 5 | 18.988 | 18.297 | 0.964× | 6.840 | 16.110 |
| `syn_p3400_mega_renames` | state | 5 | 159.785 | 141.621 | 0.886× | 9.430 | 29.460 |
| `syn_p2000_set_sparse_index` | state | 5 | 418.252 | 587.380 | 1.404× | 19.100 | 64.870 |
| `syn_p2000_set_non_cone` | state | 5 | 533.426 | 665.385 | 1.247× | 10.600 | 69.230 |
| `syn_p2000_sparse_status_n10000` | exact | 5 | 6.877 | 4.034 | 0.587× | 5.710 | 15.070 |
| `syn_p2000_sparse_diff_n10000` | exact | 5 | 4.285 | 4.968 | 1.159× | 4.880 | 14.270 |
| `syn_p2000_sparse_status_n20000` | exact | 5 | 10.522 | 4.215 | 0.401× | 6.340 | 15.180 |
| `syn_p2000_sparse_diff_n20000` | exact | 5 | 3.637 | 3.095 | 0.851× | 4.820 | 14.270 |
| `syn_p2000_sparse_status_n40000` | exact | 5 | 15.134 | 5.687 | 0.376× | 7.440 | 15.250 |
| `syn_p2000_sparse_diff_n40000` | exact | 5 | 3.126 | 5.334 | 1.706× | 4.960 | 14.270 |
| `syn_p9210_scalar_reconfigure` | state differs | 5 | 7.755 | 4.467 | 0.576× | 2.690 | 13.350 |
| `syn_p6300_count_files` | exact | 5 | 4.543 | 4.599 | 1.012× | 4.980 | 14.740 |
| `syn_p1400_contention_files` | state | 5 | 213.612 | 360.931 | 1.690× | 12.490 | 18.530 |
| `syn_p6300_count_reftable` | exact | 5 | 2.976 | 4.241 | 1.425× | 4.640 | 15.530 |
| `syn_p1400_contention_reftable` | state | 5 | 306.427 | 323.086 | 1.054× | 12.520 | 30.000 |
| `syn_p0001_reftable_rev_list_all_count` | exact | 5 | 6.943 | 16.202 | 2.334× | 7.840 | 21.280 |
| `syn_p1400_reftable_batch` | state | 5 | 8.409 | 18.517 | 2.202× | 6.620 | 19.800 |
| `syn_p1400_reftable_delete` | state | 5 | 3.279 | 3.982 | 1.214× | 4.620 | 16.250 |
| `syn_p6300_for_each_ref_all` | exact | 5 | 20.290 | 17.433 | 0.859× | 5.710 | 20.700 |
| `syn_p6300_for_each_ref_prefix` | exact | 5 | 9.522 | 8.557 | 0.899× | 4.910 | 15.980 |
| `syn_p1501_rev_parse_ref` | exact | 5 | 3.577 | 4.657 | 1.302× | 4.740 | 15.000 |
| `syn_p1400_update_ref_stdin_files` | state | 5 | 15.538 | 23.001 | 1.480× | 6.030 | 18.010 |
| `syn_p5413_connectivity_push` | state | 5 | 101.813 | 58.170 | 0.571× | 13.550 | 28.940 |
| `syn_p5552_push_hidden_refs` | state | 5 | 103.670 | 63.861 | 0.616× | 12.520 | 28.890 |
| `syn_p5516_push_delete_refspecs` | state | 5 | 919.706 | 57.497 | 0.063× | 12.690 | 30.440 |
| `syn_p5550_fetch_tags` | state | 5 | 105.369 | 38.318 | 0.364× | 17.400 | 26.770 |
| `syn_p1401_reftable_tombstone_scan` | exact | 5 | 5.122 | 5.478 | 1.070× | 5.030 | 16.140 |
| `syn_p1400_update_ref_stdin_reftable` | state | 5 | 5.267 | 8.438 | 1.602× | 5.620 | 17.480 |
| `syn_p1400_packed_delete` | state | 5 | 31.022 | 14.327 | 0.462× | 9.870 | 15.060 |
| `syn_p5310_bitmap_count_objects` | exact | 5 | 6.748 | 10.209 | 1.513× | 7.200 | 17.330 |
| `syn_p5313_pack_objects_bitmap` | exact | 5 | 28.723 | 82.160 | 2.860× | 10.420 | 38.890 |
| `syn_p5315_pack_objects_filter_blob_none` | exact | 5 | 33.744 | 74.012 | 2.193× | 10.430 | 36.790 |
| `syn_p5314_repack_adf` | state | 5 | 358.377 | 543.664 | 1.517× | 24.510 | 142.770 |
| `syn_p5302_index_pack_stdin` | state | 5 | 122.488 | 106.437 | 0.869× | 7.210 | 21.570 |
| `syn_p5601_clone_reference` | state | 5 | 21.414 | 21.427 | 1.001× | 7.310 | 19.410 |
| `syn_p5600_clone_filter_tree0` | state | 5 | 166.440 | 78.658 | 0.473× | 11.130 | 32.130 |
| `syn_p9300_fast_export` | output differs | 5 | 119.022 | 277.913 | 2.335× | 17.200 | 17.880 |
| `syn_p9300_fast_import` | state | 3 | 1,435.599 | 2,757.128 | 1.921× | 14.960 | 23.230 |
| `syn_p1006_cat_sorted` | exact | 5 | 11.163 | 17.237 | 1.544× | 6.610 | 13.170 |
| `syn_p1450_repo_structure` | exact | 5 | 84.055 | 92.933 | 1.106× | 20.270 | 19.320 |
| `syn_p5600_clone_http_no_checkout` | state | 5 | 308.591 | 313.477 | 1.016× | 9.890 | 39.680 |
| `syn_p5600_clone_http_checkout` | state | 5 | 289.744 | 313.764 | 1.083× | 9.930 | 42.180 |
| `syn_p5300_count_objects_verbose` | exact | 5 | 6.267 | 7.379 | 1.177× | 5.420 | 12.540 |
| `syn_p5303_many_packs_cat_file` | exact | 5 | 17.037 | 26.377 | 1.548× | 8.440 | 21.610 |
| `syn_p5326_midx_bitmap_count` | exact | 5 | 5.985 | 11.195 | 1.871× | 7.580 | 15.460 |
| `syn_p5326_midx_write_bitmap` | state | 5 | 10.817 | 14.851 | 1.373× | 5.410 | 18.310 |
| `syn_p5332_multi_pack_reuse` | output differs | 5 | 34.497 | 65.617 | 1.902× | 9.840 | 32.150 |
| `syn_p1006_alternate_batch` | exact | 5 | 3.163 | 5.265 | 1.665× | 5.410 | 15.380 |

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
