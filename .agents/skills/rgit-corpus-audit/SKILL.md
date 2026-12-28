---
name: rgit-corpus-audit
description: Run Boat-powered real-world multi-repo differential audits and head-to-head upstream performance matrix benchmarks (`p0000`–`p9999`) of release rgit against git 2.56.1 (ppa:git-core/ppa) across 82 stratified public GitHub repositories, `linux.git`, and clean-room synthetic mega-fixtures. Use for explicit corpus parity sweeps, head-to-head perf scorecards, smoke tests, or post-wave re-verification, not routine CI.
---

# Real-World Multi-Repo Corpus Differential Audit

Run a clean-room differential audit of release `rgit` against **`git version 2.56.1`** (`ppa:git-core/ppa`) across 82 curated public GitHub repositories stratified by category (`crlf_attributes`, `submodules_gitlinks`, `exotic_paths_refs`, `binary_delta_stress`, `mainstream_polyglot`).

- **Oracle:** `git version 2.56.1` (strictly enforced at startup; stock Ubuntu `2.43.0` is refused; no `gix`).
- **Clean-room:** C Git (`git/git`) is excluded from the corpus. All ephemeral clones and run outputs stay under ignored `.local/corpus-audit/results/<run-id>/`.
- **Fleet cap:** `<= 10` Boat `small` sandboxes (2 vCPU / 4 GB RAM / 79 GB disk), 2 worker threads per sandbox, immediate per-repo disk cleanup after each repo.

## Files

- [corpus_manifest.json](scripts/corpus_manifest.json) — 82 stratified public GitHub repos (~36.2 GB total, 5 `smoke: true` repos covering all 5 categories).
- [corpus_audit_shard.py](scripts/corpus_audit_shard.py) — Per-sandbox shard runner with deterministic LPT bin-packing by `size_mb_est`, read/storage checks (including full-repo `verify-pack` and side-by-side `pack-objects --revs` vs. `git 2.56.1`), stratified multi-starting-point forward commit replay (`--deep`), 2-parent/criss-cross/octopus merge checks, seeded CLI argument fuzzing, immediate cleanup, and `--resume`.
- [cli_diff_fuzz.py](scripts/cli_diff_fuzz.py) — Seeded CLI differential argument fuzzer (standalone or invoked per-repo by `corpus_audit_shard.py`) enforcing zero crashes/panics, 2 MiB streaming output cap + 15s timeout, valid-boundary parity, and clean invalid-argument rejection.
- [aggregate_corpus.py](scripts/aggregate_corpus.py) — Merges `shard_*` JSONL outputs, filters stale bugs from superseded repo runs, deduplicates into root-cause clusters by `(check, signature)`, and writes `corpus-summary.{md,json}`.
- [bench_upstream_perf_matrix.py](../../../scripts/bench_upstream_perf_matrix.py) — Self-contained clean-room head-to-head performance suite mapping [docs/upstream-perf-matrix.md](../../../docs/upstream-perf-matrix.md) (`p0000`–`p9999`) onto `linux.git` + synthetic mega-fixtures (`n / 2n / 4n` scaling ladders, cone sparse-checkout, 50k+ refs/reftable tombstones, multi-pack MIDX/bitmaps) with `wait4` wall/CPU/RSS capture, stdout SHA-256 parity checks, `--shard`/`--resume`, and built-in `--aggregate-dir` scorecard generation. All runs use 100% standard C Git on-disk repository formats.

## Phase 1: Build Golden Base Sandbox (1 `small` sandbox)

Create **one** Boat `small` sandbox (`type: "small"`), push this thread's `rgit` workspace (`push_workspace` -> `/home/user/rgit`), then run detached:

```bash
set -euo pipefail

# 1. Install git 2.56.1 from ppa:git-core/ppa (~35s) — NEVER use stock Ubuntu 2.43.0
sudo apt-get update -qq
sudo apt-get install -y -qq software-properties-common build-essential pkg-config libssl-dev zlib1g-dev curl ca-certificates
sudo add-apt-repository -y ppa:git-core/ppa
sudo apt-get update -qq
sudo apt-get install -y -qq git
git --version | grep -q "^git version 2\.56\.1"

# 2. Ensure pinned Rust 1.100.1 toolchain (Boat preinstalls rustup under /usr/local/cargo)
if ! command -v rustup >/dev/null 2>&1; then
  curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y --default-toolchain 1.100.1 --profile minimal
  export PATH="$HOME/.cargo/bin:$PATH"
fi
rustup toolchain install 1.100.1 --profile minimal
rustup default 1.100.1
rustc --version

# 3. Build release rgit (CARGO_BUILD_JOBS=1 fits comfortably in 4 GB RAM)
cd /home/user/rgit
CARGO_BUILD_JOBS=1 cargo build --release --locked -p rgit-cli --bin rgit
sudo cp /home/user/rgit/target/release/rgit /usr/local/bin/rgit
/usr/local/bin/rgit --version

# 4. Stage audit & perf harness & clean cargo build scratch
mkdir -p /home/user/corpus-audit /tmp/corpus-audit-out /tmp/corpus-audit-work /tmp/perf-matrix-out
cp /home/user/rgit/.agents/skills/rgit-corpus-audit/scripts/{corpus_manifest.json,corpus_audit_shard.py,cli_diff_fuzz.py,aggregate_corpus.py} /home/user/corpus-audit/
cp /home/user/rgit/scripts/bench_upstream_perf_matrix.py /home/user/corpus-audit/
chmod +x /home/user/corpus-audit/*.py
rm -rf /home/user/rgit/target

# 5. Verify golden base health & free disk
git --version && rgit --version && df -h /
```

