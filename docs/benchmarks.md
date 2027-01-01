# Local repository and transport benchmarks

## Post-Wave-21 results at `bf237385`

[OSS and matrix data](benchmarks/bf237385-linux-x86_64.json) · [Clone shootout](benchmarks/bf237385-clone-shootout.json) · [Schema and reproduction](benchmarks/README.md) · [Upstream coverage](upstream-perf-matrix.md) · [Compatibility](compatibility.md)

### Losses and limits

- **Three of 274 matrix attempts failed under concurrent ref updates.** On the wave18 files backend, two of 240 rgit updates failed on `HEAD.lock`. Git completed all 240. On reftable, Git failed one update in medium and two in wave18, while rgit completed all 240 in each. The scorecards retain those attempts without a ratio.
- **Thirteen completed comparisons differed.** Six fast exports, Linux moved-color diff, two Linux pack streams and two synthetic multi-pack reuse streams differed on stdout. Both synthetic Scalar reconfigurations differed in state. These are the same 13 cases as Wave 20.
- **Maintenance and Linux lost ground.** Wall ratios rose from 0.360× to 0.439× for maintenance and 0.853× to 0.947× for Linux. The Linux changed-path graph write took 158.09 s, up from 56.83 s, against Git’s 185.53 s. Each run measured just one pair. Daily Linux path history took 115.707 ms against Git’s 31.173 ms. On the wave18 fixture, fast import took 4.44 s against 2.29 s.
- **Memory depends on the workload.** Git used less peak RSS in every completed synthetic case and all ten Smart HTTP clones.
- **Git ignored `tree:0` in seven cases.** This affects both synthetic profiles and the five local clones in the [shootout](#clone-shootout).

### Executive summary

Daily commands matched in all 150 cases. The number of daily wall wins rose from 52 to 63.
Across OSS, the geometric mean of peak RSS ratios fell from 1.035× to 0.927×
despite higher peak memory on most daily commands. On Linux, distant checkout fell from
18.23 s to 8.84 s, just behind Git’s 8.36 s. Unordered all-object listing fell from
28.24 s to 17.71 s against Git’s 20.86 s.

Each ratio is the equal-weight geometric mean of per-case rgit/Git median ratios.
Lower is better. Wins count strictly lower wall medians. All includes every completed case.
Verified includes only `exact` and `state` rows. The OSS, matrix and shootout groups are disjoint.

| Suite | Attempts | All wins/total | All wall | All RSS | Verified wins/total | Verified wall | Verified RSS |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| Daily | 150 | 63/150 | 0.982× | 1.165× | 63/150 | 0.982× | 1.165× |
| Maintenance and transfer | 27 | 23/27 | 0.439× | 0.260× | 20/24 | 0.411× | 0.284× |
| All OSS | 177 | 86/177 | 0.868× | 0.927× | 83/174 | 0.871× | 0.959× |
| Linux matrix | 72 | 30/72 | 0.947× | 0.327× | 28/68 | 0.987× | 0.328× |
| Synthetic medium | 101 | 32/100 | 1.030× | 3.065× | 31/97 | 1.021× | 3.054× |
| Synthetic wave18 | 101 | 41/99 | 0.901× | 2.477× | 40/96 | 0.891× | 2.475× |
| Both synthetic profiles | 202 | 73/199 | 0.964× | 2.757× | 71/193 | 0.954× | 2.751× |
| Full matrix | 274 | 103/271 | 0.959× | 1.565× | 99/261 | 0.962× | 1.581× |
| Clone shootout | 25 | 25/25 | 0.340× | 0.655× | 25/25 | 0.340× | 0.655× |

### Wave 18 through Wave 21

Each cell gives **wall / peak RSS** for all completions in that snapshot. Wave 18
attempted 98 cases per synthetic profile, then each grew to 101. The full matrix
completed 267/268, 273/274, 273/274 and 271/274 cases respectively. Wave 18 has
no published shootout. The newer snapshots use the same six OSS HEADs.

| Suite | [18 · b3b12cb0](benchmarks/b3b12cb0-linux-x86_64.json) | [19 · 414014e7](benchmarks/414014e7-linux-x86_64.json) | [20 · 4c718fb1](benchmarks/4c718fb1-linux-x86_64.json) | [21 · bf237385](benchmarks/bf237385-linux-x86_64.json) |
| --- | ---: | ---: | ---: | ---: |
| Daily | 1.173× / 1.287× | 1.063× / 1.458× | 0.985× / 1.348× | 0.982× / 1.165× |
| Maintenance and transfer | 0.390× / 0.230× | 0.529× / 0.239× | 0.360× / 0.239× | 0.439× / 0.260× |
| All OSS | 0.992× / 0.990× | 0.956× / 1.107× | 0.845× / 1.035× | 0.868× / 0.927× |
| Linux matrix | 0.843× / 0.336× | 0.954× / 0.322× | 0.853× / 0.349× | 0.947× / 0.327× |
| Synthetic medium | 1.183× / 3.273× | 1.166× / 3.561× | 1.085× / 3.161× | 1.030× / 3.065× |
| Synthetic wave18 | 1.185× / 2.776× | 1.168× / 2.938× | 0.950× / 2.450× | 0.901× / 2.477× |
| Both synthetic profiles | 1.184× / 3.014× | 1.167× / 3.233× | 1.015× / 2.781× | 0.964× / 2.757× |
| Full matrix | 1.082× / 1.682× | 1.106× / 1.760× | 0.970× / 1.609× | 0.959× / 1.565× |
| Clone shootout | — | 1.263× / 1.235× | 0.335× / 0.642× | 0.340× / 0.655× |

Restricting each series to case keys verified in all four runs gives these wall ratios in wave order.

- 170 OSS cases averaged 1.020× → 0.975× → 0.859× → 0.877×.
- 254 matrix cases averaged 1.091× → 1.108× → 0.976× → 0.967×.

### Clone shootout

Git reported that it ignored `tree:0` in all five `file://` shootout cases and in
`syn_p5600_clone_filter_tree0` at both synthetic scales (medium 0.757×,
wave18 0.412×). The synthetic server repository `single.git` leaves
`uploadpack.allowFilter` unset. The Linux matrix fixture enables it.
The clone state check compares only HEAD, so matching tips cannot establish
equivalent filtering, object sets or transferred bytes.

The 25-case shootout averaged 0.340× wall and 0.655× RSS. Excluding its five
`tree:0` cases gives 0.583× wall and 0.995× RSS across the other 20 cases.

The ten localhost Smart HTTP v2 clones averaged 0.526× wall and 1.241× RSS.
With initial checkout, the five clones averaged 0.552× wall and 1.256× RSS.
All 25 cases passed the state checks and had lower rgit wall medians, though
Git’s own repository was nearly tied for `--reference`. Indexing checks the
object listing. Each cell shows **rgit/Git** followed by **rgit / Git** times.
The reference clones use local paths. Linux runs separately in the matrix.

| Repository | `index-pack` | HTTP no checkout | HTTP + checkout | `--reference` | `--filter=tree:0` |
| --- | ---: | ---: | ---: | ---: | ---: |
| gitoxide | 0.499× (6.087 / 12.199 s) | 0.471× (7.440 / 15.801 s) | 0.537× (7.711 / 14.348 s) | 0.791× (29.958 / 37.857 ms) | 0.045× (0.548 / 12.036 s) |
| git | 0.526× (6.362 / 12.090 s) | 0.538× (10.067 / 18.707 s) | 0.545× (11.649 / 21.378 s) | 0.995× (32.725 / 32.904 ms) | 0.042× (0.765 / 18.415 s) |
| go | 0.524× (9.782 / 18.660 s) | 0.566× (16.603 / 29.352 s) | 0.516× (13.923 / 26.995 s) | 0.625× (21.430 / 34.285 ms) | 0.035× (0.828 / 23.653 s) |
| vscode | 0.537× (28.139 / 52.439 s) | 0.408× (38.450 / 94.331 s) | 0.530× (33.697 / 63.583 s) | 0.989× (24.804 / 25.077 ms) | 0.035× (2.510 / 71.893 s) |
| rust | 0.502× (25.462 / 50.689 s) | 0.536× (72.170 / 134.634 s) | 0.643× (77.920 / 121.223 s) | 0.699× (12.439 / 17.808 ms) | 0.042× (3.947 / 94.610 s) |

### Daily commands across six repositories

Clean and dirty states count separately. `M` is the most recent two-parent merge
returned by Git. For `for-each-ref`, the vscode ratio fell from 3.841× to 0.973×
and Go’s from 2.681× to 1.242×. On Go, Git’s median rose from 4.734 to 10.524 ms
while rgit’s rose from 12.691 to 13.073 ms. A lower ratio can reflect a slower baseline.

| Operation | Wins/completed | Verified | Wall rgit/Git | RSS rgit/Git |
| --- | ---: | ---: | ---: | ---: |
| `status --porcelain=v1` (clean) | 5/6 | 6/6 | 0.743× | 1.800× |
| `status -uno` | 0/6 | 6/6 | 1.470× | 1.624× |
| `diff --stat` (clean) | 1/6 | 6/6 | 1.163× | 1.718× |
| `ls-files` | 0/6 | 6/6 | 1.273× | 1.657× |
| `log -n 50 --oneline` | 1/6 | 6/6 | 1.319× | 0.782× |
| `log -n 50 --oneline -- <path>` | 0/6 | 6/6 | 1.989× | 0.759× |
| `log --follow -n 20 --oneline -- <path>` | 3/6 | 6/6 | 0.770× | 0.563× |
| `show --stat HEAD` | 1/6 | 6/6 | 0.849× | 0.652× |
| `show --cc M` | 4/6 | 6/6 | 0.605× | 0.477× |
| `blame <path>` | 2/6 | 6/6 | 1.118× | 0.467× |
| `grep -F TODO` | 6/6 | 6/6 | 0.442× | 1.256× |
| `grep -E 'TODO\|FIXME'` | 6/6 | 6/6 | 0.332× | 1.235× |
| `branch -a` | 5/6 | 6/6 | 0.903× | 2.753× |
| `tag --sort=-v:refname` | 0/6 | 6/6 | 1.278× | 3.162× |
| `for-each-ref` | 3/6 | 6/6 | 1.075× | 0.384× |
| `rev-list --count HEAD` | 5/6 | 6/6 | 0.724× | 1.041× |
| `rev-list --first-parent HEAD~50..HEAD` | 2/6 | 6/6 | 1.108× | 1.232× |
| `merge-base M^1 M^2` | 1/6 | 6/6 | 1.618× | 1.462× |
| `merge-tree --write-tree M^1 M^2` | 1/6 | 6/6 | 1.532× | 1.167× |
| `status --porcelain=v1` (dirty) | 4/6 | 6/6 | 0.803× | 1.889× |
| `diff --stat` (dirty) | 1/6 | 6/6 | 1.127× | 1.744× |
| `diff --cached --stat` (staged) | 2/6 | 6/6 | 1.284× | 1.491× |
| `add -A` | 2/6 | 6/6 | 1.138× | 2.495× |
| `commit -qm ledger` | 6/6 | 6/6 | 0.673× | 1.195× |
| `checkout -q --detach HEAD~1` | 2/6 | 6/6 | 1.039× | 0.682× |

### Host and fixtures

Four 8-vCPU AMD EPYC x86-64 Boat VMs ran Ubuntu 24.04.4 LTS with kernel
`7.0.0-44-generic`, 16 GiB nominal RAM, Python 3.12.3 and Git 2.56.1 from
`ppa:git-core/ppa`. Each VM built `bf237385a89ac0f2de03dfa1fbf8d12a0c3c68c7`
with Rust 1.100.1 in locked release mode. Both executable SHA-256 digests
matched across all four VMs before and after timing. The ledger records A’s
host details and the first shard start. C reported 4 KiB less RAM than A, B and D.

| Shard | Sequential workloads | Attempts |
| --- | --- | ---: |
| A | Linux daily, maintenance and matrix | 106 |
| B | Five other daily repositories, then vscode and Rust maintenance | 143 |
| C | Synthetic medium, then wave18 | 202 |
| D | Five cases on each of five independent full clones | 25 |

Each clone used the pinned HEAD and a reachable changed-path commit graph.
Compared with Wave 20, A and B had different ref digests for Linux, Rust,
vscode and gitoxide. Pack sizes changed for all except Git. D matched B’s
ref digests. Its gitoxide pack was larger than B’s. Ref sets,
pack layouts and VM load limit attribution of changes to code alone.

| Repository | HEAD | Hot path | Commits | Files | A/B pack MiB | D pack MiB |
| --- | --- | --- | ---: | ---: | ---: | ---: |
| torvalds/linux | `f69035c81d74` | `init/main.c` | 1,533,532 | 98,464 | 6,489.78 | — |
| rust-lang/rust | `1ed841bfe850` | `Cargo.lock` | 353,147 | 65,773 | 1,067.57 | 1,067.57 |
| golang/go | `7e6bb52768a8` | `src/runtime/proc.go` | 69,666 | 16,828 | 473.95 | 473.95 |
| microsoft/vscode | `19d8695c7850` | `package.json` | 174,360 | 21,775 | 1,594.41 | 1,594.41 |
| git/git | `b8df996a24bc` | `Makefile` | 83,404 | 4,882 | 316.77 | 316.77 |
| GitoxideLabs/gitoxide | `9487bd04c07e` | `Cargo.toml` | 18,383 | 3,903 | 369.05 | 396.77 |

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
| `status --porcelain=v1` | exact | 5 | 189.194 | 102.105 | 0.540× | 30.570 | 32.480 |
| `status -uno` | exact | 5 | 80.075 | 179.402 | 2.240× | 113.760 | 127.320 |
| `diff --stat` | exact | 5 | 61.198 | 62.929 | 1.028× | 30.750 | 25.770 |
| `ls-files` | exact | 5 | 43.541 | 49.943 | 1.147× | 30.650 | 25.050 |
| `log -n 50 --oneline` | exact | 5 | 9.303 | 11.879 | 1.277× | 52.040 | 17.930 |
| `log -n 50 --oneline -- init/main.c` | exact | 5 | 31.173 | 115.707 | 3.712× | 283.760 | 121.660 |
| `log --follow -n 20 --oneline -- init/main.c` | exact | 5 | 747.383 | 209.723 | 0.281× | 577.300 | 123.390 |
| `show --stat HEAD` | exact | 5 | 120.748 | 11.497 | 0.095× | 448.830 | 18.440 |
| `show --cc f69035c81d74357401522b7e4275fa6d7f482a85` | exact | 5 | 119.626 | 9.971 | 0.083× | 448.640 | 18.200 |
| `blame init/main.c` | exact | 5 | 567.054 | 539.475 | 0.951× | 835.410 | 248.490 |
| `grep -F TODO` | exact | 3 | 1,138.233 | 396.645 | 0.348× | 119.740 | 86.750 |
| `grep -E 'TODO\|FIXME'` | exact | 3 | 1,859.284 | 442.689 | 0.238× | 140.000 | 88.780 |
| `branch -a` | exact | 5 | 4.580 | 4.498 | 0.982× | 4.620 | 13.610 |
| `tag --sort=-v:refname` | exact | 5 | 5.529 | 6.941 | 1.255× | 4.670 | 13.910 |
| `for-each-ref` | exact | 5 | 13.872 | 12.320 | 0.888× | 215.900 | 15.980 |
| `rev-list --count HEAD` | exact | 3 | 1,270.115 | 772.369 | 0.608× | 265.270 | 125.520 |
| `rev-list --first-parent HEAD~50..HEAD` | exact | 5 | 7.586 | 11.426 | 1.506× | 29.270 | 16.750 |
| `merge-base f69035c81d74357401522b7e4275fa6d7f482a85^1 f69035c81d74357401522b7e4275fa6d7f482a85^2` | exact | 5 | 6.724 | 16.467 | 2.449× | 88.580 | 25.320 |
| `merge-tree --write-tree f69035c81d74357401522b7e4275fa6d7f482a85^1 f69035c81d74357401522b7e4275fa6d7f482a85^2` | exact | 5 | 10.482 | 20.908 | 1.995× | 99.740 | 25.930 |
| `status --porcelain=v1` | exact | 5 | 213.480 | 110.864 | 0.519× | 30.710 | 34.080 |
| `diff --stat` | exact | 5 | 61.359 | 68.441 | 1.115× | 30.680 | 28.470 |
| `diff --cached --stat` | exact | 5 | 21.872 | 28.700 | 1.312× | 32.850 | 28.300 |
| `add -A` | state | 5 | 227.243 | 206.253 | 0.908× | 30.300 | 47.840 |
| `commit -qm ledger` | state | 5 | 122.143 | 62.421 | 0.511× | 50.750 | 43.050 |
| `checkout -q --detach HEAD~1` | state | 5 | 307.697 | 353.420 | 1.149× | 304.060 | 62.310 |
| `fetch -q ../sender refs/heads/ledger:refs/heads/ledger` | state | 5 | 692.070 | 68.835 | 0.099× | 647.900 | 19.430 |
| `push -q ../remote.git refs/heads/ledger:refs/heads/ledger` | state | 3 | 1,233.892 | 426.814 | 0.346× | 648.070 | 20.340 |
| `count-objects -v` | exact | 5 | 18.271 | 15.615 | 0.855× | 4.300 | 12.640 |
| `cat-file --batch-check` | exact | 5 | 106.646 | 142.624 | 1.337× | 293.520 | 18.990 |
| `fast-export HEAD~100..HEAD` | output differs | 1 | 122,456.036 | 78,439.913 | 0.641× | 1,632.090 | 123.820 |
| `bundle create range.bundle HEAD~100..HEAD` | state | 3 | 11,167.076 | 10,180.753 | 0.912× | 1,386.500 | 698.560 |
| `cherry v6.1 v6.2` | exact | 3 | 2,615.723 | 706.500 | 0.270× | 817.310 | 119.430 |
| `commit-graph write --reachable --changed-paths` | state | 1 | 185,531.576 | 158,086.114 | 0.852× | 6,523.000 | 1,711.220 |
| `fsck --strict --no-dangling` | exact | 1 | 1,066,656.178 | 113,555.359 | 0.106× | 8,700.580 | 1,692.790 |

#### rust-lang/rust

Merge `M` is `1ed841bfe850a21e08e4daeba6f4d1da9d17f9cc`.

| Command | Parity | Pairs | Git ms | rgit ms | rgit/Git | Git MiB | rgit MiB |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: |
| `status --porcelain=v1` | exact | 5 | 159.369 | 91.146 | 0.572× | 23.750 | 30.770 |
| `status -uno` | exact | 5 | 47.100 | 82.531 | 1.752× | 39.330 | 50.520 |
| `diff --stat` | exact | 5 | 47.296 | 52.621 | 1.113× | 23.850 | 25.640 |
| `ls-files` | exact | 5 | 45.215 | 55.217 | 1.221× | 23.510 | 23.830 |
| `log -n 50 --oneline` | exact | 5 | 6.841 | 10.842 | 1.585× | 32.480 | 18.600 |
| `log -n 50 --oneline -- Cargo.lock` | exact | 5 | 15.942 | 41.674 | 2.614× | 94.270 | 46.970 |
| `log --follow -n 20 --oneline -- Cargo.lock` | exact | 5 | 40.631 | 44.991 | 1.107× | 122.340 | 52.230 |
| `show --stat HEAD` | exact | 5 | 20.317 | 25.487 | 1.254× | 37.630 | 25.040 |
| `show --cc 1ed841bfe850a21e08e4daeba6f4d1da9d17f9cc` | exact | 5 | 13.088 | 14.492 | 1.107× | 26.310 | 22.180 |
| `blame Cargo.lock` | exact | 3 | 1,656.119 | 1,838.569 | 1.110× | 594.360 | 264.210 |
| `grep -F TODO` | exact | 5 | 745.546 | 219.620 | 0.295× | 31.750 | 50.660 |
| `grep -E 'TODO\|FIXME'` | exact | 5 | 782.468 | 179.289 | 0.229× | 33.450 | 50.060 |
| `branch -a` | exact | 5 | 4.022 | 5.177 | 1.287× | 4.550 | 14.680 |
| `tag --sort=-v:refname` | exact | 5 | 4.006 | 4.709 | 1.175× | 4.370 | 14.860 |
| `for-each-ref` | exact | 5 | 5.995 | 8.176 | 1.364× | 42.020 | 17.090 |
| `rev-list --count HEAD` | exact | 5 | 306.435 | 173.817 | 0.567× | 65.950 | 45.180 |
| `rev-list --first-parent HEAD~50..HEAD` | exact | 5 | 5.933 | 6.099 | 1.028× | 20.150 | 17.930 |
| `merge-base 1ed841bfe850a21e08e4daeba6f4d1da9d17f9cc^1 1ed841bfe850a21e08e4daeba6f4d1da9d17f9cc^2` | exact | 5 | 8.065 | 11.992 | 1.487× | 9.500 | 17.790 |
| `merge-tree --write-tree 1ed841bfe850a21e08e4daeba6f4d1da9d17f9cc^1 1ed841bfe850a21e08e4daeba6f4d1da9d17f9cc^2` | exact | 5 | 7.578 | 7.480 | 0.987× | 12.110 | 18.080 |
| `status --porcelain=v1` | exact | 5 | 167.224 | 86.923 | 0.520× | 23.710 | 32.020 |
| `diff --stat` | exact | 5 | 51.408 | 45.900 | 0.893× | 23.820 | 26.970 |
| `diff --cached --stat` | exact | 5 | 21.624 | 23.683 | 1.095× | 25.870 | 27.490 |
| `add -A` | state | 5 | 164.310 | 163.272 | 0.994× | 23.430 | 41.280 |
| `commit -qm ledger` | state | 5 | 86.941 | 55.628 | 0.640× | 31.410 | 39.070 |
| `checkout -q --detach HEAD~1` | state | 5 | 143.773 | 138.944 | 0.966× | 120.000 | 58.410 |
| `fetch -q ../sender refs/heads/ledger:refs/heads/ledger` | state | 5 | 133.828 | 12.775 | 0.095× | 179.530 | 21.320 |
| `push -q ../remote.git refs/heads/ledger:refs/heads/ledger` | state | 5 | 151.351 | 21.859 | 0.144× | 179.550 | 21.390 |
| `count-objects -v` | exact | 5 | 3.486 | 2.981 | 0.855× | 4.330 | 13.830 |
| `cat-file --batch-check` | exact | 5 | 34.311 | 42.790 | 1.247× | 95.120 | 20.830 |
| `fast-export HEAD~100..HEAD` | output differs | 3 | 28,859.855 | 23,263.144 | 0.806× | 416.080 | 81.770 |
| `bundle create range.bundle HEAD~100..HEAD` | state | 3 | 2,350.664 | 1,224.962 | 0.521× | 466.320 | 370.290 |
| `cherry HEAD~100 HEAD` | exact | 5 | 196.555 | 73.625 | 0.375× | 215.690 | 44.620 |
| `commit-graph write --reachable --changed-paths` | state | 1 | 48,533.661 | 16,203.548 | 0.334× | 1,384.800 | 841.600 |
| `fsck --strict --no-dangling` | exact | 1 | 251,328.242 | 37,323.769 | 0.149× | 1,757.200 | 824.280 |

#### golang/go

Merge `M` is `42d178985de65fbaa31be70dec5b53cda834933e`.

| Command | Parity | Pairs | Git ms | rgit ms | rgit/Git | Git MiB | rgit MiB |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: |
| `status --porcelain=v1` | exact | 5 | 88.838 | 66.531 | 0.749× | 10.360 | 22.060 |
| `status -uno` | exact | 5 | 31.880 | 43.409 | 1.362× | 12.450 | 21.800 |
| `diff --stat` | exact | 5 | 36.203 | 32.182 | 0.889× | 9.050 | 17.970 |
| `ls-files` | exact | 5 | 15.039 | 22.868 | 1.521× | 8.790 | 17.410 |
| `log -n 50 --oneline` | exact | 5 | 10.886 | 11.373 | 1.045× | 17.750 | 17.960 |
| `log -n 50 --oneline -- src/runtime/proc.go` | exact | 5 | 37.698 | 51.806 | 1.374× | 42.350 | 39.770 |
| `log --follow -n 20 --oneline -- src/runtime/proc.go` | exact | 5 | 44.144 | 31.326 | 0.710× | 37.130 | 30.460 |
| `show --stat HEAD` | exact | 5 | 49.451 | 67.659 | 1.368× | 42.060 | 53.320 |
| `show --cc 42d178985de65fbaa31be70dec5b53cda834933e` | exact | 5 | 26.802 | 11.125 | 0.415× | 43.930 | 19.170 |
| `blame src/runtime/proc.go` | exact | 5 | 713.879 | 646.538 | 0.906× | 264.570 | 146.240 |
| `grep -F TODO` | exact | 5 | 280.316 | 99.727 | 0.356× | 21.410 | 33.430 |
| `grep -E 'TODO\|FIXME'` | exact | 5 | 435.593 | 144.095 | 0.331× | 20.830 | 33.440 |
| `branch -a` | exact | 5 | 6.520 | 5.452 | 0.836× | 4.560 | 14.750 |
| `tag --sort=-v:refname` | exact | 5 | 5.821 | 6.805 | 1.169× | 4.500 | 15.040 |
| `for-each-ref` | exact | 5 | 10.524 | 13.073 | 1.242× | 36.220 | 17.960 |
| `rev-list --count HEAD` | exact | 5 | 57.974 | 48.759 | 0.841× | 18.900 | 25.370 |
| `rev-list --first-parent HEAD~50..HEAD` | exact | 5 | 8.706 | 10.376 | 1.192× | 10.640 | 17.780 |
| `merge-base 42d178985de65fbaa31be70dec5b53cda834933e^1 42d178985de65fbaa31be70dec5b53cda834933e^2` | exact | 5 | 9.185 | 15.997 | 1.742× | 10.240 | 20.290 |
| `merge-tree --write-tree 42d178985de65fbaa31be70dec5b53cda834933e^1 42d178985de65fbaa31be70dec5b53cda834933e^2` | exact | 5 | 9.563 | 16.647 | 1.741× | 15.140 | 21.180 |
| `status --porcelain=v1` | exact | 5 | 69.541 | 71.789 | 1.032× | 10.340 | 23.200 |
| `diff --stat` | exact | 5 | 35.293 | 45.512 | 1.290× | 9.670 | 20.230 |
| `diff --cached --stat` | exact | 5 | 17.286 | 26.792 | 1.550× | 12.090 | 20.840 |
| `add -A` | state | 5 | 92.236 | 109.823 | 1.191× | 8.860 | 25.980 |
| `commit -qm ledger` | state | 5 | 67.957 | 44.378 | 0.653× | 26.890 | 26.340 |
| `checkout -q --detach HEAD~1` | state | 5 | 90.039 | 106.332 | 1.181× | 35.320 | 35.350 |

#### microsoft/vscode

Merge `M` is `1cb6dce3936f875891252699a6be69debe3ae0f4`.

| Command | Parity | Pairs | Git ms | rgit ms | rgit/Git | Git MiB | rgit MiB |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: |
| `status --porcelain=v1` | exact | 5 | 88.511 | 60.081 | 0.679× | 12.700 | 24.410 |
| `status -uno` | exact | 5 | 50.327 | 69.736 | 1.386× | 18.110 | 22.910 |
| `diff --stat` | exact | 5 | 29.978 | 32.502 | 1.084× | 12.140 | 19.530 |
| `ls-files` | exact | 5 | 26.878 | 26.978 | 1.004× | 11.790 | 19.050 |
| `log -n 50 --oneline` | exact | 5 | 12.075 | 8.316 | 0.689× | 27.920 | 18.710 |
| `log -n 50 --oneline -- package.json` | exact | 5 | 13.174 | 28.362 | 2.153× | 69.450 | 41.630 |
| `log --follow -n 20 --oneline -- package.json` | exact | 5 | 18.725 | 24.543 | 1.311× | 85.140 | 35.690 |
| `show --stat HEAD` | exact | 5 | 23.144 | 29.414 | 1.271× | 28.260 | 28.240 |
| `show --cc 1cb6dce3936f875891252699a6be69debe3ae0f4` | exact | 5 | 12.359 | 11.596 | 0.938× | 37.090 | 19.110 |
| `blame package.json` | exact | 5 | 441.523 | 684.968 | 1.551× | 473.830 | 193.200 |
| `grep -F TODO` | exact | 5 | 446.469 | 176.297 | 0.395× | 39.470 | 42.000 |
| `grep -E 'TODO\|FIXME'` | exact | 5 | 549.424 | 148.747 | 0.271× | 41.510 | 45.410 |
| `branch -a` | exact | 5 | 37.276 | 29.286 | 0.786× | 12.180 | 17.890 |
| `tag --sort=-v:refname` | exact | 5 | 5.542 | 7.656 | 1.381× | 4.710 | 15.130 |
| `for-each-ref` | exact | 5 | 41.891 | 40.772 | 0.973× | 130.970 | 24.750 |
| `rev-list --count HEAD` | exact | 5 | 141.319 | 101.997 | 0.722× | 37.470 | 33.880 |
| `rev-list --first-parent HEAD~50..HEAD` | exact | 5 | 12.548 | 8.721 | 0.695× | 15.820 | 17.800 |
| `merge-base 1cb6dce3936f875891252699a6be69debe3ae0f4^1 1cb6dce3936f875891252699a6be69debe3ae0f4^2` | exact | 5 | 14.100 | 12.103 | 0.858× | 8.800 | 17.410 |
| `merge-tree --write-tree 1cb6dce3936f875891252699a6be69debe3ae0f4^1 1cb6dce3936f875891252699a6be69debe3ae0f4^2` | exact | 5 | 5.919 | 14.756 | 2.493× | 12.440 | 19.870 |
| `status --porcelain=v1` | exact | 5 | 82.845 | 53.799 | 0.649× | 12.230 | 26.090 |
| `diff --stat` | exact | 5 | 38.675 | 39.552 | 1.023× | 12.120 | 21.540 |
| `diff --cached --stat` | exact | 5 | 20.309 | 19.491 | 0.960× | 14.160 | 21.760 |
| `add -A` | state | 5 | 120.437 | 145.780 | 1.210× | 11.710 | 30.100 |
| `commit -qm ledger` | state | 5 | 71.174 | 42.921 | 0.603× | 23.970 | 29.410 |
| `checkout -q --detach HEAD~1` | state | 5 | 96.754 | 99.288 | 1.026× | 77.760 | 39.410 |
| `fetch -q ../sender refs/heads/ledger:refs/heads/ledger` | state | 5 | 132.371 | 62.618 | 0.473× | 142.470 | 21.320 |
| `push -q ../remote.git refs/heads/ledger:refs/heads/ledger` | state | 5 | 168.945 | 76.988 | 0.456× | 142.470 | 21.500 |
| `count-objects -v` | exact | 5 | 8.018 | 10.982 | 1.370× | 4.320 | 14.540 |
| `cat-file --batch-check` | exact | 5 | 56.925 | 58.106 | 1.021× | 84.110 | 20.710 |
| `fast-export HEAD~100..HEAD` | output differs | 3 | 2,851.033 | 2,223.197 | 0.780× | 330.480 | 43.660 |
| `bundle create range.bundle HEAD~100..HEAD` | state | 5 | 483.582 | 344.045 | 0.711× | 260.790 | 210.040 |
| `cherry HEAD~100 HEAD` | exact | 5 | 32.438 | 10.325 | 0.318× | 106.090 | 19.370 |
| `commit-graph write --reachable --changed-paths` | state | 3 | 22,122.992 | 8,759.504 | 0.396× | 1,542.800 | 445.830 |
| `fsck --strict --no-dangling` | exact | 1 | 159,831.600 | 25,323.991 | 0.158× | 2,167.340 | 676.510 |

#### git/git

Merge `M` is `79d7d7515703b66dab75600cf8e65bcd26b32a8b`.

| Command | Parity | Pairs | Git ms | rgit ms | rgit/Git | Git MiB | rgit MiB |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: |
| `status --porcelain=v1` | exact | 5 | 28.577 | 35.239 | 1.233× | 8.160 | 20.350 |
| `status -uno` | exact | 5 | 20.550 | 22.927 | 1.116× | 8.030 | 20.070 |
| `diff --stat` | exact | 5 | 11.887 | 20.947 | 1.762× | 5.680 | 17.560 |
| `ls-files` | exact | 5 | 9.803 | 12.515 | 1.277× | 5.250 | 14.760 |
| `log -n 50 --oneline` | exact | 5 | 5.966 | 12.406 | 2.079× | 17.380 | 18.660 |
| `log -n 50 --oneline -- Makefile` | exact | 5 | 32.103 | 50.684 | 1.579× | 33.000 | 37.590 |
| `log --follow -n 20 --oneline -- Makefile` | exact | 5 | 62.025 | 44.419 | 0.716× | 51.990 | 41.950 |
| `show --stat HEAD` | exact | 5 | 5.752 | 10.221 | 1.777× | 11.060 | 19.920 |
| `show --cc 79d7d7515703b66dab75600cf8e65bcd26b32a8b` | exact | 5 | 13.047 | 12.292 | 0.942× | 16.250 | 20.120 |
| `blame Makefile` | exact | 5 | 832.828 | 962.092 | 1.155× | 261.580 | 133.020 |
| `grep -F TODO` | exact | 5 | 86.667 | 47.419 | 0.547× | 11.520 | 20.370 |
| `grep -E 'TODO\|FIXME'` | exact | 5 | 130.614 | 62.085 | 0.475× | 12.120 | 20.090 |
| `branch -a` | exact | 5 | 13.389 | 9.341 | 0.698× | 4.620 | 14.750 |
| `tag --sort=-v:refname` | exact | 5 | 8.954 | 12.244 | 1.367× | 4.740 | 15.280 |
| `for-each-ref` | exact | 5 | 13.760 | 15.192 | 1.104× | 15.540 | 18.910 |
| `rev-list --count HEAD` | exact | 5 | 82.233 | 51.219 | 0.623× | 19.780 | 26.020 |
| `rev-list --first-parent HEAD~50..HEAD` | exact | 5 | 5.298 | 9.927 | 1.874× | 11.340 | 17.770 |
| `merge-base 79d7d7515703b66dab75600cf8e65bcd26b32a8b^1 79d7d7515703b66dab75600cf8e65bcd26b32a8b^2` | exact | 5 | 6.943 | 12.747 | 1.836× | 10.790 | 19.980 |
| `merge-tree --write-tree 79d7d7515703b66dab75600cf8e65bcd26b32a8b^1 79d7d7515703b66dab75600cf8e65bcd26b32a8b^2` | exact | 5 | 13.825 | 20.709 | 1.498× | 16.040 | 22.300 |
| `status --porcelain=v1` | exact | 5 | 30.437 | 49.587 | 1.629× | 8.160 | 21.080 |
| `diff --stat` | exact | 5 | 20.121 | 23.870 | 1.186× | 7.520 | 19.320 |
| `diff --cached --stat` | exact | 5 | 13.988 | 13.329 | 0.953× | 9.430 | 19.520 |
| `add -A` | state | 5 | 33.901 | 44.480 | 1.312× | 6.700 | 22.110 |
| `commit -qm ledger` | state | 5 | 48.522 | 46.034 | 0.949× | 17.700 | 22.980 |
| `checkout -q --detach HEAD~1` | state | 5 | 62.211 | 58.075 | 0.934× | 19.090 | 23.200 |

#### GitoxideLabs/gitoxide

Merge `M` is `9487bd04c07e04100a7b0ba9641dc00c1be9a990`.

| Command | Parity | Pairs | Git ms | rgit ms | rgit/Git | Git MiB | rgit MiB |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: |
| `status --porcelain=v1` | exact | 5 | 28.639 | 24.971 | 0.872× | 8.250 | 19.980 |
| `status -uno` | exact | 5 | 20.868 | 25.457 | 1.220× | 8.880 | 20.430 |
| `diff --stat` | exact | 5 | 20.681 | 26.320 | 1.273× | 5.700 | 16.490 |
| `ls-files` | exact | 5 | 8.067 | 12.592 | 1.561× | 5.360 | 14.880 |
| `log -n 50 --oneline` | exact | 5 | 8.241 | 14.355 | 1.742× | 11.840 | 18.920 |
| `log -n 50 --oneline -- Cargo.toml` | exact | 5 | 19.007 | 25.978 | 1.367× | 19.820 | 27.640 |
| `log --follow -n 20 --oneline -- Cargo.toml` | exact | 5 | 19.700 | 19.891 | 1.010× | 18.310 | 23.000 |
| `show --stat HEAD` | exact | 5 | 15.300 | 15.556 | 1.017× | 15.500 | 19.070 |
| `show --cc 9487bd04c07e04100a7b0ba9641dc00c1be9a990` | exact | 5 | 11.470 | 16.628 | 1.450× | 15.440 | 19.160 |
| `blame Cargo.toml` | exact | 5 | 113.060 | 128.730 | 1.139× | 79.260 | 54.440 |
| `grep -F TODO` | exact | 5 | 180.521 | 169.551 | 0.939× | 42.260 | 48.800 |
| `grep -E 'TODO\|FIXME'` | exact | 5 | 190.645 | 110.583 | 0.580× | 40.640 | 52.200 |
| `branch -a` | exact | 5 | 7.151 | 6.700 | 0.937× | 4.940 | 14.930 |
| `tag --sort=-v:refname` | exact | 5 | 11.865 | 15.865 | 1.337× | 5.390 | 15.360 |
| `for-each-ref` | exact | 5 | 16.468 | 15.696 | 0.953× | 19.480 | 18.290 |
| `rev-list --count HEAD` | exact | 5 | 19.729 | 21.867 | 1.108× | 8.700 | 21.440 |
| `rev-list --first-parent HEAD~50..HEAD` | exact | 5 | 12.823 | 9.875 | 0.770× | 7.690 | 17.950 |
| `merge-base 9487bd04c07e04100a7b0ba9641dc00c1be9a990^1 9487bd04c07e04100a7b0ba9641dc00c1be9a990^2` | exact | 5 | 7.699 | 13.833 | 1.797× | 7.080 | 17.800 |
| `merge-tree --write-tree 9487bd04c07e04100a7b0ba9641dc00c1be9a990^1 9487bd04c07e04100a7b0ba9641dc00c1be9a990^2` | exact | 5 | 12.933 | 13.086 | 1.012× | 9.400 | 19.700 |
| `status --porcelain=v1` | exact | 5 | 33.050 | 30.015 | 0.908× | 8.370 | 20.530 |
| `diff --stat` | exact | 5 | 17.785 | 23.380 | 1.315× | 6.700 | 18.760 |
| `diff --cached --stat` | exact | 5 | 14.296 | 31.498 | 2.203× | 8.740 | 19.100 |
| `add -A` | state | 5 | 35.897 | 45.636 | 1.271× | 6.330 | 22.050 |
| `commit -qm ledger` | state | 5 | 35.585 | 27.047 | 0.760× | 13.120 | 23.210 |
| `checkout -q --detach HEAD~1` | state | 5 | 33.016 | 33.165 | 1.005× | 14.120 | 23.160 |

### Upstream scorecard

The omitted ratios mark failed or skipped comparisons. Each ID resolves to the command, input generator and fixture in the runner. The [snapshot](benchmarks/bf237385-linux-x86_64.json) retains per-pair measurements. Both generated profiles include DAG, sparse, and Smart HTTP clone ladders.

#### Linux matrix (72 cases)

| Case | Parity | Pairs | Git ms | rgit ms | rgit/Git | Git MiB | rgit MiB |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: |
| `mega_p9300_fast_export_100` | output differs | 1 | 128,423.323 | 58,661.826 | 0.457× | 1,631.960 | 123.070 |
| `mega_p0001_rev_list_objects_500` | exact | 5 | 465.809 | 656.503 | 1.409× | 735.690 | 80.740 |
| `mega_p5600_bundle_create_100` | state | 3 | 6,906.104 | 4,978.195 | 0.721× | 1,376.040 | 696.420 |
| `mega_p0003_cat_file_batch_check_10k` | exact | 5 | 80.934 | 91.375 | 1.129× | 298.270 | 13.930 |
| `mega_p4200_cherry` | exact | 3 | 1,357.286 | 383.506 | 0.283× | 815.810 | 116.620 |
| `mega_p0001_alternates_walk` | exact | 5 | 164.066 | 234.385 | 1.429× | 98.480 | 116.820 |
| `mega_p4200_pickaxe_literal` | exact | 3 | 9,144.698 | 5,551.341 | 0.607× | 1,186.140 | 717.130 |
| `mega_p5601_clone_tree` | state | 1 | 51,088.967 | 19,471.617 | 0.381× | 3,539.570 | 920.680 |
| `mega_p5601_clone_blob_depth` | state | 5 | 310.322 | 277.174 | 0.893× | 451.270 | 25.420 |
| `mega_p0006_checkout_distant` | state | 3 | 8,364.323 | 8,842.062 | 1.057× | 1,553.950 | 577.230 |
| `mega_p1400_for_each_ref_merged` | exact | 5 | 208.079 | 243.372 | 1.170× | 324.840 | 126.220 |
| `mega_p1400_for_each_ref_no_merged` | exact | 5 | 174.336 | 206.061 | 1.182× | 323.150 | 126.280 |
| `mega_p6030_cold_bisect` | exact | 5 | 206.476 | 169.193 | 0.819× | 102.140 | 123.880 |
| `mega_p4205_combined_range` | exact | 5 | 290.569 | 734.184 | 2.527× | 593.700 | 149.650 |
| `mega_p7820_mac_ere_aws` | exact | 3 | 2,883.582 | 1,965.886 | 0.682× | 1,026.710 | 461.560 |
| `mega_p3400_mega_renames` | state | 5 | 589.829 | 463.613 | 0.786× | 480.070 | 93.380 |
| `mega_p0001_rev_list_count_head` | exact | 3 | 1,196.158 | 653.335 | 0.546× | 265.250 | 124.510 |
| `mega_p0001_rev_list_first_parent_50` | exact | 5 | 3.218 | 5.324 | 1.654× | 26.450 | 14.620 |
| `mega_p0001_rev_list_count_range` | exact | 5 | 40.337 | 64.079 | 1.589× | 102.660 | 77.140 |
| `mega_p1500_log_date_order_20` | exact | 5 | 21.480 | 6.588 | 0.307× | 105.510 | 15.700 |
| `mega_p1500_rev_list_topo_100` | exact | 5 | 31.328 | 75.090 | 2.397× | 96.590 | 78.990 |
| `mega_p1501_rev_parse_verify` | exact | 5 | 2.573 | 4.013 | 1.560× | 4.130 | 13.130 |
| `mega_p6100_describe_tags` | exact | 5 | 64.980 | 126.525 | 1.947× | 354.210 | 113.020 |
| `mega_p6030_rev_list_bisect` | exact | 5 | 224.602 | 221.608 | 0.987× | 102.070 | 124.050 |
| `mega_p0001_rev_list_objects_100` | exact | 5 | 316.103 | 457.981 | 1.449× | 616.600 | 53.150 |
| `mega_p0002_ls_tree_gpu` | exact | 5 | 42.864 | 61.036 | 1.424× | 332.010 | 25.680 |
| `mega_p1500_topo_tools` | exact | 5 | 158.646 | 121.057 | 0.763× | 551.370 | 104.670 |
| `mega_p6100_linux_describe` | exact | 5 | 95.954 | 158.049 | 1.647× | 189.430 | 82.100 |
| `mega_p6010_merge_base` | exact | 5 | 5.551 | 10.800 | 1.946× | 84.820 | 22.980 |
| `mega_p6010_merge_base_all` | exact | 5 | 4.533 | 10.062 | 2.220× | 84.860 | 23.160 |
| `mega_p6010_merge_tree_write_tree` | exact | 5 | 7.088 | 14.066 | 1.984× | 94.120 | 23.710 |
| `mega_p6011_rev_list_left_right_count` | exact | 5 | 33.424 | 64.530 | 1.931× | 102.100 | 78.360 |
| `mega_p6011_merge_base_independent` | exact | 5 | 5.975 | 13.203 | 2.210× | 93.550 | 26.850 |
| `mega_p6011_all_tags` | exact | 5 | 99.824 | 173.082 | 1.734× | 315.000 | 113.380 |
| `mega_p4205_log_pretty_1000` | exact | 5 | 33.225 | 49.493 | 1.490× | 291.280 | 33.710 |
| `mega_p4209_pickaxe_path` | exact | 5 | 19.782 | 44.409 | 2.245× | 188.070 | 63.350 |
| `mega_p4211_line_log` | exact | 3 | 1,155.022 | 302.199 | 0.262× | 802.500 | 172.680 |
| `mega_p4220_log_grep_ere` | exact | 5 | 19.138 | 28.118 | 1.469× | 164.280 | 23.070 |
| `mega_p4221_log_grep_fixed` | exact | 5 | 11.769 | 16.798 | 1.427× | 120.250 | 19.830 |
| `mega_p8020_log_path_50` | exact | 5 | 26.075 | 78.803 | 3.022× | 275.050 | 119.550 |
| `mega_p8020_blame_hot_path` | exact | 5 | 520.437 | 456.185 | 0.877× | 835.200 | 231.990 |
| `mega_p7821_grep_fixed_head` | exact | 5 | 5.132 | 6.283 | 1.224× | 15.860 | 15.730 |
| `mega_p7820_grep_ere_head` | exact | 5 | 5.915 | 6.625 | 1.120× | 15.470 | 15.710 |
| `mega_p7822_grep_perl_head` | exact | 5 | 4.749 | 6.634 | 1.397× | 15.910 | 15.800 |
| `mega_p4216_follow_linux` | exact | 3 | 11,974.921 | 2,563.715 | 0.214× | 2,756.670 | 178.150 |
| `mega_p4205_linux_numstat` | exact | 5 | 131.731 | 174.234 | 1.323× | 348.650 | 73.700 |
| `mega_p4205_ignore_missing` | exact | 5 | 6.140 | 13.429 | 2.187× | 36.010 | 17.670 |
| `mega_p4205_combined` | exact | 5 | 68.799 | 168.136 | 2.444× | 433.370 | 118.470 |
| `mega_p8020_zig_last` | exact | 5 | 104.774 | 141.219 | 1.348× | 591.010 | 154.630 |
| `mega_p7820_mac_ere` | exact | 5 | 7.608 | 7.450 | 0.979× | 15.630 | 15.910 |
| `mega_p4211_line_full` | exact | 5 | 269.619 | 177.602 | 0.659× | 301.680 | 153.500 |
| `mega_p0009_diff_pathspec` | exact | 5 | 19.654 | 6.866 | 0.349× | 30.290 | 15.300 |
| `mega_p4000_diff_histogram` | exact | 3 | 5,127.398 | 1,796.348 | 0.350× | 756.490 | 352.290 |
| `mega_p4002_diff_color_moved` | output differs | 1 | 212,886.628 | 19,109.097 | 0.090× | 1,003.920 | 492.940 |
| `mega_p0003_cat_file_batch_check_5k` | exact | 5 | 34.159 | 20.990 | 0.614× | 285.010 | 18.050 |
| `mega_p1006_cat_file_batch_all_unordered` | exact | 3 | 20,859.463 | 17,709.306 | 0.849× | 7,351.690 | 709.720 |
| `mega_p1006_cat_sorted` | exact | 3 | 4,242.221 | 2,623.182 | 0.618× | 923.050 | 11.550 |
| `mega_p1450_repo_structure` | exact | 1 | 231,633.058 | 27,783.796 | 0.120× | 14,341.060 | 1,651.560 |
| `mega_p5313_pack_objects_range_50` | output differs | 3 | 4,937.480 | 5,196.810 | 1.053× | 972.130 | 501.120 |
| `mega_p5315_pack_objects_blob_none` | output differs | 3 | 934.787 | 1,031.768 | 1.104× | 691.900 | 338.420 |
| `mega_p1450_verify_pack_stat` | exact | 1 | 450,392.118 | 63,340.107 | 0.141× | 8,198.170 | 1,200.480 |
| `mega_p6300_for_each_ref_all` | exact | 5 | 10.369 | 8.444 | 0.814× | 207.190 | 13.170 |
| `mega_p6300_for_each_ref_tags_top20` | exact | 5 | 19.848 | 21.575 | 1.087× | 207.660 | 15.000 |
| `mega_p0002_ls_files_stage` | exact | 5 | 58.293 | 81.172 | 1.392× | 29.980 | 22.290 |
| `mega_p0005_status_porcelain` | exact | 3 | 161.047 | 89.904 | 0.558× | 30.520 | 29.920 |
| `mega_p0005_status_uno` | exact | 5 | 55.820 | 58.949 | 1.056× | 30.520 | 26.570 |
| `mega_p3010_ls_files_others` | exact | 5 | 128.051 | 55.459 | 0.433× | 30.150 | 25.650 |
| `mega_p4000_diff_files_raw` | exact | 5 | 52.360 | 60.975 | 1.165× | 30.540 | 25.790 |
| `mega_p4000_diff_index_cached` | exact | 5 | 18.459 | 23.466 | 1.271× | 31.690 | 26.730 |
| `mega_p0007_apply_cached_index` | state | 5 | 79.413 | 64.291 | 0.810× | 30.250 | 40.080 |
| `mega_p0090_write_tree_after_apply` | state | 5 | 71.954 | 85.260 | 1.185× | 44.270 | 39.410 |
| `mega_p5300_count_objects_verbose` | exact | 5 | 3.661 | 5.194 | 1.419× | 4.070 | 10.310 |

#### Synthetic medium (101 cases)

| Case | Parity | Pairs | Git ms | rgit ms | rgit/Git | Git MiB | rgit MiB |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: |
| `syn_p0001_first_parent_n1000` | exact | 5 | 5.379 | 6.419 | 1.193× | 5.660 | 16.440 |
| `syn_p1500_date_order_20_n1000` | exact | 5 | 4.835 | 8.156 | 1.687× | 5.880 | 16.980 |
| `syn_p6100_describe_n1000` | exact | 5 | 5.834 | 11.135 | 1.909× | 5.440 | 17.460 |
| `syn_p8020_log_path_10_n1000` | exact | 5 | 5.913 | 8.539 | 1.444× | 6.130 | 17.400 |
| `syn_p8020_last_modified_n1000` | exact | 5 | 4.573 | 5.715 | 1.250× | 6.010 | 17.880 |
| `syn_p8020_go_two_n1000` | exact | 5 | 4.979 | 5.255 | 1.055× | 5.710 | 17.200 |
| `syn_p8020_zig_last_n1000` | exact | 5 | 6.559 | 10.193 | 1.554× | 6.450 | 18.370 |
| `syn_p6010_merge_base_n1000` | exact | 5 | 3.584 | 5.963 | 1.664× | 5.330 | 16.120 |
| `syn_p0001_first_parent_n2000` | exact | 5 | 3.602 | 4.606 | 1.279× | 5.860 | 16.430 |
| `syn_p1500_date_order_20_n2000` | exact | 5 | 5.609 | 5.918 | 1.055× | 6.120 | 17.150 |
| `syn_p6100_describe_n2000` | exact | 5 | 4.437 | 5.972 | 1.346× | 5.680 | 17.690 |
| `syn_p8020_log_path_10_n2000` | exact | 5 | 5.336 | 7.590 | 1.422× | 6.370 | 17.790 |
| `syn_p8020_last_modified_n2000` | exact | 5 | 5.040 | 7.105 | 1.410× | 6.280 | 17.530 |
| `syn_p8020_go_two_n2000` | exact | 5 | 4.832 | 7.362 | 1.524× | 6.100 | 17.050 |
| `syn_p8020_zig_last_n2000` | exact | 5 | 9.543 | 13.357 | 1.400× | 7.340 | 19.480 |
| `syn_p6010_merge_base_n2000` | exact | 5 | 4.476 | 4.720 | 1.055× | 5.590 | 15.980 |
| `syn_p0001_first_parent_n4000` | exact | 5 | 4.252 | 6.550 | 1.540× | 6.080 | 16.260 |
| `syn_p1500_date_order_20_n4000` | exact | 5 | 4.205 | 5.330 | 1.268× | 6.310 | 16.890 |
| `syn_p6100_describe_n4000` | exact | 5 | 3.335 | 4.740 | 1.421× | 5.950 | 17.530 |
| `syn_p8020_log_path_10_n4000` | exact | 5 | 3.798 | 7.046 | 1.855× | 6.640 | 17.710 |
| `syn_p8020_last_modified_n4000` | exact | 5 | 3.762 | 7.944 | 2.112× | 6.490 | 17.720 |
| `syn_p8020_go_two_n4000` | exact | 5 | 6.787 | 9.003 | 1.327× | 6.530 | 17.320 |
| `syn_p8020_zig_last_n4000` | exact | 5 | 16.948 | 20.262 | 1.196× | 9.030 | 20.890 |
| `syn_p6010_merge_base_n4000` | exact | 5 | 3.094 | 3.631 | 1.174× | 5.820 | 16.020 |
| `syn_p0002_ls_files_stage` | exact | 5 | 12.545 | 12.220 | 0.974× | 5.190 | 13.740 |
| `syn_p0005_status` | exact | 5 | 43.664 | 20.777 | 0.476× | 6.990 | 18.730 |
| `syn_p0005_status_uno` | exact | 5 | 38.221 | 21.682 | 0.567× | 6.800 | 18.520 |
| `syn_p0004_status_ignorecase` | exact | 5 | 47.039 | 20.795 | 0.442× | 7.100 | 19.130 |
| `syn_p0100_check_ignore_glob` | exact | 5 | 392.298 | 80.734 | 0.206× | 5.360 | 16.480 |
| `syn_p3010_ls_files_others` | exact | 5 | 9.832 | 10.161 | 1.033× | 5.420 | 15.420 |
| `syn_p7300_clean_dry_run` | exact | 5 | 13.328 | 19.256 | 1.445× | 5.390 | 15.840 |
| `syn_p7810_grep_worktree` | exact | 5 | 49.318 | 17.333 | 0.351× | 5.950 | 16.080 |
| `syn_p7821_grep_fixed` | exact | 5 | 57.127 | 19.008 | 0.333× | 5.980 | 16.200 |
| `syn_p7820_grep_ere` | exact | 5 | 70.152 | 24.483 | 0.349× | 5.660 | 16.710 |
| `syn_p7822_grep_perl` | exact | 5 | 60.268 | 24.938 | 0.414× | 6.020 | 16.500 |
| `syn_p7820_mac_ere` | exact | 5 | 89.007 | 34.791 | 0.391× | 5.740 | 16.060 |
| `syn_p4001_diff_no_index` | exact | 5 | 22.342 | 17.598 | 0.788× | 4.930 | 16.210 |
| `syn_p0007_add_narrow` | state | 5 | 29.047 | 23.908 | 0.823× | 6.010 | 18.340 |
| `syn_p0007_apply_index` | state | 5 | 15.021 | 20.416 | 1.359× | 5.990 | 19.750 |
| `syn_p0090_write_tree` | state | 5 | 12.890 | 18.857 | 1.463× | 5.550 | 19.380 |
| `syn_p0006_checkout_switch` | state | 5 | 308.835 | 250.320 | 0.811× | 7.430 | 33.300 |
| `syn_p7102_reset_hard` | state | 5 | 283.261 | 163.906 | 0.579× | 7.340 | 31.470 |
| `syn_p3400_rebase_linear` | state | 5 | 433.267 | 125.022 | 0.289× | 8.600 | 27.790 |
| `syn_p0008_odb_fsync_add` | state | 5 | 56.907 | 47.354 | 0.832× | 5.950 | 18.960 |
| `syn_p1400_reflog_raw` | exact | 5 | 4.691 | 5.330 | 1.136× | 5.370 | 15.640 |
| `syn_p7300_clean_ignored_target` | exact | 5 | 14.254 | 17.538 | 1.230× | 5.450 | 15.690 |
| `syn_p0002_ls_files` | exact | 5 | 7.682 | 8.234 | 1.072× | 5.240 | 13.840 |
| `syn_p0090_write_tree_cold` | state | 5 | 11.828 | 24.981 | 2.112× | 5.490 | 19.850 |
| `syn_p0005_status_ignored_dirs` | exact | 5 | 63.224 | 41.368 | 0.654× | 7.430 | 18.810 |
| `syn_p0006_vscode_attributes_checkout` | state | 5 | 215.317 | 179.664 | 0.834× | 6.700 | 29.820 |
| `syn_p7810_grep_bre_alternation` | exact | 5 | 51.449 | 22.016 | 0.428× | 5.770 | 16.720 |
| `syn_p4200_log_bre_alternation` | exact | 5 | 4.508 | 5.170 | 1.147× | 5.720 | 17.840 |
| `syn_p5413_push_one_file` | state | 5 | 52.998 | 37.112 | 0.700× | 6.200 | 19.710 |
| `syn_p0002_status_flat_10k` | exact | 5 | 54.004 | 40.471 | 0.749× | 6.830 | 18.390 |
| `syn_p3400_mega_renames` | state | 5 | 76.158 | 76.167 | 1.000× | 6.780 | 24.340 |
| `syn_p2000_set_sparse_index` | state | 5 | 148.529 | 278.801 | 1.877× | 7.950 | 28.480 |
| `syn_p2000_set_non_cone` | state | 5 | 145.425 | 269.885 | 1.856× | 5.610 | 29.590 |
| `syn_p2000_sparse_status_n2000` | exact | 5 | 8.410 | 7.211 | 0.857× | 5.230 | 16.670 |
| `syn_p2000_sparse_diff_n2000` | exact | 5 | 5.441 | 7.436 | 1.367× | 4.940 | 14.910 |
| `syn_p2000_sparse_status_n4000` | exact | 5 | 7.359 | 8.630 | 1.173× | 5.390 | 16.470 |
| `syn_p2000_sparse_diff_n4000` | exact | 5 | 5.079 | 6.560 | 1.292× | 4.890 | 15.070 |
| `syn_p2000_sparse_status_n8000` | exact | 5 | 8.836 | 7.102 | 0.804× | 5.510 | 16.470 |
| `syn_p2000_sparse_diff_n8000` | exact | 5 | 6.217 | 11.740 | 1.888× | 4.870 | 14.930 |
| `syn_p9210_scalar_reconfigure` | state differs | 5 | 14.701 | 8.678 | 0.590× | 2.770 | 14.250 |
| `syn_p6300_count_files` | exact | 5 | 5.550 | 8.585 | 1.547× | 4.830 | 16.070 |
| `syn_p1400_contention_files` | state | 5 | 264.618 | 295.918 | 1.118× | 12.460 | 18.610 |
| `syn_p6300_count_reftable` | exact | 5 | 3.106 | 3.227 | 1.039× | 4.660 | 17.070 |
| `syn_p1400_contention_reftable` | skipped | 1 | 399.424 | 338.021 | — | 12.320 | 22.840 |
| `syn_p0001_reftable_rev_list_all_count` | exact | 5 | 4.699 | 7.089 | 1.509× | 5.780 | 17.960 |
| `syn_p1400_reftable_batch` | state | 5 | 9.582 | 13.226 | 1.380× | 6.210 | 21.550 |
| `syn_p1400_reftable_delete` | state | 5 | 3.270 | 5.047 | 1.543× | 4.670 | 17.540 |
| `syn_p6300_for_each_ref_all` | exact | 5 | 7.551 | 8.720 | 1.155× | 4.840 | 17.460 |
| `syn_p6300_for_each_ref_prefix` | exact | 5 | 3.982 | 4.772 | 1.198× | 4.840 | 16.630 |
| `syn_p1501_rev_parse_ref` | exact | 5 | 2.562 | 3.701 | 1.445× | 4.500 | 16.110 |
| `syn_p1400_update_ref_stdin_files` | state | 5 | 19.791 | 20.098 | 1.016× | 5.590 | 17.900 |
| `syn_p5413_connectivity_push` | state | 5 | 46.074 | 23.648 | 0.513× | 7.330 | 21.680 |
| `syn_p5552_push_hidden_refs` | state | 5 | 38.976 | 27.283 | 0.700× | 6.880 | 21.590 |
| `syn_p5516_push_delete_refspecs` | state | 5 | 297.144 | 29.292 | 0.099× | 6.820 | 21.560 |
| `syn_p5550_fetch_tags` | state | 5 | 44.532 | 14.636 | 0.329× | 8.390 | 20.280 |
| `syn_p1401_reftable_tombstone_scan` | exact | 5 | 3.285 | 5.068 | 1.543× | 4.760 | 17.140 |
| `syn_p1400_update_ref_stdin_reftable` | state | 5 | 4.611 | 7.522 | 1.631× | 5.530 | 19.900 |
| `syn_p1400_packed_delete` | state | 5 | 7.375 | 6.682 | 0.906× | 4.730 | 15.430 |
| `syn_p5310_bitmap_count_objects` | exact | 5 | 4.619 | 6.798 | 1.472× | 5.860 | 17.550 |
| `syn_p5313_pack_objects_bitmap` | exact | 5 | 11.701 | 15.356 | 1.312× | 6.180 | 19.650 |
| `syn_p5315_pack_objects_filter_blob_none` | exact | 5 | 9.321 | 13.999 | 1.502× | 6.180 | 19.570 |
| `syn_p5314_repack_adf` | state | 5 | 93.340 | 102.924 | 1.103× | 8.760 | 35.550 |
| `syn_p5302_index_pack_stdin` | state | 5 | 32.039 | 39.737 | 1.240× | 4.890 | 17.670 |
| `syn_p5601_clone_reference` | state | 5 | 17.217 | 11.380 | 0.661× | 5.720 | 19.820 |
| `syn_p5600_clone_filter_tree0` | state | 5 | 58.800 | 44.483 | 0.757× | 6.180 | 20.660 |
| `syn_p9300_fast_export` | output differs | 5 | 22.164 | 49.543 | 2.235× | 6.880 | 17.540 |
| `syn_p9300_fast_import` | state | 5 | 201.975 | 404.731 | 2.004× | 6.340 | 17.700 |
| `syn_p1006_cat_sorted` | exact | 5 | 4.210 | 4.477 | 1.063× | 4.720 | 14.180 |
| `syn_p1450_repo_structure` | exact | 5 | 13.746 | 20.961 | 1.525× | 7.100 | 17.340 |
| `syn_p5600_clone_http_no_checkout` | state | 5 | 111.534 | 169.549 | 1.520× | 9.020 | 25.010 |
| `syn_p5600_clone_http_checkout` | state | 5 | 125.990 | 201.736 | 1.601× | 9.020 | 24.610 |
| `syn_p5300_count_objects_verbose` | exact | 5 | 3.482 | 5.201 | 1.494× | 4.590 | 13.280 |
| `syn_p5303_many_packs_cat_file` | exact | 5 | 6.415 | 8.892 | 1.386× | 5.150 | 16.890 |
| `syn_p5326_midx_bitmap_count` | exact | 5 | 7.064 | 5.162 | 0.731× | 5.460 | 15.820 |
| `syn_p5326_midx_write_bitmap` | state | 5 | 5.719 | 7.889 | 1.379× | 4.610 | 17.410 |
| `syn_p5332_multi_pack_reuse` | output differs | 5 | 10.401 | 20.928 | 2.012× | 6.020 | 18.910 |
| `syn_p1006_alternate_batch` | exact | 5 | 6.394 | 10.410 | 1.628× | 4.720 | 15.900 |

#### Synthetic wave18 (101 cases)

| Case | Parity | Pairs | Git ms | rgit ms | rgit/Git | Git MiB | rgit MiB |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: |
| `syn_p0001_first_parent_n4000` | exact | 5 | 4.729 | 6.375 | 1.348× | 6.090 | 16.470 |
| `syn_p1500_date_order_20_n4000` | exact | 5 | 4.218 | 7.217 | 1.711× | 6.410 | 16.980 |
| `syn_p6100_describe_n4000` | exact | 5 | 4.568 | 6.464 | 1.415× | 5.990 | 17.890 |
| `syn_p8020_log_path_10_n4000` | exact | 5 | 5.119 | 6.520 | 1.274× | 6.710 | 17.500 |
| `syn_p8020_last_modified_n4000` | exact | 5 | 5.480 | 6.982 | 1.274× | 6.550 | 17.490 |
| `syn_p8020_go_two_n4000` | exact | 5 | 4.548 | 5.984 | 1.316× | 6.430 | 17.130 |
| `syn_p8020_zig_last_n4000` | exact | 5 | 14.120 | 18.611 | 1.318× | 9.070 | 21.300 |
| `syn_p6010_merge_base_n4000` | exact | 5 | 4.909 | 5.437 | 1.108× | 5.840 | 16.270 |
| `syn_p0001_first_parent_n8000` | exact | 5 | 3.226 | 5.094 | 1.579× | 6.350 | 16.400 |
| `syn_p1500_date_order_20_n8000` | exact | 5 | 5.476 | 7.790 | 1.423× | 7.060 | 17.200 |
| `syn_p6100_describe_n8000` | exact | 5 | 5.121 | 8.874 | 1.733× | 6.810 | 17.730 |
| `syn_p8020_log_path_10_n8000` | exact | 5 | 6.061 | 7.586 | 1.252× | 7.410 | 17.660 |
| `syn_p8020_last_modified_n8000` | exact | 5 | 7.026 | 6.819 | 0.971× | 7.180 | 17.570 |
| `syn_p8020_go_two_n8000` | exact | 5 | 5.679 | 11.717 | 2.063× | 7.170 | 17.820 |
| `syn_p8020_zig_last_n8000` | exact | 5 | 24.492 | 35.576 | 1.453× | 12.550 | 25.280 |
| `syn_p6010_merge_base_n8000` | exact | 5 | 3.504 | 4.569 | 1.304× | 6.190 | 15.950 |
| `syn_p0001_first_parent_n16000` | exact | 5 | 6.512 | 7.051 | 1.083× | 6.940 | 16.550 |
| `syn_p1500_date_order_20_n16000` | exact | 5 | 7.070 | 10.402 | 1.471× | 8.270 | 17.150 |
| `syn_p6100_describe_n16000` | exact | 5 | 6.232 | 11.618 | 1.864× | 7.940 | 18.370 |
| `syn_p8020_log_path_10_n16000` | exact | 5 | 5.843 | 8.571 | 1.467× | 8.740 | 18.490 |
| `syn_p8020_last_modified_n16000` | exact | 5 | 3.643 | 6.871 | 1.886× | 8.590 | 18.230 |
| `syn_p8020_go_two_n16000` | exact | 5 | 5.178 | 6.294 | 1.216× | 8.340 | 18.050 |
| `syn_p8020_zig_last_n16000` | exact | 5 | 45.512 | 63.871 | 1.403× | 19.730 | 32.480 |
| `syn_p6010_merge_base_n16000` | exact | 5 | 5.339 | 5.549 | 1.039× | 6.690 | 16.300 |
| `syn_p0002_ls_files_stage` | exact | 5 | 30.434 | 29.180 | 0.959× | 13.410 | 17.540 |
| `syn_p0005_status` | exact | 5 | 119.806 | 86.243 | 0.720× | 13.700 | 24.690 |
| `syn_p0005_status_uno` | exact | 5 | 49.248 | 51.883 | 1.054× | 13.620 | 22.450 |
| `syn_p0004_status_ignorecase` | exact | 5 | 120.083 | 61.313 | 0.511× | 13.670 | 24.690 |
| `syn_p0100_check_ignore_glob` | exact | 3 | 22,956.458 | 549.690 | 0.024× | 13.510 | 22.110 |
| `syn_p3010_ls_files_others` | exact | 5 | 57.333 | 32.297 | 0.563× | 13.360 | 19.390 |
| `syn_p7300_clean_dry_run` | exact | 5 | 64.327 | 85.869 | 1.335× | 13.400 | 21.370 |
| `syn_p7810_grep_worktree` | exact | 5 | 324.355 | 70.908 | 0.219× | 14.080 | 21.840 |
| `syn_p7821_grep_fixed` | exact | 5 | 389.993 | 64.574 | 0.166× | 14.140 | 21.740 |
| `syn_p7820_grep_ere` | exact | 5 | 394.066 | 73.546 | 0.187× | 13.690 | 22.960 |
| `syn_p7822_grep_perl` | exact | 5 | 407.966 | 94.984 | 0.233× | 14.080 | 22.690 |
| `syn_p7820_mac_ere` | exact | 5 | 393.041 | 94.980 | 0.242× | 13.710 | 21.410 |
| `syn_p4001_diff_no_index` | exact | 5 | 25.338 | 15.925 | 0.629× | 4.940 | 16.080 |
| `syn_p0007_add_narrow` | state | 5 | 31.682 | 27.038 | 0.853× | 13.200 | 21.700 |
| `syn_p0007_apply_index` | state | 5 | 31.721 | 35.942 | 1.133× | 13.370 | 26.690 |
| `syn_p0090_write_tree` | state | 5 | 21.987 | 26.144 | 1.189× | 13.330 | 26.520 |
| `syn_p0006_checkout_switch` | state | 3 | 1,982.346 | 1,494.217 | 0.754× | 19.960 | 113.330 |
| `syn_p7102_reset_hard` | state | 3 | 1,927.946 | 1,088.401 | 0.565× | 19.770 | 101.890 |
| `syn_p3400_rebase_linear` | state | 3 | 1,948.712 | 594.267 | 0.305× | 24.060 | 61.870 |
| `syn_p0008_odb_fsync_add` | state | 5 | 92.457 | 80.080 | 0.866× | 13.310 | 25.540 |
| `syn_p1400_reflog_raw` | exact | 5 | 6.615 | 9.679 | 1.463× | 5.440 | 15.730 |
| `syn_p7300_clean_ignored_target` | exact | 5 | 63.495 | 97.721 | 1.539× | 13.470 | 21.680 |
| `syn_p0002_ls_files` | exact | 5 | 12.727 | 15.514 | 1.219× | 13.410 | 17.480 |
| `syn_p0090_write_tree_cold` | state | 5 | 48.939 | 97.454 | 1.991× | 12.310 | 37.970 |
| `syn_p0005_status_ignored_dirs` | exact | 5 | 348.350 | 125.316 | 0.360× | 17.200 | 24.610 |
| `syn_p0006_vscode_attributes_checkout` | state | 3 | 1,664.777 | 1,178.397 | 0.708× | 16.870 | 86.620 |
| `syn_p7810_grep_bre_alternation` | exact | 5 | 298.900 | 70.693 | 0.237× | 13.730 | 22.380 |
| `syn_p4200_log_bre_alternation` | exact | 5 | 3.863 | 5.232 | 1.354× | 6.570 | 17.940 |
| `syn_p5413_push_one_file` | state | 5 | 68.341 | 34.335 | 0.502× | 10.770 | 19.620 |
| `syn_p0002_status_flat_10k` | exact | 5 | 14.841 | 14.801 | 0.997× | 6.740 | 17.460 |
| `syn_p3400_mega_renames` | state | 5 | 225.039 | 137.444 | 0.611× | 9.380 | 29.870 |
| `syn_p2000_set_sparse_index` | state | 5 | 531.369 | 625.790 | 1.178× | 18.910 | 66.100 |
| `syn_p2000_set_non_cone` | state | 5 | 676.878 | 1,280.251 | 1.891× | 10.770 | 70.030 |
| `syn_p2000_sparse_status_n10000` | exact | 5 | 17.653 | 12.940 | 0.733× | 5.810 | 16.440 |
| `syn_p2000_sparse_diff_n10000` | exact | 5 | 7.378 | 8.351 | 1.132× | 4.890 | 15.090 |
| `syn_p2000_sparse_status_n20000` | exact | 5 | 16.696 | 10.033 | 0.601× | 6.340 | 16.490 |
| `syn_p2000_sparse_diff_n20000` | exact | 5 | 7.624 | 9.720 | 1.275× | 4.890 | 14.980 |
| `syn_p2000_sparse_status_n40000` | exact | 5 | 29.819 | 12.206 | 0.409× | 7.410 | 16.470 |
| `syn_p2000_sparse_diff_n40000` | exact | 5 | 5.343 | 6.877 | 1.287× | 5.020 | 14.890 |
| `syn_p9210_scalar_reconfigure` | state differs | 5 | 23.786 | 10.515 | 0.442× | 2.840 | 14.200 |
| `syn_p6300_count_files` | exact | 5 | 4.394 | 9.662 | 2.199× | 5.000 | 16.030 |
| `syn_p1400_contention_files` | failed | 1 | 602.797 | 1,706.128 | — | 12.460 | 19.830 |
| `syn_p6300_count_reftable` | exact | 5 | 8.902 | 12.144 | 1.364× | 4.770 | 17.050 |
| `syn_p1400_contention_reftable` | skipped | 3 | 719.171 | 1,243.438 | — | 12.450 | 32.110 |
| `syn_p0001_reftable_rev_list_all_count` | exact | 5 | 16.649 | 29.215 | 1.755× | 7.870 | 20.310 |
| `syn_p1400_reftable_batch` | state | 5 | 17.642 | 24.877 | 1.410× | 6.590 | 21.490 |
| `syn_p1400_reftable_delete` | state | 5 | 7.195 | 10.880 | 1.512× | 4.750 | 17.730 |
| `syn_p6300_for_each_ref_all` | exact | 5 | 35.473 | 31.521 | 0.889× | 5.640 | 22.270 |
| `syn_p6300_for_each_ref_prefix` | exact | 5 | 15.506 | 13.275 | 0.856× | 5.010 | 17.380 |
| `syn_p1501_rev_parse_ref` | exact | 5 | 5.423 | 6.006 | 1.108× | 4.740 | 16.040 |
| `syn_p1400_update_ref_stdin_files` | state | 5 | 32.566 | 39.794 | 1.222× | 5.940 | 19.010 |
| `syn_p5413_connectivity_push` | state | 5 | 200.604 | 87.240 | 0.435× | 13.520 | 30.140 |
| `syn_p5552_push_hidden_refs` | state | 5 | 171.948 | 72.913 | 0.424× | 12.440 | 29.940 |
| `syn_p5516_push_delete_refspecs` | state | 3 | 1,429.095 | 105.369 | 0.074× | 12.870 | 32.240 |
| `syn_p5550_fetch_tags` | state | 5 | 207.861 | 73.476 | 0.353× | 17.500 | 28.350 |
| `syn_p1401_reftable_tombstone_scan` | exact | 5 | 10.532 | 9.960 | 0.946× | 4.970 | 17.610 |
| `syn_p1400_update_ref_stdin_reftable` | state | 5 | 14.850 | 15.368 | 1.035× | 5.680 | 19.520 |
| `syn_p1400_packed_delete` | state | 5 | 49.196 | 20.135 | 0.409× | 9.840 | 15.480 |
| `syn_p5310_bitmap_count_objects` | exact | 5 | 8.119 | 10.519 | 1.296× | 7.260 | 19.350 |
| `syn_p5313_pack_objects_bitmap` | exact | 5 | 32.222 | 56.189 | 1.744× | 10.420 | 30.890 |
| `syn_p5315_pack_objects_filter_blob_none` | exact | 5 | 33.723 | 52.639 | 1.561× | 10.490 | 31.060 |
| `syn_p5314_repack_adf` | state | 5 | 556.195 | 984.262 | 1.770× | 24.710 | 138.710 |
| `syn_p5302_index_pack_stdin` | state | 5 | 197.416 | 160.129 | 0.811× | 7.250 | 22.990 |
| `syn_p5601_clone_reference` | state | 5 | 35.720 | 37.466 | 1.049× | 7.370 | 20.420 |
| `syn_p5600_clone_filter_tree0` | state | 5 | 326.417 | 134.609 | 0.412× | 11.100 | 25.050 |
| `syn_p9300_fast_export` | output differs | 5 | 186.503 | 493.538 | 2.646× | 17.170 | 18.790 |
| `syn_p9300_fast_import` | state | 3 | 2,291.771 | 4,439.421 | 1.937× | 15.020 | 24.190 |
| `syn_p1006_cat_sorted` | exact | 5 | 28.171 | 24.655 | 0.875× | 6.670 | 13.990 |
| `syn_p1450_repo_structure` | exact | 5 | 135.223 | 165.130 | 1.221× | 20.290 | 20.670 |
| `syn_p5600_clone_http_no_checkout` | state | 5 | 383.266 | 358.936 | 0.937× | 9.880 | 42.030 |
| `syn_p5600_clone_http_checkout` | state | 5 | 314.345 | 299.129 | 0.952× | 10.050 | 41.870 |
| `syn_p5300_count_objects_verbose` | exact | 5 | 4.941 | 7.993 | 1.618× | 5.520 | 13.370 |
| `syn_p5303_many_packs_cat_file` | exact | 5 | 31.091 | 39.392 | 1.267× | 8.570 | 23.110 |
| `syn_p5326_midx_bitmap_count` | exact | 5 | 10.781 | 10.652 | 0.988× | 7.620 | 15.890 |
| `syn_p5326_midx_write_bitmap` | state | 5 | 15.204 | 20.180 | 1.327× | 5.410 | 19.650 |
| `syn_p5332_multi_pack_reuse` | output differs | 5 | 43.785 | 87.998 | 2.010× | 9.950 | 30.030 |
| `syn_p1006_alternate_batch` | exact | 5 | 11.989 | 12.721 | 1.061× | 5.520 | 16.750 |

### Reproduction

Follow the [four-shard instructions](benchmarks/README.md#repeating-a-baseline).
The [ledger driver](../scripts/bench_oss_ledger.py) combines the raw OSS and
matrix files with `snapshot`. Keep the separate shootout summaries and compare
case keys, failures and parity before comparing times.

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
