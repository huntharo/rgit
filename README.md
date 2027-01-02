# rgit

A clean-room, memory-safe, formally verified Rust implementation of Git —
drop-in compatible with standard Git repositories, faster than C Git on
real-world clones, search, history, status, `fsck`, and `gc`, with default-on
git-bomb protection.

- **~2× faster full clones + checkout** over Smart HTTP v2 (`go` **2.2×**,
  `rust` **2.0×**, `vscode` **1.7×**); **24/25 wins** on the
  [clone shootout](docs/benchmarks.md#clone-shootout) (**2.9×** faster overall).
- **2×–17× faster with 3×–35× less RAM** on large-repo workflows — across
  all **476/476** paired benchmark attempts against Git 2.56.1 (zero failures):
  `linux.git` 72-case matrix **1.41× faster** and **3.7× less RAM** (`0.710×`
  wall / `0.273×` RSS), all 177 OSS cases **1.21× faster** and **1.18× less
  RAM** (`0.829×` / `0.850×`).
- **Up to 93% smaller packs on `rgit gc` / `repack`**: hierarchical delta
  compression shrinks bloated repos far beyond `git gc` and `git repack -adf`
  while running **2×–3.3× faster** with **2.4×–2.9× less RAM** and faster
  subsequent `git log -p` (`openclaw/openclaw`: `22.74 GiB → 1.52 GiB` /
  **-93.3%**, **-33.4%** vs `git repack -adf`, **2.1× faster**, **2.9× less
  RAM**; `t3code`: `2.50 GiB → 682 MiB` / **-72.7%**, **3.3× faster**,
  **2.4× less RAM**; `openssl`: `381 MiB → 142 MiB` / **-62.8%**,
  **2.0× faster** —
  [disk-savings benchmarks](docs/benchmarks.md#pack-compression--gc-disk-savings),
  [ADR-0012](docs/decisions/0012-packfile-v2-hierarchical-delta.md)).
- **Default-on git-bomb protection**: refuses `Katee/git-bomb` in **0.00 s /
  18 MiB / 0 B written** where C Git 2.98.0 is OOM-killed at 81 s / 3.21 GiB,
  and blocks 100 GiB zlib bombs before creating a single file.
- **Clean-room & formally verified**: zero C Git or `gix` code,
  `#![forbid(unsafe_code)]` Sans-I/O kernel, **158 Lean 4 / Anneal theorems**,
  and **4,009 Rust tests** (**97.8%** in-scope upstream suite coverage).

## Real-world benchmarks vs. Git 2.56.1

Paired runs of `rgit d6e87b99` and Git 2.56.1 on matching 8-vCPU Linux VMs.
Every row below passed byte-for-byte / state parity verification.

| Workload | Repository | Git 2.56.1 | `rgit` | Speedup | Peak RSS (Git → `rgit`) |
| --- | --- | ---: | ---: | ---: | ---: |
| `show --stat HEAD` | `linux` | 127.0 ms | **12.8 ms** | **9.9× faster** | 452 → **18 MiB** (**25× less**) |
| `grep -F TODO` | `rust` | 669.4 ms | **84.6 ms** | **7.9× faster** | 32 → 50 MiB |
| `grep -E 'TODO\|FIXME'` | `rust` | 542.6 ms | **106.4 ms** | **5.1× faster** | 33 → 49 MiB |
| `log --follow -n 20 -- init/main.c` | `linux` | 843.8 ms | **247.7 ms** | **3.4× faster** | 574 → **104 MiB** (**5.5× less**) |
| `rev-list --count HEAD` (1.53M commits) | `linux` | 1,866.7 ms | **860.9 ms** | **2.2× faster** | 265 → **61 MiB** (**4.3× less**) |
| Full HTTP clone + checkout | `go` | 28.2 s | **12.6 s** | **2.2× faster** | 218 → 234 MiB |
| Full HTTP clone + checkout | `rust` | 93.4 s | **47.6 s** | **2.0× faster** | 660 → 671 MiB |
| Full HTTP clone + checkout | `vscode` | 92.7 s | **55.6 s** | **1.7× faster** | 472 → **427 MiB** |
| `status --porcelain=v1` | `rust` | 103.5 ms | **51.8 ms** | **2.0× faster** | 24 → 29 MiB |
| `status --porcelain=v1` | `linux` | 253.0 ms | **139.2 ms** | **1.8× faster** | 31 → 32 MiB |
| `commit -qm ledger` | `linux` | 162.7 ms | **89.8 ms** | **1.8× faster** | 52 → **42 MiB** |
| `for-each-ref` | `vscode` | 25.4 ms | **14.3 ms** | **1.8× faster** | 130 → **21 MiB** (**6.1× less**) |
| `blame init/main.c` | `linux` | 752.0 ms | **573.2 ms** | **1.3× faster** | 836 → **253 MiB** (**3.3× less**) |
| Local `fetch` (one commit) | `linux` | 568.8 ms | **33.2 ms** | **17.2× faster** | 656 → **19 MiB** (**35× less**) |
| Local `push` (one commit) | `linux` | 583.5 ms | **78.0 ms** | **7.5× faster** | 656 → **19 MiB** (**34× less**) |
| `fsck --strict --no-dangling` | `linux` | 12m 50s | **2m 22s** | **5.4× faster** | 8.63 → **1.86 GiB** (**4.6× less**) |
| `commit-graph write --changed-paths` | `linux` | 115.6 s | **55.8 s** | **2.1× faster** | 6.55 → **1.71 GiB** (**3.8× less**) |
| `repack -a -d -f` (`22.74 GiB` pack) | `openclaw` | 26m 50s (`2.28 GiB`) | **12m 51s (`1.52 GiB`)** | **2.1× faster, -33.4% smaller** | 6.32 → **2.19 GiB** (**2.9× less**) |

Some short single-digit-millisecond commands (e.g. `merge-base`, `log -n 50` on
indexed paths) and 13 output/state edge cases still trail or differ from Git —
all **476** timings, caveats, and remaining gaps are published transparently in
[docs/benchmarks.md](docs/benchmarks.md).

[Full benchmarks & caveats](docs/benchmarks.md) · [Compatibility](docs/compatibility.md) · [Upstream perf matrix](docs/upstream-perf-matrix.md) · [Raw JSON](docs/benchmarks/d6e87b99-linux-x86_64.json) · [Clone data](docs/benchmarks/d6e87b99-clone-shootout.json)
