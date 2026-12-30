# Clean-Room Upstream Performance Matrix (`p0000`–`p9999`)

This ledger maps every C Git `t/perf/pXXXX-*.sh` benchmark family (**68** entries,
enumerated strictly from `git -C ~/github/git ls-files -- t/perf/` filenames
only — **no upstream source or benchmark script was ever read**) to:

1. An **independent clean-room repository shape** (commit count, merge topology,
   file/directory fanout, pack/ref cardinality, and standard Git auxiliary
   indexes: `commit-graph` with `GDAT`/Bloom `BIDX`+`BDAT`, `MIDX`, reachability
   bitmaps, `TREE` cache-tree, and `UNTR` untracked-cache).
2. **Black-box Git command lines** suitable for head-to-head benchmarking of
   `git 2.56.1` vs. `rgit` (`--require-same-output` where deterministic).
3. **Target asymptotic complexity** and **`n / 2n / 4n` scaling invariant**
   designed to expose `O(N)` / `O(N²)` cliffs that small synthetic fixtures hide.
4. **Current `rgit` coverage status** audited across [benchmarks.md](benchmarks.md),
   [mega-repo-testing.md](mega-repo-testing.md),
   [scripts/bench_rgit_vs_git.py](../scripts/bench_rgit_vs_git.py),
   [scripts/bench_commands.py](../scripts/bench_commands.py), and all 43
   `crates/*/*/*perf*.rs`, `*scaling*.rs`, `*mega*.rs`, and `*budget*.rs` test
   files.

> **100% Standard On-Disk Compatibility Guarantee:** Every benchmark in this
> matrix runs `git` and `rgit` head-to-head against the **exact same standard
> C Git on-disk repository layout and formats** (`.pack`/`.idx`/`.rev`/`.bitmap`/
> `.midx`, `commit-graph` with `GDAT`/`GDA2` and `BIDX`/`BDAT` Bloom chunks,
> standard v2/v4/sparse index with `TREE` and `UNTR` extensions, `files`/
> `packed-refs`, and `reftable`). `rgit` beats C Git through **better algorithms
> and lower-overhead execution over standard Git formats** — never by inventing
> incompatible disk files or augmenting standard repository structures.

> **Clean-room provenance:** Follows the exact methodology of
> [upstream-test-matrix.md](upstream-test-matrix.md). All workload designs,
> command lines, and complexity targets derive solely from public Git
> specifications, manpages, and black-box `git 2.56.1` behavior.

---

## Status Taxonomy & Coverage Summary

- **`covered-at-scale`**: Benchmarked head-to-head against C Git on mega-repos
  (`linux.git` 1.5M commits / 88k files, `winget-pkgs` 824k files, or synthetic
  50k–150k+ file / 100k-commit fixtures) **or** covered by `n / 2n / 4n`
  large-scale harnesses.
- **`small-fixture-only`**: Covered by deterministic `rgit` unit/CLI work-count
  or `n / 2n / 4n` tests at small-to-medium scale (`500`–`16,384` objects/files)
  or `bench_rgit_vs_git.py` on small repos, **without** a mega-repo (`linux.git`
  / `winget-pkgs` / 100k+ object) head-to-head wall-time & RSS gate.
- **`missing`**: Supported (or partially supported) in `rgit`, but has **no**
  dedicated perf benchmark or scaling gate yet.
- **`out-of-scope`**: Deliberately unsupported by `rgit` (per
  [compatibility.md](compatibility.md) / ADR-0007) or an internal C Git
  `t/perf/` harness/helper microbenchmark.

| Subsystem | Total | `covered-at-scale` | `small-fixture-only` | `missing` | `out-of-scope` |
| --- | ---: | ---: | ---: | ---: | ---: |
| 1. DAG / `rev-list` / `merge-base` / `commit-graph` | 6 | 1 | 4 | 1 | 0 |
| 2. Log / Blame / Grep / Path-Filters | 10 | 0 | 5 | 5 | 0 |
| 3. Merge / Diff / Rename / Apply / Rebase / Stash | 7 | 0 | 3 | 3 | 1 |
| 4. Index / Status / Add / Checkout / Worktree / Sparse / Scalar | 13 | 3 | 5 | 4 | 1 |
| 5. Pack / ODB / MIDX / Bitmap / Repack / GC / Fsck | 17 | 2 | 9 | 6 | 0 |
| 6. Refs / Reftable / Packed-Refs | 3 | 0 | 2 | 1 | 0 |
| 7. Transport / Clone / Fetch / Push / Bundle / Fast-Import | 8 | 0 | 5 | 3 | 0 |
| 8. Harness, Core Primitives & Legacy Rewrite | 4 | 0 | 0 | 1 | 3 |
| **Total** | **68** | **6** | **33** | **24** | **5** |

---

## 1. DAG / `rev-list` / `merge-base` / `commit-graph` (6 entries)

| `pXXXX` & Topic | Independent Repo Shape | Black-Box Git Command Lines (`git 2.56.1` vs `rgit`) | Target Complexity & `n / 2n / 4n` Invariant | Status & Existing `rgit` Coverage |
| --- | --- | --- | --- | --- |
| **`p0001`** `rev-list` | Deep DAG: 100k–1.5M commits, 5–10% merge commits, `commit-graph` with `GDAT` (and without); 10k–88k files, packed + bitmap. | `rev-list --count HEAD`; `rev-list --first-parent HEAD~50..HEAD`; `rev-list --objects --all`; `rev-list --count v6.15..HEAD` | `O(V_range)` (`O(k)` for bounded first-parent); `n / 2n / 4n` history depth below range bottom adds `O(1)` work. | **`covered-at-scale`** — Linux Boat audit (`W8-P3` 7.0 ms, `W8-P5` 214 ms); `bench_rgit_vs_git.py` (`rev-list`); `perf_rev_list_commit_graph.rs`; `blame_revwalk_perf.rs`; `wave7_dag_perf_log.rs`; `wave8_dag_merge_base_log_perf.rs` |
| **`p1500`** `graph-walks` | 100k–1.5M commits, criss-cross & topic-branch merges, split & single `commit-graph` (`GDA2` + `BIDX`/`BDAT`), plus stale tips above graph. | `rev-list --topo-order -n 100 HEAD`; `rev-list --date-order -n 20 HEAD`; `merge-base --is-ancestor <old> HEAD`; `commit-graph write --reachable --changed-paths` | Lazy `commit-graph` open `O(1)` (no full-file SHA/decode on read); bounded walk `O(k log k)`; `n / 2n / 4n` total graph size adds `O(1)` to `-n k` queries. | **`small-fixture-only`** (**Wave 11 `W11-P2` / `PWR-1115`**) — `perf_rev_list_commit_graph.rs` (1k commits), `w55_log_scaling.rs` (2k), `wave7_dag_perf_log.rs` (1k); 1.5M-commit `linux.git` still hits eager 130 MB graph checksum/decode floor (`153 ms` vs `20.5 ms`) |
| **`p1501`** `rev-parse-oneline` | 10k–100k refs (packed-refs + reftable), 100k commits, 10k short-OID / tag / `HEAD~N` / `rev^{tree}` expressions fed via stdin or args. | `rev-parse --verify HEAD`; `rev-parse --short HEAD`; `rev-parse --symbolic-full-name --all`; batch `rev-parse` over 10k revisions | `O(1)` per ref/OID lookup via binary search in `packed-refs`/reftable & pack `.idx` fanout; `O(R)` for `--all`; `n / 2n / 4n` repo size keeps single-rev lookup `O(log N)`. | **`missing`** — No dedicated `rev-parse` throughput or ref/OID disambiguation scaling benchmark (`header_lookup_scaling.rs` covers `cat-file`/ref metadata only) |
| **`p6010`** `merge-base` | 100k–1.5M commits, frequent subsystem merges, criss-cross diamonds, octopus merges; both with and without `commit-graph` (`GDAT`). | `merge-base <P1> <P2>`; `merge-base --all <A> <B>`; `merge-base --independent <R1..R32>`; `merge-base --is-ancestor <A> <B>` | `O(dist(P1, P2) log d)` with `GDAT` generation pruning and lazy `commit-graph` mmap; `n / 2n / 4n` history depth below LCA adds `O(1)` work. | **`small-fixture-only`** (**Wave 11 `W11-P1` / `PWR-1114`**) — `hotpath_graph_blame_fsck_perf.rs`, `virtual_merge_base_scaling.rs`, `wave8_dag_merge_base_log_perf.rs` (1k); on 1.5M-commit `linux.git`, `merge-base` is `321.5 ms` vs `20.9 ms` (`15.4×` slower) due to eager graph load |
| **`p6011`** `rev-list-maximal` | 100k–1.5M commits with 1k–10k branch/tag tips (dense merge graph), querying maximal/independent tips and symmetric ranges (`A...B`). | `rev-list --maximal <R1..R1000>`; `rev-list --left-right --count <A>...<B>`; `merge-base --independent <tips>` | `O(visited_frontier log F)` using `GDAT` generation pruning; `n / 2n / 4n` unreachable history below common frontier adds `O(1)` work. | **`small-fixture-only`** — `hotpath_graph_blame_fsck_perf.rs` (`merge_base_independent_uses_commit_graph_and_prunes_generations`) & `wave4_read_perf.rs` (small fixtures only; no 1k-tip mega-graph run) |
| **`p6100`** `describe` | 100k–1.5M commits, 500–5,000 annotated & lightweight tags (`v2.6.12`..`v6.19`), deep merge history, `commit-graph` present. | `describe HEAD`; `describe --tags HEAD~500`; `describe --contains <old-commit>`; `describe --always --match 'v6.*' HEAD` | `O(distance_to_nearest_tag)` via generation/date-bounded frontier; `n / 2n / 4n` history older than nearest tag adds `O(1)` work. | **`small-fixture-only`** — `wave7_dag_perf_log.rs` (`review_describe_stops_near_tip_above_stale_graph`, `tag_distance_and_split_merge_use_independent_parent_model`) at <=1k commits; no 1.5M-commit `linux.git` `describe` gate |

