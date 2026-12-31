# rgit

An experimental rewrite of Git using Rust.

`rgit` works with standard Git repositories. It can open both sides of a local
transfer in one process and parallelize searches, pack indexing and verification.
See [compatibility](docs/compatibility.md) for supported commands and limits.

## Common commands on real repositories

**Across all 177 OSS comparisons, `rgit` led at 0.956× wall time**
(verified: **0.962×**, 81/177 wins, zero `rgit` failures).
Across the 150 daily commands (25 commands × 6 repos), all **150/150 matched**,
winning **60/150** at **1.063×** wall time
(**0.960×** excluding a 4-repo `status -uno` regression).

In the 5-repo localhost Smart HTTP full-clone shootout, `rgit` beat Git on
`index-pack` on **5/5 repos** (0.43×–0.57×) and on full clone + initial
checkout on **4/5 repos** (`go` 0.52×, `gitoxide` 0.58×, `vscode` 0.68×, `git` 0.70×).

### Selected timings

`rgit 414014e7` vs Git 2.56.1 on one 8-vCPU Linux VM. Each row matched stdout
and exit status, plus selected state for writes. Lower rgit/Git is faster.

| Repository | Workload | Git ms | rgit ms | rgit/Git | Git MiB | rgit MiB |
| --- | --- | ---: | ---: | ---: | ---: | ---: |
| go | Full HTTP clone + checkout | 27,206.729 | 14,129.107 | 0.519× | 216.34 | 293.68 |
| vscode | Full HTTP clone + checkout | 95,480.110 | 65,364.847 | 0.685× | 468.50 | 638.72 |
| linux | `status --porcelain=v1`, clean | 229.530 | 217.525 | 0.948× | 30.68 | 34.55 |
| rust | `status -uno` (regression) | 47.835 | 3,669.315 | 76.708× | 39.01 | 203.99 |
| linux | `add -A` | 535.278 | 382.691 | 0.715× | 30.00 | 49.46 |
| vscode | `checkout` first parent | 62.265 | 78.966 | 1.268× | 77.59 | 42.45 |
| go | `tag --sort=-v:refname` | 5.333 | 4.239 | 0.795× | 4.44 | 18.95 |
| linux | `commit -q` | 270.701 | 120.873 | 0.447× | 47.90 | 46.34 |
| rust | `grep -F TODO` | 663.505 | 229.519 | 0.346× | 31.84 | 54.47 |
| linux | `log --follow` on `init/main.c` | 719.628 | 239.376 | 0.333× | 569.95 | 117.86 |
| linux | `show --stat HEAD` | 109.865 | 11.381 | 0.104× | 445.75 | 25.51 |
| linux | Local fetch, one commit | 667.444 | 88.461 | 0.133× | 646.59 | 22.50 |
| vscode | `commit-graph write --changed-paths` | 32,412.602 | 7,829.988 | 0.242× | 1,548.17 | 380.91 |
| linux | `verify-pack -s` (matrix) | 515,337.129 | 63,819.909 | 0.124× | 8,037.68 | 1,180.55 |
| linux | `fsck --strict --no-dangling` | 1,059,428.300 | 106,547.047 | 0.101× | 8,579.11 | 1,626.92 |
| linux | `repo structure` (matrix) | 239,758.760 | 32,633.510 | 0.136× | 14,743.79 | 1,648.79 |

Caveats: `status -uno` regressed on 4 of 6 repos (Wave 20 P0), `rust` full HTTP
clone (`1.71×`) and `clone --reference` still trail Git, fast-export and several
non-canonical pack streams differ bytewise, and small-repo peak RSS remains
above Git (`1.458×` daily geomean vs `0.322×` on the Linux matrix).

[All timings and caveats](docs/benchmarks.md) · [JSON ledger](docs/benchmarks/414014e7-linux-x86_64.json) · [Clone shootout](docs/benchmarks/414014e7-clone-shootout.json) · [Upstream matrix](docs/upstream-perf-matrix.md)