Once verified, call **`stop_sandbox`** on the golden base. It becomes a warm snapshot that forks in `< 15s`.

## Phase 2: Fan-Out via `fork_sandbox`

### Option A: 1-Sandbox Smoke Test (5 repos, ~2 min)

Fork 1 `small` sandbox from the stopped golden base and run detached:

```bash
mkdir -p /tmp/corpus-audit-out /tmp/corpus-audit-work
rm -rf /tmp/corpus-audit-out/* /tmp/corpus-audit-work/*
python3 /home/user/corpus-audit/corpus_audit_shard.py \
  --manifest /home/user/corpus-audit/corpus_manifest.json \
  --smoke-only \
  --shard 0 --num-shards 1 --workers 2 \
  --rgit /usr/local/bin/rgit \
  --out-dir /tmp/corpus-audit-out \
  --work-dir /tmp/corpus-audit-work
```

### Option B: Full 10-Sandbox Fleet (82 repos, 8–9 repos/shard, ~30–40 min)

Fork 10 `small` sandboxes from the stopped golden base. On shard `K` (`0..9`), run detached:

```bash
mkdir -p /tmp/corpus-audit-out /tmp/corpus-audit-work
rm -rf /tmp/corpus-audit-out/* /tmp/corpus-audit-work/*
python3 /home/user/corpus-audit/corpus_audit_shard.py \
  --manifest /home/user/corpus-audit/corpus_manifest.json \
  --shard "$K" --num-shards 10 --workers 2 \
  --rgit /usr/local/bin/rgit \
  --replay-commits 50 \
  --merge-samples 15 \
  --cmd-timeout 300 \
  --out-dir /tmp/corpus-audit-out \
  --work-dir /tmp/corpus-audit-work
```

Delete each worker sandbox as soon as its shard finishes and its `/tmp/corpus-audit-out/shard_<K>_{meta.json,results.jsonl,bugs.jsonl}` files are downloaded locally.

### Option C: Deep Mode (`--deep`, Multi-Starting-Point Replay + Expanded Merges + Heavy CLI Fuzz)

Add `--deep` to run 4 stratified historical replay windows × 150 commits (600 commits/repo across epochs using fast `--topo-order --skip` slicing), 40 2-parent merges + criss-cross/octopus merge checks, and 120 seeded CLI differential fuzz cases per repo:

```bash
python3 /home/user/corpus-audit/corpus_audit_shard.py \
  --manifest /home/user/corpus-audit/corpus_manifest.json \
  --deep --shard "$K" --num-shards 10 --workers 2 \
  --rgit /usr/local/bin/rgit \
  --out-dir /tmp/corpus-audit-out \
  --work-dir /tmp/corpus-audit-work
```

### Option D: Single Mega-Repo 100k Commit Sweep (`--local-bare` + Intra-Repo Window Sharding)

For a 10-sandbox 100k sweep against a pre-cloned bare mega-repo (such as Linux at `/home/user/linux.git`), use `--local-bare` (clones via `git clone --shared --no-checkout` with zero packfile duplication), `--window-shard K --window-shards 10` (partitions replay windows and merge samples across all 10 sandboxes, running `--workers 2` parallel window clones per sandbox), `--skip-read-checks` on shards `1..9` (so only Shard 0 runs `fsck`, `pack-objects --revs`, `archive`, and `cli_diff_fuzz`), optional `--window-refs` (comma-separated epoch tags to avoid deep `--skip` overhead), and per-window checkpointing in `shard_<K>_windows.jsonl` for idempotent `--resume` across TTL rolls:

