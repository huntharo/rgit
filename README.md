# rgit

An experimental rewrite of Git using Rust.

`rgit` works with standard Git repositories. It can open both sides of a local
transfer in one process and parallelize searches, pack indexing and verification.
See [compatibility](docs/compatibility.md) for supported commands and limits.

## Common commands on real repositories

Across six repositories, `rgit` matched all **150 daily commands** and was faster
on **57**. The geometric mean of rgit/Git wall times was **0.948×** for daily
commands and **0.325×** for maintenance. Daily peak RSS averaged **1.010×**.
Across all 177 OSS cases, wall time averaged **0.805×** (0.812× for the 174
verified cases) and peak RSS averaged **0.826×**. Three fast exports differed on stdout.

All five localhost Smart HTTP clones with checkout were faster with `rgit`
(**0.528×** wall, **1.136×** peak RSS). The [25-case shootout](docs/benchmarks.md#clone-shootout)
recorded 22 wall wins at 0.358× overall (three `--reference` clones were within 0.5 ms).
Git ignored filtering in five local `tree:0` cases. Clone state checks compare only HEAD.

### Selected timings

`rgit a9eab4e4` and Git 2.56.1 ran on matching 8-vCPU Linux VMs.
Each row passed its parity check. Lower rgit/Git is faster.

| Repository | Workload | Git ms | rgit ms | rgit/Git | Git MiB | rgit MiB |
| --- | --- | ---: | ---: | ---: | ---: | ---: |
| linux | `log -n 50 --oneline -- init/main.c` | 27.411 | 59.572 | 2.173× | 284.64 | 62.40 |
| linux | `status -uno` | 60.745 | 60.119 | 0.990× | 114.03 | 62.60 |
| vscode | `blame package.json` | 308.937 | 309.160 | 1.001× | 471.77 | 204.08 |
| linux | `cat-file --batch-check` | 87.172 | 31.475 | 0.361× | 293.54 | 16.90 |
| vscode | `for-each-ref` | 18.337 | 11.506 | 0.627× | 130.08 | 21.06 |
| linux | `status --porcelain=v1`, clean | 186.538 | 77.232 | 0.414× | 30.72 | 31.17 |
| linux | `commit -qm ledger` | 99.907 | 51.593 | 0.516× | 51.24 | 41.52 |
| rust | `grep -F TODO` | 580.880 | 76.152 | 0.131× | 31.46 | 48.79 |
| linux | `log --follow` on `init/main.c` | 667.011 | 179.867 | 0.270× | 578.16 | 103.27 |
| linux | Local fetch, one commit | 449.685 | 19.428 | 0.043× | 645.78 | 17.24 |
| linux | Changed-path commit graph | 102,418.088 | 46,591.131 | 0.455× | 6,504.33 | 1,722.69 |
| linux | `fsck --strict --no-dangling` | 761,199.784 | 126,813.584 | 0.167× | 9,372.81 | 1,816.82 |
| go | Full HTTP clone + checkout | 18,047.322 | 9,370.815 | 0.519× | 212.37 | 235.91 |
| vscode | Full HTTP clone + checkout | 48,598.486 | 24,525.364 | 0.505× | 465.70 | 420.23 |
| rust | Full HTTP clone + checkout | 76,192.089 | 40,228.205 | 0.528× | 663.82 | 669.64 |

The [upstream matrix](docs/upstream-perf-matrix.md) verified 263 of 274 cases (0.871× wall).
Ten differed and one hit a Git reftable lock error, with zero `rgit` failures.

[All timings and caveats](docs/benchmarks.md) · [JSON ledger](docs/benchmarks/a9eab4e4-linux-x86_64.json) · [Clone data](docs/benchmarks/a9eab4e4-clone-shootout.json)