---

## 2. Log / Blame / Grep / Path-Filters (10 entries)

| `pXXXX` & Topic | Independent Repo Shape | Black-Box Git Command Lines (`git 2.56.1` vs `rgit`) | Target Complexity & `n / 2n / 4n` Invariant | Status & Existing `rgit` Coverage |
| --- | --- | --- | --- | --- |
| **`p4205`** `log-pretty-formats` | 100k–1.5M commits, `.mailmap` with 1k+ entries, decorations (1k+ refs), GPG signatures; packed. | `log -n 10000 --format='%H %aN <%aE> %ad %s'`; `log -n 10000 --oneline --decorate`; `log -n 5000 --format='%H %(trailers)'` | `O(k)` in printed commits (no eager full-ref or full-history scan); `n / 2n / 4n` total commits keeps `-n k` `O(1)`. | **`small-fixture-only`** — `bench_rgit_vs_git.py` (`log -n 100`), `wave5_perf_cliffs.rs` (`bare_mailmap_uses_one_tree_and_blob`), `w55_log_scaling.rs`; no 10k-commit format throughput mega-benchmark |
| **`p4209`** `pickaxe` | 10k–100k commits, 10k–88k files, rare & common tokens across history; packed with `commit-graph`. | `log -S <rare-token> -n 20`; `log -G '<regex>' -n 20`; `log -S <token> -- <subdir>` | `O(commits_changing_matching_blobs)` using tree-OID short-circuit + Bloom filter when path-scoped; `n / 2n / 4n` unchanged sibling files add `O(1)` blob reads. | **`small-fixture-only`** — `w55_log_scale_mbt.rs` & `wave7_dag_perf_log.rs` (`review_separate_parent_pickaxe_before_pagination`) on small fixtures; no large-repo `-S`/`-G` benchmark |
| **`p4211`** `line-log` | 10k–100k commits, frequently edited 5k-line source file (e.g. `init/main.c` or `kernel/sched/core.c`), `commit-graph` with changed-path Bloom filters (`BIDX`/`BDAT`). | `log -L 1,50:<file> -n 20`; `log -L :func_name:<file> --no-patch` | `O(commits_touching_file * diff_hunk_size)` with Bloom filter skipping non-touching commits; `n / 2n / 4n` unrelated commits add `O(1)` tree opens. | **`missing`** — `log -L` is implemented (`docs/compatibility.md:4385`) but has zero perf or scaling tests |
| **`p4220`** `log-grep-engines` | 100k–1.5M commits with multi-paragraph commit messages (trailers, Signed-off-by), packed. | `log --grep='Signed-off-by:.*@kernel\.org' -n 100`; `log -E --grep='(fix|revert).*' -n 100`; `log -P --grep='...' -n 100`; `log -i --grep='...'` | `O(scanned_commits * msg_bytes)` with zero tree/blob reads; `n / 2n / 4n` file count adds `O(1)` work. | **`missing`** — No benchmark for `log --grep` regex engine throughput (BRE/ERE/PCRE2/case-folding) at 100k+ commit scale |
| **`p4221`** `log-grep-engines-fixed` | Same 100k–1.5M commit corpus as `p4220`, searching fixed literal substrings (`-F`) with and without `-i`. | `log -F --grep='Reviewed-by:' -n 100`; `log -F -i --grep='regression' -n 100` | `O(scanned_commits * msg_bytes)` using SIMD/memmem literal search (faster than regex engine); `n / 2n / 4n` tree size adds `O(1)`. | **`missing`** — No fixed-string `log -F --grep` throughput benchmark |
| **`p7810`** `grep` | Large worktree (50k–88k tracked files, deep directory tree) + packed bare tree; both worktree and `--cached`/tree-rev modes. | `grep 'pattern'`; `grep --cached 'pattern'`; `grep 'pattern' HEAD`; `grep -n -w 'pattern' -- drivers/` | `O(total_bytes_in_selected_paths / cores)` with parallel workers, single-read buffer reuse, literal prefilter, and directory-FD caching; `n / 2n / 4n` non-matching sibling dirs skipped under pathspec. | **`small-fixture-only`** — `grep_syscall_perf.rs` (500–4k files) and `orca_perf_regression.rs` (`grep_sibling_io`, 8k files); no 88k-file `linux.git` or `winget-pkgs` head-to-head `grep` benchmark |
| **`p7820`** `grep-engines` | 50k–88k text files (e.g. `linux.git`), regex patterns across BRE (`-G`), ERE (`-E`), and Perl (`-P`), with and without `-i`. | `grep -G 'foo.*bar'`; `grep -E '(foo|bar)_baz'`; `grep -P '(?<=foo)bar'`; `grep -i -E 'err(or|no)'` | `O(scanned_bytes / cores)` with literal prefix acceleration; `n / 2n / 4n` file count scales linearly with zero quadratic backtracking. | **`small-fixture-only`** — `grep_syscall_perf.rs` tests literal prefilter vs regex counters at <=4k files; no head-to-head engine comparison at scale |
| **`p7821`** `grep-engines-fixed` | Same 50k–88k text file worktree, fixed-string (`-F`) single and multi-pattern (`-e`) searches, case-sensitive and `-i`. | `grep -F 'EXPORT_SYMBOL_GPL'`; `grep -F -i 'copyright'`; `grep -F -e 'foo' -e 'bar' -e 'baz'` | `O(scanned_bytes / cores)` via multi-pattern Aho-Corasick / SIMD memmem; strictly faster than `-G`/`-E` on literals. | **`small-fixture-only`** — `grep_syscall_perf.rs` (`grep_literal_prefilter_skips_non_matching_files_with_exact_parity`) at small scale only |
| **`p7822`** `grep-perl-character` | 50k+ UTF-8 & ASCII text files with Unicode/character-class patterns (`\w`, `\d`, `\s`, `\p{L}`) under `-P` / `grep.patternType=perl`. | `grep -P '\b\w+_init\b'`; `grep -P -i '[\p{L}]+'` | `O(scanned_bytes / cores)`; ASCII fast-path for `\w`/`\d`/`\s` without per-byte UTF-8 overhead when input is ASCII. | **`missing`** — `grep -P` is supported (`docs/compatibility.md:960`) but has zero perf benchmarks |
| **`p8020`** `last-modified` | 100k–1.5M commits, 50k–88k files across wide top-level & nested subdirs; `commit-graph` with changed-path Bloom filters (`BIDX`/`BDAT`). | `last-modified HEAD`; `last-modified -r HEAD -- drivers/net/`; `last-modified --max-depth=2 HEAD` | `O(active_paths * avg_age)` via subtree-OID pruning + Bloom filter skip + early stop when all active paths resolve; `n / 2n / 4n` unrelated subtrees add `O(1)` tree reads. | **`missing`** — `rgit last-modified` is implemented (`docs/compatibility.md:5296`), and `log -n 50 -- <path>` (**Wave 11 `W11-P3` / `PWR-1116`**, `434.8 ms` vs `97.0 ms`) shares the exact same Bloom + subtree-OID hot path, yet `last-modified` itself has no perf/scaling benchmark |

*(Note on `blame`: While C Git `t/perf/` has no separate `p800x-blame.sh`, `rgit` already tracks `blame` in `bench_rgit_vs_git.py`, `blame_revwalk_perf.rs`, `hotpath_graph_blame_fsck_perf.rs`, and `w50_read_hotspot_scaling.rs`, and `p4211` / `p8020` exercise the closely related line-history and path-attribution hot paths.)*

