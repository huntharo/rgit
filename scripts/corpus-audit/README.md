# rgit Real-World Multi-Repo Corpus Differential Audit (Boat Runbook)

This harness runs a clean-room differential audit of release `rgit` against **`git version 2.56.1`** (`ppa:git-core/ppa`) across 80 stratified public GitHub repositories, testing both **read/storage parity** and **write/merge parity** (commit replay via `apply --index` + `commit`, plus real 2-parent `merge-tree --write-tree`).

- **Oracle:** `git version 2.56.1` (strictly enforced at startup; stock Ubuntu `2.43.0` is refused; no `gix`).
- **Clean-room:** C Git (`git/git`) is excluded from the corpus; the harness and manifest live in `scripts/corpus-audit/`, while ephemeral run outputs live under ignored `.local/corpus-audit/results/`.
- **Fleet cap:** `<= 10` Boat `small` sandboxes (2 vCPU / 4 GB RAM / 79 GB disk), 2 worker threads per sandbox, immediate per-repo disk cleanup after each repo.

---

## Files

- `corpus_manifest.json` — 80 curated public GitHub repos stratified across 5 categories (`crlf_attributes`, `submodules_gitlinks`, `exotic_paths_refs`, `binary_delta_stress`, `mainstream_polyglot`), plus 5 `smoke: true` repos (1 per category).
- `corpus_audit_shard.py` — Per-sandbox shard runner with LPT bin-packing by `size_mb_est`, 12 differential check suites, JSONL append-only logging, automatic cleanup, and `--resume` support.
- `aggregate_corpus.py` — Collects all `shard_*` outputs, deduplicates bug events into root-cause clusters by `(check, signature)`, and writes `corpus-summary.md` + `corpus-summary.json`.

---

## Phase 1: Build Golden Base Sandbox (1 `small` sandbox)

Create **one** Boat `small` sandbox (2 vCPU / 4 GB RAM / 79 GB disk), push the workspace (`push_workspace` -> `/home/user/rgit`), then run:

```bash
set -euo pipefail

# 1. Install git 2.56.1 from ppa:git-core/ppa (~35s) — NEVER use stock Ubuntu 2.43.0
sudo apt-get update -qq
sudo apt-get install -y -qq software-properties-common build-essential pkg-config libssl-dev zlib1g-dev
sudo add-apt-repository -y ppa:git-core/ppa
sudo apt-get update -qq
sudo apt-get install -y -qq git
git --version | grep -q "^git version 2\.56\.1"

# 2. Install pinned Rust 1.100.1 toolchain
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y --default-toolchain 1.100.1 --profile minimal
source "$HOME/.cargo/env"
rustc --version

# 3. Build release rgit (CARGO_BUILD_JOBS=1 fits comfortably in 4 GB RAM)
cd /home/user/rgit
CARGO_BUILD_JOBS=1 cargo build --release --locked -p rgit-cli --bin rgit
/home/user/rgit/target/release/rgit --version

# 4. Stage audit harness & clean cargo build scratch except release binary
mkdir -p /home/user/corpus-audit
cp /home/user/rgit/scripts/corpus-audit/{corpus_manifest.json,corpus_audit_shard.py,aggregate_corpus.py} /home/user/corpus-audit/
chmod +x /home/user/corpus-audit/*.py
sudo cp /home/user/rgit/target/release/rgit /usr/local/bin/rgit
rm -rf /home/user/rgit/target

# 5. Verify golden base health & free disk
git --version
rgit --version
df -h /
```

Once verified, **`stop_sandbox`** the golden base sandbox. It is now a warm snapshot that forks in `< 15s`.

---

## Phase 2: Fan-Out Execution via `fork_sandbox`

### Option A: 1-Sandbox Smoke Test (5 repos, ~2–4 min)

Fork 1 `small` sandbox from the golden base and run:

```bash
mkdir -p /tmp/corpus-audit-out /tmp/corpus-audit-work
python3 /home/user/corpus-audit/corpus_audit_shard.py \
  --manifest /home/user/corpus-audit/corpus_manifest.json \
  --smoke-only \
  --shard 0 --num-shards 1 --workers 2 \
  --rgit /usr/local/bin/rgit \
  --out-dir /tmp/corpus-audit-out \
  --work-dir /tmp/corpus-audit-work \
  > /tmp/corpus-audit-out/shard_00.log 2>&1 &
```

### Option B: Full 10-Sandbox Fleet (82 repos, 8–9 repos/shard)

Fork `10` `small` sandboxes (`corpus-shard-00` .. `corpus-shard-09`) from the stopped golden base. On shard `k` (`0..9`), run:

```bash
mkdir -p /tmp/corpus-audit-out /tmp/corpus-audit-work
python3 /home/user/corpus-audit/corpus_audit_shard.py \
  --manifest /home/user/corpus-audit/corpus_manifest.json \
  --shard "$K" --num-shards 10 --workers 2 \
  --rgit /usr/local/bin/rgit \
  --replay-commits 50 \
  --merge-samples 15 \
  --cmd-timeout 300 \
  --out-dir /tmp/corpus-audit-out \
  --work-dir /tmp/corpus-audit-work \
  > "/tmp/corpus-audit-out/shard_$(printf '%02d' "$K").log" 2>&1 &
```

Monitor progress non-intrusively via:

```bash
tail -n 20 /tmp/corpus-audit-out/shard_*.log
wc -l /tmp/corpus-audit-out/shard_*_results.jsonl /tmp/corpus-audit-out/shard_*_bugs.jsonl 2>/dev/null
```

---

## Phase 3: TTL Roll Procedure (If Any Shard Approaches Sandbox TTL)

Because `corpus_audit_shard.py` flushes every completed repo immediately to `shard_<k>_results.jsonl` and `shard_<k>_bugs.jsonl`:

1. Download `/tmp/corpus-audit-out/shard_<k>_results.jsonl`, `shard_<k>_bugs.jsonl`, and `shard_<k>_meta.json` from the expiring sandbox.
2. Delete the expiring sandbox and `fork_sandbox` a fresh replacement from the stopped golden base.
3. Upload the partial `shard_<k>_*.jsonl` files into `/tmp/corpus-audit-out/` on the replacement sandbox.
4. Re-launch with `--resume` (identical `--shard`, `--num-shards`, `--manifest` flags). Already-audited repos are skipped automatically.

---

## Phase 4: Collect Results & Aggregate

Pull all shard outputs into a local run directory (e.g. `.local/corpus-audit/results/run-YYYYMMDD/`):

```bash
python3 scripts/corpus-audit/aggregate_corpus.py \
  --input-dir .local/corpus-audit/results/run-YYYYMMDD \
  --out-dir .local/corpus-audit/results/run-YYYYMMDD
```

Inspect:
- `.local/corpus-audit/results/run-YYYYMMDD/corpus-summary.md` — Executive scorecard, category/check tables, and deduplicated bug clusters with repro commands.
- `.local/corpus-audit/results/run-YYYYMMDD/corpus-summary.json` — Machine-readable summary for tracking regressions across waves.

---

## Phase 5: Teardown

1. Verify all `shard_00`..`shard_09` JSONL files and logs are downloaded locally and aggregated.
2. Delete all 10 worker sandboxes via Boat teardown.
3. Keep the stopped golden base only if planning an immediate Wave 8 re-run; otherwise delete it too.