```bash
# Shard 0 (read/storage/fuzzer checks + 10 replay windows x 1000 commits + merge slice)
python3 /home/user/corpus-audit/corpus_audit_shard.py \
  --local-bare /home/user/linux.git --repo-slug torvalds/linux \
  --window-shard 0 --window-shards 10 --workers 2 \
  --replay-windows 100 --replay-commits 1000 --merge-samples 250 \
  --fuzz-cli-cases 120 --rgit /usr/local/bin/rgit \
  --out-dir /tmp/corpus-audit-out --work-dir /tmp/corpus-audit-work

# Shards K=1..9 (disjoint replay windows + merge slice only; --skip-read-checks)
python3 /home/user/corpus-audit/corpus_audit_shard.py \
  --local-bare /home/user/linux.git --repo-slug torvalds/linux \
  --window-shard "$K" --window-shards 10 --workers 2 \
  --replay-windows 100 --replay-commits 1000 --merge-samples 250 \
  --skip-read-checks --rgit /usr/local/bin/rgit \
  --out-dir /tmp/corpus-audit-out --work-dir /tmp/corpus-audit-work
```

### Option E: Head-to-Head Upstream Performance Matrix (`p0000`–`p9999`, `linux.git` + Synthetic Mega-Fixtures)

Benchmark release `rgit` head-to-head against `git version 2.56.1` across the clean-room [upstream performance matrix](../../../docs/upstream-perf-matrix.md) using **100% standard C Git on-disk formats** (`wait4` wall ms, CPU ms, peak RSS MiB, and stdout SHA-256 parity).

1. **Single-sandbox Wave 11 + `linux.git` mega-repo check** (on warm snapshot `bx_4pqtkghy` with `/home/user/linux.git`):

```bash
mkdir -p /tmp/perf-matrix-out /tmp/perf-matrix-work
python3 /home/user/corpus-audit/bench_upstream_perf_matrix.py \
  --linux-repo /home/user/linux.git --materialize-worktree \
  --rgit /usr/local/bin/rgit --git /usr/bin/git \
  --samples 3 --cmd-timeout 180 \
  --out-dir /tmp/perf-matrix-out --work-dir /tmp/perf-matrix-work
```

Pass `--only W11-P1,W11-P2,W11-P3,W11-P4` for a focused ~2-minute Wave 11 verification gate.

2. **Full sharded Boat fleet (`K = 0..4`, 5 `small` sandboxes)**: fan out both `--linux-repo /home/user/linux.git` and `--synthetic-suite --scale mega` across 5 sandboxes:

```bash
python3 /home/user/corpus-audit/bench_upstream_perf_matrix.py \
  --linux-repo /home/user/linux.git --materialize-worktree \
  --synthetic-suite --scale mega \
  --shard "$K" --num-shards 5 --resume \
  --rgit /usr/local/bin/rgit --git /usr/bin/git \
  --samples 3 --cmd-timeout 180 \
  --out-dir /tmp/perf-matrix-out --work-dir /tmp/perf-matrix-work
```

3. **Aggregate locally** after downloading `/tmp/perf-matrix-out/perf_shard_*.{jsonl,json}` into `.local/perf-matrix/results/<run-id>/`:

```bash
python3 scripts/bench_upstream_perf_matrix.py \
  --aggregate-dir .local/perf-matrix/results/<run-id>
```

Inspect `perf-matrix-scorecard.md` and `perf-matrix-scorecard.json` (includes the Wave 11 tracker, top `rgit / git` slowdowns, `rgit` wins, `n / 2n / 4n` scaling cliff flags, and parity errors).

### Standalone CLI Differential Argument Fuzzer

Run `cli_diff_fuzz.py` directly against any local Git repository to fuzz valid boundary args and adversarial/invalid parameters with a 2 MiB output cap and 15s per-case timeout:

```bash
python3 .agents/skills/rgit-corpus-audit/scripts/cli_diff_fuzz.py \
  --repo /path/to/repo --rgit /path/to/rgit --seed 42 --cases 100
```

## Phase 3: TTL Roll Procedure (If a Shard Approaches Sandbox TTL)

1. Download `/tmp/corpus-audit-out/shard_<K>_{meta.json,results.jsonl,bugs.jsonl,windows.jsonl}` from the expiring sandbox.
2. Delete the expiring sandbox and `fork_sandbox` a fresh replacement from the stopped golden base.
3. Upload the partial `shard_<K>_*.jsonl` files into `/tmp/corpus-audit-out/` and re-launch with `--resume`.

## Phase 4: Aggregate & Report

Save all shard outputs into `.local/corpus-audit/results/<run-id>/` and run:

```bash
python3 .agents/skills/rgit-corpus-audit/scripts/aggregate_corpus.py \
  --input-dir .local/corpus-audit/results/<run-id>
```

Inspect `corpus-summary.md` and `corpus-summary.json`. Report exact audited repo counts, clone errors/timeouts, replay and merge-tree pass rates, and deduplicated bug clusters with repro commands. Keep the stopped golden base only if planning an immediate follow-up run; otherwise delete it too.