---

## 3. Merge / Diff / Rename / Apply / Rebase / Stash (7 entries)

| `pXXXX` & Topic | Independent Repo Shape | Black-Box Git Command Lines (`git 2.56.1` vs `rgit`) | Target Complexity & `n / 2n / 4n` Invariant | Status & Existing `rgit` Coverage |
| --- | --- | --- | --- | --- |
| **`p0009`** `diff-pathspec` | 50k–88k tracked files across 1k+ dirs, 100–2,000 pathspec patterns (literal, glob, `:!` negative, `--pathspec-from-file`). | `diff --name-only -- <200 pathspecs>`; `diff-tree -r <A> <B> -- 'drivers/*/Kconfig' ':!drivers/gpu/**'` | `O(matched_subtrees * log(pathspecs))` with prefix trie / directory pruning; `n / 2n / 4n` unmatched sibling subtrees add `O(1)` tree/dir opens. | **`small-fixture-only`** — `status_diff_syscall_perf.rs` (`tree_diff_reads_only_changed_and_selected_ancestors`), `diff_attr_tree_scaling.rs` (500 dirs); no many-pathspec mega-repo benchmark |
| **`p3400`** `rebase` | 50k–88k file tree, upstream moves 500 commits ahead, topic branch has 20–100 linear commits touching 1–5 files each; packed + `commit-graph`. | `rebase <upstream>`; `rebase --onto <newbase> <oldbase> <branch>` | `O(topic_commits * (changed_files + log(index)))` via in-memory ORT/3-way merge without per-commit full-worktree checkout; `n / 2n / 4n` unchanged tracked files add `O(1)` work per rebased commit. | **`missing`** — `patch_merge_scaling.rs` tests `apply`/`merge` up to 5k files, and `W11-P4` (`PWR-1117`) targets 88k-file `apply --index`/`write-tree`, but multi-commit `rebase` has no perf benchmark at 50k+ files |
| **`p3404`** `rebase-interactive` | Same 50k–88k file tree, 50–200 todo items (`pick`, `reword`, `squash`, `fixup`, `drop`, `update-ref`) driven non-interactively via `GIT_SEQUENCE_EDITOR`. | `GIT_SEQUENCE_EDITOR=... rebase -i --update-refs <upstream>` | `O(todo_items * changed_files)` with single-pass todo validation & incremental index/cache-tree reuse; `n / 2n / 4n` unchanged files do not multiply per-pick cost. | **`missing`** — Only correctness/crash tests exist (`t_matrix_batch1.rs`, `wave20b_audit.rs`); zero perf/scaling coverage |
| **`p3904`** `stash-patch` | Worktree with 10k+ tracked files and 50 modified files / 500 hunks; interactive `stash push -p` hunk staging. | `stash push -p` (interactive TTY hunk filter; non-interactive equivalent: `stash push -- <pathspec>`) | Interactive `-p` is unsupported; non-interactive `stash push -- <pathspec>` should be `O(selected_paths)`. | **`out-of-scope`** — Interactive TTY hunk selection (`stash -p` / `add -p`) is out of scope; non-interactive `stash push -- <pathspec>` is supported but unbenchmarked at scale |
| **`p4000`** `diff-algorithms` | Pair of large source/JSON/generated files (10k–100k lines, repetitive boilerplate + moved/reordered blocks) across 50 commits. | `diff --diff-algorithm=myers <A> <B>`; `diff --diff-algorithm=patience <A> <B>`; `diff --diff-algorithm=histogram <A> <B>`; `diff --minimal <A> <B>` | `O((N + M) + D * min(N, M))` (Myers) / `O((N + M) log N)` (Patience/Histogram); `n / 2n / 4n` repetitive lines avoid `O(N²)` blowup. | **`small-fixture-only`** — `w50_read_hotspot_scaling.rs` (`repeated_diff_alignment_work_stays_bounded`, `histogram_diff_merges_search_the_final_gap_once`) and `pack_planner_scaling.rs` (4k–16k lines); no head-to-head CLI benchmark vs C Git |
| **`p4001`** `diff-no-index` | Two unversioned directory trees (10k–50k files) or two 50 MiB text/binary files outside any `.git` repo. | `diff --no-index <dirA> <dirB>`; `diff --no-index --stat <fileA> <fileB>` | `O(files_visited + changed_bytes)`; identical-size/content scan linear, `n / 2n / 4n` files scales linearly. | **`missing`** — `diff --no-index` is supported (`crates/rgit-cli/src/diff_cli.rs`), zero perf/scaling coverage |
| **`p4002`** `diff-color-moved` | Large refactor diff (5k–20k moved lines across 50+ files, repetitive lines) with `--color=always --color-moved=<mode>`. | `diff --color=always --color-moved=zebra <A> <B>`; `diff --color=always --color-moved=dimmed-zebra --color-moved-ws=ignore-all-space <A> <B>` | `O(diff_lines)` expected via hash-indexed line-block matching (no `O(L²)` scan over all removed/added lines); `n / 2n / 4n` diff lines scales linearly. | **`missing`** — `diff --color-moved` is fully implemented (`docs/compatibility.md:4021`), but has zero perf/scaling tests to guard against `O(L²)` block-matching cliffs |

*(Note on `merge-tree` / `apply --index`: C Git `t/perf/` has no `p64xx-merge-tree.sh` or `p41xx-apply.sh`, but `rgit` explicitly benchmarks both at 88k-file `linux.git` scale in the Linux Replay Audit and tracks them in **Wave 11 `W11-P1` / `W11-P4`** plus `patch_merge_scaling.rs`.)*

---

## 4. Index / Status / Add / Checkout / Worktree / Sparse / Scalar (13 entries)

