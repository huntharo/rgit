# LOC and history benchmarks

The post-Wave-15 rgit snapshot was collected on **2026-12-09 America/New_York**
using loccount 2.29, Git 2.56.1-dev-pwrgit.2, and Python 3.15.1 on arm64 macOS 27.2.1. Each
checkout was clean for tracked files. The comparison snapshots remain pinned
to the December 8 baseline. Commit timestamps below are UTC.

| Checkout | HEAD | Tip committer time (UTC) |
| --- | --- | --- |
| rgit | `6bc90e243693524cfdc6630a139e3f88b3ec47a1` | 2026-12-10 01:24:06 |
| Gitoxide | `94a3ea52f21adffe8cf7d04dd8c409fc7f7396c7` | 2026-12-09 00:10:19 |
| C Git | `acba8bf9753134d9bde89f94369f775838a8c5fe` | 2026-11-25 19:57:42 |

## Counted SLOC

| Checkout | Product Core | Tests & Oracles | Docs | Build/CI/i18n | Extras/Vendored | Total counted |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| rgit | 68,633 | 38,891 | 2,180 | 731 | 29 | 110,464 |
| Gitoxide | 273,219 | 230,665 | 105,477 | 5,309 | 3,812 | 618,482 |
| C Git | 312,192 | 306,825 | 117,846 | 331,876 | 93,160 | 1,161,899 |

| Checkout | Tracked entries | Inputs to loccount | Counted files | No loccount row | Lockfiles | Symlinks | Gitlinks | loccount diagnostic lines |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| rgit | 323 | 320 | 294 | 26 | 1 | 2 | 0 | 0 |
| Gitoxide | 3,758 | 3,612 | 2,744 | 868 | 4 | 142 | 0 | 10 |
| C Git | 4,876 | 4,870 | 3,648 | 1,222 | 2 | 3 | 1 | 77 |

The C Git gitlink is `sha1collisiondetection`. Excluded lockfiles are
`Cargo.lock` for rgit, `Cargo.lock`, `tests/it/Cargo.lock`,
`tests/tools/Cargo.lock` and
`gix-reqwest/examples/wasm_github_fetch/package-lock.json` for Gitoxide, and
`contrib/libgit-rs/Cargo.lock` and `contrib/libgit-sys/Cargo.lock` for C Git.

The post-Wave-15 snapshot includes 103,685 Rust SLOC. Product Core is
25.1% of Gitoxide and 22.0% of C Git by the same bucket definition.
The initial milestone at `4b0cd5d` had 7,795 Product Core, 13,267 Tests &
Oracles and 21,742 total SLOC.

## Feature-Complete SLOC Projection

| Tier | Product Core SLOC | Total SLOC |
| --- | ---: | ---: |
| Tier 1 Daily-Driver | ~95K–110K | ~165K–200K |
| Tier 2 Exhaustive | ~130K–160K | ~240K–300K |

These planning ranges cover daily workflows in Tier 1 and broader
compatibility in Tier 2. Rust expresses many parsing, ownership and
error-handling contracts in fewer lines than equivalent explicit C code.
rgit's four crates also have fewer crate boundaries than Gitoxide's
roughly 80-crate architecture. Total SLOC includes the verification work
that accompanies product code, including differential tests and formal
oracles.

## Non-merge commit velocity

Each window is measured backward from the pinned tip's committer timestamp.
Product and test churn are Git numstat lines. The SLOC snapshot uses
loccount's language rules, so the two metrics measure different things.

