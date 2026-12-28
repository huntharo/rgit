# Local repository and transport benchmarks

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
