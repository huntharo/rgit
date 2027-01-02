# Local repository and transport benchmarks

## Post-Wave-23 results at `d6e87b99`

[OSS and matrix data](benchmarks/d6e87b99-linux-x86_64.json) · [Clone shootout](benchmarks/d6e87b99-clone-shootout.json) · [Schema and reproduction](benchmarks/README.md) · [Upstream coverage](upstream-perf-matrix.md) · [Compatibility](compatibility.md)

### Losses and limits

- **Zero failures across all 476 attempts.** All 274 matrix attempts, 177 OSS attempts and 25 shootout attempts completed cleanly for both `rgit` and Git (the first snapshot with 274/274 matrix completions, including wave18 `syn_p1400_contention_reftable` at 191.3 vs. Git’s 235.5 ms, 0.812×).
- **Thirteen completed comparisons differed.** Six fast exports, Linux moved-color diff, two Linux pack streams and two synthetic multi-pack reuse streams differed on stdout. Both synthetic Scalar reconfigurations differed in state. These are the same 13 cases as Waves 20, 21 and 22.
- **Distant Linux checkout and merge-base recovered sharply, while path history and small-command overhead still trail Git.** On Linux, `mega_p0006_checkout_distant` dropped from 21.60 s (2.322×) to 7.50 s (1.301×) against Git’s 5.76 s, `mega_p6010_merge_base` halved from 2.455× to 1.363×, `mega_p6010_merge_base_all` dropped from 2.821× to 1.563×, and `mega_p6010_merge_tree_write_tree` fell from 2.413× to 1.330×. Daily Linux path history (93.553 vs. Git’s 45.769 ms, 2.044×), `mega_p4205_combined` (1.878×), and short single-digit-millisecond daily commands remain the main wall-time losses; `maintenance` Linux `cat-file --batch-check` rose from 31.48 ms (0.361×) to 62.67 ms (0.891×) while remaining faster than Git’s 70.34 ms.
- **Memory depends on the workload.** Git used less peak RSS in 201 of 202 completed synthetic cases (only wave18 `syn_p1450_repo_structure` favored rgit at 19.53 vs. 20.36 MiB) and 7 of 10 Smart HTTP clones (vscode in both modes at 0.917× / 0.904× and rust no-checkout at 0.995× favored rgit, while rust with checkout was within 2%).
- **Git ignored `tree:0` in seven cases.** This affects both synthetic profiles and the five local clones in the [shootout](#clone-shootout).

### Executive summary

Wave 23 (`d6e87b99`, including the default-on bomb guard and LKML parity & perf work) completed all **476/476** benchmark attempts with zero failures and pushed the Linux matrix, full matrix, synthetic medium and 25-case clone shootout to new bests. The 72-case Linux matrix improved from 0.732× to **0.710×** wall and from 0.293× to **0.273×** peak RSS: `mega_p6030_cold_bisect` crossed below parity at **0.906×** (170.0 vs. 187.7 ms), `mega_p4205_combined_range` fell from 1.998× to **1.301×**, `mega_p4200_cherry` reached **0.093×** (83.6 vs. 900.9 ms), and `mega_p1450_repo_structure` reached **0.089×** (14.86 vs. 166.79 s). Synthetic medium improved from 0.993× to **0.978×** (101/101 completed) and the full 274-case matrix reached **0.858×** (**0.868×** across 264 verified cases). In the 25-case clone shootout (with same-mount `TMPDIR`), `rgit` won **24/25** cases at **0.344×** wall and **0.625×** peak RSS (only `vscode --reference` trailed by 1.1 ms at 1.051×). Daily OSS averaged **0.974×** wall across all 150 matching cases (with 6/6 wins on `commit -qm ledger` at 0.632× and sub-parity means on `for-each-ref` and `ls-files`, offset by slightly higher short-command and grep ratios on this run’s VMs).

Each ratio is the equal-weight geometric mean of per-case rgit/Git median ratios.
Lower is better. Wins count strictly lower wall medians. All includes every completed case.
Verified includes only `exact` and `state` rows. The OSS, matrix and shootout groups are disjoint.

| Suite | Attempts | All wins/total | All wall | All RSS | Verified wins/total | Verified wall | Verified RSS |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| Daily | 150 | 56/150 | 0.974× | 1.041× | 56/150 | 0.974× | 1.041× |
| Maintenance and transfer | 27 | 24/27 | 0.337× | 0.276× | 21/24 | 0.329× | 0.249× |
| All OSS | 177 | 80/177 | 0.829× | 0.850× | 77/174 | 0.839× | 0.854× |
| Linux matrix | 72 | 40/72 | 0.710× | 0.273× | 37/68 | 0.747× | 0.265× |
| Synthetic medium | 101 | 35/101 | 0.978× | 2.834× | 33/98 | 0.975× | 2.814× |
| Synthetic wave18 | 101 | 43/101 | 0.861× | 2.332× | 41/98 | 0.858× | 2.309× |
| Both synthetic profiles | 202 | 78/202 | 0.918× | 2.571× | 74/196 | 0.915× | 2.549× |
| Full matrix | 274 | 118/274 | 0.858× | 1.427× | 111/264 | 0.868× | 1.423× |
| Clone shootout | 25 | 24/25 | 0.344× | 0.625× | 24/25 | 0.344× | 0.625× |

### Wave 18 through Wave 23

Each cell gives **wall / peak RSS** for all completions in that snapshot. Wave 18
attempted 98 cases per synthetic profile, then each grew to 101. The full matrix
completed 267/268, 273/274, 273/274, 271/274, 273/274 and 274/274 cases respectively.
Wave 18 has no published shootout. The newer snapshots use the same six OSS HEADs.

| Suite | [18 · b3b12cb0](benchmarks/b3b12cb0-linux-x86_64.json) | [19 · 414014e7](benchmarks/414014e7-linux-x86_64.json) | [20 · 4c718fb1](benchmarks/4c718fb1-linux-x86_64.json) | [21 · bf237385](benchmarks/bf237385-linux-x86_64.json) | [22 · a9eab4e4](benchmarks/a9eab4e4-linux-x86_64.json) | [23 · d6e87b99](benchmarks/d6e87b99-linux-x86_64.json) |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| Daily | 1.173× / 1.287× | 1.063× / 1.458× | 0.985× / 1.348× | 0.982× / 1.165× | 0.948× / 1.010× | 0.974× / 1.041× |
| Maintenance and transfer | 0.390× / 0.230× | 0.529× / 0.239× | 0.360× / 0.239× | 0.439× / 0.260× | 0.325× / 0.271× | 0.337× / 0.276× |
| All OSS | 0.992× / 0.990× | 0.956× / 1.107× | 0.845× / 1.035× | 0.868× / 0.927× | 0.805× / 0.826× | 0.829× / 0.850× |
| Linux matrix | 0.843× / 0.336× | 0.954× / 0.322× | 0.853× / 0.349× | 0.947× / 0.327× | 0.732× / 0.293× | 0.710× / 0.273× |
| Synthetic medium | 1.183× / 3.273× | 1.166× / 3.561× | 1.085× / 3.161× | 1.030× / 3.065× | 0.993× / 2.718× | 0.978× / 2.834× |
| Synthetic wave18 | 1.185× / 2.776× | 1.168× / 2.938× | 0.950× / 2.450× | 0.901× / 2.477× | 0.833× / 2.235× | 0.861× / 2.332× |
| Both synthetic profiles | 1.184× / 3.014× | 1.167× / 3.233× | 1.015× / 2.781× | 0.964× / 2.757× | 0.910× / 2.466× | 0.918× / 2.571× |
| Full matrix | 1.082× / 1.682× | 1.106× / 1.760× | 0.970× / 1.609× | 0.959× / 1.565× | 0.859× / 1.407× | 0.858× / 1.427× |
| Clone shootout | — | 1.263× / 1.235× | 0.335× / 0.642× | 0.340× / 0.655× | 0.358× / 0.627× | 0.344× / 0.625× |

Restricting each series to case keys verified in all six runs gives these wall ratios in wave order.

- 170 OSS cases averaged 1.020× → 0.975× → 0.859× → 0.877× → 0.821× → 0.848×.
- 254 matrix cases averaged 1.091× → 1.108× → 0.976× → 0.967× → 0.870× → 0.871×.

### Clone shootout

Git reported that it ignored `tree:0` in all five `file://` shootout cases and in
`syn_p5600_clone_filter_tree0` at both synthetic scales (medium 0.613×,
wave18 0.244×). The synthetic server repository `single.git` leaves
`uploadpack.allowFilter` unset. The Linux matrix fixture enables it.
The clone state check compares only HEAD, so matching tips cannot establish
equivalent filtering, object sets or transferred bytes.

The 25-case shootout averaged 0.344× wall and 0.625× RSS (24/25 wall wins, 13/25 RSS wins). Excluding its five
`tree:0` cases gives 0.595× wall and 0.926× RSS across the other 20 cases (19/20 wall wins).

The ten localhost Smart HTTP v2 clones averaged 0.530× wall and 1.120× RSS
(10/10 wall wins; vscode in both modes and rust no-checkout used less peak RSS with rgit).
With initial checkout, the five clones averaged 0.535× wall and 1.136× RSS.
All 25 cases passed the state checks on a single same-mount 8-vCPU VM (`TMPDIR=/home/user/tmp`,
same filesystem as the clones so C Git avoided cross-mount pack-copy fallbacks). `rgit` won
4/5 `--reference` cases (only `vscode` trailed by 1.1 ms at 1.051× while using 4.6× less peak RSS).
Indexing checks the object listing.
Each cell shows **rgit/Git** followed by **rgit / Git** times. Linux runs separately in the matrix.

| Repository | `index-pack` | HTTP no checkout | HTTP + checkout | `--reference` | `--filter=tree:0` |
| --- | ---: | ---: | ---: | ---: | ---: |
| gitoxide | 0.481× (5.020 / 10.427 s) | 0.600× (6.367 / 10.611 s) | 0.646× (6.915 / 10.712 s) | 0.839× (25.199 / 30.041 ms) | 0.053× (0.520 / 9.761 s) |
| git | 0.541× (6.733 / 12.439 s) | 0.508× (10.787 / 21.217 s) | 0.495× (9.927 / 20.073 s) | 0.994× (40.744 / 40.997 ms) | 0.049× (0.870 / 17.802 s) |
| go | 0.540× (11.199 / 20.732 s) | 0.502× (14.268 / 28.449 s) | 0.449× (12.649 / 28.157 s) | 0.631× (14.410 / 22.831 ms) | 0.032× (0.719 / 22.331 s) |
| vscode | 0.518× (43.688 / 84.411 s) | 0.482× (48.983 / 101.527 s) | 0.600× (55.644 / 92.723 s) | 1.051× (23.747 / 22.605 ms) | 0.031× (2.989 / 95.830 s) |
| rust | 0.500× (29.450 / 58.911 s) | 0.537× (64.453 / 120.013 s) | 0.509× (47.552 / 93.358 s) | 0.877× (7.980 / 9.097 ms) | 0.033× (3.282 / 99.899 s) |

## Pack Compression & `gc` Disk Savings

Separate from the Wave 23 `d6e87b99` 8-vCPU ledger above, the measurements below record
`rgit`'s hierarchical packfile v2 delta planner ([ADR-0012](decisions/0012-packfile-v2-hierarchical-delta.md)).
It emits 100% standard Git packfiles (`PACK` v2, `.idx` v2, `.rev` v1, RFC 1950/1951 DEFLATE,
`OBJ_OFS_DELTA` with `max_depth <= 40`) while keeping `HEAD` trees at depth `0`, `HEAD` blobs
at depth `<= 1`, and up to `16,384` selected regular-file blobs changed along first-parent
`HEAD..HEAD~32` (`MAX_RECENT_BLOBS`) at depth `<= 2`. Every `rgit` output pack below passed
stock C Git `git verify-pack -s`, `git fsck --strict --full --no-dangling`, and packed
object-count parity checks (note that pack integrity checks verify object validity and count
rather than full working-tree or ref-state parity).

### Cross-repository disk-savings summary (`repack -a -d -f` / default auto-bloat promotion)

| Repository | Objects | Original `.pack` | C Git `-a -d -f` (`.pack` / Wall / RSS) | **`rgit -a -d -f` (`.pack` / Wall / RSS)** | `rgit` vs. Clone | `rgit` vs. C Git `-a -d -f` |
| --- | ---: | ---: | ---: | ---: | ---: | --- |
| **`openclaw/openclaw`** (`95a88f9c21c1`) | 3,369,062 | 22.74 GiB (`23,289.6 MiB`) | 2.28 GiB / `26m 50s` / `6.32 GiB` | **1.52 GiB / `12m 51s` / `2.19 GiB`** | **-93.34%** (`15.0×` smaller, saves `21.23 GiB`) | **-33.44%** (`-780 MiB`), **2.09× faster**, **2.89× less RAM** |
| **`t3code`** (ADR-0012) | 1,080,708 | 2.41 GiB (`2,469.9 MiB`) | 878.3 MiB / `3m 27s` / `4.12 GiB` | **681.6 MiB / `1m 02s` / `1.70 GiB`** | **-72.40%** (`gc`: `2,496.2 → 681.8 MiB`, `-72.69%`) | **-22.39%**, **3.34× faster**, **2.42× less RAM** |
| **`openssl`** (ADR-0012) | 596,627 | 381.2 MiB | 182.9 MiB / `25.5s` / `1.33 GiB` | **141.9 MiB / `13.1s` / `1.26 GiB`** | **-62.76%** | **-22.40%**, **1.95× faster**, lower RSS |
| **`winget-pkgs`** (`--single-branch`, ADR-0012) | 4,410,971 | 1,033.6 MiB | 840.0 MiB / `2m 14s` / `3.35 GiB` | **737.1 MiB / `2m 03s` / `4.40 GiB`** | **-28.68%** | **-12.25%** (`-102.9 MiB`), **1.08× faster** |

### Head-to-head `openclaw/openclaw` benchmark (`95a88f9c21c1`)

Measured on a clean Boat Linux VM (4 vCPU AMD EPYC, 8 GiB RAM, Ubuntu 24.04.4 LTS, kernel `7.0.0-44-generic`)
comparing Git `2.56.1` (`ppa:git-core/ppa`, sha256 `08ca4d2ee4d8`) against release `rgit` built with
Rust `1.100.1` from `eb37a5ae`/`f1c99984` (sha256 `80526f77e1fa`). Source clone:
`https://github.com/openclaw/openclaw.git` at `HEAD` `95a88f9c21c134e04d1ef80bca3f65acd8311ff7`
(`153,041` HEAD commits, `216,073` commits across all refs, `3,369,062` packed objects, initial `.pack`
`24,420,955,096` B / `22.74 GiB`, `.git/objects/pack` `24,551,167,228` B / `22.87 GiB`, `.git`
`24,560,311,023` B / `22.87 GiB`). Each command ran on an identical fresh copy with immutable source
pack files hardlinked so disk headroom stayed constant.

| Command | `.pack` Size | vs. Clone | `.git/objects/pack` | `.git` Total | Wall Time | Peak RSS | Warm `git log -p -n 200` | Verification & Notes |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | --- |
| Original clone (`git clone`) | 22.74 GiB (`23,289.64 MiB`) | — | 22.87 GiB (`23,413.82 MiB`) | 22.87 GiB | — | — | `0.381 s` | `3,369,062` packed objects |
| `git gc` (`git 2.56.1`) | 22.74 GiB (`23,287.48 MiB`) | `-0.01%` | 22.86 GiB (`23,409.53 MiB`) | 22.88 GiB | `5m 32.6s` | `6.08 GiB` | `0.359 s` | Reused bloated deltas (`816,419` non-delta objects; saved 2.2 MiB) |
| `git repack -a -d -f` (`git 2.56.1`) | 2.28 GiB (`2,331.47 MiB`) | `-89.99%` | 2.38 GiB (`2,435.76 MiB`) | 2.39 GiB | `26m 49.8s` | `6.32 GiB` | `0.312 s` | `617,637` non-delta objects |
| **`rgit repack -a -d`** (default auto-bloat, no `-f`) | **1.52 GiB** (`1,551.78 MiB`) | **-93.34%** (`-33.44%` vs `git -adf`) | **1.62 GiB** (`1,654.60 MiB`) | **1.62 GiB** | **15m 46.7s** (Run #2: `47.2s`) | **2.14 GiB** (`2.84×` less vs `git gc`) | **`0.289 s`** (`-24.1%`) | Auto-promoted; `verify-pack -s` (`290,189` non-delta, `max_depth <= 40`) & `git fsck --strict --full --no-dangling` PASS; Run #2 strictly idempotent (`1.06 GiB` RSS, same pack `pack-0dbf949c`) |
| **`rgit repack -a -d -f`** | **1.52 GiB** (`1,551.78 MiB`) | **-93.34%** (`-33.44%` vs `git -adf`) | **1.62 GiB** (`1,654.60 MiB`) | **1.62 GiB** | **12m 51.2s** (**2.09× faster** vs `git -adf`) | **2.19 GiB** (**2.89× less RAM** vs `git -adf`) | **`0.299 s`** (`-21.5%`) | Byte-identical `pack-0dbf949c` (`1,627,164,150` B); `verify-pack -s` & `git fsck --strict --full --no-dangling` PASS |

**Caveat on `rgit gc --no-detach` for `openclaw/openclaw`:** While `rgit repack -a -d` (default
auto-bloat promotion) and `rgit repack -a -d -f` both completed cleanly at `2.14–2.19 GiB` peak RSS,
`rgit gc --no-detach` failed on a separate `openclaw/openclaw` snapshot (`dcddab069039`, `3,368,196`
packed objects) at `11m 25.7s` / `5.38 GiB` peak RSS with
`fatal: reachable object graph exceeds the read limit` — hitting `Storage::walk_closure`'s
distinct-object outgoing-link / pending-link guard (`MAX_EDGES` / `MAX_WALK_EDGES` in
`crates/rgit-core/src/maintenance/mod.rs`). On a 4 GiB `small` VM, `rgit gc` hit a
`try_reserve_exact` allocator OOM at `2.78 GiB` RSS before reaching that guard. Raising or
streaming `walk_closure` for `gc` on 3M+ object repositories is tracked as follow-up work.

**Reproduction commands:**

```sh
git clone https://github.com/openclaw/openclaw.git openclaw-orig

run_case() {
  label="$1"; shift
  rm -rf "run-$label"
  mkdir -p "run-$label/.git/objects/pack"
  tar -C openclaw-orig --exclude='./.git/objects/pack/*' -cf - . | tar -C "run-$label" -xf -
  ln openclaw-orig/.git/objects/pack/* "run-$label/.git/objects/pack/"
  (
    cd "run-$label" &&
    /usr/bin/time -v "$@" &&
    git verify-pack -s .git/objects/pack/*.idx &&
    git fsck --strict --full --no-dangling
  )
}

run_case git_gc git gc
run_case git_repack_adf git repack -a -d -f
run_case rgit_repack_ad rgit repack -a -d       # default auto-bloat promotion (no -f)
run_case rgit_repack_adf rgit repack -a -d -f
```

### Limited-history-depth (`--depth`) shallow clones on `openclaw/openclaw`

Paired medians (1 primer + 3 trials per depth, 4 vCPU / 8 GiB Boat VM) on frozen
`openclaw/openclaw` (`dcddab069039c0a2d8b4f2d2cbf21892cb452903`). All six controlled localhost
Smart HTTP v2 (`git-http-backend`) and local `file://` cases passed exact `HEAD`,
`rev-list --count HEAD`, `status --porcelain=v1`, `.git/shallow`, and `git fsck --strict --no-dangling`
parity checks.

| Transport | Depth | Git 2.56.1 | `rgit` | Wall rgit/Git | Peak RSS (Git → `rgit`) | `.pack` (Git → `rgit`) |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| Localhost Smart HTTP v2 | `--depth=1` | 34.47 s | **31.36 s** | **0.910× (1.10× faster)** | 293.2 → **100.4 MiB** (**2.92× less**) | 208.8 → 208.8 MiB |
| Localhost Smart HTTP v2 | `--depth=50` | 32.00 s | **30.93 s** | **0.966× (1.03× faster)** | 293.9 → **97.1 MiB** (**3.03× less**) | 209.4 → 209.4 MiB |
| Localhost Smart HTTP v2 | `--depth=200` | 29.94 s | **25.51 s** | **0.852× (1.17× faster)** | 298.5 → **90.1 MiB** (**3.31× less**) | 210.5 → 210.5 MiB |
| Live GitHub HTTPS (`openclaw`) | `--depth=1` | 39.87 s | 40.53 s | 1.017× | 293.9 → **143.7 MiB** (**2.05× less**) | 208.8 → 208.8 MiB |
| Live GitHub HTTPS (`openclaw`) | `--depth=50` | 40.03 s | **38.74 s** | **0.968× (1.03× faster)** | 295.2 → **146.2 MiB** (**2.02× less**) | 208.9 → 208.7 MiB |
| Live GitHub HTTPS (`openclaw`) | `--depth=200` | 40.48 s | 40.47 s | 1.000× | 298.9 → **150.1 MiB** (**1.99× less**) | 209.8 → 209.4 MiB |
| Local `file://` | `--depth=1` | **21.66 s** | 50.87 s | 2.349× | 672.8 → **452.1 MiB** (**1.49× less**) | 208.8 → 265.0 MiB |
| Local `file://` | `--depth=50` | **25.56 s** | 58.99 s | 2.308× | 664.7 → **460.1 MiB** (**1.44× less**) | 209.4 → 269.2 MiB |
| Local `file://` | `--depth=200` | **25.61 s** | 64.98 s | 2.537× | 668.7 → **493.6 MiB** (**1.35× less**) | 210.5 → 284.9 MiB |

Over Smart HTTP v2, `rgit` beat Git at all three shallow depths while using **2.9×–3.3× less RAM**
(on live GitHub HTTPS, ~35 s of server-side pack generation dominated wall time for both tools while
`rgit` still used **~2.0× less RAM**; note live GitHub `HEAD` advanced during the `--depth=50` and
`--depth=200` runs). On local `file://` shallow clones, `rgit` produced larger packs (`265–285 MiB`
vs. Git's `209–210 MiB`) and trailed by `2.3×–2.5×` in wall time while still using `1.35×–1.49×` less
peak RSS; profiling the local shallow pack-selection and encoding path is tracked as follow-up work
alongside CoW pack cloning for matching local full clones.

## Post-Wave-23 daily commands and scorecards (`d6e87b99`)

### Daily commands across six repositories

Clean and dirty states count separately. `M` is the most recent two-parent merge
returned by Git. Daily geometric mean wall ratio was 0.974× and peak RSS 1.041× across all 150 matching cases. `commit -qm ledger` swept all six repos at 0.632× (down from 0.819×), `for-each-ref` (0.916×) and `ls-files` (0.992×) crossed below parity, `status -uno` improved from 1.429× to 1.242×, and Linux `merge-base` dropped from 2.515× to 1.125×, while fast single-digit-millisecond commands (`branch -a`, `rev-list --first-parent`, `tag`) and path-scoped `log` still trail Git.

| Operation | Wins/completed | Verified | Wall rgit/Git | RSS rgit/Git |
| --- | ---: | ---: | ---: | ---: |
| `status --porcelain=v1` (clean) | 5/6 | 6/6 | 0.665× | 1.621× |
| `status -uno` | 1/6 | 6/6 | 1.242× | 1.177× |
| `diff --stat` (clean) | 1/6 | 6/6 | 1.083× | 1.524× |
| `ls-files` | 3/6 | 6/6 | 0.992× | 1.404× |
| `log -n 50 --oneline` | 0/6 | 6/6 | 1.433× | 0.721× |
| `log -n 50 --oneline -- <path>` | 0/6 | 6/6 | 1.944× | 0.594× |
| `log --follow -n 20 --oneline -- <path>` | 3/6 | 6/6 | 0.824× | 0.482× |
| `show --stat HEAD` | 1/6 | 6/6 | 0.933× | 0.650× |
| `show --cc M` | 2/6 | 6/6 | 0.807× | 0.459× |
| `blame <path>` | 2/6 | 6/6 | 1.019× | 0.641× |
| `grep -F TODO` | 6/6 | 6/6 | 0.342× | 1.174× |
| `grep -E 'TODO\|FIXME'` | 6/6 | 6/6 | 0.334× | 1.183× |
| `branch -a` | 1/6 | 6/6 | 1.124× | 2.421× |
| `tag --sort=-v:refname` | 0/6 | 6/6 | 1.343× | 2.753× |
| `for-each-ref` | 4/6 | 6/6 | 0.916× | 0.340× |
| `rev-list --count HEAD` | 5/6 | 6/6 | 0.667× | 0.761× |
| `rev-list --first-parent HEAD~50..HEAD` | 0/6 | 6/6 | 1.608× | 1.099× |
| `merge-base M^1 M^2` | 0/6 | 6/6 | 1.536× | 1.122× |
| `merge-tree --write-tree M^1 M^2` | 0/6 | 6/6 | 1.619× | 1.036× |
| `status --porcelain=v1` (dirty) | 4/6 | 6/6 | 0.707× | 1.709× |
| `diff --stat` (dirty) | 3/6 | 6/6 | 1.120× | 1.574× |
| `diff --cached --stat` (staged) | 0/6 | 6/6 | 1.288× | 1.324× |
| `add -A` | 2/6 | 6/6 | 1.064× | 2.255× |
| `commit -qm ledger` | 6/6 | 6/6 | 0.632× | 1.103× |
| `checkout -q --detach HEAD~1` | 1/6 | 6/6 | 1.154× | 0.627× |

### Host and fixtures

Four 8-vCPU AMD EPYC x86-64 Boat VMs ran Ubuntu 24.04.4 LTS with kernel
`7.0.0-44-generic`, 16 GiB nominal RAM (16,371,296 KiB on A and B, 16,370,280 KiB on C, 16,371,352 KiB on D),
Python 3.12.3 and Git 2.56.1 from `ppa:git-core/ppa` (`1:2.56.1-0ppa1~ubuntu24.04.1`).
A golden base VM built `d6e87b999c7bafe7d4dcba9a0957854261c75c9b` with Rust 1.100.1 in locked release mode
and was forked into the four benchmark shards (`--no-snapshots`), with `TMPDIR=/home/user/tmp`
on the same `/dev/vda1` mount as `/home/user/oss`. Both executable
SHA-256 digests (`rgit` `09f7f6ec167c`, `git` `08ca4d2ee4d8`)
matched across all four VMs before and after timing.
The ledger records A’s host details and the earliest A–C shard start (`2027-01-01T23:36:36Z`).

| Shard | Sequential workloads | Attempts |
| --- | --- | ---: |
| A | Linux daily, maintenance and matrix | 106 |
| B | Five other daily repositories, then vscode and Rust maintenance | 143 |
| C | Synthetic medium, then wave18 | 202 |
| D | Five cases on each of five independent full clones (same-mount `TMPDIR`) | 25 |

Each clone used the exact pinned HEAD from Waves 19–22 and a reachable changed-path commit graph.
Compared with Wave 22, A and B matched ref digests on linux, go, vscode and git, differed on rust
and gitoxide, and had slightly different pack sizes on linux, rust, vscode and gitoxide. D matched B’s
ref digests on all five repos and matched pack sizes on four, differing only on vscode. Ref sets,
pack layouts and VM load limit attribution of small changes to code alone.

| Repository | HEAD | Hot path | Commits | Files | A/B pack MiB | D pack MiB |
| --- | --- | --- | ---: | ---: | ---: | ---: |
| torvalds/linux | `f69035c81d74` | `init/main.c` | 1,533,532 | 98,464 | 6,325.91 | — |
| rust-lang/rust | `1ed841bfe850` | `Cargo.lock` | 353,147 | 65,773 | 1,067.92 | 1,067.92 |
| golang/go | `7e6bb52768a8` | `src/runtime/proc.go` | 69,666 | 16,828 | 474.01 | 474.01 |
| microsoft/vscode | `19d8695c7850` | `package.json` | 174,360 | 21,775 | 1,551.55 | 1,762.09 |
| git/git | `b8df996a24bc` | `Makefile` | 83,404 | 4,882 | 316.54 | 316.54 |
| GitoxideLabs/gitoxide | `9487bd04c07e` | `Cargo.toml` | 18,383 | 3,903 | 369.65 | 369.65 |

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
| `status --porcelain=v1` | exact | 5 | 252.950 | 139.217 | 0.550× | 30.730 | 31.540 |
| `status -uno` | exact | 5 | 110.648 | 109.977 | 0.994× | 114.200 | 59.920 |
| `diff --stat` | exact | 5 | 80.186 | 84.023 | 1.048× | 30.690 | 25.010 |
| `ls-files` | exact | 5 | 37.387 | 36.910 | 0.987× | 30.360 | 23.640 |
| `log -n 50 --oneline` | exact | 5 | 10.196 | 13.237 | 1.298× | 56.830 | 17.010 |
| `log -n 50 --oneline -- init/main.c` | exact | 5 | 45.769 | 93.553 | 2.044× | 286.140 | 62.760 |
| `log --follow -n 20 --oneline -- init/main.c` | exact | 5 | 843.805 | 247.710 | 0.294× | 574.380 | 104.130 |
| `show --stat HEAD` | exact | 5 | 127.017 | 12.778 | 0.101× | 451.860 | 18.390 |
| `show --cc f69035c81d74357401522b7e4275fa6d7f482a85` | exact | 5 | 109.880 | 11.241 | 0.102× | 451.270 | 17.300 |
| `blame init/main.c` | exact | 5 | 752.047 | 573.220 | 0.762× | 836.010 | 253.100 |
| `grep -F TODO` | exact | 5 | 709.977 | 372.056 | 0.524× | 131.150 | 89.770 |
| `grep -E 'TODO\|FIXME'` | exact | 3 | 802.346 | 358.877 | 0.447× | 139.830 | 91.330 |
| `branch -a` | exact | 5 | 3.767 | 5.957 | 1.581× | 4.650 | 12.510 |
| `tag --sort=-v:refname` | exact | 5 | 4.913 | 6.390 | 1.301× | 4.640 | 13.320 |
| `for-each-ref` | exact | 5 | 12.932 | 10.788 | 0.834× | 218.940 | 15.310 |
| `rev-list --count HEAD` | exact | 3 | 1,866.719 | 860.855 | 0.461× | 265.420 | 61.190 |
| `rev-list --first-parent HEAD~50..HEAD` | exact | 5 | 9.378 | 15.510 | 1.654× | 29.570 | 15.390 |
| `merge-base f69035c81d74357401522b7e4275fa6d7f482a85^1 f69035c81d74357401522b7e4275fa6d7f482a85^2` | exact | 5 | 12.799 | 14.395 | 1.125× | 88.720 | 15.750 |
| `merge-tree --write-tree f69035c81d74357401522b7e4275fa6d7f482a85^1 f69035c81d74357401522b7e4275fa6d7f482a85^2` | exact | 5 | 17.340 | 22.669 | 1.307× | 100.680 | 19.590 |
| `status --porcelain=v1` | exact | 5 | 240.133 | 123.206 | 0.513× | 30.700 | 32.860 |
| `diff --stat` | exact | 5 | 70.512 | 67.688 | 0.960× | 30.660 | 27.260 |
| `diff --cached --stat` | exact | 5 | 25.808 | 31.788 | 1.232× | 33.030 | 27.010 |
| `add -A` | state | 5 | 271.293 | 254.205 | 0.937× | 30.410 | 47.200 |
| `commit -qm ledger` | state | 5 | 162.696 | 89.790 | 0.552× | 52.410 | 42.440 |
| `checkout -q --detach HEAD~1` | state | 5 | 205.522 | 187.572 | 0.913× | 313.830 | 61.250 |
| `fetch -q ../sender refs/heads/ledger:refs/heads/ledger` | state | 5 | 568.806 | 33.171 | 0.058× | 656.070 | 18.590 |
| `push -q ../remote.git refs/heads/ledger:refs/heads/ledger` | state | 5 | 583.501 | 78.027 | 0.134× | 656.240 | 19.140 |
| `count-objects -v` | exact | 5 | 4.693 | 9.298 | 1.981× | 4.390 | 11.260 |
| `cat-file --batch-check` | exact | 5 | 70.342 | 62.666 | 0.891× | 314.880 | 16.620 |
| `fast-export HEAD~100..HEAD` | output differs | 1 | 130,242.827 | 29,037.124 | 0.223× | 1,527.430 | 706.150 |
| `bundle create range.bundle HEAD~100..HEAD` | state | 3 | 5,160.366 | 3,005.327 | 0.582× | 1,376.250 | 629.680 |
| `cherry v6.1 v6.2` | exact | 3 | 925.438 | 129.397 | 0.140× | 816.070 | 49.670 |
| `commit-graph write --reachable --changed-paths` | state | 1 | 115,607.582 | 55,844.027 | 0.483× | 6,550.130 | 1,712.060 |
| `fsck --strict --no-dangling` | exact | 1 | 769,881.338 | 142,291.666 | 0.185× | 8,634.280 | 1,862.120 |

#### rust-lang/rust

Merge `M` is `1ed841bfe850a21e08e4daeba6f4d1da9d17f9cc`.

| Command | Parity | Pairs | Git ms | rgit ms | rgit/Git | Git MiB | rgit MiB |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: |
| `status --porcelain=v1` | exact | 5 | 103.483 | 51.754 | 0.500× | 23.810 | 28.490 |
| `status -uno` | exact | 5 | 26.923 | 36.796 | 1.367× | 39.370 | 26.880 |
| `diff --stat` | exact | 5 | 26.835 | 28.631 | 1.067× | 23.790 | 23.890 |
| `ls-files` | exact | 5 | 21.773 | 20.453 | 0.939× | 23.380 | 20.660 |
| `log -n 50 --oneline` | exact | 5 | 5.594 | 6.592 | 1.178× | 32.210 | 16.390 |
| `log -n 50 --oneline -- Cargo.lock` | exact | 5 | 8.814 | 15.215 | 1.726× | 94.060 | 29.450 |
| `log --follow -n 20 --oneline -- Cargo.lock` | exact | 5 | 26.261 | 28.374 | 1.080× | 122.430 | 36.510 |
| `show --stat HEAD` | exact | 5 | 11.782 | 17.147 | 1.455× | 38.070 | 25.280 |
| `show --cc 1ed841bfe850a21e08e4daeba6f4d1da9d17f9cc` | exact | 5 | 5.746 | 10.366 | 1.804× | 26.460 | 19.510 |
| `blame Cargo.lock` | exact | 3 | 1,196.292 | 1,289.400 | 1.078× | 597.180 | 384.250 |
| `grep -F TODO` | exact | 5 | 669.376 | 84.554 | 0.126× | 31.840 | 49.560 |
| `grep -E 'TODO\|FIXME'` | exact | 5 | 542.601 | 106.355 | 0.196× | 32.820 | 48.960 |
| `branch -a` | exact | 5 | 2.743 | 3.948 | 1.439× | 4.550 | 12.890 |
| `tag --sort=-v:refname` | exact | 5 | 2.877 | 4.259 | 1.480× | 4.550 | 12.890 |
| `for-each-ref` | exact | 5 | 5.732 | 5.610 | 0.979× | 42.270 | 14.890 |
| `rev-list --count HEAD` | exact | 5 | 252.412 | 128.606 | 0.510× | 66.150 | 29.750 |
| `rev-list --first-parent HEAD~50..HEAD` | exact | 5 | 2.431 | 3.714 | 1.528× | 20.180 | 16.010 |
| `merge-base 1ed841bfe850a21e08e4daeba6f4d1da9d17f9cc^1 1ed841bfe850a21e08e4daeba6f4d1da9d17f9cc^2` | exact | 5 | 2.529 | 3.548 | 1.403× | 9.520 | 14.950 |
| `merge-tree --write-tree 1ed841bfe850a21e08e4daeba6f4d1da9d17f9cc^1 1ed841bfe850a21e08e4daeba6f4d1da9d17f9cc^2` | exact | 5 | 3.290 | 5.286 | 1.607× | 12.020 | 15.320 |
| `status --porcelain=v1` | exact | 5 | 99.164 | 49.373 | 0.498× | 23.630 | 29.330 |
| `diff --stat` | exact | 5 | 31.056 | 29.668 | 0.955× | 23.820 | 24.700 |
| `diff --cached --stat` | exact | 5 | 11.891 | 12.673 | 1.066× | 26.090 | 24.640 |
| `add -A` | state | 5 | 110.592 | 117.024 | 1.058× | 23.610 | 39.160 |
| `commit -qm ledger` | state | 5 | 60.472 | 36.470 | 0.603× | 31.140 | 36.720 |
| `checkout -q --detach HEAD~1` | state | 5 | 111.085 | 124.932 | 1.125× | 119.880 | 54.970 |
| `fetch -q ../sender refs/heads/ledger:refs/heads/ledger` | state | 5 | 153.267 | 25.523 | 0.167× | 179.020 | 18.330 |
| `push -q ../remote.git refs/heads/ledger:refs/heads/ledger` | state | 5 | 184.635 | 28.069 | 0.152× | 179.230 | 18.870 |
| `count-objects -v` | exact | 5 | 3.426 | 4.291 | 1.252× | 4.360 | 11.260 |
| `cat-file --batch-check` | exact | 5 | 60.772 | 30.775 | 0.506× | 95.260 | 17.700 |
| `fast-export HEAD~100..HEAD` | output differs | 3 | 24,416.114 | 10,180.640 | 0.417× | 414.690 | 336.560 |
| `bundle create range.bundle HEAD~100..HEAD` | state | 3 | 1,399.403 | 569.740 | 0.407× | 463.230 | 363.860 |
| `cherry HEAD~100 HEAD` | exact | 5 | 103.835 | 16.164 | 0.156× | 216.000 | 24.550 |
| `commit-graph write --reachable --changed-paths` | state | 3 | 27,696.320 | 11,530.333 | 0.416× | 1,385.820 | 845.700 |
| `fsck --strict --no-dangling` | exact | 1 | 232,928.450 | 35,299.935 | 0.152× | 1,759.860 | 868.220 |

#### golang/go

Merge `M` is `42d178985de65fbaa31be70dec5b53cda834933e`.

| Command | Parity | Pairs | Git ms | rgit ms | rgit/Git | Git MiB | rgit MiB |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: |
| `status --porcelain=v1` | exact | 5 | 63.695 | 47.589 | 0.747× | 10.480 | 19.890 |
| `status -uno` | exact | 5 | 26.844 | 41.045 | 1.529× | 12.520 | 19.390 |
| `diff --stat` | exact | 5 | 43.607 | 48.630 | 1.115× | 9.110 | 15.390 |
| `ls-files` | exact | 5 | 18.834 | 18.842 | 1.000× | 8.610 | 14.140 |
| `log -n 50 --oneline` | exact | 5 | 8.923 | 12.358 | 1.385× | 17.880 | 16.070 |
| `log -n 50 --oneline -- src/runtime/proc.go` | exact | 5 | 33.020 | 61.196 | 1.853× | 43.150 | 36.470 |
| `log --follow -n 20 --oneline -- src/runtime/proc.go` | exact | 5 | 30.340 | 24.443 | 0.806× | 37.410 | 26.620 |
| `show --stat HEAD` | exact | 5 | 62.568 | 90.663 | 1.449× | 42.230 | 49.620 |
| `show --cc 42d178985de65fbaa31be70dec5b53cda834933e` | exact | 5 | 24.836 | 13.982 | 0.563× | 42.490 | 17.200 |
| `blame src/runtime/proc.go` | exact | 5 | 726.836 | 531.829 | 0.732× | 263.910 | 226.000 |
| `grep -F TODO` | exact | 5 | 233.145 | 70.840 | 0.304× | 22.210 | 31.200 |
| `grep -E 'TODO\|FIXME'` | exact | 5 | 255.150 | 68.377 | 0.268× | 22.320 | 31.660 |
| `branch -a` | exact | 5 | 7.684 | 10.416 | 1.356× | 4.570 | 12.390 |
| `tag --sort=-v:refname` | exact | 5 | 7.707 | 9.060 | 1.176× | 4.540 | 13.010 |
| `for-each-ref` | exact | 5 | 11.272 | 12.496 | 1.109× | 36.100 | 15.740 |
| `rev-list --count HEAD` | exact | 5 | 69.354 | 41.607 | 0.600× | 18.870 | 22.120 |
| `rev-list --first-parent HEAD~50..HEAD` | exact | 5 | 7.556 | 9.489 | 1.256× | 10.620 | 15.570 |
| `merge-base 42d178985de65fbaa31be70dec5b53cda834933e^1 42d178985de65fbaa31be70dec5b53cda834933e^2` | exact | 5 | 6.122 | 10.027 | 1.638× | 10.190 | 15.010 |
| `merge-tree --write-tree 42d178985de65fbaa31be70dec5b53cda834933e^1 42d178985de65fbaa31be70dec5b53cda834933e^2` | exact | 5 | 9.653 | 22.153 | 2.295× | 15.250 | 20.380 |
| `status --porcelain=v1` | exact | 5 | 71.822 | 55.282 | 0.770× | 10.400 | 20.960 |
| `diff --stat` | exact | 5 | 34.947 | 31.061 | 0.889× | 9.770 | 18.010 |
| `diff --cached --stat` | exact | 5 | 11.086 | 14.413 | 1.300× | 12.250 | 18.970 |
| `add -A` | state | 5 | 76.780 | 82.667 | 1.077× | 9.050 | 23.220 |
| `commit -qm ledger` | state | 5 | 58.327 | 35.826 | 0.614× | 26.730 | 24.500 |
| `checkout -q --detach HEAD~1` | state | 5 | 76.645 | 91.698 | 1.196× | 35.260 | 32.670 |

#### microsoft/vscode

Merge `M` is `1cb6dce3936f875891252699a6be69debe3ae0f4`.

| Command | Parity | Pairs | Git ms | rgit ms | rgit/Git | Git MiB | rgit MiB |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: |
| `status --porcelain=v1` | exact | 5 | 48.648 | 27.899 | 0.573× | 12.990 | 22.690 |
| `status -uno` | exact | 5 | 18.677 | 25.308 | 1.355× | 19.140 | 20.120 |
| `diff --stat` | exact | 5 | 16.460 | 21.228 | 1.290× | 12.060 | 16.640 |
| `ls-files` | exact | 5 | 11.465 | 11.939 | 1.041× | 11.570 | 15.260 |
| `log -n 50 --oneline` | exact | 5 | 6.381 | 9.155 | 1.435× | 27.980 | 16.380 |
| `log -n 50 --oneline -- package.json` | exact | 5 | 12.118 | 26.259 | 2.167× | 68.750 | 31.790 |
| `log --follow -n 20 --oneline -- package.json` | exact | 5 | 13.155 | 16.244 | 1.235× | 84.870 | 25.140 |
| `show --stat HEAD` | exact | 5 | 16.216 | 20.987 | 1.294× | 29.510 | 28.540 |
| `show --cc 1cb6dce3936f875891252699a6be69debe3ae0f4` | exact | 5 | 7.042 | 7.241 | 1.028× | 37.230 | 17.390 |
| `blame package.json` | exact | 5 | 451.537 | 466.013 | 1.032× | 469.320 | 170.590 |
| `grep -F TODO` | exact | 5 | 328.154 | 99.914 | 0.304× | 40.820 | 39.660 |
| `grep -E 'TODO\|FIXME'` | exact | 5 | 267.206 | 84.020 | 0.314× | 41.130 | 41.820 |
| `branch -a` | exact | 5 | 33.287 | 17.362 | 0.522× | 12.040 | 15.980 |
| `tag --sort=-v:refname` | exact | 5 | 2.930 | 4.264 | 1.455× | 4.700 | 13.010 |
| `for-each-ref` | exact | 5 | 25.350 | 14.338 | 0.566× | 129.780 | 21.430 |
| `rev-list --count HEAD` | exact | 5 | 118.598 | 82.589 | 0.696× | 37.400 | 25.220 |
| `rev-list --first-parent HEAD~50..HEAD` | exact | 5 | 4.408 | 6.127 | 1.390× | 15.910 | 15.810 |
| `merge-base 1cb6dce3936f875891252699a6be69debe3ae0f4^1 1cb6dce3936f875891252699a6be69debe3ae0f4^2` | exact | 5 | 4.065 | 6.934 | 1.706× | 8.890 | 14.760 |
| `merge-tree --write-tree 1cb6dce3936f875891252699a6be69debe3ae0f4^1 1cb6dce3936f875891252699a6be69debe3ae0f4^2` | exact | 5 | 5.072 | 8.274 | 1.631× | 12.700 | 18.230 |
| `status --porcelain=v1` | exact | 5 | 77.622 | 41.680 | 0.537× | 12.590 | 23.620 |
| `diff --stat` | exact | 5 | 20.073 | 28.409 | 1.415× | 12.150 | 19.070 |
| `diff --cached --stat` | exact | 5 | 8.575 | 10.741 | 1.253× | 14.200 | 19.010 |
| `add -A` | state | 5 | 75.751 | 85.589 | 1.130× | 11.640 | 27.410 |
| `commit -qm ledger` | state | 5 | 30.955 | 25.076 | 0.810× | 24.550 | 27.200 |
| `checkout -q --detach HEAD~1` | state | 5 | 45.230 | 58.100 | 1.285× | 78.390 | 37.970 |
| `fetch -q ../sender refs/heads/ledger:refs/heads/ledger` | state | 5 | 105.825 | 24.111 | 0.228× | 135.720 | 18.540 |
| `push -q ../remote.git refs/heads/ledger:refs/heads/ledger` | state | 5 | 81.305 | 19.304 | 0.237× | 135.810 | 19.050 |
| `count-objects -v` | exact | 5 | 2.865 | 3.176 | 1.109× | 4.290 | 11.320 |
| `cat-file --batch-check` | exact | 5 | 54.353 | 27.117 | 0.499× | 83.860 | 18.120 |
| `fast-export HEAD~100..HEAD` | output differs | 3 | 2,805.826 | 1,994.590 | 0.711× | 315.430 | 209.550 |
| `bundle create range.bundle HEAD~100..HEAD` | state | 5 | 541.170 | 333.808 | 0.617× | 257.390 | 204.020 |
| `cherry HEAD~100 HEAD` | exact | 5 | 28.606 | 10.888 | 0.381× | 107.660 | 16.590 |
| `commit-graph write --reachable --changed-paths` | state | 3 | 18,273.637 | 6,446.384 | 0.353× | 1,498.930 | 457.380 |
| `fsck --strict --no-dangling` | exact | 1 | 146,488.764 | 24,680.016 | 0.168× | 2,166.670 | 698.490 |

#### git/git

Merge `M` is `79d7d7515703b66dab75600cf8e65bcd26b32a8b`.

| Command | Parity | Pairs | Git ms | rgit ms | rgit/Git | Git MiB | rgit MiB |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: |
| `status --porcelain=v1` | exact | 5 | 29.198 | 34.044 | 1.166× | 8.390 | 17.700 |
| `status -uno` | exact | 5 | 20.737 | 23.368 | 1.127× | 8.120 | 17.320 |
| `diff --stat` | exact | 5 | 16.831 | 17.699 | 1.052× | 5.700 | 15.510 |
| `ls-files` | exact | 5 | 8.687 | 9.467 | 1.090× | 5.340 | 12.100 |
| `log -n 50 --oneline` | exact | 5 | 8.788 | 13.900 | 1.582× | 17.390 | 16.010 |
| `log -n 50 --oneline -- Makefile` | exact | 5 | 19.159 | 36.798 | 1.921× | 32.600 | 32.570 |
| `log --follow -n 20 --oneline -- Makefile` | exact | 5 | 64.043 | 54.977 | 0.858× | 50.840 | 37.140 |
| `show --stat HEAD` | exact | 5 | 12.890 | 14.312 | 1.110× | 11.240 | 17.850 |
| `show --cc 79d7d7515703b66dab75600cf8e65bcd26b32a8b` | exact | 5 | 17.165 | 19.598 | 1.142× | 15.640 | 17.890 |
| `blame Makefile` | exact | 5 | 815.205 | 1,027.430 | 1.260× | 262.530 | 250.890 |
| `grep -F TODO` | exact | 5 | 78.972 | 32.639 | 0.413× | 12.380 | 18.410 |
| `grep -E 'TODO\|FIXME'` | exact | 5 | 144.364 | 52.643 | 0.365× | 11.890 | 18.750 |
| `branch -a` | exact | 5 | 8.507 | 9.788 | 1.151× | 4.710 | 12.820 |
| `tag --sort=-v:refname` | exact | 5 | 6.083 | 9.225 | 1.517× | 4.770 | 13.240 |
| `for-each-ref` | exact | 5 | 8.590 | 11.036 | 1.285× | 15.610 | 16.520 |
| `rev-list --count HEAD` | exact | 5 | 93.440 | 74.663 | 0.799× | 19.910 | 21.410 |
| `rev-list --first-parent HEAD~50..HEAD` | exact | 5 | 5.712 | 13.231 | 2.316× | 11.580 | 15.570 |
| `merge-base 79d7d7515703b66dab75600cf8e65bcd26b32a8b^1 79d7d7515703b66dab75600cf8e65bcd26b32a8b^2` | exact | 5 | 7.457 | 14.170 | 1.900× | 10.800 | 14.890 |
| `merge-tree --write-tree 79d7d7515703b66dab75600cf8e65bcd26b32a8b^1 79d7d7515703b66dab75600cf8e65bcd26b32a8b^2` | exact | 5 | 11.715 | 19.269 | 1.645× | 16.130 | 20.960 |
| `status --porcelain=v1` | exact | 5 | 28.927 | 32.772 | 1.133× | 8.320 | 18.450 |
| `diff --stat` | exact | 5 | 18.647 | 26.228 | 1.407× | 7.550 | 17.490 |
| `diff --cached --stat` | exact | 5 | 7.633 | 10.191 | 1.335× | 9.750 | 17.460 |
| `add -A` | state | 5 | 26.250 | 34.908 | 1.330× | 6.790 | 19.070 |
| `commit -qm ledger` | state | 5 | 33.531 | 20.983 | 0.626× | 17.880 | 21.010 |
| `checkout -q --detach HEAD~1` | state | 5 | 33.007 | 40.375 | 1.223× | 19.460 | 20.780 |

#### GitoxideLabs/gitoxide

Merge `M` is `9487bd04c07e04100a7b0ba9641dc00c1be9a990`.

| Command | Parity | Pairs | Git ms | rgit ms | rgit/Git | Git MiB | rgit MiB |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: |
| `status --porcelain=v1` | exact | 5 | 25.460 | 16.015 | 0.629× | 8.270 | 17.450 |
| `status -uno` | exact | 5 | 15.184 | 17.563 | 1.157× | 9.040 | 19.320 |
| `diff --stat` | exact | 5 | 11.800 | 11.232 | 0.952× | 5.690 | 13.730 |
| `ls-files` | exact | 5 | 12.982 | 11.732 | 0.904× | 5.330 | 12.070 |
| `log -n 50 --oneline` | exact | 5 | 8.933 | 16.068 | 1.799× | 11.750 | 22.320 |
| `log -n 50 --oneline -- Cargo.toml` | exact | 5 | 18.683 | 37.045 | 1.983× | 19.450 | 31.760 |
| `log --follow -n 20 --oneline -- Cargo.toml` | exact | 5 | 22.440 | 25.848 | 1.152× | 18.410 | 27.640 |
| `show --stat HEAD` | exact | 5 | 12.588 | 27.150 | 2.157× | 15.140 | 23.330 |
| `show --cc 9487bd04c07e04100a7b0ba9641dc00c1be9a990` | exact | 5 | 9.859 | 22.346 | 2.267× | 15.070 | 23.150 |
| `blame Cargo.toml` | exact | 5 | 111.116 | 158.748 | 1.429× | 79.140 | 94.570 |
| `grep -F TODO` | exact | 5 | 183.221 | 115.520 | 0.630× | 41.270 | 50.010 |
| `grep -E 'TODO\|FIXME'` | exact | 5 | 177.899 | 92.447 | 0.520× | 40.980 | 50.700 |
| `branch -a` | exact | 5 | 13.523 | 14.703 | 1.087× | 4.750 | 12.810 |
| `tag --sort=-v:refname` | exact | 5 | 15.642 | 18.351 | 1.173× | 5.550 | 13.490 |
| `for-each-ref` | exact | 5 | 20.103 | 18.013 | 0.896× | 19.610 | 16.070 |
| `rev-list --count HEAD` | exact | 5 | 28.433 | 31.905 | 1.122× | 8.830 | 19.400 |
| `rev-list --first-parent HEAD~50..HEAD` | exact | 5 | 7.735 | 13.090 | 1.692× | 7.580 | 16.510 |
| `merge-base 9487bd04c07e04100a7b0ba9641dc00c1be9a990^1 9487bd04c07e04100a7b0ba9641dc00c1be9a990^2` | exact | 5 | 18.518 | 29.070 | 1.570× | 7.110 | 15.070 |
| `merge-tree --write-tree 9487bd04c07e04100a7b0ba9641dc00c1be9a990^1 9487bd04c07e04100a7b0ba9641dc00c1be9a990^2` | exact | 5 | 11.790 | 16.407 | 1.392× | 9.090 | 18.140 |
| `status --porcelain=v1` | exact | 5 | 31.729 | 33.221 | 1.047× | 8.290 | 18.510 |
| `diff --stat` | exact | 5 | 18.800 | 22.896 | 1.218× | 6.680 | 16.430 |
| `diff --cached --stat` | exact | 5 | 11.878 | 19.001 | 1.600× | 8.850 | 16.600 |
| `add -A` | state | 5 | 31.296 | 28.380 | 0.907× | 6.460 | 19.450 |
| `commit -qm ledger` | state | 5 | 36.675 | 22.483 | 0.613× | 13.320 | 21.010 |
| `checkout -q --detach HEAD~1` | state | 5 | 33.402 | 40.955 | 1.226× | 14.460 | 20.400 |

### Upstream scorecard

The omitted ratios mark failed or skipped comparisons. Each ID resolves to the command, input generator and fixture in the runner. The [snapshot](benchmarks/d6e87b99-linux-x86_64.json) retains per-pair measurements. Both generated profiles include DAG, sparse, and Smart HTTP clone ladders.

#### Linux matrix (72 cases)

| Case | Parity | Pairs | Git ms | rgit ms | rgit/Git | Git MiB | rgit MiB |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: |
| `mega_p9300_fast_export_100` | output differs | 1 | 130,282.350 | 25,402.023 | 0.195× | 1,528.120 | 711.820 |
| `mega_p0001_rev_list_objects_500` | exact | 5 | 772.181 | 805.169 | 1.043× | 743.030 | 62.610 |
| `mega_p5600_bundle_create_100` | state | 3 | 4,892.492 | 2,840.747 | 0.581× | 1,361.390 | 627.770 |
| `mega_p0003_cat_file_batch_check_10k` | exact | 5 | 51.888 | 26.088 | 0.503× | 316.180 | 15.800 |
| `mega_p4200_cherry` | exact | 3 | 900.896 | 83.582 | 0.093× | 735.310 | 49.460 |
| `mega_p0001_alternates_walk` | exact | 5 | 104.114 | 73.451 | 0.705× | 98.810 | 53.140 |
| `mega_p4200_pickaxe_literal` | exact | 3 | 6,779.661 | 3,357.571 | 0.495× | 1,193.350 | 690.100 |
| `mega_p5601_clone_tree` | state | 1 | 44,105.231 | 11,800.480 | 0.268× | 3,647.160 | 1,064.930 |
| `mega_p5601_clone_blob_depth` | state | 5 | 323.618 | 232.666 | 0.719× | 474.130 | 26.070 |
| `mega_p0006_checkout_distant` | state | 3 | 5,760.419 | 7,495.117 | 1.301× | 1,735.270 | 557.390 |
| `mega_p1400_for_each_ref_merged` | exact | 5 | 208.559 | 142.719 | 0.684× | 331.910 | 69.390 |
| `mega_p1400_for_each_ref_no_merged` | exact | 5 | 155.267 | 140.735 | 0.906× | 330.490 | 69.330 |
| `mega_p6030_cold_bisect` | exact | 5 | 187.702 | 170.042 | 0.906× | 102.640 | 68.800 |
| `mega_p4205_combined_range` | exact | 5 | 235.470 | 306.445 | 1.301× | 684.450 | 263.040 |
| `mega_p7820_mac_ere_aws` | exact | 3 | 1,830.965 | 1,433.625 | 0.783× | 971.800 | 456.960 |
| `mega_p3400_mega_renames` | state | 5 | 364.396 | 280.655 | 0.770× | 556.050 | 95.310 |
| `mega_p0001_rev_list_count_head` | exact | 3 | 1,060.941 | 519.316 | 0.489× | 265.520 | 61.090 |
| `mega_p0001_rev_list_first_parent_50` | exact | 5 | 3.006 | 4.102 | 1.365× | 29.610 | 15.190 |
| `mega_p0001_rev_list_count_range` | exact | 5 | 35.520 | 31.106 | 0.876× | 103.280 | 46.360 |
| `mega_p1500_log_date_order_20` | exact | 5 | 18.328 | 5.381 | 0.294× | 108.840 | 16.580 |
| `mega_p1500_rev_list_topo_100` | exact | 5 | 20.934 | 26.781 | 1.279× | 96.930 | 47.350 |
| `mega_p1501_rev_parse_verify` | exact | 5 | 2.124 | 2.608 | 1.228× | 4.340 | 13.700 |
| `mega_p6100_describe_tags` | exact | 5 | 43.857 | 36.851 | 0.840× | 360.860 | 49.680 |
| `mega_p6030_rev_list_bisect` | exact | 5 | 164.584 | 123.332 | 0.749× | 102.700 | 68.960 |
| `mega_p0001_rev_list_objects_100` | exact | 5 | 300.213 | 282.869 | 0.942× | 635.150 | 53.000 |
| `mega_p0002_ls_tree_gpu` | exact | 5 | 37.229 | 42.379 | 1.138× | 329.100 | 26.690 |
| `mega_p1500_topo_tools` | exact | 5 | 113.528 | 69.548 | 0.613× | 545.630 | 47.080 |
| `mega_p6100_linux_describe` | exact | 5 | 106.920 | 66.780 | 0.625× | 193.960 | 48.060 |
| `mega_p6010_merge_base` | exact | 5 | 4.705 | 6.411 | 1.363× | 89.330 | 15.800 |
| `mega_p6010_merge_base_all` | exact | 5 | 3.633 | 5.679 | 1.563× | 89.360 | 16.010 |
| `mega_p6010_merge_tree_write_tree` | exact | 5 | 6.247 | 8.307 | 1.330× | 99.700 | 19.880 |
| `mega_p6011_rev_list_left_right_count` | exact | 5 | 32.442 | 37.327 | 1.151× | 102.670 | 47.260 |
| `mega_p6011_merge_base_independent` | exact | 5 | 5.252 | 6.878 | 1.310× | 97.500 | 15.120 |
| `mega_p6011_all_tags` | exact | 5 | 105.421 | 105.430 | 1.000× | 322.590 | 48.020 |
| `mega_p4205_log_pretty_1000` | exact | 5 | 34.122 | 44.019 | 1.290× | 314.640 | 23.890 |
| `mega_p4209_pickaxe_path` | exact | 5 | 19.516 | 32.879 | 1.685× | 194.330 | 49.950 |
| `mega_p4211_line_log` | exact | 3 | 1,352.917 | 243.812 | 0.180× | 1,118.790 | 121.730 |
| `mega_p4220_log_grep_ere` | exact | 5 | 18.406 | 22.486 | 1.222× | 188.420 | 18.960 |
| `mega_p4221_log_grep_fixed` | exact | 5 | 14.747 | 15.120 | 1.025× | 135.020 | 17.970 |
| `mega_p8020_log_path_50` | exact | 5 | 27.720 | 49.336 | 1.780× | 289.620 | 62.920 |
| `mega_p8020_blame_hot_path` | exact | 5 | 760.795 | 619.134 | 0.814× | 1,263.750 | 251.790 |
| `mega_p7821_grep_fixed_head` | exact | 5 | 8.325 | 8.347 | 1.003× | 16.730 | 16.790 |
| `mega_p7820_grep_ere_head` | exact | 5 | 7.103 | 8.375 | 1.179× | 16.300 | 16.940 |
| `mega_p7822_grep_perl_head` | exact | 5 | 9.645 | 9.880 | 1.024× | 16.630 | 16.960 |
| `mega_p4216_follow_linux` | exact | 3 | 13,303.336 | 2,739.769 | 0.206× | 2,970.880 | 163.980 |
| `mega_p4205_linux_numstat` | exact | 5 | 104.058 | 125.809 | 1.209× | 367.460 | 73.190 |
| `mega_p4205_ignore_missing` | exact | 5 | 9.304 | 11.561 | 1.243× | 39.800 | 15.820 |
| `mega_p4205_combined` | exact | 5 | 65.970 | 123.863 | 1.878× | 445.420 | 127.610 |
| `mega_p8020_zig_last` | exact | 5 | 124.976 | 131.971 | 1.056× | 617.090 | 103.570 |
| `mega_p7820_mac_ere` | exact | 5 | 9.660 | 9.755 | 1.010× | 16.380 | 17.040 |
| `mega_p4211_line_full` | exact | 5 | 358.924 | 182.637 | 0.509× | 317.520 | 103.430 |
| `mega_p0009_diff_pathspec` | exact | 5 | 15.904 | 6.508 | 0.409× | 30.310 | 16.250 |
| `mega_p4000_diff_histogram` | exact | 3 | 5,313.011 | 1,748.090 | 0.329× | 737.410 | 387.230 |
| `mega_p4002_diff_color_moved` | output differs | 1 | 564,437.209 | 28,696.784 | 0.051× | 995.570 | 575.130 |
| `mega_p0003_cat_file_batch_check_5k` | exact | 5 | 80.567 | 19.570 | 0.243× | 308.110 | 16.500 |
| `mega_p1006_cat_file_batch_all_unordered` | exact | 1 | 23,915.842 | 12,646.242 | 0.529× | 7,206.590 | 851.320 |
| `mega_p1006_cat_sorted` | exact | 3 | 1,789.043 | 729.394 | 0.408× | 922.800 | 12.710 |
| `mega_p1450_repo_structure` | exact | 1 | 166,790.797 | 14,861.027 | 0.089× | 15,043.980 | 1,654.100 |
| `mega_p5313_pack_objects_range_50` | output differs | 3 | 2,251.355 | 2,352.271 | 1.045× | 1,005.890 | 456.840 |
| `mega_p5315_pack_objects_blob_none` | output differs | 5 | 413.301 | 304.333 | 0.736× | 688.300 | 284.110 |
| `mega_p1450_verify_pack_stat` | exact | 1 | 281,801.884 | 55,894.531 | 0.198× | 7,993.170 | 1,246.390 |
| `mega_p6300_for_each_ref_all` | exact | 5 | 7.508 | 5.918 | 0.788× | 214.750 | 14.770 |
| `mega_p6300_for_each_ref_tags_top20` | exact | 5 | 12.984 | 12.835 | 0.989× | 215.300 | 16.000 |
| `mega_p0002_ls_files_stage` | exact | 5 | 30.385 | 23.408 | 0.770× | 30.060 | 22.840 |
| `mega_p0005_status_porcelain` | exact | 5 | 106.350 | 50.917 | 0.479× | 30.770 | 31.290 |
| `mega_p0005_status_uno` | exact | 5 | 30.130 | 32.540 | 1.080× | 30.800 | 26.960 |
| `mega_p3010_ls_files_others` | exact | 5 | 84.167 | 29.529 | 0.351× | 30.300 | 26.450 |
| `mega_p4000_diff_files_raw` | exact | 5 | 29.424 | 33.181 | 1.128× | 30.680 | 26.230 |
| `mega_p4000_diff_index_cached` | exact | 5 | 10.249 | 14.284 | 1.394× | 32.250 | 27.520 |
| `mega_p0007_apply_cached_index` | state | 5 | 58.796 | 45.911 | 0.781× | 30.490 | 40.900 |
| `mega_p0090_write_tree_after_apply` | state | 5 | 38.514 | 48.022 | 1.247× | 46.040 | 40.780 |
| `mega_p5300_count_objects_verbose` | exact | 5 | 2.167 | 2.955 | 1.364× | 4.300 | 11.140 |

#### Synthetic medium (101 cases)

| Case | Parity | Pairs | Git ms | rgit ms | rgit/Git | Git MiB | rgit MiB |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: |
| `syn_p0001_first_parent_n1000` | exact | 5 | 2.276 | 3.134 | 1.377× | 5.820 | 15.010 |
| `syn_p1500_date_order_20_n1000` | exact | 5 | 2.118 | 3.446 | 1.627× | 5.910 | 16.200 |
| `syn_p6100_describe_n1000` | exact | 5 | 2.097 | 3.297 | 1.572× | 5.520 | 16.750 |
| `syn_p8020_log_path_10_n1000` | exact | 5 | 2.455 | 3.121 | 1.271× | 6.100 | 16.700 |
| `syn_p8020_last_modified_n1000` | exact | 5 | 2.227 | 3.471 | 1.559× | 6.120 | 16.890 |
| `syn_p8020_go_two_n1000` | exact | 5 | 2.185 | 3.229 | 1.478× | 5.780 | 16.570 |
| `syn_p8020_zig_last_n1000` | exact | 5 | 3.104 | 4.407 | 1.420× | 6.440 | 17.550 |
| `syn_p6010_merge_base_n1000` | exact | 5 | 2.291 | 3.192 | 1.393× | 5.430 | 14.570 |
| `syn_p0001_first_parent_n2000` | exact | 5 | 2.099 | 3.011 | 1.434× | 5.940 | 15.320 |
| `syn_p1500_date_order_20_n2000` | exact | 5 | 1.968 | 3.179 | 1.615× | 6.220 | 16.450 |
| `syn_p6100_describe_n2000` | exact | 5 | 2.024 | 2.802 | 1.384× | 5.580 | 16.350 |
| `syn_p8020_log_path_10_n2000` | exact | 5 | 2.695 | 3.523 | 1.307× | 6.400 | 17.070 |
| `syn_p8020_last_modified_n2000` | exact | 5 | 2.013 | 2.863 | 1.422× | 6.330 | 16.780 |
| `syn_p8020_go_two_n2000` | exact | 5 | 1.734 | 2.609 | 1.505× | 6.230 | 16.640 |
| `syn_p8020_zig_last_n2000` | exact | 5 | 4.094 | 5.359 | 1.309× | 7.420 | 18.000 |
| `syn_p6010_merge_base_n2000` | exact | 5 | 1.926 | 2.577 | 1.338× | 5.580 | 14.570 |
| `syn_p0001_first_parent_n4000` | exact | 5 | 2.708 | 3.676 | 1.357× | 6.280 | 14.940 |
| `syn_p1500_date_order_20_n4000` | exact | 5 | 2.749 | 4.330 | 1.575× | 6.430 | 16.640 |
| `syn_p6100_describe_n4000` | exact | 5 | 2.937 | 4.448 | 1.514× | 5.970 | 16.660 |
| `syn_p8020_log_path_10_n4000` | exact | 5 | 2.840 | 3.956 | 1.393× | 6.760 | 16.890 |
| `syn_p8020_last_modified_n4000` | exact | 5 | 2.656 | 3.787 | 1.426× | 6.570 | 16.800 |
| `syn_p8020_go_two_n4000` | exact | 5 | 2.633 | 3.529 | 1.340× | 6.470 | 16.360 |
| `syn_p8020_zig_last_n4000` | exact | 5 | 8.711 | 9.098 | 1.044× | 9.040 | 19.620 |
| `syn_p6010_merge_base_n4000` | exact | 5 | 2.223 | 3.368 | 1.515× | 5.860 | 14.710 |
| `syn_p0002_ls_files_stage` | exact | 5 | 3.039 | 3.825 | 1.259× | 5.340 | 12.100 |
| `syn_p0005_status` | exact | 5 | 20.129 | 15.640 | 0.777× | 7.130 | 17.070 |
| `syn_p0005_status_uno` | exact | 5 | 21.220 | 17.137 | 0.808× | 6.880 | 16.880 |
| `syn_p0004_status_ignorecase` | exact | 5 | 25.107 | 16.106 | 0.641× | 7.140 | 17.200 |
| `syn_p0100_check_ignore_glob` | exact | 5 | 200.201 | 31.025 | 0.155× | 5.410 | 15.340 |
| `syn_p3010_ls_files_others` | exact | 5 | 5.597 | 5.641 | 1.008× | 5.460 | 13.570 |
| `syn_p7300_clean_dry_run` | exact | 5 | 4.931 | 7.346 | 1.490× | 5.460 | 14.730 |
| `syn_p7810_grep_worktree` | exact | 5 | 32.648 | 10.047 | 0.308× | 6.000 | 15.580 |
| `syn_p7821_grep_fixed` | exact | 5 | 34.394 | 11.161 | 0.325× | 6.120 | 15.440 |
| `syn_p7820_grep_ere` | exact | 5 | 45.377 | 9.737 | 0.215× | 5.690 | 16.280 |
| `syn_p7822_grep_perl` | exact | 5 | 53.018 | 11.338 | 0.214× | 6.120 | 15.820 |
| `syn_p7820_mac_ere` | exact | 5 | 25.440 | 9.730 | 0.382× | 5.760 | 15.260 |
| `syn_p4001_diff_no_index` | exact | 5 | 9.496 | 5.035 | 0.530× | 5.000 | 14.540 |
| `syn_p0007_add_narrow` | state | 5 | 11.933 | 12.574 | 1.054× | 6.090 | 17.200 |
| `syn_p0007_apply_index` | state | 5 | 4.341 | 5.777 | 1.331× | 6.070 | 19.140 |
| `syn_p0090_write_tree` | state | 5 | 3.945 | 5.868 | 1.487× | 5.660 | 18.510 |
| `syn_p0006_checkout_switch` | state | 5 | 78.204 | 97.654 | 1.249× | 7.600 | 32.070 |
| `syn_p7102_reset_hard` | state | 5 | 79.040 | 63.104 | 0.798× | 7.520 | 31.290 |
| `syn_p3400_rebase_linear` | state | 5 | 356.086 | 49.237 | 0.138× | 8.790 | 27.570 |
| `syn_p0008_odb_fsync_add` | state | 5 | 27.952 | 22.352 | 0.800× | 6.100 | 18.010 |
| `syn_p1400_reflog_raw` | exact | 5 | 2.159 | 3.248 | 1.504× | 5.370 | 14.120 |
| `syn_p7300_clean_ignored_target` | exact | 5 | 6.678 | 11.120 | 1.665× | 5.410 | 14.300 |
| `syn_p0002_ls_files` | exact | 5 | 2.440 | 3.218 | 1.319× | 5.300 | 11.970 |
| `syn_p0090_write_tree_cold` | state | 5 | 5.687 | 7.342 | 1.291× | 5.620 | 18.600 |
| `syn_p0005_status_ignored_dirs` | exact | 5 | 24.806 | 14.514 | 0.585× | 7.650 | 17.570 |
| `syn_p0006_vscode_attributes_checkout` | state | 5 | 83.641 | 69.252 | 0.828× | 6.730 | 29.000 |
| `syn_p7810_grep_bre_alternation` | exact | 5 | 37.645 | 12.311 | 0.327× | 5.720 | 16.400 |
| `syn_p4200_log_bre_alternation` | exact | 5 | 2.299 | 3.866 | 1.682× | 5.720 | 16.930 |
| `syn_p5413_push_one_file` | state | 5 | 20.200 | 11.785 | 0.583× | 6.380 | 18.550 |
| `syn_p0002_status_flat_10k` | exact | 5 | 33.939 | 25.823 | 0.761× | 6.880 | 17.910 |
| `syn_p3400_mega_renames` | state | 5 | 27.429 | 28.704 | 1.046× | 7.340 | 24.140 |
| `syn_p2000_set_sparse_index` | state | 5 | 55.253 | 46.809 | 0.847× | 7.980 | 20.700 |
| `syn_p2000_set_non_cone` | state | 5 | 54.608 | 47.894 | 0.877× | 5.500 | 20.620 |
| `syn_p2000_sparse_status_n2000` | exact | 5 | 2.930 | 3.222 | 1.100× | 5.340 | 15.950 |
| `syn_p2000_sparse_diff_n2000` | exact | 5 | 1.789 | 2.420 | 1.353× | 5.030 | 13.760 |
| `syn_p2000_sparse_status_n4000` | exact | 5 | 3.695 | 3.622 | 0.980× | 5.480 | 15.640 |
| `syn_p2000_sparse_diff_n4000` | exact | 5 | 2.755 | 3.614 | 1.312× | 5.020 | 13.890 |
| `syn_p2000_sparse_status_n8000` | exact | 5 | 4.641 | 3.394 | 0.731× | 5.680 | 15.760 |
| `syn_p2000_sparse_diff_n8000` | exact | 5 | 2.204 | 3.039 | 1.379× | 4.950 | 12.890 |
| `syn_p9210_scalar_reconfigure` | state differs | 5 | 4.737 | 4.006 | 0.846× | 2.810 | 12.530 |
| `syn_p6300_count_files` | exact | 5 | 2.439 | 3.409 | 1.398× | 5.040 | 15.390 |
| `syn_p1400_contention_files` | state | 5 | 99.351 | 122.985 | 1.238× | 12.540 | 17.270 |
| `syn_p6300_count_reftable` | exact | 5 | 1.871 | 3.112 | 1.663× | 4.800 | 15.510 |
| `syn_p1400_contention_reftable` | state | 5 | 203.207 | 170.173 | 0.837× | 12.460 | 21.420 |
| `syn_p0001_reftable_rev_list_all_count` | exact | 5 | 2.404 | 2.582 | 1.074× | 5.950 | 16.640 |
| `syn_p1400_reftable_batch` | state | 5 | 5.006 | 6.838 | 1.366× | 6.360 | 20.400 |
| `syn_p1400_reftable_delete` | state | 5 | 1.663 | 3.177 | 1.910× | 4.420 | 16.600 |
| `syn_p6300_for_each_ref_all` | exact | 5 | 4.186 | 4.103 | 0.980× | 4.820 | 16.550 |
| `syn_p6300_for_each_ref_prefix` | exact | 5 | 2.025 | 2.489 | 1.229× | 4.780 | 15.820 |
| `syn_p1501_rev_parse_ref` | exact | 5 | 1.377 | 2.261 | 1.642× | 4.500 | 14.390 |
| `syn_p1400_update_ref_stdin_files` | state | 5 | 6.698 | 9.183 | 1.371× | 5.670 | 17.240 |
| `syn_p5413_connectivity_push` | state | 5 | 24.477 | 11.093 | 0.453× | 7.230 | 20.890 |
| `syn_p5552_push_hidden_refs` | state | 5 | 25.843 | 11.493 | 0.445× | 7.030 | 21.040 |
| `syn_p5516_push_delete_refspecs` | state | 5 | 154.722 | 14.733 | 0.095× | 6.660 | 20.540 |
| `syn_p5550_fetch_tags` | state | 5 | 22.600 | 8.571 | 0.379× | 8.570 | 19.160 |
| `syn_p1401_reftable_tombstone_scan` | exact | 5 | 2.409 | 2.637 | 1.095× | 4.670 | 16.070 |
| `syn_p1400_update_ref_stdin_reftable` | state | 5 | 3.050 | 4.257 | 1.396× | 5.450 | 18.400 |
| `syn_p1400_packed_delete` | state | 5 | 3.899 | 4.453 | 1.142× | 4.770 | 14.630 |
| `syn_p5310_bitmap_count_objects` | exact | 5 | 2.616 | 3.518 | 1.345× | 5.800 | 15.950 |
| `syn_p5313_pack_objects_bitmap` | exact | 5 | 3.636 | 5.685 | 1.564× | 6.150 | 18.440 |
| `syn_p5315_pack_objects_filter_blob_none` | exact | 5 | 3.674 | 5.371 | 1.462× | 6.180 | 18.510 |
| `syn_p5314_repack_adf` | state | 5 | 42.345 | 37.103 | 0.876× | 8.770 | 36.070 |
| `syn_p5302_index_pack_stdin` | state | 5 | 15.390 | 12.741 | 0.828× | 4.790 | 16.770 |
| `syn_p5601_clone_reference` | state | 5 | 5.776 | 4.910 | 0.850× | 5.810 | 18.530 |
| `syn_p5600_clone_filter_tree0` | state | 5 | 24.389 | 14.940 | 0.613× | 6.280 | 19.430 |
| `syn_p9300_fast_export` | output differs | 5 | 11.716 | 11.396 | 0.973× | 6.980 | 22.250 |
| `syn_p9300_fast_import` | state | 5 | 103.423 | 23.739 | 0.230× | 6.450 | 18.750 |
| `syn_p1006_cat_sorted` | exact | 5 | 2.355 | 2.658 | 1.129× | 4.680 | 12.700 |
| `syn_p1450_repo_structure` | exact | 5 | 6.938 | 10.434 | 1.504× | 7.330 | 16.290 |
| `syn_p5600_clone_http_no_checkout` | state | 5 | 74.973 | 145.410 | 1.939× | 9.280 | 22.780 |
| `syn_p5600_clone_http_checkout` | state | 5 | 79.006 | 149.686 | 1.895× | 9.200 | 23.490 |
| `syn_p5300_count_objects_verbose` | exact | 5 | 1.888 | 2.217 | 1.174× | 4.530 | 11.640 |
| `syn_p5303_many_packs_cat_file` | exact | 5 | 3.079 | 3.437 | 1.116× | 5.040 | 15.950 |
| `syn_p5326_midx_bitmap_count` | exact | 5 | 2.479 | 2.578 | 1.040× | 5.610 | 14.640 |
| `syn_p5326_midx_write_bitmap` | state | 5 | 2.274 | 3.264 | 1.435× | 4.600 | 16.780 |
| `syn_p5332_multi_pack_reuse` | output differs | 5 | 3.426 | 5.266 | 1.537× | 6.010 | 19.000 |
| `syn_p1006_alternate_batch` | exact | 5 | 2.369 | 3.112 | 1.314× | 4.870 | 14.890 |

#### Synthetic wave18 (101 cases)

| Case | Parity | Pairs | Git ms | rgit ms | rgit/Git | Git MiB | rgit MiB |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: |
| `syn_p0001_first_parent_n4000` | exact | 5 | 2.311 | 2.672 | 1.156× | 6.160 | 15.450 |
| `syn_p1500_date_order_20_n4000` | exact | 5 | 1.948 | 2.652 | 1.361× | 6.430 | 16.510 |
| `syn_p6100_describe_n4000` | exact | 5 | 1.882 | 3.000 | 1.594× | 6.030 | 16.770 |
| `syn_p8020_log_path_10_n4000` | exact | 5 | 2.423 | 3.381 | 1.395× | 6.780 | 16.950 |
| `syn_p8020_last_modified_n4000` | exact | 5 | 1.794 | 2.899 | 1.616× | 6.580 | 16.800 |
| `syn_p8020_go_two_n4000` | exact | 5 | 2.043 | 3.523 | 1.724× | 6.490 | 16.570 |
| `syn_p8020_zig_last_n4000` | exact | 5 | 7.390 | 7.867 | 1.065× | 9.100 | 19.880 |
| `syn_p6010_merge_base_n4000` | exact | 5 | 1.867 | 2.591 | 1.388× | 5.770 | 14.710 |
| `syn_p0001_first_parent_n8000` | exact | 5 | 2.129 | 3.347 | 1.572× | 6.510 | 15.390 |
| `syn_p1500_date_order_20_n8000` | exact | 5 | 1.930 | 3.090 | 1.601× | 7.060 | 17.200 |
| `syn_p6100_describe_n8000` | exact | 5 | 2.100 | 3.290 | 1.567× | 6.810 | 16.930 |
| `syn_p8020_log_path_10_n8000` | exact | 5 | 2.246 | 3.186 | 1.419× | 7.410 | 17.820 |
| `syn_p8020_last_modified_n8000` | exact | 5 | 1.991 | 3.249 | 1.632× | 7.290 | 17.150 |
| `syn_p8020_go_two_n8000` | exact | 5 | 2.480 | 3.051 | 1.230× | 7.130 | 16.950 |
| `syn_p8020_zig_last_n8000` | exact | 5 | 11.677 | 13.136 | 1.125× | 12.630 | 22.780 |
| `syn_p6010_merge_base_n8000` | exact | 5 | 1.665 | 3.270 | 1.964× | 6.140 | 14.800 |
| `syn_p0001_first_parent_n16000` | exact | 5 | 1.874 | 2.797 | 1.493× | 7.040 | 15.310 |
| `syn_p1500_date_order_20_n16000` | exact | 5 | 1.830 | 3.427 | 1.873× | 8.410 | 17.890 |
| `syn_p6100_describe_n16000` | exact | 5 | 3.206 | 4.121 | 1.285× | 8.010 | 18.300 |
| `syn_p8020_log_path_10_n16000` | exact | 5 | 2.552 | 4.477 | 1.754× | 8.800 | 19.010 |
| `syn_p8020_last_modified_n16000` | exact | 5 | 2.257 | 4.379 | 1.940× | 8.610 | 17.750 |
| `syn_p8020_go_two_n16000` | exact | 5 | 2.446 | 3.521 | 1.439× | 8.520 | 17.200 |
| `syn_p8020_zig_last_n16000` | exact | 5 | 24.407 | 24.412 | 1.000× | 19.740 | 29.320 |
| `syn_p6010_merge_base_n16000` | exact | 5 | 1.801 | 2.685 | 1.491× | 6.860 | 14.960 |
| `syn_p0002_ls_files_stage` | exact | 5 | 10.201 | 8.382 | 0.822× | 13.320 | 15.950 |
| `syn_p0005_status` | exact | 5 | 148.167 | 73.318 | 0.495× | 13.640 | 23.910 |
| `syn_p0005_status_uno` | exact | 5 | 123.856 | 70.244 | 0.567× | 13.480 | 21.910 |
| `syn_p0004_status_ignorecase` | exact | 5 | 148.587 | 78.035 | 0.525× | 13.710 | 23.230 |
| `syn_p0100_check_ignore_glob` | exact | 3 | 11,433.477 | 229.102 | 0.020× | 13.390 | 20.700 |
| `syn_p3010_ls_files_others` | exact | 5 | 32.698 | 16.935 | 0.518× | 13.320 | 17.700 |
| `syn_p7300_clean_dry_run` | exact | 5 | 29.134 | 38.822 | 1.333× | 13.520 | 20.350 |
| `syn_p7810_grep_worktree` | exact | 5 | 286.004 | 77.048 | 0.269× | 14.160 | 21.120 |
| `syn_p7821_grep_fixed` | exact | 5 | 290.426 | 91.200 | 0.314× | 14.180 | 20.960 |
| `syn_p7820_grep_ere` | exact | 5 | 451.237 | 71.168 | 0.158× | 13.670 | 22.470 |
| `syn_p7822_grep_perl` | exact | 5 | 471.791 | 71.617 | 0.152× | 14.050 | 22.160 |
| `syn_p7820_mac_ere` | exact | 5 | 258.687 | 71.032 | 0.275× | 13.640 | 20.790 |
| `syn_p4001_diff_no_index` | exact | 5 | 11.971 | 9.767 | 0.816× | 4.940 | 15.720 |
| `syn_p0007_add_narrow` | state | 5 | 57.286 | 63.308 | 1.105× | 13.380 | 23.460 |
| `syn_p0007_apply_index` | state | 5 | 13.584 | 18.016 | 1.326× | 13.540 | 25.500 |
| `syn_p0090_write_tree` | state | 5 | 13.252 | 13.256 | 1.000× | 13.310 | 25.660 |
| `syn_p0006_checkout_switch` | state | 5 | 616.137 | 754.092 | 1.224× | 20.040 | 113.630 |
| `syn_p7102_reset_hard` | state | 5 | 607.799 | 455.163 | 0.749× | 19.870 | 105.520 |
| `syn_p3400_rebase_linear` | state | 5 | 988.664 | 289.081 | 0.292× | 24.080 | 61.220 |
| `syn_p0008_odb_fsync_add` | state | 5 | 68.741 | 70.100 | 1.020× | 13.470 | 24.000 |
| `syn_p1400_reflog_raw` | exact | 5 | 2.371 | 3.697 | 1.559× | 5.410 | 15.510 |
| `syn_p7300_clean_ignored_target` | exact | 5 | 30.166 | 48.373 | 1.604× | 13.450 | 20.040 |
| `syn_p0002_ls_files` | exact | 5 | 5.724 | 6.855 | 1.198× | 13.270 | 15.820 |
| `syn_p0090_write_tree_cold` | state | 5 | 24.468 | 28.141 | 1.150× | 12.230 | 39.530 |
| `syn_p0005_status_ignored_dirs` | exact | 5 | 161.957 | 80.788 | 0.499× | 17.380 | 23.410 |
| `syn_p0006_vscode_attributes_checkout` | state | 5 | 585.327 | 502.054 | 0.858× | 16.980 | 88.240 |
| `syn_p7810_grep_bre_alternation` | exact | 5 | 291.081 | 88.131 | 0.303× | 13.700 | 21.660 |
| `syn_p4200_log_bre_alternation` | exact | 5 | 2.596 | 4.143 | 1.596× | 6.580 | 17.960 |
| `syn_p5413_push_one_file` | state | 5 | 48.573 | 25.088 | 0.517× | 10.960 | 18.500 |
| `syn_p0002_status_flat_10k` | exact | 5 | 21.929 | 18.580 | 0.847× | 6.990 | 16.700 |
| `syn_p3400_mega_renames` | state | 5 | 103.699 | 80.977 | 0.781× | 9.610 | 31.230 |
| `syn_p2000_set_sparse_index` | state | 5 | 257.297 | 237.019 | 0.921× | 18.930 | 38.180 |
| `syn_p2000_set_non_cone` | state | 5 | 294.456 | 225.700 | 0.766× | 10.730 | 38.590 |
| `syn_p2000_sparse_status_n10000` | exact | 5 | 6.498 | 4.701 | 0.723× | 5.860 | 15.570 |
| `syn_p2000_sparse_diff_n10000` | exact | 5 | 2.513 | 4.271 | 1.700× | 4.980 | 13.200 |
| `syn_p2000_sparse_status_n20000` | exact | 5 | 9.184 | 5.356 | 0.583× | 6.490 | 16.030 |
| `syn_p2000_sparse_diff_n20000` | exact | 5 | 2.587 | 2.893 | 1.118× | 4.910 | 13.570 |
| `syn_p2000_sparse_status_n40000` | exact | 5 | 14.634 | 5.095 | 0.348× | 7.460 | 15.450 |
| `syn_p2000_sparse_diff_n40000` | exact | 5 | 2.054 | 2.989 | 1.455× | 5.100 | 13.450 |
| `syn_p9210_scalar_reconfigure` | state differs | 5 | 5.218 | 4.147 | 0.795× | 2.740 | 12.520 |
| `syn_p6300_count_files` | exact | 5 | 2.082 | 3.147 | 1.512× | 4.910 | 15.320 |
| `syn_p1400_contention_files` | state | 5 | 116.118 | 141.462 | 1.218× | 12.450 | 17.260 |
| `syn_p6300_count_reftable` | exact | 5 | 2.699 | 3.795 | 1.406× | 4.870 | 15.700 |
| `syn_p1400_contention_reftable` | state | 5 | 235.537 | 191.336 | 0.812× | 12.450 | 29.500 |
| `syn_p0001_reftable_rev_list_all_count` | exact | 5 | 7.277 | 5.053 | 0.694× | 7.850 | 16.810 |
| `syn_p1400_reftable_batch` | state | 5 | 7.249 | 9.251 | 1.276× | 6.670 | 20.770 |
| `syn_p1400_reftable_delete` | state | 5 | 2.621 | 4.269 | 1.629× | 4.650 | 16.630 |
| `syn_p6300_for_each_ref_all` | exact | 5 | 13.998 | 14.448 | 1.032× | 5.520 | 20.820 |
| `syn_p6300_for_each_ref_prefix` | exact | 5 | 4.296 | 4.473 | 1.041× | 5.040 | 16.760 |
| `syn_p1501_rev_parse_ref` | exact | 5 | 1.800 | 2.794 | 1.552× | 4.660 | 14.650 |
| `syn_p1400_update_ref_stdin_files` | state | 5 | 7.818 | 12.576 | 1.609× | 6.230 | 18.370 |
| `syn_p5413_connectivity_push` | state | 5 | 74.845 | 26.271 | 0.351× | 13.610 | 28.850 |
| `syn_p5552_push_hidden_refs` | state | 5 | 53.163 | 30.489 | 0.574× | 12.510 | 28.960 |
| `syn_p5516_push_delete_refspecs` | state | 5 | 600.797 | 34.294 | 0.057× | 12.890 | 30.820 |
| `syn_p5550_fetch_tags` | state | 5 | 73.753 | 21.700 | 0.294× | 17.650 | 26.800 |
| `syn_p1401_reftable_tombstone_scan` | exact | 5 | 4.800 | 4.089 | 0.852× | 4.900 | 16.070 |
| `syn_p1400_update_ref_stdin_reftable` | state | 5 | 4.338 | 5.589 | 1.288× | 5.760 | 18.640 |
| `syn_p1400_packed_delete` | state | 5 | 20.600 | 6.544 | 0.318× | 9.880 | 14.640 |
| `syn_p5310_bitmap_count_objects` | exact | 5 | 4.739 | 6.755 | 1.425× | 7.310 | 18.620 |
| `syn_p5313_pack_objects_bitmap` | exact | 5 | 15.276 | 19.446 | 1.273× | 10.570 | 26.070 |
| `syn_p5315_pack_objects_filter_blob_none` | exact | 5 | 15.236 | 19.537 | 1.282× | 10.510 | 25.550 |
| `syn_p5314_repack_adf` | state | 5 | 218.721 | 196.819 | 0.900× | 24.710 | 88.890 |
| `syn_p5302_index_pack_stdin` | state | 5 | 97.410 | 66.169 | 0.679× | 7.280 | 21.880 |
| `syn_p5601_clone_reference` | state | 5 | 9.073 | 12.615 | 1.390× | 7.460 | 19.510 |
| `syn_p5600_clone_filter_tree0` | state | 5 | 132.675 | 32.366 | 0.244× | 11.510 | 24.090 |
| `syn_p9300_fast_export` | output differs | 5 | 83.518 | 69.556 | 0.833× | 17.280 | 45.300 |
| `syn_p9300_fast_import` | state | 5 | 821.032 | 180.844 | 0.220× | 15.260 | 33.530 |
| `syn_p1006_cat_sorted` | exact | 5 | 5.966 | 5.829 | 0.977× | 6.700 | 12.760 |
| `syn_p1450_repo_structure` | exact | 5 | 60.490 | 80.141 | 1.325× | 20.360 | 19.530 |
| `syn_p5600_clone_http_no_checkout` | state | 5 | 194.711 | 167.133 | 0.858× | 10.370 | 42.430 |
| `syn_p5600_clone_http_checkout` | state | 5 | 195.104 | 182.813 | 0.937× | 10.350 | 42.290 |
| `syn_p5300_count_objects_verbose` | exact | 5 | 2.799 | 3.170 | 1.133× | 5.320 | 11.890 |
| `syn_p5303_many_packs_cat_file` | exact | 5 | 16.454 | 14.698 | 0.893× | 8.570 | 22.760 |
| `syn_p5326_midx_bitmap_count` | exact | 5 | 4.414 | 4.738 | 1.073× | 7.650 | 15.890 |
| `syn_p5326_midx_write_bitmap` | state | 5 | 6.915 | 6.947 | 1.005× | 5.430 | 18.520 |
| `syn_p5332_multi_pack_reuse` | output differs | 5 | 16.783 | 23.465 | 1.398× | 10.060 | 28.060 |
| `syn_p1006_alternate_batch` | exact | 5 | 3.966 | 5.170 | 1.304× | 5.500 | 15.640 |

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
