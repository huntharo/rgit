# rgit

An experimental rewrite of Git using Rust.

`rgit` works with standard Git repositories. It can open both sides of a local
transfer in one process and parallelize searches, pack indexing and verification.
See [compatibility](docs/compatibility.md) for supported commands and limits.

## Common commands on real repositories

Across six repositories, `rgit` matched all **150 daily commands** (56 faster,
**0.974×** wall, **1.041×** RSS) and **24/27** maintenance cases (**0.337×** wall).
Across all 177 OSS cases, wall time averaged **0.829×** (0.839× verified) and peak RSS
**0.850×**; three fast exports differed on stdout. Over six waves (W18→W23), 170
verified OSS cases moved **1.020× → 0.975× → 0.859× → 0.877× → 0.821× → 0.848×** and 254 matrix cases **1.091× → 1.108× → 0.976× → 0.967× → 0.870× → 0.871×**.

All five localhost Smart HTTP clones with checkout were faster with `rgit`
(**0.535×** wall, **1.136×** RSS). The [25-case shootout](docs/benchmarks.md#clone-shootout)
recorded **24/25** wall wins at **0.344×** overall (only `vscode --reference` trailed by 1.1 ms).
Git ignored filtering in five local `tree:0` cases. Clone state checks compare only HEAD.

### Selected timings

`rgit d6e87b99` and Git 2.56.1 ran on matching 8-vCPU Linux VMs.
Each row passed its parity check. Lower rgit/Git is faster.

| Repository | Workload | Git ms | rgit ms | rgit/Git | Git MiB | rgit MiB |
| --- | --- | ---: | ---: | ---: | ---: | ---: |
| linux | `log -n 50 --oneline -- init/main.c` | 45.769 | 93.553 | 2.044× | 286.14 | 62.76 |
| linux | `status -uno` | 110.648 | 109.977 | 0.994× | 114.20 | 59.92 |
| linux | `merge-base M^1 M^2` | 12.799 | 14.395 | 1.125× | 88.72 | 15.75 |
| linux | `blame init/main.c` | 752.047 | 573.220 | 0.762× | 836.01 | 253.10 |
| vscode | `for-each-ref` | 25.350 | 14.338 | 0.566× | 129.78 | 21.43 |
| linux | `status --porcelain=v1`, clean | 252.950 | 139.217 | 0.550× | 30.73 | 31.54 |
| linux | `commit -qm ledger` | 162.696 | 89.790 | 0.552× | 52.41 | 42.44 |
| rust | `grep -F TODO` | 669.376 | 84.554 | 0.126× | 31.84 | 49.56 |
| linux | `log --follow` on `init/main.c` | 843.805 | 247.710 | 0.294× | 574.38 | 104.13 |
| linux | Local fetch, one commit | 568.806 | 33.171 | 0.058× | 656.07 | 18.59 |
| linux | Changed-path commit graph | 115,607.582 | 55,844.027 | 0.483× | 6,550.13 | 1,712.06 |
| linux | `fsck --strict --no-dangling` | 769,881.338 | 142,291.666 | 0.185× | 8,634.28 | 1,862.12 |
| go | Full HTTP clone + checkout | 28,157.159 | 12,648.567 | 0.449× | 218.09 | 234.12 |
| vscode | Full HTTP clone + checkout | 92,722.783 | 55,644.274 | 0.600× | 471.70 | 426.50 |
| rust | Full HTTP clone + checkout | 93,357.509 | 47,552.231 | 0.509× | 659.75 | 670.61 |

The [upstream matrix](docs/upstream-perf-matrix.md) completed all **274/274** cases
(zero failures) and verified 264 (**0.868×** wall; Linux **0.710×**). Ten differed.

[All timings and caveats](docs/benchmarks.md) · [JSON ledger](docs/benchmarks/d6e87b99-linux-x86_64.json) · [Clone data](docs/benchmarks/d6e87b99-clone-shootout.json)