| `pXXXX` & Topic | Independent Repo Shape | Black-Box Git Command Lines (`git 2.56.1` vs `rgit`) | Target Complexity & `n / 2n / 4n` Invariant | Status & Existing `rgit` Coverage |
| --- | --- | --- | --- | --- |
| **`p0002`** `read-cache` | 50k–824k tracked files (`winget-pkgs` 124–135 MB v2 index, v4 prefix-compressed index, split index, sparse index). | `ls-files --stage >/dev/null`; `status --porcelain=v1 -uno` (with `GIT_OPTIONAL_LOCKS=0` and `index.skipHash=true/false`) | `O(index_bytes)` zero-copy slab decode + parallel checksum (or skipHash); `n / 2n / 4n` index entries scales strictly linearly with bounded RSS (`< 2×` index bytes). | **`covered-at-scale`** — [benchmarks.md](benchmarks.md) (`winget-pkgs` 824k files: `ls-files --stage` 0.46 s / 269 MiB vs C Git 0.30 s / 353 MiB, PWR-497 slab index reader); `perf_bitmap_clone_diff.rs` (8k) |
| **`p0004`** `lazy-init-name-hash` | 100k–824k tracked files on case-insensitive filesystem (`core.ignorecase=true`, deep dirs with 50k+ directories). | `status --porcelain=v1`; `add <single-new-file>`; `check-ignore <1000 paths>` | `O(index_entries / cores)` parallel or lazy name-hash construction; `n / 2n / 4n` directory count avoids `O(D²)` collision chains. | **`small-fixture-only`** — `status_diff_parallel_bloom_perf.rs` & `add_syscall_bloom_perf.rs` (tracked Bloom filter); no dedicated case-fold name-hash mega-repo benchmark |
| **`p0005`** `status` | 50k–824k tracked files (`winget-pkgs` + synthetic 150k), 1 modified + 1 staged + 2 untracked; stock, `core.untrackedCache`, and `core.fsmonitor`. | `status --porcelain=v1`; `status --porcelain=v1 -uno`; `status --porcelain=v2 --branch` | Stock: `O(N / cores)` parallel stat; with `fsmonitor`+`UNTR`: `O(index_read + changed_paths)` (independent of total worktree files). | **`covered-at-scale`** — [mega-repo-testing.md](mega-repo-testing.md), [benchmarks.md](benchmarks.md) (`winget-pkgs` 824k files & synthetic 150k files), `scripts/bench_rgit_vs_git.py`, `status_diff_syscall_perf.rs`, `status_diff_parallel_bloom_perf.rs` |
| **`p0006`** `read-tree-checkout` | 50k–88k tracked files, switching between two branches differing in 10 vs. 5,000 files; packed with `TREE` cache-tree. | `checkout <branchB>`; `read-tree -m -u <treeA> <treeB>`; `switch <branchB>` | `O(changed_files + index_write)` via unchanged-subtree pruning (`TREE` OID short-circuit); `n / 2n / 4n` unchanged files do not trigger blob reads or leaf writes. | **`small-fixture-only`** — `perf_mega_clone_checkout.rs` (2k batch), `patch_merge_scaling.rs` (`switch_caches_reused_directories_and_their_descendants`, 5k), `write_workflow_perf.rs` (8k–16k); no 88k-file `linux.git` branch-switch head-to-head benchmark |
| **`p0007`** `write-cache` | 50k–824k tracked files, narrow edit to 1–10 files (staging `add` / `update-index` / `apply --index`), v2 and v4 indexes. | `add <1 modified file>`; `apply --index <small.patch>`; `update-index --refresh` | `O(index_bytes)` raw-record splice/reuse + single streaming checksum (no full-entry re-parse/re-encode of unchanged rows); `n / 2n / 4n` unchanged rows have minimal per-row CPU. | **`small-fixture-only`** (**Wave 11 `W11-P4` / `PWR-1117`**) — `write_workflow_perf.rs` (`narrow_add_bounds_rss_on_long_index_paths`, 16k), `add_write_perf.rs`, `add_syscall_bloom_perf.rs`; on 88k-file `linux.git`, `apply --index` is `112.8 ms` vs `77.7 ms` |
| **`p0090`** `cache-tree` | 50k–88k tracked files across 5k+ directories; 1–10 staged file edits invalidating only 1–3 ancestor dirs, followed by `write-tree` / `commit`. | `write-tree`; `commit -m "small edit"` (after `add` or `apply --index`) | `O(invalidated_ancestors * local_dir_entries)` reusing valid `TREE` extension subtrees; `n / 2n / 4n` untouched directories add `O(1)` tree hashes. | **`small-fixture-only`** (**Wave 11 `W11-P4` / `PWR-1117`**) — `write_workflow_perf.rs` (`add_retains_untouched_cache_tree_across_two_edits`, `narrow_stage_and_commit_scale_with_changed_paths`); on 88k-file `linux.git`, `write-tree` after `apply --index` is `182.6 ms` vs `72.3 ms` |
| **`p2000`** `sparse-operations` | 100k–824k tracked files in deep cone hierarchy; cone-mode `sparse-checkout` selecting 1–5% of dirs, with `index.sparse=true` (sparse directory entries). | `sparse-checkout set <cone>`; `status`; `diff`; `add <file>`; `commit -m x`; `checkout <branch>` inside sparse cone | `O(in_cone_files + top_level_sparse_dirs)` — must NEVER expand out-of-cone sparse directory entries; `n / 2n / 4n` out-of-cone files add `O(1)` work. | **`missing`** — Cone `sparse-checkout` & sparse directory entries are implemented (`docs/compatibility.md:3314`), but have **zero** perf or `n / 2n / 4n` out-of-cone scaling tests |
| **`p3010`** `ls-files` | 100k–824k tracked files + 50k untracked/ignored files + nested `.gitignore` files across 10k dirs. | `ls-files`; `ls-files -s`; `ls-files -o --exclude-standard`; `ls-files -m -d`; `ls-files -- '*.rs'` | Cached: `O(index_entries)` buffered 64 KiB output; `-o --exclude-standard`: `O(dirs + files)` with cached ignore stack & `UNTR`. | **`small-fixture-only`** — `ls-files --stage` measured once on `winget-pkgs` in [benchmarks.md](benchmarks.md) (`0.46 s` vs `0.30 s`), but `-o --exclude-standard`, `-m`, `-d`, and glob pathspecs have no scale benchmark |
| **`p7102`** `reset` | 50k–88k tracked files; `reset --soft`, `reset --mixed`, `reset --hard` across 10–1,000 changed files. | `reset --mixed HEAD~10`; `reset --hard HEAD~10`; `reset -- <1 file>` | `--soft`: `O(1)`; `--mixed`: `O(index_write + changed_trees)`; `--hard`: `O(changed_files + index_write)` with `TREE` reuse. | **`missing`** — Correctness & failpoint tests exist (`t_matrix_batch2.rs`), zero perf/scaling benchmarks |
| **`p7300`** `clean` | 50k–100k tracked files + 10k–50k untracked/ignored files in nested dirs + `.gitignore` rules. | `clean -nd`; `clean -fd`; `clean -fdx` | `O(untracked_dirs + tracked_index_read)` skipping tracked-only subtrees via `UNTR` or sorted index range check; `n / 2n / 4n` tracked files do not cause per-file `lstat` during `clean -fd`. | **`small-fixture-only`** — `perf_worktree_fd_cache_and_clean.rs` tests parity at small scale; no 50k-file `clean` scaling benchmark |
| **`p7519`** `fsmonitor` | 150k–824k tracked files (`winget-pkgs`), `core.fsmonitor=true` + `core.untrackedCache=true`, 0–10 dirty paths reported by monitor. | `status --porcelain=v1`; `status --porcelain=v1 -uno`; `diff --name-only` (with active fsmonitor IPC) | `O(index_read + dirty_paths_from_monitor)` — zero full-worktree `lstat`/`readdir` walk; `n / 2n / 4n` clean files add only linear slab-index cost. | **`covered-at-scale`** — [benchmarks.md](benchmarks.md) (`winget-pkgs` 824k files: `0.286 s` vs `0.176 s`, −61% RSS; synthetic 150k files: `0.039 s` vs `0.030 s`); `scripts/bench_rgit_vs_git.py` |
| **`p7527`** `builtin-fsmonitor` | Daemon startup, FSEvents/inotify watcher queue throughput under 10k file-touch storms. | `fsmonitor--daemon start/status/stop` under concurrent worktree churn | N/A — `rgit` does not spawn or host background OS daemons (ADR-0007); it consumes C Git's existing `fsmonitor--daemon` IPC socket read-only. | **`out-of-scope`** — Explicitly out of scope per ADR-0007 ([mega-repo-testing.md](mega-repo-testing.md)) |
| **`p9210`** `scalar` | Monorepo enlistment (100k+ files, deep cone, 50+ registered repos in global `scalar.repo`). | `scalar clone <url> <dir>`; `scalar reconfigure -a`; `scalar diagnose`; `scalar run all` | `clone`: partial + cone sparse `O(cone_files)`; `reconfigure -a` / `list`: `O(registered_repos)` linear. | **`small-fixture-only`** — `w54_scalar_url_parse.rs` (`scalar_list_and_reconfigure_all_scale_linearly`) at small scale; no mega-monorepo `scalar clone` / `diagnose` benchmark |

---

## 5. Pack / ODB / MIDX / Bitmap / Repack / GC / Fsck (17 entries)

