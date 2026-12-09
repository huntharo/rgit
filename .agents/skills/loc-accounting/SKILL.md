---
name: loc-accounting
description: Count and compare rgit, gitoxide, and C Git repository lines of code with loccount 2.29 using clean-room Git metadata, mutually exclusive buckets, crate/language breakdowns, velocity windows, and ignored snapshots under .local/loc-accounting/. Use for LOC checks, historical deltas, and repo comparisons.
---

# rgit Repository LOC Accounting

Produce a reproducible, read-only `loccount 2.29` SLOC snapshot for **rgit** and its comparison checkouts (**gitoxide** at `~/github/gitoxide` and **C Git** at `~/github/git`), saving the latest report, JSON ledger, and per-commit cache under the main checkout's ignored `.local/loc-accounting/` directory.

SLOC and test-to-product ratios measure code size, not feature completeness, test coverage, quality, or engineering effort.

## Quick Run

Run from the `rgit` checkout or any linked worktree (ignored accounting outputs always land in the main checkout's `.local/loc-accounting/` unless `--output-dir` or `--no-write` is passed):

```bash
# Default: rgit + ~/github/gitoxide + ~/github/git (reusing cache for unchanged commits)
python3 .agents/skills/loc-accounting/scripts/count_loc.py

# rgit only (fast check after a merge)
python3 .agents/skills/loc-accounting/scripts/count_loc.py --rgit-only

# Specific checkout(s), force fresh recount, or machine-readable JSON
python3 .agents/skills/loc-accounting/scripts/count_loc.py --repo /path/to/checkout --no-cache
python3 .agents/skills/loc-accounting/scripts/count_loc.py --format json --no-write

# Self-test (no Git or loccount required)
python3 .agents/skills/loc-accounting/scripts/count_loc.py --self-test
```

## Clean-Room & Provenance Rules

1. **Clean-room C Git boundary:** Access `~/github/git` **only** through `git ls-files`, `git log --numstat`, `git rev-parse`, and `loccount` (enforced by [scripts/loc-report.py](../../../../scripts/loc-report.py) and [AGENTS.md](../../../../AGENTS.md)). Never open or read C Git source files.
2. **Pin exact provenance:** Record full & short `HEAD`, commit timestamp, checkout path, `loccount -V` (`loccount 2.29`), and clean-index verification (`HEAD^{tree}` reconstructed from `git ls-files -v --stage -z`). Never fetch, switch branches, or mutate any checkout.
3. **Single-invocation `loccount`:** Run `loccount -k -i --no-duplicates --no-gitmodules` once per repository over verified clean tracked regular files (excluding lockfiles, symlinks, and gitlinks) so global duplicate handling stays exact. Never sum partial `LLOC` values as whole-project logical lines.
4. **Canonical bucket precedence (shared verbatim with `scripts/loc-report.py`):**
   1. `Extras/Vendored` (`vendor/`, `third_party/`, `examples/`, `etc/`, C Git `contrib/`, `git-gui/`, `gitk-git/`, `gitweb/`, `compat/{nedmalloc,regex,poll}/`, `sha1dc/`, `ewah/`, `xdiff/`)
   2. `Tests & Oracles` (`tests/`, `test/`, `fixtures/`, `testdata/`, `benches/`, `fuzz/`, `formal/`, `oracles/`, C Git `t/`, `gix-testtools/`)
   3. `Docs` (`docs/`, `Documentation/`, `*.md`, `*.adoc`, `*.rst`, license files)
   4. `Build/CI/i18n` (`.github/`, `.agents/`, `scripts/`, `po/`, `*.toml`, `*.yml`, Makefiles, build config)
   5. `Product Core` (`crates/*/src/**` in `rgit`; `src/` & `gix*/src/` in `gitoxide`; core sources in `git`)
5. **Ignored persistence (`<main-checkout>/.local/loc-accounting/`):**
   - `latest.md` — formatted snapshot, crate/language breakdown, comparison table, and deltas vs previous commit
   - `latest.json` — structured JSON snapshot
   - `history.jsonl` — append-only per-commit ledger (deduplicated per `(repository, commit)`)
   - `cache/<repo>-<commit>.json` — clean-commit cache keyed by script digest so unchanged `git`/`gitoxide` tips resolve in < 1 s (`--no-cache` forces a fresh scan)

## Reporting Guidance

Lead with `rgit`'s current commit, `Product Core` / `Tests & Oracles` / `Total` SLOC, delta vs previous recorded commit, per-crate breakdown (`rgit-core`, `rgit-cli`, `rgit-kernel`, `rgit-fs-win`, `formal`), language split, and the `rgit` vs `gitoxide` vs `git` comparison table. Report skipped lockfiles, symlinks, gitlinks, and `loccount` omissions honestly.
