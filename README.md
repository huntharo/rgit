# rgit

An experimental rewrite of Git using Rust.

`rgit` works with standard Git repositories. It can open both sides of a local
transfer in one process and parallelize searches, pack indexing and verification.
See [compatibility](docs/compatibility.md) for supported commands and limits.

## Common commands on real repositories

**Every major suite now favors `rgit`**: **0.845×** across all 177 OSS
comparisons (verified **0.847×**, zero `rgit` failures), **0.985×** across all
150 daily commands (**150/150 matched**), **0.360×** on maintenance (24/27 wins,
0.239× RSS), **0.853×** on the 72-case Linux matrix (0.349× RSS), and **0.335×**
on the 5-repo Smart HTTP clone shootout (**23/25 wins**, 5/5 full clones +
checkouts at 0.50×–0.66× and 5/5 `index-pack` at 0.39×–0.51×).

### Selected timings

`rgit 4c718fb1` vs Git 2.56.1 on one 8-vCPU Linux VM. Each row matched stdout
and exit status, plus selected state for writes. Lower rgit/Git is faster.

| Repository | Workload | Git ms | rgit ms | rgit/Git | Git MiB | rgit MiB |
| --- | --- | ---: | ---: | ---: | ---: | ---: |
| go | Full HTTP clone + checkout | 23,152.296 | 12,073.504 | 0.521× | 214.50 | 258.24 |
| vscode | Full HTTP clone + checkout | 65,198.363 | 43,000.820 | 0.660× | 468.93 | 475.91 |
| rust | Full HTTP clone + checkout | 107,486.599 | 67,097.040 | 0.624× | 668.87 | 853.36 |
| rust | `clone --reference` (no bitmap) | 36.392 | 24.727 | 0.679× | 56.14 | 18.18 |
| linux | `clone --filter=tree:0` (full) | 46,660.949 | 15,513.341 | 0.332× | 3,528.20 | 919.94 |
| linux | `diff --histogram` (matrix) | 5,060.839 | 1,744.006 | 0.345× | 766.46 | 353.11 |
| linux | `status --porcelain=v1`, clean | 146.880 | 158.591 | 1.080× | 30.70 | 33.67 |
| go | `status -uno` (behind 12) | 14.584 | 13.422 | 0.920× | 11.33 | 24.61 |
| vscode | `for-each-ref` (Wave 21 P0) | 22.556 | 86.643 | 3.841× | 130.96 | 94.14 |
| linux | `commit -q` | 102.285 | 63.075 | 0.617× | 48.54 | 44.05 |
| rust | `grep -F TODO` | 335.528 | 90.896 | 0.271× | 31.33 | 47.52 |
| linux | `log --follow` on `init/main.c` | 588.982 | 152.095 | 0.258× | 571.11 | 123.88 |
| linux | `show --stat HEAD` | 97.473 | 7.967 | 0.082× | 433.05 | 20.26 |
| linux | Local fetch, one commit | 387.874 | 20.531 | 0.053× | 655.58 | 17.62 |
| linux | `commit-graph write --changed-paths` | 162,615.554 | 56,829.873 | 0.349× | 6,574.34 | 1,727.23 |
| linux | `fsck --strict --no-dangling` | 840,088.400 | 137,564.287 | 0.164× | 8,583.23 | 1,642.39 |

Caveats: `for-each-ref` regressed on `vscode` (`3.84×`) and `go` (`2.68×`),
`mega_p0006_checkout_distant` (`2.86×`), `log -- <path>` (`1.79×`) and small-repo
`status`/RSS (`1.348×` daily RSS geomean vs `0.349×` on Linux) still trail Git
(Wave 21 targets); fast-export and several non-canonical pack streams differ.

[All timings and caveats](docs/benchmarks.md) · [JSON ledger](docs/benchmarks/4c718fb1-linux-x86_64.json) · [Clone shootout](docs/benchmarks/4c718fb1-clone-shootout.json) · [Upstream matrix](docs/upstream-perf-matrix.md)