| `pXXXX` & Topic | Independent Repo Shape | Black-Box Git Command Lines (`git 2.56.1` vs `rgit`) | Target Complexity & `n / 2n / 4n` Invariant | Status & Existing `rgit` Coverage |
| --- | --- | --- | --- | --- |
| **`p0003`** `delta-base-cache` | Single pack (500 MiB–5 GiB) with deep delta chains (depth 20–50) across 10k–100k objects (trees + blobs). | `rev-list --objects --all \| cat-file --batch-check`; `log -p -n 200` over deep delta chains | `O(objects_reconstructed)` with bounded LRU delta-base cache (avoiding `O(depth²)` repeated base inflation); `n / 2n / 4n` chain depth keeps base inflations `<= 1` per cached base. | **`small-fixture-only`** — `odb_pack_window_perf.rs` (`delta_base_lru_cache_bounds_deep_chain_reconstructions_and_memory_cap`, 1k–4k); no multi-GiB pack head-to-head benchmark |
| **`p0008`** `odb-fsync` | Bulk object write workload (1k–20k loose objects + pack write) under `core.fsync=none`, `committed,-loose-object` (default), `all`, and `core.fsyncMethod=fsync\|batch`. | `add -A` (10k new files); `hash-object -w --stdin-paths` (10k files); `unpack-objects` / `repack -ad` | Default `committed,-loose-object`: `O(1)` fsyncs for loose objects; `batch`: `O(1)` final barrier instead of `O(N)` per-file fsyncs. | **`small-fixture-only`** — `write_lock_budget.rs` (`locks_and_flushes_do_not_scale_with_changed_files`, `default_core_fsync_issues_zero_flushes_on_daily_writes`), `add_write_perf.rs`; no 10k-file wall-time fsync comparison vs C Git |
| **`p1006`** `cat-file` | 100k–10M packed objects (e.g. `linux.git`), querying 50k–500k OIDs via `--batch`, `--batch-check`, `--batch-all-objects`, `--unordered`. | `cat-file --batch-check --batch-all-objects --unordered`; `cat-file --batch --buffer < 50k_oids.txt`; `cat-file --batch-check='%(objectname) %(objecttype) %(objectsize:disk)' < oids.txt` | Header/size queries `O(1)` per OID with **zero** payload inflation; `--batch-all-objects --unordered` streams in pack-offset order; `n / 2n / 4n` blob size adds `O(1)` to `--batch-check`. | **`small-fixture-only`** — `header_lookup_scaling.rs` (`cat_file_metadata_skips_payload_reads`, 4k) & `wave5_perf_cliffs.rs`; no 100k–10M object `--batch` / `--batch-all-objects` throughput benchmark |
| **`p1450`** `fsck` | 100k–10M objects (single pack + MIDX + commit-graph + 10k refs + `.gitmodules`), clean and with injected corruption. | `fsck --full`; `fsck --strict`; `fsck --connectivity-only`; `verify-pack -s <pack.idx>` | Single-pass pack verification + bounded delta-base cache `O(pack_bytes + edges)` with bounded RSS; `n / 2n / 4n` pack size scales linearly. | **`covered-at-scale`** (partial: `verify-pack -s` 0.10 s vs Git 0.70 s on 100k-commit fixture in Wave 10 `W10-E`) — `hotpath_graph_blame_fsck_perf.rs`; full `linux.git` `fsck --strict` wall-time/RSS gate still needed |
| **`p1451`** `fsck-skip-list` | 100k–1M objects with a `fsck.skipList` file containing 1k–50k OIDs to ignore during `fsck`. | `git -c fsck.skipList=skip.txt fsck --full` | `O(log S)` sorted-array or `O(1)` hash-set lookup per checked object (never `O(N * S)` linear scan). | **`missing`** — `fsck.skipList` config/benchmark not yet present in `rgit` |
| **`p5302`** `pack-index` | Large packfile (500 MiB–5 GiB, 500k–10M objects, deep OFS/REF deltas) indexed from raw `.pack` stream. | `index-pack --stdin < repo.pack`; `index-pack --threads=8 <repo.pack>` | `O(pack_bytes / cores)` streaming + parallel delta resolution with bounded RSS; `n / 2n / 4n` pack size scales linearly. | **`small-fixture-only`** — `mega_repo_scale.rs` & `pack_transfer_perf.rs` (<=16k objects); no multi-GiB `index-pack` wall-time/RSS benchmark vs C Git |
| **`p5303`** `many-packs` | Repository with 10, 50, 200, and 1,000 separate packfiles (both with and without `multi-pack-index` / MIDX). | `rev-list --objects --all`; `cat-file --batch-check < 10k_oids.txt`; `multi-pack-index write` | Without MIDX: multipack Bloom filter avoids `O(P)` negative `.idx` opens; with MIDX: `O(log N)` single binary search independent of pack count `P`. | **`small-fixture-only`** — `odb_pack_window_perf.rs` (`multipack_bloom_filter_skips_negative_idx_searches_with_zero_false_negatives`) & `mega_repo_scale.rs` (`midx_hit_only_loads_the_selected_index`); no 200–1,000 pack stress benchmark |
| **`p5304`** `prune` | 50k–200k loose objects (half reachable, half unreachable/expired) across all 256 `objects/xx/` fanout shards. | `prune --expire=now`; `prune-packed`; `gc --prune=now` | `O(reachable_objects + loose_objects)` with single reachability mark + 256-shard linear sweep; `n / 2n / 4n` loose objects scales linearly. | **`missing`** — `rgit prune-packed` and `gc --prune` exist, but no loose-object `prune` scaling benchmark at 50k+ loose objects |
| **`p5310`** `pack-bitmaps` | 100k–1.5M commits, 1M–10M objects in single pack; generating `.bitmap` (`repack -adb`) and answering reachability queries. | `repack -adbq`; `rev-list --use-bitmap-index --count --objects --all`; `rev-list --use-bitmap-index --disk-usage --all` | Bitmap queries `O(bitmap_words)` (`O(N / 64)`) with zero commit/tree inflation; `n / 2n / 4n` commit count scales as `O(N / 64)`. | **`small-fixture-only`** — `bench_rgit_vs_git.py` (`pack-bitmap` vs `pack-walk` on small `rgit` repo: `601 ms` vs `8.1 ms` in Round 4), `perf_bitmap_clone_diff.rs`; no 1M+ object bitmap benchmark |
| **`p5311`** `pack-bitmaps-fetch` | Bare server with 100k–1.5M commits + `.bitmap`; client fetches recent 10, 100, and 10k commits (`want` minus `have`). | `fetch origin <tip>` (or `upload-pack` with bitmap subtraction over local/HTTP transport) | `O(bitmap_words + delta_commits)` using EWAH bitmap XOR/AND-NOT subtraction without walking shared history. | **`small-fixture-only`** — `pack_transfer_perf.rs` & `perf_pack_reuse_and_apfs_diff.rs` (<=4k objects); no mega-repo bitmap fetch benchmark |
| **`p5312`** `pack-bitmaps-revs` | 100k–1.5M commits + `.bitmap`; `rev-list --use-bitmap-index` with positive + negative tips (`A..B`, `--all --not <tag>`). | `rev-list --use-bitmap-index --count --objects v6.15..HEAD`; `rev-list --use-bitmap-index --objects --all --not v6.0` | `O(bitmap_words + boundary_trees)` avoiding full tree walk for covered ranges; `n / 2n / 4n` excluded history adds `O(1)` tree reads. | **`small-fixture-only`** — `wave5_perf_cliffs.rs` (`bitmap_listing_does_not_replace_disk_usage`) & `perf_bitmap_clone_diff.rs`; no 1.5M-commit `linux.git` bitmap-rev benchmark |
| **`p5313`** `pack-objects` | 100k–1.5M commits, 1M–10M objects; full pack, incremental pack (`A..B`), with/without `--reuse-delta` and `--use-bitmap-index`. | `pack-objects --stdout --revs --all --use-bitmap-index >/dev/null`; `pack-objects --stdout --revs < range.txt >/dev/null`; `repack -ad` | Verbatim pack reuse `O(reused_bytes)` (zero re-inflation/re-compression); delta search `O(N * window)` with hierarchical planner bounded RSS. | **`covered-at-scale`** (Wave 10 `W10-E` 100k-commit / 117k-object fixture: `0.32 s` vs Git `0.30 s`) — `bench_rgit_vs_git.py`, `pack_planner_scaling.rs`, `pack_transfer_perf.rs`; still needs 10M-object `linux.git` full-pack gate |
| **`p5314`** `name-hash` | 100k–1M blobs/trees across deep nested paths (testing pack name-hash v1 vs v2 path-hashing for delta window grouping). | `repack -adf --window=10 --depth=50` (measuring resulting pack size AND wall time) | `O(objects * path_len)` hash computation + `O(objects log objects)` sort; hierarchical MST planner (`ADR-0012`) must stay linear-log with equal or smaller pack size. | **`small-fixture-only`** — `pack_planner_scaling.rs` (`scaling_stage4_radix_csr_index_diverse_and_all_colliding_keys`, 16k objects); no mega-repo pack-size + wall-time comparison vs C Git |
| **`p5315`** `pack-objects-filter` | 100k–1.5M commits, 1M–10M objects (mixed small text + 10 MiB blobs) with `--filter=blob:none`, `--filter=blob:limit=1m`, `--filter=tree:0`. | `pack-objects --stdout --revs --filter=blob:none --all >/dev/null`; `pack-objects --stdout --revs --filter=blob:limit=64k --all >/dev/null` | `O(selected_objects)` skipping filtered blobs without inflating payloads (`objectsize` header-only check); `n / 2n / 4n` filtered blob bytes add `O(1)` CPU. | **`small-fixture-only`** — `wave5_perf_cliffs.rs` (`review_size_filter_verifies_loose_and_small_pack_payloads`, 1k); no mega-repo filtered `pack-objects` benchmark |
| **`p5326`** `multi-pack-bitmaps` | 10–100 packs (1M+ total objects) with `multi-pack-index write --bitmap` and `--preferred-pack`. | `multi-pack-index write --bitmap`; `rev-list --use-bitmap-index --count --objects --all` | MIDX bitmap build `O(objects + bitmap_commits * words)`; queries `O(bitmap_words)` across all packs without per-pack fallback. | **`missing`** — Correctness tested in `gdat_midx_bitmap_fsck.rs`, zero perf/scaling benchmarks for multi-pack bitmap build or query |
| **`p5332`** `multi-pack-reuse` | 5–50 overlapping packs covered by a MIDX + MIDX bitmap (`pack.allowPackReuse=multi`), serving full/partial clones. | `pack-objects --stdout --revs --all --use-bitmap-index >/dev/null` across multi-pack MIDX | `O(reused_pack_bytes)` verbatim multi-pack slice copy across pack boundaries without re-encoding deltas. | **`missing`** — Single-pack verbatim reuse is covered (`W10-E`, `perf_pack_reuse_and_apfs_diff.rs`), but multi-pack MIDX reuse has no perf benchmark |
| **`p5333`** `pseudo-merge-bitmaps` | 100k–1.5M commits with 10k–100k branch/tag tips (monorepo/forge server shape), `bitmapPseudoMerge.*` config. | `multi-pack-index write --bitmap` (with pseudo-merges); `rev-list --use-bitmap-index --count --objects <random-tip>` | `O(bitmap_words)` even for un-bitmapped tips via pseudo-merge group coverage (avoiding `O(V)` fallback walks on 10k+ refs). | **`missing`** — Readers validate pseudo-merge framing, but writers omit pseudo-merge bitmaps (`docs/compatibility.md:2945`); zero perf coverage |

