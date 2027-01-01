# rgit

An experimental rewrite of Git using Rust.

`rgit` works with standard Git repositories. It can open both sides of a local
transfer in one process and parallelize searches, pack indexing and verification.
See [compatibility](docs/compatibility.md) for supported commands and limits.

## Common commands on real repositories

Across six repositories, `rgit` matched all **150 daily commands** and was faster
on **63**. The geometric mean of rgit/Git wall times was **0.982×** for daily
commands and **0.439×** for maintenance. Daily peak RSS averaged **1.165×**.
Across all 177 OSS cases, wall time averaged **0.868×** (0.871× for the 174
verified cases). Three fast exports differed on stdout.

All five localhost Smart HTTP clones with checkout were faster with `rgit`
(**0.552×** wall, **1.256×** peak RSS). The [25-case shootout](docs/benchmarks.md#clone-shootout)
recorded 25 wall wins at 0.340× overall. Git ignored filtering in five
local `tree:0` cases. Clone state checks compare only HEAD.

### Selected timings

`rgit bf237385` and Git 2.56.1 ran on matching 8-vCPU Linux VMs.
Each row passed its parity check. Lower rgit/Git is faster.

| Repository | Workload | Git ms | rgit ms | rgit/Git | Git MiB | rgit MiB |
| --- | --- | ---: | ---: | ---: | ---: | ---: |
| linux | `log -n 50 --oneline -- init/main.c` | 31.173 | 115.707 | 3.712× | 283.76 | 121.66 |
| linux | `status -uno` | 80.075 | 179.402 | 2.240× | 113.76 | 127.32 |
| vscode | `blame package.json` | 441.523 | 684.968 | 1.551× | 473.83 | 193.20 |
| linux | `cat-file --batch-check` | 106.646 | 142.624 | 1.337× | 293.52 | 18.99 |
| vscode | `for-each-ref` | 41.891 | 40.772 | 0.973× | 130.97 | 24.75 |
| linux | `status --porcelain=v1`, clean | 189.194 | 102.105 | 0.540× | 30.57 | 32.48 |
| linux | `commit -qm ledger` | 122.143 | 62.421 | 0.511× | 50.75 | 43.05 |
| rust | `grep -F TODO` | 745.546 | 219.620 | 0.295× | 31.75 | 50.66 |
| linux | `log --follow` on `init/main.c` | 747.383 | 209.723 | 0.281× | 577.30 | 123.39 |
| linux | Local fetch, one commit | 692.070 | 68.835 | 0.099× | 647.90 | 19.43 |
| linux | Changed-path commit graph | 185,531.576 | 158,086.114 | 0.852× | 6,523.00 | 1,711.22 |
| linux | `fsck --strict --no-dangling` | 1,066,656.178 | 113,555.359 | 0.106× | 8,700.58 | 1,692.79 |
| go | Full HTTP clone + checkout | 26,995.220 | 13,923.099 | 0.516× | 211.40 | 263.49 |
| vscode | Full HTTP clone + checkout | 63,582.656 | 33,697.479 | 0.530× | 472.13 | 476.21 |
| rust | Full HTTP clone + checkout | 121,222.906 | 77,919.623 | 0.643× | 667.11 | 715.83 |

The [upstream matrix](docs/upstream-perf-matrix.md) verified 261 of 274 cases.
Ten differed and three hit ref lock errors, including one `rgit` failure.

[All timings and caveats](docs/benchmarks.md) · [JSON ledger](docs/benchmarks/bf237385-linux-x86_64.json) · [Clone data](docs/benchmarks/bf237385-clone-shootout.json)