| Checkout | Window | Commits | Commits/day | Product added | Product deleted | Product net | Product net/day | Tests net |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| rgit | 7d | 41 | 5.9 | 72,915 | 8,242 | +64,673 | +9,239.0 | +27,346 |
| rgit | 30d | 49 | 1.6 | 83,394 | 9,254 | +74,140 | +2,471.3 | +42,322 |
| rgit | 90d | 49 | 0.5 | 83,394 | 9,254 | +74,140 | +823.8 | +42,322 |
| rgit | 180d | 49 | 0.3 | 83,394 | 9,254 | +74,140 | +411.9 | +42,322 |
| rgit | 365d | 49 | 0.1 | 83,394 | 9,254 | +74,140 | +203.1 | +42,322 |
| Gitoxide | 7d | 183 | 26.1 | 31,355 | 5,449 | +25,906 | +3,700.9 | +22,701 |
| Gitoxide | 30d | 440 | 14.7 | 78,792 | 25,147 | +53,645 | +1,788.2 | +56,319 |
| Gitoxide | 90d | 1,053 | 11.7 | 191,209 | 86,746 | +104,463 | +1,160.7 | +117,227 |
| Gitoxide | 180d | 1,918 | 10.7 | 300,516 | 124,726 | +175,790 | +976.6 | +144,552 |
| Gitoxide | 365d | 2,454 | 6.7 | 325,177 | 139,074 | +186,103 | +509.9 | +320,556 |
| C Git | 7d | 3 | 0.4 | 0 | 0 | 0 | 0.0 | 0 |
| C Git | 30d | 188 | 6.3 | 2,289 | 1,128 | +1,161 | +38.7 | +2,056 |
| C Git | 90d | 713 | 7.9 | 10,315 | 5,595 | +4,720 | +52.4 | +8,378 |
| C Git | 180d | 1,456 | 8.1 | 26,137 | 14,997 | +11,140 | +61.9 | +16,289 |
| C Git | 365d | 2,924 | 8.0 | 56,536 | 28,382 | +28,154 | +77.1 | +33,254 |

Velocity follows all non-merge commits reachable from the tip whose
committer timestamp is in the window, including commits with no product
changes. Windows are exact multiples of 24 hours and exclude their lower
endpoint. Line churn excludes lockfiles, binary numstat entries and gitlink
pointer changes. Rename detection is disabled, so renames enter as a
deletion and addition at their respective paths. Daily figures divide by
the full window and round to one decimal.

## Reproduce the snapshot

Run the [reporter](../scripts/loc-report.py) with Python 3.10 or later,
complete Git history, and loccount 2.29. Supply clean checkout roots at
the pinned revisions. The default paths are `~/github/{rgit,gitoxide,git}`.
Use `--list-skipped` for omitted filenames.

```sh
python3 scripts/loc-report.py --self-test
python3 scripts/loc-report.py \
  --repo ~/github/rgit --repo ~/github/gitoxide --repo ~/github/git
```

- The reporter verifies that stage-zero index metadata reconstructs the
  HEAD tree and checks Git's tracked worktree status before and after the
  run. Use an idle checkout with its normal tracked file contents;
  checkout-time transforms such as filters can change what loccount
  measures. Untracked files are outside the input set.
- A single `loccount -k -i --no-duplicates --no-gitmodules` invocation per
  checkout receives only explicit Git-tracked regular files. Lockfiles,
  symlinks and gitlinks are excluded. The SLOC column uses the SLOC field
  from each emitted file row. Missing rows include binary, unrecognized,
  generated or deduplicated files. The diagnostic counts are loccount
  stderr lines from a successful run. Recognized rows contribute their
  reported SLOC even when loccount emitted diagnostics. Language inference
  and parser behavior can affect those counts.
- The reporter assigns one bucket per path. Vendored subtrees and C Git
  GUI, web and contrib trees take precedence. Test trees, fixtures, fuzz
  targets and formal oracles precede docs. Build, CI and translation paths
  follow. Examples and ancillary files enter Extras/Vendored. Product
  Core uses the runtime source roots for rgit and Gitoxide. C Git's
  remaining product paths include the shipped runtime scripts and builtins.
  The same path rules apply to historical numstat rows. This repository's
  path rules account for bucket differences from the preliminary Linear
  estimates.
- For the GPL-2.0 C Git checkout, the reporter uses only
  `git ls-files`, `git log --numstat`, `git rev-parse`, and `loccount` for
  metadata. The report contains no source excerpts. Follow
  [ADR-0005's clean-room policy](decisions/0005-zero-gix-verified-architecture.md#clean-room-policy).