---

## 6. Refs / Reftable / Packed-Refs (3 entries)

| `pXXXX` & Topic | Independent Repo Shape | Black-Box Git Command Lines (`git 2.56.1` vs `rgit`) | Target Complexity & `n / 2n / 4n` Invariant | Status & Existing `rgit` Coverage |
| --- | --- | --- | --- | --- |
| **`p1400`** `update-ref` | 10k–100k existing refs (both `files` + `packed-refs` and `reftable`), batching 1k–10k creates, updates, and deletes via `--stdin`. | `update-ref --stdin < 10k_updates.txt`; `pack-refs --all`; `refs migrate --ref-format=reftable` | `files`: `O(batch + packed_refs_size)` single atomic rewrite; `reftable`: `O(batch log batch)` new table append + geometric compaction (never `O(N * batch)`). | **`small-fixture-only`** — `wave6_scaling.rs` (`packed_files_migration_emits_subquadratic_reftable_bytes`, 1k refs), `audit_scaling.rs` (1k); no 50k–100k ref batch `update-ref --stdin` head-to-head benchmark |
| **`p1401`** `ref-store-tombstones` | 50k–100k refs created then 90% deleted across multiple `reftable` layers (tombstone-heavy stack) vs `files` backend. | `for-each-ref refs/heads/active/`; `rev-parse --verify refs/heads/active/tip`; `refs optimize --auto` | Point lookup `O(layers * log(block))`; prefix scan `O(live_in_prefix + tombstones_in_prefix)` with geometric compaction retiring tombstones; `n / 2n / 4n` tombstones outside prefix add `O(1)` work. | **`missing`** — No tombstone-heavy reftable stack perf or compaction benchmark |
| **`p6300`** `for-each-ref` | 50k–200k refs (branches, tags, PR refs) in `packed-refs` & `reftable`, querying full list, literal prefix (`refs/tags/v6.*`), `--count=20`, `--sort=-committerdate`, `--contains`, `--merged`. | `for-each-ref`; `for-each-ref refs/tags/`; `for-each-ref --count=20 --sort=-committerdate`; `for-each-ref --format='%(refname) %(objectname) %(ahead-behind:HEAD)'` | Prefix query `O(log R + matches)` in-place binary search; `--count=k` without sort `O(k)`; `--merged`/`--contains` share single `commit-graph` walk `O(R + V_visited)`. | **`small-fixture-only`** — `w50_read_hotspot_scaling.rs` (`ref_listing_work_is_linear_in_refs`, `one_directory_of_refs_costs_the_same_in_any_repository`, 8k refs), `wave4_read_perf.rs`, `wave5_perf_cliffs.rs`; no 100k-ref mega-repo head-to-head benchmark |

---

## 7. Transport / Clone / Fetch / Push / Bundle / Fast-Import (8 entries)

| `pXXXX` & Topic | Independent Repo Shape | Black-Box Git Command Lines (`git 2.56.1` vs `rgit`) | Target Complexity & `n / 2n / 4n` Invariant | Status & Existing `rgit` Coverage |
| --- | --- | --- | --- | --- |
| **`p5413`** `connectivity-check` | Receiver with 100k–1.5M commits, 50k–100k existing refs, receiving a small incremental pack (10–100 new commits) over `receive-pack` / `fetch-pack`. | `push <receiver> <small-branch>`; `fetch <origin> <small-branch>` (measuring receiver quarantine connectivity check) | `O(new_objects + boundary_trees)` — must NOT walk all 100k receiver refs or rehash unchanged published subtrees; `n / 2n / 4n` unrelated receiver refs/history add `O(1)` work. | **`small-fixture-only`** — `pack_transfer_perf.rs` (`incremental_push_validation_scales_with_the_increment`, 4k) & `write_workflow_perf.rs` (`nearby_fork_ignores_history_and_unrelated_refs`, 8k); no 100k-ref / 1M-commit connectivity benchmark |
| **`p5516`** `push-delete-refspec` | Remote with 10k–50k refs (`files` & `reftable`), deleting 1, 100, and 5,000 refs in a single `push --delete` / `:ref` transaction. | `push origin :refs/heads/b0001 ... :refs/heads/b1000`; `push --atomic origin --delete <1000 refs>` | `O(deleted_refs + packed_refs_rewrite)` (single `receive-pack` ref transaction, zero pack generation); `n / 2n / 4n` repo object count adds `O(1)` work. | **`missing`** — Correctness covered in `t_matrix_batch2.rs` (`t5516`), zero perf/scaling benchmarks for bulk ref-delete push |
| **`p5550`** `fetch-tags` | Remote with 10k–50k tags + 100k commits; client already up-to-date except for 5 new commits + 5 new tags (auto-tag-following). | `fetch origin`; `fetch --tags origin`; `fetch --no-tags origin` | `O(new_commits + new_tags)` with `commit-graph` reachability check for auto-tag following; `n / 2n / 4n` existing local tags do not cause `O(T²)` ref/peel scans. | **`missing`** — No many-tag `fetch` auto-tag-following scaling benchmark |
| **`p5551`** `fetch-rescan` | Client with 10k–100k local refs & 100k+ commits fetching from a remote over Smart HTTP/v2 (`ls-refs` + negotiation + ref update). | `fetch origin main` (no-op and 10-commit incremental over Smart HTTP v2) | `O(negotiation_rounds + matched_refs)` using protocol v2 `ls-refs` ref-prefix filtering (avoiding full 100k-ref advertisement). | **`small-fixture-only`** — `bench_rgit_vs_git.py` (loopback HTTP partial/bundle clone on small repo), `pack_transfer_perf.rs`; no 100k-ref Smart HTTP v2 `fetch` benchmark |
| **`p5552`** `push-hidden-refs` | Server with 50k–100k refs and `receive.hideRefs` / `transfer.hideRefs` hiding 90% of refs (e.g. `refs/pull/`, `refs/internal/`), receiving small push. | `push <server-with-hideRefs> main` | `O(visible_refs + new_objects)` — hidden-ref prefix exclusion skips hidden subtrees without loading or advertising them; `n / 2n / 4n` hidden refs add `O(1)` advertisement bytes. | **`missing`** — `hideRefs` correctness covered in `w53_fsck_and_ref_in_want.rs`, zero perf/scaling benchmarks at 50k+ hidden refs |
| **`p5600`** `partial-clone` | Server with 100k–1.5M commits, 1M+ objects, 50k+ files; client runs `clone --filter=blob:none`, then `checkout` (batched promisor fetch) & `log`. | `clone --filter=blob:none --no-checkout <http-url> <dst>`; `clone --filter=tree:0 <http-url> <dst>` | `O(commits + trees)` for `blob:none` (zero blob transfer); checkout batches missing blobs in `O(1)` round-trips; `n / 2n / 4n` historical blob bytes add `O(1)` clone time. | **`small-fixture-only`** — `bench_rgit_vs_git.py` (`partial-clone` on small `rgit` repo: `111 ms` vs `76 ms`); no large-repo `blob:none` / `tree:0` + lazy-checkout batching benchmark |
| **`p5601`** `clone-reference` | Local alternate repo with 100k–1.5M commits (500 MiB–5 GiB pack); `clone --reference <alt>` and `clone --reference <alt> --dissociate`. | `clone --reference <alt> --no-checkout <origin> <dst>`; `clone --reference <alt> --dissociate --no-checkout <origin> <dst>` | With `--reference`: `O(delta_objects + refs)` (zero re-copy of alternate pack); with `--dissociate`: `O(pack_bytes)` single-pass repack. | **`small-fixture-only`** — `bench_rgit_vs_git.py` (`local-clone` without `--reference`), `mega_repo_scale.rs` (`physical_clone_preserves_multiple_verified_packs`); no `--reference` / `--dissociate` scale benchmark |
| **`p9300`** `fast-import-export` | 10k–100k commits, 10k+ files, 100k–500k marks; piping `fast-export --all` into `fast-import --export-marks`. | `fast-export --all > dump.fi`; `fast-import --done < dump.fi`; round-trip pipe `fast-export --all \| fast-import` | `O(commits + changed_blobs)` streaming with `O(1)` mark table lookup and bounded RSS; `n / 2n / 4n` commits scales linearly without `O(C²)` tree rebuilds. | **`small-fixture-only`** — Correctness & marks covered in `t_matrix_batch2.rs` (`t9300`–`t9351`), zero 10k–100k commit streaming throughput/RSS benchmark |

