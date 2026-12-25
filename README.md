# rgit

An experimental rewrite of Git using Rust.

## Why `rgit` is faster than C Git

- **No multi-process boundary between repositories.** C Git carries process-global repository state, so even a local `fetch`, `push`, or `pull` spawns separate client and server processes (`upload-pack` / `receive-pack`, `pack-objects`, `index-pack`, `rev-list`). Both sides independently open and load large pack indexes and ref tables, serialize pack streams across OS pipes, and re-verify objects through extra subprocesses. `rgit` has no process-global repository state: it opens both repositories in-process over handle-anchored I/O, reuses verified pack records directly, validates incoming objects in parallel inside quarantine, and publishes via lock-then-rename. *(Network SSH/HTTPS remotes still speak the Git wire protocol across the network, while keeping `rgit`'s single-process client pipeline and parallel validation.)*
- **Parallel object verification and maintenance.** C Git's `fsck` is single-threaded. `rgit fsck` splits pack chunks, pack trailer checksums, and loose-object scans across worker threads with a lock-free 1-`u32`-per-object registry while running full collision-detecting `sha1dc` / `SHA-256` checks and `zlib-rs` SIMD inflation. `commit-graph write --changed-paths` similarly computes MurmurHash3 Bloom filters in directory-grouped parallel batches, lowering both wall and CPU time.
- **Whole-buffer SIMD search and in-place staging.** `grep` scans file buffers with SIMD prefilters across worker threads instead of matching line by line. `add` and `commit` borrow v2 index rows in place and coalesce flushes under Git-compatible `core.fsync` defaults (`committed,-loose-object`).
- **Lower peak memory on large repositories.** Streaming large blobs directly to the hasher and compact per-object state cut peak RSS substantially (`fsck`: 343 MiB vs 772 MiB on `gitoxide`; `repack`: 2.48 GiB vs 4.62 GiB on `orca`).

## Measured performance on real repositories

Paired wall-time measurements of `rgit @ bce04a63` vs. C Git (lower ratio is faster; every row below verified output/state parity and C Git `fsck --strict`):

| Workload | Platform | C Git | `rgit` | Ratio (`rgit/git`) |
| --- | --- | ---: | ---: | ---: |
| `gitoxide` 57-commit / 284-op lifecycle replay (total) | macOS APFS (`git 2.56.0`) | 189.6 s | 45.4 s | **0.24×** (4.2× faster) |
| `gitoxide` 57-commit / 284-op lifecycle replay (total) | Linux 8-vCPU (`git 2.43.0`) | 187.1 s | 64.2 s | **0.34×** (2.9× faster) |
| `orca` (3.8 GiB, 2.53M objects) `fetch` (1 commit, local) | Linux 8-vCPU | 253 ms | 19 ms | **0.08×** (13.2× faster) |
| `orca` `fsck --strict --no-dangling` | Linux 8-vCPU | 280.1 s | 29.9 s | **0.11×** (9.4× faster) |
| `orca` `grep -F the` | Linux 8-vCPU | 583 ms | 90 ms | **0.15×** (6.5× faster) |
| `orca` `add -A` (10 modified + 5 new) | Linux 8-vCPU | 1,503 ms | 254 ms | **0.17×** (5.9× faster) |
| `orca` `commit-graph write --reachable --changed-paths` | Linux 8-vCPU | 22.6 s | 5.7 s | **0.25×** (4.0× faster) |
| `gitoxide` `fetch` (12 checkpoints, local) | macOS APFS | 8.97 s | 1.63 s | **0.18×** (5.5× faster) |
| `gitoxide` `push` (12 checkpoints, local) | macOS APFS | 10.13 s | 3.97 s | **0.39×** (2.6× faster) |
| `t3code` `syncFork` (17 steps, 40.9k files, 9.1k refs) | macOS APFS | 7.90 s | 5.41 s | **0.68×** (1.5× faster) |
| `linux` 500-commit default patch `diff` (`0/500` mismatches) | macOS APFS | 5.79 s | 4.42 s | **0.76×** (1.3× faster) |

*Hosts: macOS 27.3 on Apple M5 Max (18 cores, exclusive checkout) and Ubuntu 24.04 on 8-vCPU AMD EPYC Zen 5 (16 GiB RAM). Current caveats: short sub-10 ms commands on Linux (`log`, `diff --cached`) and dirty worktree `diff --stat` still trail C Git, and `rgit fsck` does not yet implement every C Git semantic header/config lint. See [docs/benchmarks.md](docs/benchmarks.md) and [docs/compatibility.md](docs/compatibility.md) for methodology and exact compatibility boundaries.*
