# Local repository and transport benchmarks

[PWR-403](https://linear.app/pwrdrvr/issue/PWR-403) records the repository
and transport baseline. Reserve a local CPU checkout before building or
running the benchmark. [Local CPU checkout](local-cpu-checkout.md)

```sh
RUSTC_WRAPPER=sccache CARGO_BUILD_JOBS=4 RUST_TEST_THREADS=4 cargo build --release --locked -p rgit-cli
python3 scripts/bench_rgit_vs_git.py --repo . --json .local/benchmarks/rgit-release.json
python3 scripts/bench_rgit_vs_git.py --repo /path/to/large/repository --blame-path README.md
```

The harness requires Python 3.11 or later on Unix. Use
`--rgit target/debug/rgit --quick` to smoke-test the harness with one
sample per phase. The default takes three samples. `--operations` selects
a subset. Save JSON to retain individual observations, source HEAD,
platform, paths and transport settings.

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
time. It discards stdout and treats nonzero exit status as a failed
sample.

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
