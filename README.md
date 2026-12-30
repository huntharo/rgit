# rgit

An experimental rewrite of Git using Rust.

`rgit` works with standard Git repositories. It can open both sides of a local
transfer in one process and parallelize searches and pack verification.
See [compatibility](docs/compatibility.md) for supported commands and limits.

## Common commands on real repositories

**Git led the daily mix.** Across 25 commands and states on six repositories,
`rgit` won **48/150 (32%)**. By geometric mean, it used **1.173× Git’s wall
time** and **1.287× Git’s peak RSS**. Each command on each repo counts once.

Both tested grep modes and a quiet commit were faster in all six repositories.
Git won every clean and dirty status, `add -A`, one-parent checkout and
version-sorted tag listing. On Linux, `show --stat HEAD` ran 10.7× as fast
with rgit, and a local one-commit fetch used 97% less peak memory.

### Selected timings

`rgit b3b12cb0` vs Git 2.56.1 on one 8-vCPU Linux VM. Each row below
matched stdout and exit status, plus selected state for writes. Lower
rgit/Git is faster. Memory columns show median peak RSS.

| Repository | Workload | Git ms | rgit ms | rgit/Git | Git MiB | rgit MiB |
| --- | --- | ---: | ---: | ---: | ---: | ---: |
| linux | `status --porcelain=v1`, clean | 108.207 | 127.659 | 1.180× | 30.52 | 45.96 |
| gitoxide | `diff --stat`, dirty | 2.864 | 4.674 | 1.632× | 6.47 | 19.30 |
| git | `add -A` | 9.403 | 15.246 | 1.621× | 6.44 | 21.90 |
| vscode | `checkout` first parent | 50.070 | 335.356 | 6.698× | 77.01 | 72.43 |
| linux | `commit -q` | 60.948 | 31.311 | 0.514× | 45.60 | 43.90 |
| go | `rev-list --count HEAD` | 39.227 | 20.004 | 0.510× | 18.59 | 24.88 |
| rust | `grep -F TODO` | 272.034 | 66.339 | 0.244× | 31.87 | 49.73 |
| linux | `grep -E` TODO or FIXME | 561.556 | 224.940 | 0.401× | 139.62 | 88.49 |
| linux | `log --follow` on `init/main.c` | 560.823 | 206.993 | 0.369× | 572.53 | 139.43 |
| linux | `show --stat HEAD` | 85.674 | 8.039 | 0.094× | 434.52 | 21.59 |
| linux | Local fetch, one commit | 449.963 | 40.693 | 0.090× | 645.28 | 17.73 |
| linux | Local push, one commit | 513.466 | 59.940 | 0.117× | 645.59 | 18.04 |
| linux | Bundle `HEAD~100..HEAD` | 4,995.790 | 3,153.277 | 0.631× | 1,412.41 | 704.31 |
| linux | `cherry v6.1 v6.2` | 1,014.979 | 200.282 | 0.197× | 809.75 | 116.77 |
| linux | `fsck --strict --no-dangling` | 530,360.378 | 63,685.435 | 0.120× | 8,580.68 | 1,626.77 |
| linux | `repo structure` (matrix) | 210,453.372 | 37,268.907 | 0.177× | 14,075.95 | 1,648.17 |

The daily mix includes a VS Code `blame package.json` output mismatch.
The other 149 comparisons matched. Maintenance and matrix cases are separate.
Linux’s full-history `tree:0` clone hit a transfer object-count limit in rgit.
Fast-export output also differed. The two longest rows use one timed pair
each. Matching fsck on a clean clone doesn’t establish identical lint coverage.

[All timings and caveats](docs/benchmarks.md) · [JSON ledger](docs/benchmarks/b3b12cb0-linux-x86_64.json) · [Upstream matrix](docs/upstream-perf-matrix.md)