---

## 8. Harness, Core Primitives & Legacy Rewrite (4 entries)

| `pXXXX` & Topic | Independent Repo Shape | Black-Box Git Command Lines (`git 2.56.1` vs `rgit`) | Target Complexity & `n / 2n / 4n` Invariant | Status & Existing `rgit` Coverage |
| --- | --- | --- | --- | --- |
| **`p0000`** `perf-lib-sanity` | Minimal 1-commit fixture (C Git's internal `perf-lib.sh` harness self-test). | N/A (harness self-check only) | N/A | **`out-of-scope`** — C Git `t/perf/perf-lib.sh` internal harness test (`rgit` uses `scripts/bench_rgit_vs_git.py`, `scripts/bench_upstream_perf_matrix.py`, and Rust scaling harnesses) |
| **`p0071`** `sort` | C Git internal `test-tool mergesort` microbenchmark on random/presorted lists. | N/A (black-box equivalents covered by `p6300` `for-each-ref --sort` and `p0002`/`p0007` index sorting) | `O(N log N)` worst-case, `O(N)` on presorted input (Rust `slice::sort` drift/timsort). | **`out-of-scope`** — Internal C Git `test-tool` microbenchmark |
| **`p0100`** `globbing` | 50k–100k paths with pathological wildcards (`*a*a*a*b`, `**/foo/**/bar/*.c`, deep `.gitignore` rules). | `check-ignore --stdin < 50k_paths.txt`; `ls-files -- '**/a*b*c*.txt'`; `for-each-ref 'refs/**/*/*'` | `O(path_len * pattern_len)` DP/linear wildmatch (zero exponential backtracking on repeated `*` / `**`); `n / 2n / 4n` wildcard repetitions stay linear/polynomial. | **`missing`** — No pathological wildmatch/glob backtracking or 50k-path `check-ignore` scaling gate |
| **`p7000`** `filter-branch` | Legacy shell-script history rewriter (`git filter-branch --tree-filter` / `--index-filter`). | N/A — refused before alias/plugin dispatch | N/A (`rgit replay` is the native in-memory history rewriter). | **`out-of-scope`** — Explicitly refused per ADR-0007 (`docs/compatibility.md:751`) |

---

## Audit of Existing `rgit` Performance Infrastructure

### 1. Head-to-Head Benchmark Harnesses & Docs
- **[scripts/bench_upstream_perf_matrix.py](../scripts/bench_upstream_perf_matrix.py)** (Boat-ready head-to-head Upstream Perf Matrix runner):
  - Self-contained Python 3.11+ stdlib harness (mirrors the Boat shard/JSONL/aggregation design of [`.agents/skills/rgit-corpus-audit/`](../.agents/skills/rgit-corpus-audit/SKILL.md)).
  - Runs head-to-head `git 2.56.1` vs. `rgit` using `wait4` (`wall_ms`, `cpu_ms`, `peak_rss_mib`, exit code, and stdout SHA-256 parity check) across:
    1. **Mega-repo mode (`--linux-repo /home/user/linux.git`)** — real 1.51M-commit / 88k-file `linux.git` (warm Boat snapshot `bx_4pqtkghy`) covering Wave 11 (`W11-P1`–`W11-P4`) + DAG, log, grep, diff, pack/ODB, fsck, refs, and optional materialized worktree benchmarks.
    2. **Synthetic mega-fixture & `n / 2n / 4n` mode (`--synthetic-suite --scale smoke|medium|mega`)** — zero-network clean-room fixtures for large worktrees, cone `sparse-checkout` (`p2000`), 50k+ refs & tombstone reftables (`p1400`/`p1401`/`p6300`/`p5516`/`p5550`/`p5552`), multi-pack MIDX + bitmaps (`p5303`/`p5310`/`p5326`/`p5332`), and controlled `n / 2n / 4n` DAG scaling ladders (`p0001`/`p1500`/`p6010`/`p8020`).
  - Supports `--shard K --num-shards M`, `--resume`, `--only p6010,p1500,...`, and built-in `--aggregate-dir` to emit `perf-matrix-scorecard.{json,md}` sorted by `rgit / git` slowdown ratio.
- **[scripts/bench_rgit_vs_git.py](../scripts/bench_rgit_vs_git.py)** + **[scripts/bench_commands.py](../scripts/bench_commands.py)**:
  - Covers local repo + loopback Smart HTTP/HTTPS bundle Range throughput and in-place `winget-pkgs` (824k files) / synthetic 50k–150k file `status` + `diff` benchmarks.
- **[benchmarks.md](benchmarks.md)** & **[mega-repo-testing.md](mega-repo-testing.md)**:
  - Strong mega-repo evidence for `status` / `ls-files` / `diff` on `winget-pkgs` (824k files) and synthetic 50k–150k worktrees (PWR-471, PWR-497, PWR-609, PWR-614).

### 2. Rust Deterministic Scaling & Work-Count Suites (43 files, ~250 tests)
- Strong deterministic syscall/I/O/object-read work counters and `n / 2n / 4n` probes at `500`–`16,384` scale (`w50_read_hotspot_scaling.rs`, `w55_log_scaling.rs`, `wave4_read_perf.rs`, `wave5_perf_cliffs.rs`, `wave7_dag_perf_log.rs`, `wave8_dag_merge_base_log_perf.rs`, `pack_planner_scaling.rs`, `patch_merge_scaling.rs`, `write_workflow_perf.rs`, `pack_transfer_perf.rs`, `odb_pack_window_perf.rs`, `status_diff_syscall_perf.rs`, `grep_syscall_perf.rs`, `blame_revwalk_perf.rs`).
- **Why mega-repo cliffs still escaped:** At `n = 1,000` commits, eagerly hashing and decoding a ~100 KB `commit-graph` takes `< 0.5 ms` and passes work-count tests that count ODB reads rather than graph-file bytes decoded. At `linux.git` scale (`1.51M` commits, ~130 MB `commit-graph`), that same eager checksum + full-table decode creates a **150–320 ms startup floor** on every `merge-base`, `merge-tree`, `log --date-order`, and `log -- <path>` invocation.

---

## Top Gap Summary & Highest-Leverage "Beat C Git" Opportunities

### Tier 1 — Active Wave 11 Targets (`PWR-1114`–`PWR-1117`, Queued After Wave 10)

| Priority | Wave 11 / Linear | Upstream `pXXXX` | `91bc0cb9` vs `git 2.56.1` (`linux.git`) | Target | Algorithmic Lever (100% Standard Git Formats) |
| --- | --- | --- | --- | --- | --- |
| **1** | **`W11-P1` (`PWR-1114`)** | **`p6010`** (`merge-base`), `merge-tree` | `321.5 ms` vs `20.9 ms` (`15.4×`); `merge-tree`: `337.7 ms` vs `25.8 ms` (`13.1×`) | **`< 15–20 ms`** / **`< 25 ms`** | Amend ADR-0002 for lazy zero-copy mmap of standard `commit-graph` (validate header/fanout + visited rows only; keep full checksum in `commit-graph verify`/`fsck`) + `GDAT` generation-pruned LCA priority queue. (`merge-tree` 3-way core is already **~16 ms**, faster than C Git!) |
| **2** | **`W11-P2` (`PWR-1115`)** | **`p1500`** (`graph-walks`) | `log --date-order -n 20`: `153.3 ms` vs `20.5 ms` (`7.5×`) | **`< 15–20 ms`** | Lazy zero-copy `commit-graph` + bounded generation/date-ordered priority queue without eager full-graph traversal. |
| **3** | **`W11-P3` (`PWR-1116`)** | **`p8020`** (`last-modified`), **`p4211`** (`line-log`), `log -- <path>` | `log -n 50 -- init/main.c`: `434.8 ms` vs `97.0 ms` (`4.5×`) | **`< 70–90 ms`** | Lazy `commit-graph` `BIDX`/`BDAT` changed-path Bloom filter lookup + subtree-OID short-circuiting during TREESAME simplification (unlocks `log -- <path>`, `log -L`, and `last-modified` simultaneously). |
| **4** | **`W11-P4` (`PWR-1117`)** | **`p0007`** (`write-cache`), **`p0090`** (`cache-tree`) | 88k-file `apply --index` `112.8 ms` vs `77.7 ms`; `write-tree` `182.6 ms` vs `72.3 ms` | **`< 70 ms` each** | Incremental zero-copy v2/v4 index record splice + partial `TREE` cache-tree invalidation/serialization touching only mutated ancestor directories. |

### Tier 2 — Highest-Leverage Post-Wave-11 Gaps (Where Better Algorithms Decisively Beat C Git)

1. **Multi-Pack Bitmaps & Multi-Pack Verbatim Reuse (`p5310`, `p5312`, `p5326`, `p5332`, `p5333`)**:
   - Wave 10 `W10-E` already proved `rgit` beats C Git **7×** on `verify-pack -s` (`0.10 s` vs `0.70 s`) and matches C Git on 100k-commit single-pack `pack-objects` (`0.32 s` vs `0.30 s`).
   - Extending verbatim reuse across MIDX multi-pack boundaries (`p5332`), scaling bitmap generation/queries (`p5310`/`p5326`) to 10M-object `linux.git`, and adding pseudo-merge bitmap writing (`p5333`) unlocks server-grade clone/fetch speedups.
2. **Sparse-Index Cone Operations (`p2000`, `p9210`)**:
   - Currently **0** perf/scaling tests. Ensuring `status`, `diff`, `add`, `commit`, and `checkout` never expand out-of-cone standard sparse directory entries on 500k–1M file monorepos eliminates full-index scan overhead.
3. **High-Throughput Plumbing & Search (`p1006` `cat-file --batch`, `p7810`–`p7822` `grep`, `p4220`–`p4221` `log --grep`, `p0100` globbing)**:
   - Rust's SIMD `memchr`/`memmem`, lock-free Rayon parallelism, and zero-copy pack-window readers can decisively beat C Git on `cat-file --batch-all-objects`, `grep -F`/`-E`/`-P`, and `log --grep` on `linux.git`.
4. **Many-Ref & Reftable Scale (`p1400`, `p1401`, `p6300`, `p5413`, `p5516`, `p5550`, `p5552`)**:
   - Testing 100k-ref repos (including tombstone-heavy reftable stacks, `for-each-ref`, `fetch --tags`, `push --delete`, and `hideRefs` connectivity checks) catches `O(R²)` ref/tag regressions before they hit large monorepo servers.
5. **Large-Tree History Rewriting & Diff Presentation (`p3400`/`p3404` `rebase`, `p4002` `diff --color-moved`, `p9300` `fast-import`/`fast-export`)**:
   - Completely unbenchmarked at scale; `p3400` in particular benefits directly from `W11-P1` (`merge-base`) + `W11-P4` (incremental index/cache-tree) + in-memory ORT-style tree merges.

---

## Running the Head-to-Head Boat Suite

See [`.agents/skills/rgit-corpus-audit/SKILL.md`](../.agents/skills/rgit-corpus-audit/SKILL.md) (Option E) for full Boat golden-base setup and multi-sandbox fan-out commands. Quick local or single-sandbox invocation:

```sh
# Synthetic clean-room suite (smoke runs in ~15-30s; use --scale mega on Boat)
python3 scripts/bench_upstream_perf_matrix.py \
  --synthetic-suite --scale smoke --quick \
  --rgit target/release/rgit --git git --allow-any-git \
  --out-dir .local/perf-matrix/smoke-run

# Mega-repo head-to-head on Boat linux.git snapshot (bx_4pqtkghy)
python3 scripts/bench_upstream_perf_matrix.py \
  --linux-repo /home/user/linux.git --materialize-worktree \
  --rgit /usr/local/bin/rgit --git /usr/bin/git \
  --samples 3 --out-dir /tmp/perf-matrix-out

# Aggregate sharded JSONL runs into perf-matrix-scorecard.{json,md}
python3 scripts/bench_upstream_perf_matrix.py \
  --aggregate-dir .local/perf-matrix/results/<run-id>
```

## Wave 13 and Wave 14 regression coverage

Use `--only W13,W14` with both `--linux-repo <repository> --materialize-worktree`
and `--synthetic-suite`. The Wave 13 cases cover raw worktree diff, cached
index diff, bisect, object listing and long tree listing. The function log
case needs a recognizable function in the selected source file. The
independent walk needs at least two tips. Check the case list in the
scorecard when changing fixtures.

Each Wave 14 case below has a corresponding Rust work budget. The columns
give the input sizes and the work observed on generated Linux fixtures
with Git 2.56.1. CI enforces the bounds in the tests. Wall time remains a
separate measurement. The test symbols are indexed by issue in
[the requirements ledger](../formal/spec/requirements.json).

| Issue | Matrix case suffix | Input sizes | Work per invocation |
| --- | --- | --- | --- |
| PWR-1145 | `topo_tools` | 32, 64, 128 unchanged commits | 4 tree reads for a two-result page |
| PWR-1146 | `follow_linux` | 32, 64, 128 commits per gap | 7 tree reads across two renames |
| PWR-1147 | `mega_renames` | 8, 16, 32 directories at six picks | 24 tree reads, 4 rename blob reads and one checkout |
| PWR-1147 | `mega_renames` | 4, 8, 16 picks at 20 directories | 18, 30, 54 tree reads and one checkout |
| PWR-1148 | `linux_describe` | 16, 32, 64 release tips | 2 visits for the newest tag, 137, 281, 569 for the early tag |
| PWR-1149 | `all_tags` | 16, 32, 64 release tips | 22, 38, 70 graph visits |
| PWR-1150 | `cat_sorted` | 8, 16, 32 packed commits | Zero pack payload reads |
| PWR-1151 | `packed_delete` | 1,000, 2,000, 4,000 refs | 182,457, 314,745, 567,033 bytes read |
| PWR-1152 | `linux_numstat` | 8, 16, 32 changes | 24, 48, 96 pack records |
| PWR-1153 | `combined` | 8, 16, 32 two-parent merges | At most 12 pack catalog opens per page |
| PWR-1154 | `ignore_missing` | 8, 16, 32 changes | 9, 17, 33 pack records |
| PWR-1155 | `line_full` | 8, 16, 32 changes | 25, 49, 97 pack records |
| PWR-1156 | `go_two` | 32, 64, 128 unchanged commits | 7 tree reads for a two-result page |
| PWR-1157 | `zig_last` | 32, 64, 128 unchanged commits | 6 pack records |
| PWR-1158 | `alternate_batch` | 8, 16, 32 groups of four requests | 16, 32, 64 packed headers and two catalog opens |
| PWR-1159 | `repo_structure` | 32, 64, 128 directory entries | 39, 71, 135 header lookups and zero blob payload reads |
| PWR-1160 | `mac_ere` | 8, 16, 32 files | 8, 16, 32 packed blob reads |

## Wave 16 coverage

Select `--only W16,syn_p0005_status` with both `--linux-repo <repository>`
and `--synthetic-suite` to include the history, checkout, clone, sparse,
push, refs and status cases. Use a packed history with a reachable
commit-graph for the alternates walk. Status is a separate selector.
The one-file push checks the receiver's tip and connectivity. The
many-ref push checks the new ref even though stdout parity is disabled.
A timed-out writer or failed CAS invalidates a contention sample.

The following work checks run in the Rust suites. The
[requirements ledger](../formal/spec/requirements.json) links each
check to its test.

| Input | Expected work |
| --- | --- |
| Depth-one filtered clone with 8, 16 or 32 extra directories | One filtered read for `tree:0`, then two for a root file lookup. The `blob:none` clone performs 11, 19 or 35 filtered reads. |
| One file changed among 64, 128 or 256 siblings | Two aligned trees, zero existing blob checks, at most eight connectivity rows and four sender delta probes. |
| 20, 40 or 80 directories with five files per directory | The largest status scan uses at most six times the smallest scan's metadata operations plus 64. |

For the Wave 16 integration run on eight Linux CPUs, the matrix used
generated histories of 1,000, 2,000 and 4,000 commits, with 6,250,
12,500 and 25,000 paths changed between the checkout endpoints. The
literal pickaxe ranges covered 300, 600 and 1,200 commits. The sparse
fixtures used 75, 150 and 300 directories with 100 files each. Non-cone
selection used one pattern per directory. The refs fixtures held 12,500,
25,000 and 50,000 refs. Each contention trial ran eight writers making
30 updates each.

Status was also measured separately on 25,000, 50,000 and 100,000 files
with a modified file, an untracked file and an ignored file. Across seven
warm trials, median wall times were 47, 104 and 185 ms for rgit and
24, 52 and 88 ms for Git 2.56.1. The corresponding rgit median CPU times
were 121, 231 and 457 ms. These timings describe the fixture and host
load. CI uses work counts for regression checks.

At 50,000 reftable refs, Git 2.56.1 reported lock failures in a default
timeout trial. With `reftable.lockTimeout=1000` explicitly set for both
binaries, all three trials at each size completed every update and left
the expected refs. Keep the default-timeout result separate from this
controlled comparison.
