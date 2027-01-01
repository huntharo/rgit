# Local repository and transport benchmarks

## Post-Wave-22 results at `a9eab4e4`

[OSS and matrix data](benchmarks/a9eab4e4-linux-x86_64.json) · [Clone shootout](benchmarks/a9eab4e4-clone-shootout.json) · [Schema and reproduction](benchmarks/README.md) · [Upstream coverage](upstream-perf-matrix.md) · [Compatibility](compatibility.md)

### Losses and limits

- **One of 274 matrix attempts failed under concurrent ref updates.** On the wave18 reftable backend, Git failed one of 240 updates (`error: cannot lock references`), while rgit completed all 240. rgit completed every contention trial on both `files` and `reftable` at both scales (zero rgit failures across all 476 attempts, resolving Wave 21’s `HEAD.lock` failure on wave18 `files`). The scorecards retain the skipped attempt without a ratio.
- **Thirteen completed comparisons differed.** Six fast exports, Linux moved-color diff, two Linux pack streams and two synthetic multi-pack reuse streams differed on stdout. Both synthetic Scalar reconfigurations differed in state. These are the same 13 cases as Waves 20 and 21.
- **Distant Linux checkout regressed; small-range merge-base and path history still trail Git.** On Linux, `mega_p0006_checkout_distant` rose from 8.84 s (1.057×) to 21.60 s (2.322×) against Git’s 9.30 s across all three trials. Linux `merge-base --all` (2.821×), `merge-base` (2.455×–2.515×), `merge-tree` (2.392×–2.413×) and daily path history (59.572 ms vs. Git’s 27.411 ms, 2.173×) remain the largest losses, even though path history halved from 115.707 ms in Wave 21.
- **Memory depends on the workload.** Git used less peak RSS in 200 of 201 completed synthetic cases (only wave18 `syn_p1450_repo_structure` favored rgit at 18.76 vs. 20.38 MiB) and 8 of 10 Smart HTTP clones (vscode HTTP clones used less peak RSS with rgit at 0.896× and 0.902×, while rust was within 1%).
- **Git ignored `tree:0` in seven cases.** This affects both synthetic profiles and the five local clones in the [shootout](#clone-shootout).

### Executive summary

Wave 22 improved every benchmark suite on wall time and cut peak RSS across OSS, the matrix and the shootout. Daily commands matched in all 150 cases at 0.948× wall and 1.010× peak RSS (down from 0.982× / 1.165×). Maintenance fell from 0.439× to 0.325× (24/27 wins): Linux changed-path graph write dropped from 158.09 s to 46.59 s against Git’s 102.42 s (0.455×), and 10k `cat-file --batch-check` fell from 142.62 ms to 31.48 ms (0.361×). On Linux, `status -uno` dropped from 179.40 ms to 60.12 ms (0.990×), unordered all-object listing dropped from 17.71 s to 8.79 s against Git’s 21.13 s (0.416×), and the 72-case Linux matrix fell from 0.947× to 0.732× (43/72 wins). Synthetic medium crossed below parity at 0.993× (101/101 completed), led by wave18 fast import falling 24× from 4.44 s to 184.4 ms against Git’s 1.10 s (0.168×).

Each ratio is the equal-weight geometric mean of per-case rgit/Git median ratios.
Lower is better. Wins count strictly lower wall medians. All includes every completed case.
Verified includes only `exact` and `state` rows. The OSS, matrix and shootout groups are disjoint.

| Suite | Attempts | All wins/total | All wall | All RSS | Verified wins/total | Verified wall | Verified RSS |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| Daily | 150 | 57/150 | 0.948× | 1.010× | 57/150 | 0.948× | 1.010× |
| Maintenance and transfer | 27 | 24/27 | 0.325× | 0.271× | 21/24 | 0.309× | 0.244× |
| All OSS | 177 | 81/177 | 0.805× | 0.826× | 78/174 | 0.812× | 0.830× |
| Linux matrix | 72 | 43/72 | 0.732× | 0.293× | 40/68 | 0.772× | 0.287× |
| Synthetic medium | 101 | 35/101 | 0.993× | 2.718× | 34/98 | 0.992× | 2.699× |
| Synthetic wave18 | 101 | 46/100 | 0.833× | 2.235× | 44/97 | 0.832× | 2.212× |
| Both synthetic profiles | 202 | 81/201 | 0.910× | 2.466× | 78/195 | 0.909× | 2.445× |
| Full matrix | 274 | 124/273 | 0.859× | 1.407× | 118/263 | 0.871× | 1.404× |
| Clone shootout | 25 | 22/25 | 0.358× | 0.627× | 22/25 | 0.358× | 0.627× |

### Wave 18 through Wave 22

Each cell gives **wall / peak RSS** for all completions in that snapshot. Wave 18
attempted 98 cases per synthetic profile, then each grew to 101. The full matrix
completed 267/268, 273/274, 273/274, 271/274 and 273/274 cases respectively. Wave 18 has
no published shootout. The newer snapshots use the same six OSS HEADs.

| Suite | [18 · b3b12cb0](benchmarks/b3b12cb0-linux-x86_64.json) | [19 · 414014e7](benchmarks/414014e7-linux-x86_64.json) | [20 · 4c718fb1](benchmarks/4c718fb1-linux-x86_64.json) | [21 · bf237385](benchmarks/bf237385-linux-x86_64.json) | [22 · a9eab4e4](benchmarks/a9eab4e4-linux-x86_64.json) |
| --- | ---: | ---: | ---: | ---: | ---: |
| Daily | 1.173× / 1.287× | 1.063× / 1.458× | 0.985× / 1.348× | 0.982× / 1.165× | 0.948× / 1.010× |
| Maintenance and transfer | 0.390× / 0.230× | 0.529× / 0.239× | 0.360× / 0.239× | 0.439× / 0.260× | 0.325× / 0.271× |
| All OSS | 0.992× / 0.990× | 0.956× / 1.107× | 0.845× / 1.035× | 0.868× / 0.927× | 0.805× / 0.826× |
| Linux matrix | 0.843× / 0.336× | 0.954× / 0.322× | 0.853× / 0.349× | 0.947× / 0.327× | 0.732× / 0.293× |
| Synthetic medium | 1.183× / 3.273× | 1.166× / 3.561× | 1.085× / 3.161× | 1.030× / 3.065× | 0.993× / 2.718× |
| Synthetic wave18 | 1.185× / 2.776× | 1.168× / 2.938× | 0.950× / 2.450× | 0.901× / 2.477× | 0.833× / 2.235× |
| Both synthetic profiles | 1.184× / 3.014× | 1.167× / 3.233× | 1.015× / 2.781× | 0.964× / 2.757× | 0.910× / 2.466× |
| Full matrix | 1.082× / 1.682× | 1.106× / 1.760× | 0.970× / 1.609× | 0.959× / 1.565× | 0.859× / 1.407× |
| Clone shootout | — | 1.263× / 1.235× | 0.335× / 0.642× | 0.340× / 0.655× | 0.358× / 0.627× |

Restricting each series to case keys verified in all five runs gives these wall ratios in wave order.

- 170 OSS cases averaged 1.020× → 0.975× → 0.859× → 0.877× → 0.821×.
- 254 matrix cases averaged 1.091× → 1.108× → 0.976× → 0.967× → 0.870×.

### Clone shootout

Git reported that it ignored `tree:0` in all five `file://` shootout cases and in
`syn_p5600_clone_filter_tree0` at both synthetic scales (medium 0.640×,
wave18 0.297×). The synthetic server repository `single.git` leaves
`uploadpack.allowFilter` unset. The Linux matrix fixture enables it.
The clone state check compares only HEAD, so matching tips cannot establish
equivalent filtering, object sets or transferred bytes.

The 25-case shootout averaged 0.358× wall and 0.627× RSS (22/25 wall wins, 12/25 RSS wins). Excluding its five
`tree:0` cases gives 0.612× wall and 0.932× RSS across the other 20 cases.

The ten localhost Smart HTTP v2 clones averaged 0.549× wall and 1.137× RSS
(10/10 wall wins; peak RSS fell from 1.241× in Wave 21, with vscode below Git in both modes).
With initial checkout, the five clones averaged 0.528× wall and 1.136× RSS.
All 25 cases passed the state checks; the three `--reference` losses were near-ties within 0.5 ms
(gitoxide 1.008×, git 1.006×, vscode 1.001×). The five `--reference` cases were measured on a
matching same-mount 8-vCPU VM with identical executable digests after an initial cross-mount
`/home` → `/tmp` run triggered C Git’s pack-copy fallback. Indexing checks the object listing.
Each cell shows **rgit/Git** followed by **rgit / Git** times. Linux runs separately in the matrix.

| Repository | `index-pack` | HTTP no checkout | HTTP + checkout | `--reference` | `--filter=tree:0` |
| --- | ---: | ---: | ---: | ---: | ---: |
| gitoxide | 0.504× (3.910 / 7.763 s) | 0.539× (4.740 / 8.797 s) | 0.600× (5.567 / 9.283 s) | 1.008× (58.920 / 58.461 ms) | 0.045× (0.422 / 9.325 s) |
| git | 0.494× (4.096 / 8.300 s) | 0.492× (5.674 / 11.536 s) | 0.495× (5.846 / 11.811 s) | 1.006× (47.363 / 47.080 ms) | 0.047× (0.445 / 9.461 s) |
| go | 0.493× (5.187 / 10.516 s) | 0.498× (8.470 / 17.019 s) | 0.519× (9.371 / 18.047 s) | 0.615× (22.581 / 36.709 ms) | 0.036× (0.606 / 16.902 s) |
| vscode | 0.624× (26.095 / 41.793 s) | 0.558× (29.229 / 52.343 s) | 0.505× (24.525 / 48.598 s) | 1.001× (42.674 / 42.618 ms) | 0.038× (1.861 / 49.407 s) |
| rust | 0.544× (17.817 / 32.752 s) | 0.818× (52.498 / 64.166 s) | 0.528× (40.228 / 76.192 s) | 0.855× (23.555 / 27.550 ms) | 0.043× (2.713 / 62.929 s) |

### Daily commands across six repositories

Clean and dirty states count separately. `M` is the most recent two-parent merge
returned by Git. Daily geometric mean wall ratio improved from 0.982× to 0.948× and peak RSS from 1.165× to 1.010×. Linux `status -uno` improved from 2.240× to 0.990× and `blame` averaged 0.871× across all six repos (down from 1.118×), while fast single-digit-millisecond commands (`branch -a`, `rev-list --first-parent`, `merge-base`) remain sensitive to process startup overhead.

| Operation | Wins/completed | Verified | Wall rgit/Git | RSS rgit/Git |
| --- | ---: | ---: | ---: | ---: |
| `status --porcelain=v1` (clean) | 5/6 | 6/6 | 0.655× | 1.567× |
| `status -uno` | 1/6 | 6/6 | 1.429× | 1.189× |
| `diff --stat` (clean) | 2/6 | 6/6 | 1.193× | 1.470× |
| `ls-files` | 1/6 | 6/6 | 1.183× | 1.331× |
| `log -n 50 --oneline` | 0/6 | 6/6 | 1.072× | 0.665× |
| `log -n 50 --oneline -- <path>` | 0/6 | 6/6 | 1.792× | 0.564× |
| `log --follow -n 20 --oneline -- <path>` | 5/6 | 6/6 | 0.708× | 0.452× |
| `show --stat HEAD` | 1/6 | 6/6 | 0.836× | 0.596× |
| `show --cc M` | 2/6 | 6/6 | 0.695× | 0.422× |
| `blame <path>` | 4/6 | 6/6 | 0.828× | 0.578× |
| `grep -F TODO` | 6/6 | 6/6 | 0.226× | 1.138× |
| `grep -E 'TODO\|FIXME'` | 6/6 | 6/6 | 0.264× | 1.153× |
| `branch -a` | 1/6 | 6/6 | 1.183× | 2.321× |
| `tag --sort=-v:refname` | 0/6 | 6/6 | 1.241× | 2.642× |
| `for-each-ref` | 2/6 | 6/6 | 1.017× | 0.322× |
| `rev-list --count HEAD` | 5/6 | 6/6 | 0.654× | 0.763× |
| `rev-list --first-parent HEAD~50..HEAD` | 0/6 | 6/6 | 1.458× | 1.052× |
| `merge-base M^1 M^2` | 0/6 | 6/6 | 1.755× | 1.305× |
| `merge-tree --write-tree M^1 M^2` | 0/6 | 6/6 | 1.744× | 1.125× |
| `status --porcelain=v1` (dirty) | 5/6 | 6/6 | 0.678× | 1.653× |
| `diff --stat` (dirty) | 2/6 | 6/6 | 1.188× | 1.538× |
| `diff --cached --stat` (staged) | 3/6 | 6/6 | 1.120× | 1.284× |
| `add -A` | 1/6 | 6/6 | 1.151× | 2.198× |
| `commit -qm ledger` | 5/6 | 6/6 | 0.819× | 1.057× |
| `checkout -q --detach HEAD~1` | 0/6 | 6/6 | 1.376× | 0.617× |

### Host and fixtures

Four 8-vCPU AMD EPYC x86-64 Boat VMs ran Ubuntu 24.04.4 LTS with kernel
`7.0.0-44-generic`, 16 GiB nominal RAM (16,371,296 KiB on all four A–D VMs),
Python 3.12.3 and Git 2.56.1 from `ppa:git-core/ppa` (`1:2.56.1-0ppa1~ubuntu24.04.1`).
A golden base VM built `a9eab4e441179f5fa644082f818fd5ea74a8f914` with Rust 1.100.1 in locked release mode
and was forked into the four benchmark shards (`--no-snapshots`). Both executable
SHA-256 digests (`rgit` `3603e803a841`, `git` `08ca4d2ee4d8`)
matched across all four VMs before and after timing, as well as on the matching
same-mount 8-vCPU VM (`16,371,352` KiB RAM) used for the five `--reference` shootout cases.
The ledger records A’s host details and the earliest A–C shard start (`2027-01-01T18:11:38Z`).

| Shard | Sequential workloads | Attempts |
| --- | --- | ---: |
| A | Linux daily, maintenance and matrix | 106 |
| B | Five other daily repositories, then vscode and Rust maintenance | 143 |
| C | Synthetic medium, then wave18 | 202 |
| D | Five cases on each of five independent full clones (`--reference` rerun same-mount) | 25 |

Each clone used the exact pinned HEAD from Wave 21 and a reachable changed-path commit graph.
Compared with Wave 21, A and B had different ref digests for rust, vscode, gitoxide and slightly
different pack sizes across all six clones. D matched B’s ref digests on all five repos; its
pack sizes differed on gitoxide, go, vscode. Ref sets, pack layouts and VM load limit
attribution of small changes to code alone.

| Repository | HEAD | Hot path | Commits | Files | A/B pack MiB | D pack MiB |
| --- | --- | --- | ---: | ---: | ---: | ---: |
| torvalds/linux | `f69035c81d74` | `init/main.c` | 1,533,532 | 98,464 | 6,489.63 | — |
| rust-lang/rust | `1ed841bfe850` | `Cargo.lock` | 353,147 | 65,773 | 1,067.37 | 1,067.37 |
| golang/go | `7e6bb52768a8` | `src/runtime/proc.go` | 69,666 | 16,828 | 474.01 | 473.95 |
| microsoft/vscode | `19d8695c7850` | `package.json` | 174,360 | 21,775 | 1,592.97 | 1,762.09 |
| git/git | `b8df996a24bc` | `Makefile` | 83,404 | 4,882 | 316.54 | 316.54 |
| GitoxideLabs/gitoxide | `9487bd04c07e` | `Cargo.toml` | 18,383 | 3,903 | 369.73 | 396.33 |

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
| `status --porcelain=v1` | exact | 5 | 186.538 | 77.232 | 0.414× | 30.720 | 31.170 |
| `status -uno` | exact | 5 | 60.745 | 60.119 | 0.990× | 114.030 | 62.600 |
| `diff --stat` | exact | 5 | 37.069 | 37.055 | 1.000× | 30.730 | 24.460 |
| `ls-files` | exact | 5 | 27.235 | 27.946 | 1.026× | 30.300 | 22.900 |
| `log -n 50 --oneline` | exact | 5 | 9.888 | 10.001 | 1.011× | 52.260 | 16.210 |
| `log -n 50 --oneline -- init/main.c` | exact | 5 | 27.411 | 59.572 | 2.173× | 284.640 | 62.400 |
| `log --follow -n 20 --oneline -- init/main.c` | exact | 5 | 667.011 | 179.867 | 0.270× | 578.160 | 103.270 |
| `show --stat HEAD` | exact | 5 | 93.948 | 8.655 | 0.092× | 441.560 | 17.710 |
| `show --cc f69035c81d74357401522b7e4275fa6d7f482a85` | exact | 5 | 92.763 | 8.769 | 0.095× | 441.330 | 16.810 |
| `blame init/main.c` | exact | 5 | 550.564 | 443.110 | 0.805× | 836.970 | 284.490 |
| `grep -F TODO` | exact | 5 | 853.077 | 286.696 | 0.336× | 134.590 | 87.930 |
| `grep -E 'TODO\|FIXME'` | exact | 5 | 829.230 | 329.112 | 0.397× | 139.960 | 90.520 |
| `branch -a` | exact | 5 | 3.281 | 4.247 | 1.294× | 4.570 | 12.090 |
| `tag --sort=-v:refname` | exact | 5 | 3.887 | 4.572 | 1.176× | 4.760 | 12.300 |
| `for-each-ref` | exact | 5 | 12.031 | 8.706 | 0.724× | 218.940 | 14.510 |
| `rev-list --count HEAD` | exact | 3 | 1,141.876 | 572.847 | 0.502× | 265.410 | 61.130 |
| `rev-list --first-parent HEAD~50..HEAD` | exact | 5 | 5.722 | 8.809 | 1.539× | 29.300 | 15.210 |
| `merge-base f69035c81d74357401522b7e4275fa6d7f482a85^1 f69035c81d74357401522b7e4275fa6d7f482a85^2` | exact | 5 | 8.045 | 20.231 | 2.515× | 88.520 | 45.330 |
| `merge-tree --write-tree f69035c81d74357401522b7e4275fa6d7f482a85^1 f69035c81d74357401522b7e4275fa6d7f482a85^2` | exact | 5 | 7.474 | 17.879 | 2.392× | 99.640 | 46.150 |
| `status --porcelain=v1` | exact | 5 | 170.575 | 85.502 | 0.501× | 30.820 | 32.350 |
| `diff --stat` | exact | 5 | 38.144 | 37.340 | 0.979× | 30.750 | 26.960 |
| `diff --cached --stat` | exact | 5 | 16.257 | 15.463 | 0.951× | 32.850 | 26.960 |
| `add -A` | state | 5 | 176.308 | 178.734 | 1.014× | 30.140 | 46.180 |
| `commit -qm ledger` | state | 5 | 99.907 | 51.593 | 0.516× | 51.240 | 41.520 |
| `checkout -q --detach HEAD~1` | state | 5 | 149.702 | 171.847 | 1.148× | 304.610 | 60.680 |
| `fetch -q ../sender refs/heads/ledger:refs/heads/ledger` | state | 5 | 449.685 | 19.428 | 0.043× | 645.780 | 17.240 |
| `push -q ../remote.git refs/heads/ledger:refs/heads/ledger` | state | 5 | 477.211 | 47.396 | 0.099× | 645.730 | 18.070 |
| `count-objects -v` | exact | 5 | 3.122 | 4.061 | 1.301× | 4.320 | 10.900 |
| `cat-file --batch-check` | exact | 5 | 87.172 | 31.475 | 0.361× | 293.540 | 16.900 |
| `fast-export HEAD~100..HEAD` | output differs | 1 | 92,152.283 | 48,363.783 | 0.525× | 1,532.880 | 700.310 |
| `bundle create range.bundle HEAD~100..HEAD` | state | 3 | 8,114.497 | 4,900.230 | 0.604× | 1,402.320 | 631.160 |
| `cherry v6.1 v6.2` | exact | 3 | 1,190.658 | 140.778 | 0.118× | 824.230 | 51.750 |
| `commit-graph write --reachable --changed-paths` | state | 1 | 102,418.088 | 46,591.131 | 0.455× | 6,504.330 | 1,722.690 |
| `fsck --strict --no-dangling` | exact | 1 | 761,199.784 | 126,813.584 | 0.167× | 9,372.810 | 1,816.820 |

#### rust-lang/rust

Merge `M` is `1ed841bfe850a21e08e4daeba6f4d1da9d17f9cc`.

| Command | Parity | Pairs | Git ms | rgit ms | rgit/Git | Git MiB | rgit MiB |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: |
| `status --porcelain=v1` | exact | 5 | 64.092 | 32.050 | 0.500× | 23.730 | 27.550 |
| `status -uno` | exact | 5 | 20.206 | 28.749 | 1.423× | 39.540 | 32.070 |
| `diff --stat` | exact | 5 | 16.594 | 16.694 | 1.006× | 23.750 | 23.210 |
| `ls-files` | exact | 5 | 13.147 | 12.509 | 0.951× | 23.470 | 19.780 |
| `log -n 50 --oneline` | exact | 5 | 3.720 | 3.767 | 1.013× | 32.650 | 15.590 |
| `log -n 50 --oneline -- Cargo.lock` | exact | 5 | 6.307 | 10.737 | 1.702× | 94.590 | 29.710 |
| `log --follow -n 20 --oneline -- Cargo.lock` | exact | 5 | 17.844 | 15.880 | 0.890× | 122.730 | 36.280 |
| `show --stat HEAD` | exact | 5 | 6.226 | 9.022 | 1.449× | 38.100 | 22.720 |
| `show --cc 1ed841bfe850a21e08e4daeba6f4d1da9d17f9cc` | exact | 5 | 3.397 | 5.904 | 1.738× | 26.590 | 19.210 |
| `blame Cargo.lock` | exact | 5 | 995.194 | 865.839 | 0.870× | 593.930 | 359.050 |
| `grep -F TODO` | exact | 5 | 580.880 | 76.152 | 0.131× | 31.460 | 48.790 |
| `grep -E 'TODO\|FIXME'` | exact | 5 | 585.406 | 83.041 | 0.142× | 33.240 | 49.220 |
| `branch -a` | exact | 5 | 2.389 | 3.044 | 1.274× | 4.490 | 12.210 |
| `tag --sort=-v:refname` | exact | 5 | 1.629 | 2.659 | 1.632× | 4.230 | 12.280 |
| `for-each-ref` | exact | 5 | 3.786 | 4.620 | 1.220× | 41.930 | 14.150 |
| `rev-list --count HEAD` | exact | 5 | 219.440 | 114.294 | 0.521× | 66.070 | 29.140 |
| `rev-list --first-parent HEAD~50..HEAD` | exact | 5 | 2.522 | 3.783 | 1.500× | 20.190 | 15.030 |
| `merge-base 1ed841bfe850a21e08e4daeba6f4d1da9d17f9cc^1 1ed841bfe850a21e08e4daeba6f4d1da9d17f9cc^2` | exact | 5 | 1.848 | 3.252 | 1.760× | 9.550 | 14.280 |
| `merge-tree --write-tree 1ed841bfe850a21e08e4daeba6f4d1da9d17f9cc^1 1ed841bfe850a21e08e4daeba6f4d1da9d17f9cc^2` | exact | 5 | 2.914 | 4.294 | 1.474× | 12.230 | 14.780 |
| `status --porcelain=v1` | exact | 5 | 91.609 | 42.759 | 0.467× | 23.630 | 29.080 |
| `diff --stat` | exact | 5 | 22.693 | 20.918 | 0.922× | 23.790 | 24.150 |
| `diff --cached --stat` | exact | 5 | 9.521 | 9.044 | 0.950× | 25.910 | 23.960 |
| `add -A` | state | 5 | 108.679 | 98.757 | 0.909× | 23.410 | 38.270 |
| `commit -qm ledger` | state | 5 | 54.024 | 48.314 | 0.894× | 31.680 | 35.530 |
| `checkout -q --detach HEAD~1` | state | 5 | 66.553 | 87.719 | 1.318× | 120.230 | 55.340 |
| `fetch -q ../sender refs/heads/ledger:refs/heads/ledger` | state | 5 | 114.577 | 40.959 | 0.357× | 179.380 | 17.200 |
| `push -q ../remote.git refs/heads/ledger:refs/heads/ledger` | state | 5 | 117.083 | 16.767 | 0.143× | 179.340 | 18.010 |
| `count-objects -v` | exact | 5 | 2.539 | 2.822 | 1.111× | 4.200 | 10.900 |
| `cat-file --batch-check` | exact | 5 | 49.325 | 18.000 | 0.365× | 95.320 | 16.620 |
| `fast-export HEAD~100..HEAD` | output differs | 3 | 23,595.184 | 7,695.152 | 0.326× | 416.950 | 335.250 |
| `bundle create range.bundle HEAD~100..HEAD` | state | 3 | 1,440.404 | 665.710 | 0.462× | 462.830 | 349.160 |
| `cherry HEAD~100 HEAD` | exact | 5 | 132.202 | 22.107 | 0.167× | 215.910 | 27.820 |
| `commit-graph write --reachable --changed-paths` | state | 1 | 32,214.064 | 11,644.364 | 0.361× | 1,382.500 | 834.470 |
| `fsck --strict --no-dangling` | exact | 1 | 185,189.529 | 28,704.526 | 0.155× | 1,756.750 | 873.360 |

#### golang/go

Merge `M` is `42d178985de65fbaa31be70dec5b53cda834933e`.

| Command | Parity | Pairs | Git ms | rgit ms | rgit/Git | Git MiB | rgit MiB |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: |
| `status --porcelain=v1` | exact | 5 | 19.199 | 14.268 | 0.743× | 10.500 | 18.780 |
| `status -uno` | exact | 5 | 7.106 | 15.192 | 2.138× | 12.550 | 18.270 |
| `diff --stat` | exact | 5 | 5.944 | 7.466 | 1.256× | 9.040 | 15.030 |
| `ls-files` | exact | 5 | 4.877 | 5.661 | 1.161× | 8.650 | 13.340 |
| `log -n 50 --oneline` | exact | 5 | 2.983 | 3.180 | 1.066× | 17.740 | 15.280 |
| `log -n 50 --oneline -- src/runtime/proc.go` | exact | 5 | 13.704 | 23.772 | 1.735× | 43.100 | 35.920 |
| `log --follow -n 20 --oneline -- src/runtime/proc.go` | exact | 5 | 17.500 | 12.555 | 0.717× | 37.500 | 26.030 |
| `show --stat HEAD` | exact | 5 | 26.232 | 30.121 | 1.148× | 42.200 | 49.340 |
| `show --cc 42d178985de65fbaa31be70dec5b53cda834933e` | exact | 5 | 10.186 | 3.678 | 0.361× | 42.510 | 16.650 |
| `blame src/runtime/proc.go` | exact | 5 | 419.568 | 198.148 | 0.472× | 263.960 | 164.500 |
| `grep -F TODO` | exact | 5 | 142.404 | 29.930 | 0.210× | 21.740 | 30.410 |
| `grep -E 'TODO\|FIXME'` | exact | 5 | 121.539 | 30.502 | 0.251× | 22.040 | 30.910 |
| `branch -a` | exact | 5 | 1.694 | 2.552 | 1.506× | 4.510 | 12.090 |
| `tag --sort=-v:refname` | exact | 5 | 2.041 | 2.236 | 1.096× | 4.570 | 12.530 |
| `for-each-ref` | exact | 5 | 3.236 | 4.117 | 1.272× | 36.080 | 14.780 |
| `rev-list --count HEAD` | exact | 5 | 19.972 | 12.698 | 0.636× | 18.880 | 22.030 |
| `rev-list --first-parent HEAD~50..HEAD` | exact | 5 | 1.973 | 2.596 | 1.316× | 10.820 | 14.900 |
| `merge-base 42d178985de65fbaa31be70dec5b53cda834933e^1 42d178985de65fbaa31be70dec5b53cda834933e^2` | exact | 5 | 1.825 | 3.136 | 1.718× | 10.140 | 14.590 |
| `merge-tree --write-tree 42d178985de65fbaa31be70dec5b53cda834933e^1 42d178985de65fbaa31be70dec5b53cda834933e^2` | exact | 5 | 2.984 | 5.244 | 1.757× | 15.270 | 18.100 |
| `status --porcelain=v1` | exact | 5 | 16.026 | 12.735 | 0.795× | 10.390 | 20.030 |
| `diff --stat` | exact | 5 | 6.239 | 6.424 | 1.030× | 9.740 | 17.590 |
| `diff --cached --stat` | exact | 5 | 4.795 | 6.236 | 1.301× | 12.180 | 17.870 |
| `add -A` | state | 5 | 22.791 | 32.884 | 1.443× | 9.070 | 22.590 |
| `commit -qm ledger` | state | 5 | 12.933 | 11.184 | 0.865× | 26.860 | 23.350 |
| `checkout -q --detach HEAD~1` | state | 5 | 26.936 | 45.770 | 1.699× | 35.460 | 32.000 |

#### microsoft/vscode

Merge `M` is `1cb6dce3936f875891252699a6be69debe3ae0f4`.

| Command | Parity | Pairs | Git ms | rgit ms | rgit/Git | Git MiB | rgit MiB |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: |
| `status --porcelain=v1` | exact | 5 | 47.752 | 23.686 | 0.496× | 12.620 | 21.460 |
| `status -uno` | exact | 5 | 10.575 | 17.673 | 1.671× | 18.860 | 19.520 |
| `diff --stat` | exact | 5 | 10.139 | 19.144 | 1.888× | 12.130 | 16.030 |
| `ls-files` | exact | 5 | 6.914 | 8.264 | 1.195× | 11.790 | 14.400 |
| `log -n 50 --oneline` | exact | 5 | 4.001 | 4.549 | 1.137× | 27.960 | 15.460 |
| `log -n 50 --oneline -- package.json` | exact | 5 | 8.670 | 17.313 | 1.997× | 68.250 | 30.620 |
| `log --follow -n 20 --oneline -- package.json` | exact | 5 | 9.061 | 10.426 | 1.151× | 84.890 | 24.400 |
| `show --stat HEAD` | exact | 5 | 11.677 | 15.112 | 1.294× | 29.240 | 27.190 |
| `show --cc 1cb6dce3936f875891252699a6be69debe3ae0f4` | exact | 5 | 3.444 | 4.081 | 1.185× | 37.530 | 16.530 |
| `blame package.json` | exact | 5 | 308.937 | 309.160 | 1.001× | 471.770 | 204.080 |
| `grep -F TODO` | exact | 5 | 270.139 | 51.753 | 0.192× | 40.820 | 40.750 |
| `grep -E 'TODO\|FIXME'` | exact | 5 | 238.023 | 46.183 | 0.194× | 41.490 | 42.970 |
| `branch -a` | exact | 5 | 15.320 | 10.754 | 0.702× | 12.020 | 15.340 |
| `tag --sort=-v:refname` | exact | 5 | 2.038 | 2.498 | 1.226× | 4.630 | 12.530 |
| `for-each-ref` | exact | 5 | 18.337 | 11.506 | 0.627× | 130.080 | 21.060 |
| `rev-list --count HEAD` | exact | 5 | 77.607 | 41.791 | 0.538× | 37.390 | 24.900 |
| `rev-list --first-parent HEAD~50..HEAD` | exact | 5 | 1.956 | 2.511 | 1.284× | 15.980 | 15.210 |
| `merge-base 1cb6dce3936f875891252699a6be69debe3ae0f4^1 1cb6dce3936f875891252699a6be69debe3ae0f4^2` | exact | 5 | 1.971 | 3.101 | 1.573× | 8.860 | 14.530 |
| `merge-tree --write-tree 1cb6dce3936f875891252699a6be69debe3ae0f4^1 1cb6dce3936f875891252699a6be69debe3ae0f4^2` | exact | 5 | 3.340 | 5.216 | 1.562× | 12.740 | 17.090 |
| `status --porcelain=v1` | exact | 5 | 36.162 | 18.258 | 0.505× | 12.350 | 22.840 |
| `diff --stat` | exact | 5 | 8.558 | 13.755 | 1.607× | 12.150 | 18.960 |
| `diff --cached --stat` | exact | 5 | 3.984 | 5.087 | 1.277× | 14.300 | 18.400 |
| `add -A` | state | 5 | 43.812 | 50.149 | 1.145× | 11.780 | 26.730 |
| `commit -qm ledger` | state | 5 | 18.237 | 14.468 | 0.793× | 24.400 | 26.220 |
| `checkout -q --detach HEAD~1` | state | 5 | 30.045 | 53.531 | 1.782× | 78.120 | 36.260 |
| `fetch -q ../sender refs/heads/ledger:refs/heads/ledger` | state | 5 | 51.863 | 12.122 | 0.234× | 135.970 | 17.240 |
| `push -q ../remote.git refs/heads/ledger:refs/heads/ledger` | state | 5 | 62.134 | 24.702 | 0.398× | 136.070 | 18.180 |
| `count-objects -v` | exact | 5 | 1.910 | 2.467 | 1.292× | 4.380 | 10.840 |
| `cat-file --batch-check` | exact | 5 | 38.555 | 15.112 | 0.392× | 83.970 | 17.030 |
| `fast-export HEAD~100..HEAD` | output differs | 3 | 1,841.958 | 1,231.231 | 0.668× | 308.350 | 205.920 |
| `bundle create range.bundle HEAD~100..HEAD` | state | 5 | 294.313 | 176.950 | 0.601× | 250.870 | 197.150 |
| `cherry HEAD~100 HEAD` | exact | 5 | 12.590 | 4.904 | 0.390× | 105.930 | 16.080 |
| `commit-graph write --reachable --changed-paths` | state | 3 | 11,370.022 | 4,139.395 | 0.364× | 1,540.430 | 453.150 |
| `fsck --strict --no-dangling` | exact | 1 | 141,336.908 | 20,361.719 | 0.144× | 2,166.700 | 706.450 |

#### git/git

Merge `M` is `79d7d7515703b66dab75600cf8e65bcd26b32a8b`.

| Command | Parity | Pairs | Git ms | rgit ms | rgit/Git | Git MiB | rgit MiB |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: |
| `status --porcelain=v1` | exact | 5 | 8.647 | 10.028 | 1.160× | 8.170 | 17.150 |
| `status -uno` | exact | 5 | 4.421 | 5.395 | 1.220× | 8.060 | 16.930 |
| `diff --stat` | exact | 5 | 4.361 | 3.998 | 0.917× | 5.760 | 14.800 |
| `ls-files` | exact | 5 | 2.702 | 4.084 | 1.511× | 5.340 | 11.460 |
| `log -n 50 --oneline` | exact | 5 | 4.295 | 4.850 | 1.129× | 17.480 | 15.780 |
| `log -n 50 --oneline -- Makefile` | exact | 5 | 10.466 | 19.227 | 1.837× | 32.610 | 31.650 |
| `log --follow -n 20 --oneline -- Makefile` | exact | 5 | 27.772 | 21.250 | 0.765× | 50.980 | 36.400 |
| `show --stat HEAD` | exact | 5 | 2.439 | 3.603 | 1.477× | 11.220 | 17.580 |
| `show --cc 79d7d7515703b66dab75600cf8e65bcd26b32a8b` | exact | 5 | 3.331 | 4.284 | 1.286× | 15.650 | 17.090 |
| `blame Makefile` | exact | 5 | 500.774 | 455.153 | 0.909× | 262.530 | 193.060 |
| `grep -F TODO` | exact | 5 | 59.070 | 11.382 | 0.193× | 12.600 | 17.600 |
| `grep -E 'TODO\|FIXME'` | exact | 5 | 49.960 | 13.450 | 0.269× | 12.890 | 17.870 |
| `branch -a` | exact | 5 | 2.163 | 2.819 | 1.303× | 4.720 | 12.090 |
| `tag --sort=-v:refname` | exact | 5 | 2.026 | 2.603 | 1.285× | 4.660 | 12.480 |
| `for-each-ref` | exact | 5 | 3.261 | 4.758 | 1.459× | 15.840 | 15.460 |
| `rev-list --count HEAD` | exact | 5 | 23.329 | 19.825 | 0.850× | 19.890 | 21.770 |
| `rev-list --first-parent HEAD~50..HEAD` | exact | 5 | 2.069 | 3.264 | 1.578× | 11.430 | 14.960 |
| `merge-base 79d7d7515703b66dab75600cf8e65bcd26b32a8b^1 79d7d7515703b66dab75600cf8e65bcd26b32a8b^2` | exact | 5 | 2.326 | 3.955 | 1.700× | 10.960 | 14.520 |
| `merge-tree --write-tree 79d7d7515703b66dab75600cf8e65bcd26b32a8b^1 79d7d7515703b66dab75600cf8e65bcd26b32a8b^2` | exact | 5 | 4.110 | 7.532 | 1.833× | 16.140 | 19.530 |
| `status --porcelain=v1` | exact | 5 | 6.902 | 9.066 | 1.314× | 8.360 | 18.030 |
| `diff --stat` | exact | 5 | 5.878 | 7.989 | 1.359× | 7.570 | 16.940 |
| `diff --cached --stat` | exact | 5 | 5.431 | 4.940 | 0.910× | 9.770 | 17.150 |
| `add -A` | state | 5 | 9.515 | 10.734 | 1.128× | 6.750 | 18.750 |
| `commit -qm ledger` | state | 5 | 9.156 | 9.406 | 1.027× | 17.930 | 19.710 |
| `checkout -q --detach HEAD~1` | state | 5 | 7.365 | 8.250 | 1.120× | 19.380 | 20.220 |

#### GitoxideLabs/gitoxide

Merge `M` is `9487bd04c07e04100a7b0ba9641dc00c1be9a990`.

| Command | Parity | Pairs | Git ms | rgit ms | rgit/Git | Git MiB | rgit MiB |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: |
| `status --porcelain=v1` | exact | 5 | 8.517 | 7.590 | 0.891× | 8.420 | 16.590 |
| `status -uno` | exact | 5 | 4.581 | 6.365 | 1.389× | 9.190 | 18.400 |
| `diff --stat` | exact | 5 | 3.135 | 4.125 | 1.316× | 5.730 | 13.170 |
| `ls-files` | exact | 5 | 2.277 | 3.041 | 1.336× | 5.180 | 11.210 |
| `log -n 50 --oneline` | exact | 5 | 4.206 | 4.547 | 1.081× | 11.820 | 16.030 |
| `log -n 50 --oneline -- Cargo.toml` | exact | 5 | 7.690 | 10.814 | 1.406× | 19.550 | 25.150 |
| `log --follow -n 20 --oneline -- Cargo.toml` | exact | 5 | 7.581 | 6.276 | 0.828× | 18.410 | 20.960 |
| `show --stat HEAD` | exact | 5 | 3.581 | 4.172 | 1.165× | 15.170 | 16.710 |
| `show --cc 9487bd04c07e04100a7b0ba9641dc00c1be9a990` | exact | 5 | 2.627 | 3.272 | 1.246× | 14.990 | 16.230 |
| `blame Cargo.toml` | exact | 5 | 57.117 | 61.114 | 1.070× | 79.030 | 72.040 |
| `grep -F TODO` | exact | 5 | 63.313 | 24.413 | 0.386× | 41.580 | 45.740 |
| `grep -E 'TODO\|FIXME'` | exact | 5 | 61.912 | 28.225 | 0.456× | 40.910 | 49.860 |
| `branch -a` | exact | 5 | 2.163 | 2.611 | 1.207× | 4.870 | 12.090 |
| `tag --sort=-v:refname` | exact | 5 | 3.283 | 3.629 | 1.105× | 5.520 | 12.600 |
| `for-each-ref` | exact | 5 | 4.719 | 5.076 | 1.076× | 19.770 | 15.120 |
| `rev-list --count HEAD` | exact | 5 | 6.916 | 7.131 | 1.031× | 8.720 | 19.960 |
| `rev-list --first-parent HEAD~50..HEAD` | exact | 5 | 2.310 | 3.602 | 1.559× | 7.860 | 16.030 |
| `merge-base 9487bd04c07e04100a7b0ba9641dc00c1be9a990^1 9487bd04c07e04100a7b0ba9641dc00c1be9a990^2` | exact | 5 | 2.283 | 3.274 | 1.434× | 7.050 | 14.530 |
| `merge-tree --write-tree 9487bd04c07e04100a7b0ba9641dc00c1be9a990^1 9487bd04c07e04100a7b0ba9641dc00c1be9a990^2` | exact | 5 | 2.602 | 4.125 | 1.585× | 9.190 | 17.300 |
| `status --porcelain=v1` | exact | 5 | 8.540 | 6.699 | 0.784× | 8.550 | 17.590 |
| `diff --stat` | exact | 5 | 2.889 | 4.001 | 1.385× | 6.860 | 16.200 |
| `diff --cached --stat` | exact | 5 | 2.521 | 3.646 | 1.446× | 9.000 | 16.040 |
| `add -A` | state | 5 | 8.685 | 11.793 | 1.358× | 6.480 | 18.590 |
| `commit -qm ledger` | state | 5 | 8.018 | 7.429 | 0.927× | 13.380 | 19.950 |
| `checkout -q --detach HEAD~1` | state | 5 | 8.416 | 11.114 | 1.321× | 14.470 | 19.830 |

### Upstream scorecard

The omitted ratios mark failed or skipped comparisons. Each ID resolves to the command, input generator and fixture in the runner. The [snapshot](benchmarks/a9eab4e4-linux-x86_64.json) retains per-pair measurements. Both generated profiles include DAG, sparse, and Smart HTTP clone ladders.

#### Linux matrix (72 cases)

| Case | Parity | Pairs | Git ms | rgit ms | rgit/Git | Git MiB | rgit MiB |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: |
| `mega_p9300_fast_export_100` | output differs | 1 | 130,468.389 | 28,427.397 | 0.218× | 1,532.950 | 700.160 |
| `mega_p0001_rev_list_objects_500` | exact | 5 | 488.487 | 526.295 | 1.077× | 780.130 | 91.460 |
| `mega_p5600_bundle_create_100` | state | 3 | 5,435.132 | 3,629.210 | 0.668× | 1,399.210 | 635.550 |
| `mega_p0003_cat_file_batch_check_10k` | exact | 5 | 75.138 | 26.964 | 0.359× | 303.610 | 14.500 |
| `mega_p4200_cherry` | exact | 3 | 937.898 | 114.853 | 0.122× | 824.360 | 51.760 |
| `mega_p0001_alternates_walk` | exact | 5 | 140.571 | 78.063 | 0.555× | 98.780 | 52.360 |
| `mega_p4200_pickaxe_literal` | exact | 3 | 7,058.804 | 3,520.974 | 0.499× | 1,252.570 | 679.910 |
| `mega_p5601_clone_tree` | state | 1 | 37,481.198 | 14,538.630 | 0.388× | 3,549.700 | 1,065.710 |
| `mega_p5601_clone_blob_depth` | state | 5 | 339.131 | 269.583 | 0.795× | 461.620 | 25.430 |
| `mega_p0006_checkout_distant` | state | 3 | 9,303.075 | 21,600.649 | 2.322× | 1,554.260 | 530.860 |
| `mega_p1400_for_each_ref_merged` | exact | 5 | 256.993 | 198.119 | 0.771× | 330.120 | 68.720 |
| `mega_p1400_for_each_ref_no_merged` | exact | 5 | 231.305 | 200.319 | 0.866× | 328.660 | 68.780 |
| `mega_p6030_cold_bisect` | exact | 5 | 214.897 | 225.150 | 1.048× | 102.550 | 68.170 |
| `mega_p4205_combined_range` | exact | 5 | 345.452 | 690.176 | 1.998× | 589.250 | 295.560 |
| `mega_p7820_mac_ere_aws` | exact | 3 | 3,270.019 | 2,000.386 | 0.612× | 1,137.610 | 439.500 |
| `mega_p3400_mega_renames` | state | 5 | 572.481 | 433.357 | 0.757× | 478.120 | 94.580 |
| `mega_p0001_rev_list_count_head` | exact | 3 | 1,331.129 | 638.501 | 0.480× | 265.510 | 61.020 |
| `mega_p0001_rev_list_first_parent_50` | exact | 5 | 4.823 | 5.671 | 1.176× | 29.460 | 15.130 |
| `mega_p0001_rev_list_count_range` | exact | 5 | 42.929 | 31.386 | 0.731× | 103.010 | 45.720 |
| `mega_p1500_log_date_order_20` | exact | 5 | 20.116 | 6.528 | 0.325× | 106.580 | 15.960 |
| `mega_p1500_rev_list_topo_100` | exact | 5 | 25.544 | 30.225 | 1.183× | 96.840 | 46.780 |
| `mega_p1501_rev_parse_verify` | exact | 5 | 2.747 | 4.034 | 1.469× | 4.190 | 13.770 |
| `mega_p6100_describe_tags` | exact | 5 | 54.769 | 43.503 | 0.794× | 359.520 | 49.210 |
| `mega_p6030_rev_list_bisect` | exact | 5 | 192.774 | 158.116 | 0.820× | 102.660 | 68.230 |
| `mega_p0001_rev_list_objects_100` | exact | 5 | 445.692 | 411.105 | 0.922× | 657.330 | 52.230 |
| `mega_p0002_ls_tree_gpu` | exact | 5 | 47.863 | 52.812 | 1.103× | 346.010 | 25.020 |
| `mega_p1500_topo_tools` | exact | 5 | 150.375 | 94.254 | 0.627× | 550.680 | 46.840 |
| `mega_p6100_linux_describe` | exact | 5 | 125.311 | 75.674 | 0.604× | 193.410 | 47.530 |
| `mega_p6010_merge_base` | exact | 5 | 6.674 | 16.383 | 2.455× | 88.980 | 45.640 |
| `mega_p6010_merge_base_all` | exact | 5 | 5.680 | 16.022 | 2.821× | 88.930 | 45.640 |
| `mega_p6010_merge_tree_write_tree` | exact | 5 | 7.682 | 18.537 | 2.413× | 98.770 | 46.020 |
| `mega_p6011_rev_list_left_right_count` | exact | 5 | 39.498 | 42.579 | 1.078× | 102.290 | 46.400 |
| `mega_p6011_merge_base_independent` | exact | 5 | 9.181 | 16.138 | 1.758× | 97.310 | 44.870 |
| `mega_p6011_all_tags` | exact | 5 | 108.184 | 86.685 | 0.801× | 320.780 | 47.450 |
| `mega_p4205_log_pretty_1000` | exact | 5 | 46.370 | 51.480 | 1.110× | 299.340 | 54.140 |
| `mega_p4209_pickaxe_path` | exact | 5 | 21.534 | 34.443 | 1.599× | 193.810 | 48.450 |
| `mega_p4211_line_log` | exact | 3 | 1,487.029 | 309.941 | 0.208× | 801.800 | 120.720 |
| `mega_p4220_log_grep_ere` | exact | 5 | 19.560 | 22.344 | 1.142× | 174.330 | 18.460 |
| `mega_p4221_log_grep_fixed` | exact | 5 | 15.846 | 13.622 | 0.860× | 128.960 | 17.620 |
| `mega_p8020_log_path_50` | exact | 5 | 30.393 | 57.970 | 1.907× | 280.320 | 62.470 |
| `mega_p8020_blame_hot_path` | exact | 5 | 567.811 | 406.889 | 0.717× | 820.660 | 250.940 |
| `mega_p7821_grep_fixed_head` | exact | 5 | 6.346 | 7.034 | 1.108× | 15.990 | 15.610 |
| `mega_p7820_grep_ere_head` | exact | 5 | 6.328 | 6.699 | 1.059× | 15.590 | 16.190 |
| `mega_p7822_grep_perl_head` | exact | 5 | 6.923 | 8.094 | 1.169× | 15.980 | 16.050 |
| `mega_p4216_follow_linux` | exact | 3 | 14,465.542 | 2,581.871 | 0.178× | 2,710.910 | 162.970 |
| `mega_p4205_linux_numstat` | exact | 5 | 121.765 | 143.861 | 1.181× | 366.110 | 75.580 |
| `mega_p4205_ignore_missing` | exact | 5 | 6.667 | 8.107 | 1.216× | 39.840 | 15.530 |
| `mega_p4205_combined` | exact | 5 | 68.442 | 142.458 | 2.081× | 440.770 | 124.530 |
| `mega_p8020_zig_last` | exact | 5 | 114.885 | 108.302 | 0.943× | 596.170 | 103.090 |
| `mega_p7820_mac_ere` | exact | 5 | 9.492 | 8.407 | 0.886× | 15.860 | 15.940 |
| `mega_p4211_line_full` | exact | 5 | 281.860 | 134.893 | 0.479× | 306.460 | 101.890 |
| `mega_p0009_diff_pathspec` | exact | 5 | 13.784 | 6.304 | 0.457× | 30.410 | 15.450 |
| `mega_p4000_diff_histogram` | exact | 3 | 4,700.981 | 1,474.224 | 0.314× | 868.160 | 352.140 |
| `mega_p4002_diff_color_moved` | output differs | 1 | 283,772.135 | 15,180.447 | 0.053× | 1,120.790 | 510.800 |
| `mega_p0003_cat_file_batch_check_5k` | exact | 5 | 44.417 | 12.369 | 0.278× | 287.370 | 17.790 |
| `mega_p1006_cat_file_batch_all_unordered` | exact | 1 | 21,133.269 | 8,785.013 | 0.416× | 7,393.880 | 850.030 |
| `mega_p1006_cat_sorted` | exact | 3 | 1,691.676 | 778.368 | 0.460× | 923.160 | 12.210 |
| `mega_p1450_repo_structure` | exact | 1 | 215,602.124 | 23,417.969 | 0.109× | 15,057.500 | 1,654.470 |
| `mega_p5313_pack_objects_range_50` | output differs | 3 | 3,100.423 | 3,121.890 | 1.007× | 1,008.030 | 448.070 |
| `mega_p5315_pack_objects_blob_none` | output differs | 5 | 631.461 | 432.288 | 0.685× | 697.770 | 279.070 |
| `mega_p1450_verify_pack_stat` | exact | 1 | 431,202.015 | 78,943.656 | 0.183× | 8,498.450 | 1,266.530 |
| `mega_p6300_for_each_ref_all` | exact | 5 | 13.292 | 10.693 | 0.804× | 212.850 | 13.480 |
| `mega_p6300_for_each_ref_tags_top20` | exact | 5 | 17.876 | 18.471 | 1.033× | 213.600 | 14.540 |
| `mega_p0002_ls_files_stage` | exact | 5 | 55.283 | 30.872 | 0.558× | 30.130 | 22.200 |
| `mega_p0005_status_porcelain` | exact | 3 | 184.365 | 91.995 | 0.499× | 30.490 | 30.230 |
| `mega_p0005_status_uno` | exact | 5 | 56.841 | 57.160 | 1.006× | 30.400 | 25.770 |
| `mega_p3010_ls_files_others` | exact | 5 | 193.467 | 60.913 | 0.315× | 30.190 | 25.780 |
| `mega_p4000_diff_files_raw` | exact | 5 | 54.927 | 54.006 | 0.983× | 30.450 | 25.840 |
| `mega_p4000_diff_index_cached` | exact | 5 | 18.756 | 22.561 | 1.203× | 31.820 | 26.920 |
| `mega_p0007_apply_cached_index` | state | 5 | 69.630 | 67.750 | 0.973× | 30.520 | 40.120 |
| `mega_p0090_write_tree_after_apply` | state | 5 | 55.665 | 66.811 | 1.200× | 44.510 | 40.200 |
| `mega_p5300_count_objects_verbose` | exact | 5 | 3.251 | 5.343 | 1.643× | 4.230 | 10.530 |

#### Synthetic medium (101 cases)

| Case | Parity | Pairs | Git ms | rgit ms | rgit/Git | Git MiB | rgit MiB |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: |
| `syn_p0001_first_parent_n1000` | exact | 5 | 2.960 | 4.075 | 1.377× | 5.700 | 14.900 |
| `syn_p1500_date_order_20_n1000` | exact | 5 | 3.350 | 4.130 | 1.233× | 5.910 | 15.650 |
| `syn_p6100_describe_n1000` | exact | 5 | 3.106 | 4.516 | 1.454× | 5.520 | 16.100 |
| `syn_p8020_log_path_10_n1000` | exact | 5 | 3.337 | 5.021 | 1.505× | 6.070 | 16.130 |
| `syn_p8020_last_modified_n1000` | exact | 5 | 2.607 | 3.772 | 1.447× | 6.020 | 16.190 |
| `syn_p8020_go_two_n1000` | exact | 5 | 2.573 | 3.786 | 1.471× | 5.930 | 15.840 |
| `syn_p8020_zig_last_n1000` | exact | 5 | 4.375 | 5.968 | 1.364× | 6.480 | 16.860 |
| `syn_p6010_merge_base_n1000` | exact | 5 | 2.398 | 3.532 | 1.473× | 5.380 | 14.280 |
| `syn_p0001_first_parent_n2000` | exact | 5 | 2.764 | 3.587 | 1.298× | 6.050 | 15.030 |
| `syn_p1500_date_order_20_n2000` | exact | 5 | 2.947 | 4.021 | 1.364× | 6.260 | 15.650 |
| `syn_p6100_describe_n2000` | exact | 5 | 2.499 | 4.237 | 1.695× | 5.760 | 16.100 |
| `syn_p8020_log_path_10_n2000` | exact | 5 | 2.788 | 4.142 | 1.486× | 6.340 | 16.090 |
| `syn_p8020_last_modified_n2000` | exact | 5 | 2.741 | 3.972 | 1.449× | 6.360 | 16.200 |
| `syn_p8020_go_two_n2000` | exact | 5 | 2.519 | 3.920 | 1.556× | 6.120 | 15.960 |
| `syn_p8020_zig_last_n2000` | exact | 5 | 6.168 | 8.005 | 1.298× | 7.530 | 17.440 |
| `syn_p6010_merge_base_n2000` | exact | 5 | 2.636 | 3.475 | 1.318× | 5.510 | 14.280 |
| `syn_p0001_first_parent_n4000` | exact | 5 | 2.480 | 4.072 | 1.642× | 6.120 | 15.050 |
| `syn_p1500_date_order_20_n4000` | exact | 5 | 2.837 | 4.182 | 1.474× | 6.390 | 15.680 |
| `syn_p6100_describe_n4000` | exact | 5 | 2.575 | 4.035 | 1.567× | 6.000 | 16.410 |
| `syn_p8020_log_path_10_n4000` | exact | 5 | 3.244 | 4.601 | 1.418× | 6.770 | 16.270 |
| `syn_p8020_last_modified_n4000` | exact | 5 | 2.815 | 4.284 | 1.522× | 6.540 | 16.210 |
| `syn_p8020_go_two_n4000` | exact | 5 | 3.235 | 4.318 | 1.335× | 6.700 | 15.980 |
| `syn_p8020_zig_last_n4000` | exact | 5 | 9.470 | 11.448 | 1.209× | 9.130 | 19.040 |
| `syn_p6010_merge_base_n4000` | exact | 5 | 2.292 | 3.293 | 1.437× | 5.860 | 14.270 |
| `syn_p0002_ls_files_stage` | exact | 5 | 3.370 | 3.883 | 1.152× | 5.310 | 11.640 |
| `syn_p0005_status` | exact | 5 | 25.120 | 13.092 | 0.521× | 7.100 | 17.030 |
| `syn_p0005_status_uno` | exact | 5 | 22.430 | 13.140 | 0.586× | 6.960 | 16.650 |
| `syn_p0004_status_ignorecase` | exact | 5 | 28.186 | 14.606 | 0.518× | 7.160 | 16.840 |
| `syn_p0100_check_ignore_glob` | exact | 5 | 196.175 | 34.790 | 0.177× | 5.460 | 14.480 |
| `syn_p3010_ls_files_others` | exact | 5 | 6.270 | 5.161 | 0.823× | 5.460 | 13.020 |
| `syn_p7300_clean_dry_run` | exact | 5 | 5.979 | 8.851 | 1.480× | 5.290 | 14.090 |
| `syn_p7810_grep_worktree` | exact | 5 | 24.189 | 10.811 | 0.447× | 6.000 | 14.880 |
| `syn_p7821_grep_fixed` | exact | 5 | 26.982 | 8.934 | 0.331× | 6.120 | 14.710 |
| `syn_p7820_grep_ere` | exact | 5 | 34.965 | 11.250 | 0.322× | 5.660 | 15.210 |
| `syn_p7822_grep_perl` | exact | 5 | 37.469 | 11.948 | 0.319× | 6.110 | 15.350 |
| `syn_p7820_mac_ere` | exact | 5 | 17.809 | 10.068 | 0.565× | 5.730 | 14.300 |
| `syn_p4001_diff_no_index` | exact | 5 | 13.116 | 8.403 | 0.641× | 4.820 | 13.830 |
| `syn_p0007_add_narrow` | state | 5 | 11.488 | 13.325 | 1.160× | 6.220 | 16.530 |
| `syn_p0007_apply_index` | state | 5 | 5.382 | 7.497 | 1.393× | 6.200 | 18.090 |
| `syn_p0090_write_tree` | state | 5 | 5.285 | 7.010 | 1.326× | 5.640 | 17.340 |
| `syn_p0006_checkout_switch` | state | 5 | 94.256 | 123.693 | 1.312× | 7.720 | 31.690 |
| `syn_p7102_reset_hard` | state | 5 | 93.566 | 79.174 | 0.846× | 7.410 | 30.180 |
| `syn_p3400_rebase_linear` | state | 5 | 228.947 | 64.931 | 0.284× | 8.180 | 26.760 |
| `syn_p0008_odb_fsync_add` | state | 5 | 28.637 | 20.664 | 0.722× | 6.130 | 17.210 |
| `syn_p1400_reflog_raw` | exact | 5 | 2.348 | 3.427 | 1.460× | 5.360 | 14.040 |
| `syn_p7300_clean_ignored_target` | exact | 5 | 6.859 | 10.311 | 1.503× | 5.350 | 13.870 |
| `syn_p0002_ls_files` | exact | 5 | 3.259 | 4.364 | 1.339× | 5.180 | 11.330 |
| `syn_p0090_write_tree_cold` | state | 5 | 6.090 | 10.961 | 1.800× | 5.650 | 18.190 |
| `syn_p0005_status_ignored_dirs` | exact | 5 | 27.789 | 14.386 | 0.518× | 7.480 | 16.710 |
| `syn_p0006_vscode_attributes_checkout` | state | 5 | 98.449 | 74.847 | 0.760× | 6.840 | 27.860 |
| `syn_p7810_grep_bre_alternation` | exact | 5 | 28.490 | 9.951 | 0.349× | 5.730 | 15.180 |
| `syn_p4200_log_bre_alternation` | exact | 5 | 2.474 | 3.996 | 1.615× | 5.740 | 16.320 |
| `syn_p5413_push_one_file` | state | 5 | 23.311 | 16.679 | 0.715× | 6.260 | 17.940 |
| `syn_p0002_status_flat_10k` | exact | 5 | 34.865 | 23.134 | 0.664× | 6.920 | 16.880 |
| `syn_p3400_mega_renames` | state | 5 | 33.186 | 30.812 | 0.928× | 7.340 | 23.610 |
| `syn_p2000_set_sparse_index` | state | 5 | 67.382 | 56.308 | 0.836× | 8.110 | 20.710 |
| `syn_p2000_set_non_cone` | state | 5 | 65.214 | 48.548 | 0.744× | 5.640 | 20.490 |
| `syn_p2000_sparse_status_n2000` | exact | 5 | 3.661 | 3.748 | 1.024× | 5.380 | 15.710 |
| `syn_p2000_sparse_diff_n2000` | exact | 5 | 2.385 | 3.287 | 1.378× | 5.020 | 13.050 |
| `syn_p2000_sparse_status_n4000` | exact | 5 | 4.153 | 3.744 | 0.902× | 5.600 | 15.150 |
| `syn_p2000_sparse_diff_n4000` | exact | 5 | 2.341 | 2.985 | 1.275× | 4.950 | 12.960 |
| `syn_p2000_sparse_status_n8000` | exact | 5 | 5.984 | 4.362 | 0.729× | 5.660 | 15.150 |
| `syn_p2000_sparse_diff_n8000` | exact | 5 | 2.419 | 3.108 | 1.285× | 4.940 | 13.090 |
| `syn_p9210_scalar_reconfigure` | state differs | 5 | 5.004 | 3.332 | 0.666× | 2.740 | 12.200 |
| `syn_p6300_count_files` | exact | 5 | 2.431 | 2.954 | 1.215× | 4.950 | 13.900 |
| `syn_p1400_contention_files` | state | 5 | 84.345 | 109.408 | 1.297× | 12.530 | 16.190 |
| `syn_p6300_count_reftable` | exact | 5 | 1.812 | 2.404 | 1.327× | 4.620 | 14.340 |
| `syn_p1400_contention_reftable` | state | 5 | 195.545 | 167.321 | 0.856× | 12.470 | 20.270 |
| `syn_p0001_reftable_rev_list_all_count` | exact | 5 | 2.620 | 2.800 | 1.069× | 6.030 | 15.840 |
| `syn_p1400_reftable_batch` | state | 5 | 4.903 | 6.720 | 1.371× | 6.340 | 19.080 |
| `syn_p1400_reftable_delete` | state | 5 | 2.015 | 2.894 | 1.436× | 4.760 | 15.610 |
| `syn_p6300_for_each_ref_all` | exact | 5 | 4.149 | 3.408 | 0.821× | 4.850 | 15.540 |
| `syn_p6300_for_each_ref_prefix` | exact | 5 | 1.940 | 2.444 | 1.260× | 4.670 | 14.460 |
| `syn_p1501_rev_parse_ref` | exact | 5 | 1.249 | 2.209 | 1.769× | 4.420 | 13.900 |
| `syn_p1400_update_ref_stdin_files` | state | 5 | 6.419 | 8.035 | 1.252× | 5.630 | 16.420 |
| `syn_p5413_connectivity_push` | state | 5 | 25.707 | 10.914 | 0.425× | 7.480 | 19.780 |
| `syn_p5552_push_hidden_refs` | state | 5 | 21.464 | 11.951 | 0.557× | 6.980 | 19.930 |
| `syn_p5516_push_delete_refspecs` | state | 5 | 150.210 | 14.936 | 0.099× | 6.720 | 19.500 |
| `syn_p5550_fetch_tags` | state | 5 | 19.871 | 7.970 | 0.401× | 8.650 | 17.770 |
| `syn_p1401_reftable_tombstone_scan` | exact | 5 | 1.837 | 2.221 | 1.209× | 4.650 | 15.030 |
| `syn_p1400_update_ref_stdin_reftable` | state | 5 | 2.972 | 4.231 | 1.424× | 5.550 | 17.360 |
| `syn_p1400_packed_delete` | state | 5 | 3.818 | 3.830 | 1.003× | 4.760 | 13.740 |
| `syn_p5310_bitmap_count_objects` | exact | 5 | 1.987 | 2.704 | 1.361× | 5.790 | 15.460 |
| `syn_p5313_pack_objects_bitmap` | exact | 5 | 2.883 | 5.576 | 1.934× | 6.150 | 17.820 |
| `syn_p5315_pack_objects_filter_blob_none` | exact | 5 | 3.353 | 4.928 | 1.470× | 6.310 | 18.120 |
| `syn_p5314_repack_adf` | state | 5 | 41.448 | 37.264 | 0.899× | 8.770 | 34.680 |
| `syn_p5302_index_pack_stdin` | state | 5 | 14.847 | 15.765 | 1.062× | 4.900 | 15.700 |
| `syn_p5601_clone_reference` | state | 5 | 6.516 | 6.463 | 0.992× | 5.770 | 17.710 |
| `syn_p5600_clone_filter_tree0` | state | 5 | 26.130 | 16.725 | 0.640× | 6.280 | 18.500 |
| `syn_p9300_fast_export` | output differs | 5 | 11.154 | 13.146 | 1.179× | 6.980 | 21.230 |
| `syn_p9300_fast_import` | state | 5 | 97.539 | 24.507 | 0.251× | 6.450 | 17.690 |
| `syn_p1006_cat_sorted` | exact | 5 | 2.367 | 2.587 | 1.093× | 4.590 | 11.930 |
| `syn_p1450_repo_structure` | exact | 5 | 8.043 | 12.701 | 1.579× | 7.320 | 15.900 |
| `syn_p5600_clone_http_no_checkout` | state | 5 | 73.111 | 146.763 | 2.007× | 9.250 | 21.700 |
| `syn_p5600_clone_http_checkout` | state | 5 | 84.746 | 158.569 | 1.871× | 9.240 | 23.230 |
| `syn_p5300_count_objects_verbose` | exact | 5 | 2.121 | 2.617 | 1.234× | 4.420 | 11.280 |
| `syn_p5303_many_packs_cat_file` | exact | 5 | 3.925 | 4.179 | 1.065× | 5.190 | 14.400 |
| `syn_p5326_midx_bitmap_count` | exact | 5 | 3.294 | 4.193 | 1.273× | 5.480 | 14.280 |
| `syn_p5326_midx_write_bitmap` | state | 5 | 3.252 | 5.166 | 1.589× | 4.590 | 15.490 |
| `syn_p5332_multi_pack_reuse` | output differs | 5 | 5.421 | 7.765 | 1.432× | 6.000 | 18.220 |
| `syn_p1006_alternate_batch` | exact | 5 | 3.525 | 4.171 | 1.183× | 4.810 | 13.710 |

#### Synthetic wave18 (101 cases)

| Case | Parity | Pairs | Git ms | rgit ms | rgit/Git | Git MiB | rgit MiB |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: |
| `syn_p0001_first_parent_n4000` | exact | 5 | 2.075 | 2.957 | 1.425× | 6.110 | 14.800 |
| `syn_p1500_date_order_20_n4000` | exact | 5 | 2.490 | 3.598 | 1.445× | 6.450 | 15.750 |
| `syn_p6100_describe_n4000` | exact | 5 | 2.230 | 3.132 | 1.404× | 6.000 | 16.200 |
| `syn_p8020_log_path_10_n4000` | exact | 5 | 2.810 | 3.885 | 1.383× | 6.770 | 16.200 |
| `syn_p8020_last_modified_n4000` | exact | 5 | 2.354 | 3.919 | 1.665× | 6.480 | 16.200 |
| `syn_p8020_go_two_n4000` | exact | 5 | 2.462 | 3.837 | 1.558× | 6.560 | 16.070 |
| `syn_p8020_zig_last_n4000` | exact | 5 | 9.390 | 10.502 | 1.118× | 9.130 | 19.070 |
| `syn_p6010_merge_base_n4000` | exact | 5 | 2.365 | 3.151 | 1.332× | 5.800 | 14.520 |
| `syn_p0001_first_parent_n8000` | exact | 5 | 2.490 | 3.757 | 1.509× | 6.470 | 15.070 |
| `syn_p1500_date_order_20_n8000` | exact | 5 | 2.665 | 3.601 | 1.351× | 7.100 | 15.840 |
| `syn_p6100_describe_n8000` | exact | 5 | 2.151 | 3.835 | 1.783× | 6.770 | 16.420 |
| `syn_p8020_log_path_10_n8000` | exact | 5 | 2.253 | 3.664 | 1.626× | 7.490 | 16.400 |
| `syn_p8020_last_modified_n8000` | exact | 5 | 2.076 | 3.261 | 1.571× | 7.180 | 16.450 |
| `syn_p8020_go_two_n8000` | exact | 5 | 2.439 | 3.729 | 1.529× | 7.190 | 16.090 |
| `syn_p8020_zig_last_n8000` | exact | 5 | 15.874 | 15.057 | 0.949× | 12.640 | 22.250 |
| `syn_p6010_merge_base_n8000` | exact | 5 | 1.487 | 2.212 | 1.488× | 6.270 | 14.290 |
| `syn_p0001_first_parent_n16000` | exact | 5 | 2.478 | 3.294 | 1.329× | 7.070 | 15.110 |
| `syn_p1500_date_order_20_n16000` | exact | 5 | 2.375 | 3.574 | 1.505× | 8.340 | 15.710 |
| `syn_p6100_describe_n16000` | exact | 5 | 3.538 | 4.142 | 1.171× | 7.930 | 16.710 |
| `syn_p8020_log_path_10_n16000` | exact | 5 | 2.437 | 3.930 | 1.613× | 8.850 | 16.930 |
| `syn_p8020_last_modified_n16000` | exact | 5 | 2.457 | 4.420 | 1.799× | 8.520 | 17.040 |
| `syn_p8020_go_two_n16000` | exact | 5 | 2.800 | 4.072 | 1.454× | 8.540 | 16.590 |
| `syn_p8020_zig_last_n16000` | exact | 5 | 30.944 | 32.494 | 1.050× | 19.780 | 28.740 |
| `syn_p6010_merge_base_n16000` | exact | 5 | 2.215 | 3.119 | 1.408× | 6.840 | 14.510 |
| `syn_p0002_ls_files_stage` | exact | 5 | 12.079 | 9.626 | 0.797× | 13.290 | 15.240 |
| `syn_p0005_status` | exact | 5 | 145.387 | 68.687 | 0.472× | 13.610 | 22.660 |
| `syn_p0005_status_uno` | exact | 5 | 120.192 | 65.847 | 0.548× | 13.720 | 20.860 |
| `syn_p0004_status_ignorecase` | exact | 5 | 139.949 | 62.441 | 0.446× | 13.690 | 22.600 |
| `syn_p0100_check_ignore_glob` | exact | 3 | 13,938.081 | 346.428 | 0.025× | 13.350 | 19.980 |
| `syn_p3010_ls_files_others` | exact | 5 | 44.807 | 21.586 | 0.482× | 13.320 | 17.170 |
| `syn_p7300_clean_dry_run` | exact | 5 | 42.356 | 61.496 | 1.452× | 13.230 | 19.340 |
| `syn_p7810_grep_worktree` | exact | 5 | 246.956 | 52.954 | 0.214× | 14.030 | 20.500 |
| `syn_p7821_grep_fixed` | exact | 5 | 292.161 | 73.778 | 0.253× | 14.130 | 20.430 |
| `syn_p7820_grep_ere` | exact | 5 | 295.279 | 53.386 | 0.181× | 13.700 | 21.650 |
| `syn_p7822_grep_perl` | exact | 5 | 178.845 | 45.454 | 0.254× | 14.070 | 21.720 |
| `syn_p7820_mac_ere` | exact | 5 | 114.747 | 38.192 | 0.333× | 13.710 | 19.990 |
| `syn_p4001_diff_no_index` | exact | 5 | 13.424 | 8.318 | 0.620× | 4.880 | 14.090 |
| `syn_p0007_add_narrow` | state | 5 | 52.232 | 58.491 | 1.120× | 13.380 | 22.580 |
| `syn_p0007_apply_index` | state | 5 | 15.117 | 14.189 | 0.939× | 13.570 | 24.790 |
| `syn_p0090_write_tree` | state | 5 | 18.024 | 18.747 | 1.040× | 13.340 | 24.890 |
| `syn_p0006_checkout_switch` | state | 5 | 644.925 | 729.649 | 1.131× | 20.080 | 111.200 |
| `syn_p7102_reset_hard` | state | 5 | 690.785 | 529.514 | 0.767× | 19.960 | 100.510 |
| `syn_p3400_rebase_linear` | state | 3 | 923.792 | 292.968 | 0.317× | 23.990 | 60.170 |
| `syn_p0008_odb_fsync_add` | state | 5 | 60.430 | 70.840 | 1.172× | 13.380 | 23.980 |
| `syn_p1400_reflog_raw` | exact | 5 | 2.558 | 3.629 | 1.419× | 5.370 | 13.820 |
| `syn_p7300_clean_ignored_target` | exact | 5 | 41.295 | 58.480 | 1.416× | 13.290 | 19.340 |
| `syn_p0002_ls_files` | exact | 5 | 7.281 | 7.877 | 1.082× | 13.290 | 14.900 |
| `syn_p0090_write_tree_cold` | state | 5 | 32.262 | 31.370 | 0.972× | 12.390 | 38.980 |
| `syn_p0005_status_ignored_dirs` | exact | 5 | 187.846 | 71.896 | 0.383× | 17.380 | 22.640 |
| `syn_p0006_vscode_attributes_checkout` | state | 5 | 768.769 | 559.960 | 0.728× | 17.150 | 85.740 |
| `syn_p7810_grep_bre_alternation` | exact | 5 | 196.041 | 42.363 | 0.216× | 13.670 | 20.960 |
| `syn_p4200_log_bre_alternation` | exact | 5 | 2.493 | 3.619 | 1.452× | 6.710 | 16.340 |
| `syn_p5413_push_one_file` | state | 5 | 52.964 | 31.014 | 0.586× | 10.860 | 17.950 |
| `syn_p0002_status_flat_10k` | exact | 5 | 40.656 | 26.322 | 0.647× | 7.000 | 16.900 |
| `syn_p3400_mega_renames` | state | 5 | 107.146 | 78.639 | 0.734× | 9.670 | 30.000 |
| `syn_p2000_set_sparse_index` | state | 5 | 296.551 | 253.420 | 0.855× | 19.120 | 37.780 |
| `syn_p2000_set_non_cone` | state | 5 | 322.555 | 177.869 | 0.551× | 10.710 | 38.160 |
| `syn_p2000_sparse_status_n10000` | exact | 5 | 5.423 | 4.778 | 0.881× | 5.820 | 15.280 |
| `syn_p2000_sparse_diff_n10000` | exact | 5 | 3.173 | 3.788 | 1.194× | 4.960 | 13.280 |
| `syn_p2000_sparse_status_n20000` | exact | 5 | 9.695 | 5.675 | 0.585× | 6.500 | 15.150 |
| `syn_p2000_sparse_diff_n20000` | exact | 5 | 3.252 | 4.002 | 1.231× | 4.950 | 12.960 |
| `syn_p2000_sparse_status_n40000` | exact | 5 | 14.193 | 4.927 | 0.347× | 7.480 | 15.210 |
| `syn_p2000_sparse_diff_n40000` | exact | 5 | 3.303 | 4.253 | 1.288× | 5.090 | 13.210 |
| `syn_p9210_scalar_reconfigure` | state differs | 5 | 5.706 | 3.994 | 0.700× | 2.810 | 11.970 |
| `syn_p6300_count_files` | exact | 5 | 2.293 | 3.168 | 1.382× | 4.910 | 14.150 |
| `syn_p1400_contention_files` | state | 5 | 183.023 | 208.677 | 1.140× | 12.400 | 16.160 |
| `syn_p6300_count_reftable` | exact | 5 | 3.257 | 4.258 | 1.307× | 4.740 | 14.400 |
| `syn_p1400_contention_reftable` | skipped | 1 | 324.888 | 391.929 | — | 12.520 | 29.680 |
| `syn_p0001_reftable_rev_list_all_count` | exact | 5 | 8.972 | 7.362 | 0.821× | 7.850 | 16.320 |
| `syn_p1400_reftable_batch` | state | 5 | 8.115 | 11.147 | 1.374× | 6.790 | 19.450 |
| `syn_p1400_reftable_delete` | state | 5 | 3.592 | 5.198 | 1.447× | 4.610 | 15.600 |
| `syn_p6300_for_each_ref_all` | exact | 5 | 19.531 | 15.378 | 0.787× | 5.720 | 20.330 |
| `syn_p6300_for_each_ref_prefix` | exact | 5 | 7.196 | 8.123 | 1.129× | 5.040 | 15.480 |
| `syn_p1501_rev_parse_ref` | exact | 5 | 3.976 | 4.417 | 1.111× | 4.640 | 13.900 |
| `syn_p1400_update_ref_stdin_files` | state | 5 | 10.701 | 15.667 | 1.464× | 6.190 | 17.460 |
| `syn_p5413_connectivity_push` | state | 5 | 86.801 | 37.969 | 0.437× | 13.700 | 28.030 |
| `syn_p5552_push_hidden_refs` | state | 5 | 75.975 | 37.249 | 0.490× | 12.580 | 27.760 |
| `syn_p5516_push_delete_refspecs` | state | 5 | 780.341 | 45.930 | 0.059× | 12.810 | 29.870 |
| `syn_p5550_fetch_tags` | state | 5 | 75.422 | 27.954 | 0.371× | 17.560 | 25.710 |
| `syn_p1401_reftable_tombstone_scan` | exact | 5 | 4.215 | 3.815 | 0.905× | 4.910 | 14.780 |
| `syn_p1400_update_ref_stdin_reftable` | state | 5 | 3.900 | 5.543 | 1.421× | 5.800 | 17.420 |
| `syn_p1400_packed_delete` | state | 5 | 20.792 | 7.235 | 0.348× | 9.880 | 14.320 |
| `syn_p5310_bitmap_count_objects` | exact | 5 | 5.838 | 8.162 | 1.398× | 7.340 | 18.220 |
| `syn_p5313_pack_objects_bitmap` | exact | 5 | 17.717 | 23.124 | 1.305× | 10.510 | 25.250 |
| `syn_p5315_pack_objects_filter_blob_none` | exact | 5 | 19.046 | 19.956 | 1.048× | 10.580 | 24.750 |
| `syn_p5314_repack_adf` | state | 5 | 235.414 | 211.652 | 0.899× | 24.640 | 88.030 |
| `syn_p5302_index_pack_stdin` | state | 5 | 93.078 | 87.852 | 0.944× | 7.200 | 21.080 |
| `syn_p5601_clone_reference` | state | 5 | 12.488 | 16.343 | 1.309× | 7.370 | 18.960 |
| `syn_p5600_clone_filter_tree0` | state | 5 | 135.324 | 40.191 | 0.297× | 11.040 | 23.540 |
| `syn_p9300_fast_export` | output differs | 5 | 91.828 | 79.467 | 0.865× | 17.260 | 44.480 |
| `syn_p9300_fast_import` | state | 3 | 1,100.884 | 184.416 | 0.168× | 15.190 | 32.590 |
| `syn_p1006_cat_sorted` | exact | 5 | 8.479 | 6.406 | 0.756× | 6.730 | 11.880 |
| `syn_p1450_repo_structure` | exact | 5 | 66.604 | 79.025 | 1.186× | 20.380 | 18.760 |
| `syn_p5600_clone_http_no_checkout` | state | 5 | 176.121 | 173.784 | 0.987× | 10.020 | 41.090 |
| `syn_p5600_clone_http_checkout` | state | 5 | 178.685 | 244.173 | 1.366× | 10.060 | 40.350 |
| `syn_p5300_count_objects_verbose` | exact | 5 | 2.837 | 3.051 | 1.075× | 5.470 | 11.280 |
| `syn_p5303_many_packs_cat_file` | exact | 5 | 11.942 | 11.614 | 0.973× | 8.630 | 19.780 |
| `syn_p5326_midx_bitmap_count` | exact | 5 | 4.473 | 5.293 | 1.183× | 7.620 | 15.030 |
| `syn_p5326_midx_write_bitmap` | state | 5 | 7.443 | 6.447 | 0.866× | 5.520 | 17.880 |
| `syn_p5332_multi_pack_reuse` | output differs | 5 | 18.816 | 20.206 | 1.074× | 10.050 | 27.500 |
| `syn_p1006_alternate_batch` | exact | 5 | 2.655 | 3.224 | 1.214× | 5.500 | 14.460 |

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
