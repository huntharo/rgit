# Clean-room upstream performance matrix

[The post-Wave-23 snapshot](benchmarks/d6e87b99-linux-x86_64.json) compares
`rgit d6e87b99` and Git 2.56.1 using standard Git storage (see also the
[5-repo full-clone shootout](benchmarks/d6e87b99-clone-shootout.json) and the
prior [post-Wave-22 snapshot](benchmarks/a9eab4e4-linux-x86_64.json)). See the
[complete scorecard](benchmarks.md#upstream-scorecard) for every case,
parity result and RSS measurement, and the [run instructions](benchmarks/README.md)
for fixture preparation, interleaving and aggregation.

The inventory covers 68 families identified by upstream `t/perf/` filenames
alone. The independent probes use public specifications and black-box behavior.
The proposed shapes, commands and complexity targets in columns two through
four are design goals. The last column reports one representative probe
per family, in **Git / rgit** median wall milliseconds. A probe can exercise
just one part of a family. Coverage records the size exercised, regardless
of which implementation won or whether the outputs matched.

## Post-Wave-23 results

All **274/274** matrix attempts completed cleanly for both `rgit` and Git (zero
failures across both `files` and `reftable` contention cases at both scales).
Eight cases differed on stdout and two on state (the same 10 matrix differences
as Waves 20–22). Across the 264 verified cases, rgit/Git averaged
**0.868× wall and 1.423× peak RSS**.
Across all 274 completions from 274 attempts, it averaged 0.858× and 1.427×
with 118 wall wins. The [ledger](benchmarks.md#losses-and-limits) retains every attempt.

Linux completed 72/72 cases. Its wall ratio fell from 0.732× to 0.710×
(40 wins), while peak RSS fell from 0.293× to 0.273× (64 wins).
The 68 matching Linux cases averaged 0.747× wall. Medium completed 101/101
at 0.978× wall and wave18 completed 101/101 at 0.861×.
Git used less peak RSS in 201 of 202 completed synthetic cases (only wave18
`syn_p1450_repo_structure` favored rgit).

| Linux probe | Git ms | rgit ms | Parity |
| --- | ---: | ---: | --- |
| Merge base of two parents | 4.705 | 6.411 | exact |
| `log --date-order -n 20 --oneline` | 18.328 | 5.381 | exact |
| `rev-list --count HEAD` | 1,060.941 | 519.316 | exact |
| `log -n 50 --oneline -- init/main.c` | 27.720 | 49.336 | exact |
| `apply --cached` | 58.796 | 45.911 | state |
| `write-tree` after apply | 38.514 | 48.022 | state |
| Distant checkout of `v5.4` | 5,760.419 | 7,495.117 | state |
| `clone --no-checkout --filter=tree:0` | 44,105.231 | 11,800.480 | state |

Git ignored `tree:0` in `syn_p5600_clone_filter_tree0` at both synthetic
scales and in the five local tree-filter cases in the [separate shootout](benchmarks.md#clone-shootout).
The clone state check compares only HEAD. The Linux probe above uses a
server with filtering enabled.

## Coverage after Wave 23

- **covered-at-scale** means a full Linux history or worktree, a large synthetic
  fixture (including 20k refs, 40k files, 40 packs, a delete from 100k refs
  or a size ladder),
  or the explicitly identified earlier large-scale fsmonitor test.
- **small-fixture-only** means bounded inputs, including the 8k-commit pack
  fixture, small no-index diff and single-file Scalar enlistment.
- **missing** means no dedicated performance probe identified.
- **out-of-scope** covers unsupported operations and internal harness tests.

| Family | Total | Covered at scale | Small fixture only | Missing | Out of scope |
| --- | ---: | ---: | ---: | ---: | ---: |
| DAG and revision walks | 6 | 6 | 0 | 0 | 0 |
| History and search | 10 | 10 | 0 | 0 | 0 |
| Merge and diff | 7 | 4 | 1 | 1 | 1 |
| Index and worktree | 13 | 11 | 1 | 0 | 1 |
| Object store | 17 | 9 | 5 | 3 | 0 |
| Refs | 3 | 3 | 0 | 0 | 0 |
| Transport | 8 | 6 | 2 | 0 | 0 |
| Harness and legacy | 4 | 1 | 0 | 0 | 3 |
| **Total** | 68 | 50 | 9 | 4 | 5 |

The runner also uses IDs outside this inventory, including `p4200`, `p4216`,
`p6030` and `p5300`. Filtered clones under `p5601` exercise the partial clone
family. The `p5600` bundle case measures a separate operation. Linux's full
strict fsck lives in the OSS suite. Its matrix probes cover repository structure
and pack statistics. The measured Linux clone lacks a bitmap, so the optional Linux
bitmap row needs a separately prepared fixture.

## 1. DAG / `rev-list` / `merge-base` / `commit-graph` (6 entries)

| `pXXXX` & Topic | Independent Repo Shape | Black-Box Git Command Lines (`git 2.56.1` vs `rgit`) | Target Complexity & `n / 2n / 4n` Invariant | Status & Existing `rgit` Coverage |
| --- | --- | --- | --- | --- |
| **`p0001`** `rev-list` | Deep DAG: 100k–1.5M commits, 5–10% merge commits, `commit-graph` with `GDAT` (and without); 10k–88k files, packed + bitmap. | `rev-list --count HEAD`; `rev-list --first-parent HEAD~50..HEAD`; `rev-list --objects --all`; `rev-list --count v6.15..HEAD` | `O(V_range)` (`O(k)` for bounded first-parent); `n / 2n / 4n` history depth below range bottom adds `O(1)` work. | **`covered-at-scale`** — Linux `mega_p0001_rev_list_count_head`, 1,060.941 / 519.316 ms (exact). |
| **`p1500`** `graph-walks` | 100k–1.5M commits, criss-cross & topic-branch merges, split & single `commit-graph` (`GDA2` + `BIDX`/`BDAT`), plus stale tips above graph. | `rev-list --topo-order -n 100 HEAD`; `rev-list --date-order -n 20 HEAD`; `merge-base --is-ancestor <old> HEAD`; `commit-graph write --reachable --changed-paths` | Lazy `commit-graph` open `O(1)` (no full-file SHA/decode on read); bounded walk `O(k log k)`; `n / 2n / 4n` total graph size adds `O(1)` to `-n k` queries. | **`covered-at-scale`** — Linux `mega_p1500_log_date_order_20`, 18.328 / 5.381 ms (exact). |
| **`p1501`** `rev-parse-oneline` | 10k–100k refs (packed-refs + reftable), 100k commits, 10k short-OID / tag / `HEAD~N` / `rev^{tree}` expressions fed via stdin or args. | `rev-parse --verify HEAD`; `rev-parse --short HEAD`; `rev-parse --symbolic-full-name --all`; batch `rev-parse` over 10k revisions | `O(1)` per ref/OID lookup via binary search in `packed-refs`/reftable & pack `.idx` fanout; `O(R)` for `--all`; `n / 2n / 4n` repo size keeps single-rev lookup `O(log N)`. | **`covered-at-scale`** — Linux `mega_p1501_rev_parse_verify`, 2.124 / 2.608 ms (exact). |
| **`p6010`** `merge-base` | 100k–1.5M commits, frequent subsystem merges, criss-cross diamonds, octopus merges; both with and without `commit-graph` (`GDAT`). | `merge-base <P1> <P2>`; `merge-base --all <A> <B>`; `merge-base --independent <R1..R32>`; `merge-base --is-ancestor <A> <B>` | `O(dist(P1, P2) log d)` with `GDAT` generation pruning and lazy `commit-graph` mmap; `n / 2n / 4n` history depth below LCA adds `O(1)` work. | **`covered-at-scale`** — Linux `mega_p6010_merge_base`, 4.705 / 6.411 ms (exact). |
| **`p6011`** `rev-list-maximal` | 100k–1.5M commits with 1k–10k branch/tag tips (dense merge graph), querying maximal/independent tips and symmetric ranges (`A...B`). | `rev-list --maximal <R1..R1000>`; `rev-list --left-right --count <A>...<B>`; `merge-base --independent <tips>` | `O(visited_frontier log F)` using `GDAT` generation pruning; `n / 2n / 4n` unreachable history below common frontier adds `O(1)` work. | **`covered-at-scale`** — Linux `mega_p6011_rev_list_left_right_count`, 32.442 / 37.327 ms (exact). |
| **`p6100`** `describe` | 100k–1.5M commits, 500–5,000 annotated & lightweight tags (`v2.6.12`..`v6.19`), deep merge history, `commit-graph` present. | `describe HEAD`; `describe --tags HEAD~500`; `describe --contains <old-commit>`; `describe --always --match 'v6.*' HEAD` | `O(distance_to_nearest_tag)` via generation/date-bounded frontier; `n / 2n / 4n` history older than nearest tag adds `O(1)` work. | **`covered-at-scale`** — Linux `mega_p6100_describe_tags`, 43.857 / 36.851 ms (exact). |

---

## 2. Log / Blame / Grep / Path-Filters (10 entries)

| `pXXXX` & Topic | Independent Repo Shape | Black-Box Git Command Lines (`git 2.56.1` vs `rgit`) | Target Complexity & `n / 2n / 4n` Invariant | Status & Existing `rgit` Coverage |
| --- | --- | --- | --- | --- |
| **`p4205`** `log-pretty-formats` | 100k–1.5M commits, `.mailmap` with 1k+ entries, decorations (1k+ refs), GPG signatures; packed. | `log -n 10000 --format='%H %aN <%aE> %ad %s'`; `log -n 10000 --oneline --decorate`; `log -n 5000 --format='%H %(trailers)'` | `O(k)` in printed commits (no eager full-ref or full-history scan); `n / 2n / 4n` total commits keeps `-n k` `O(1)`. | **`covered-at-scale`** — Linux `mega_p4205_log_pretty_1000`, 34.122 / 44.019 ms (exact). |
| **`p4209`** `pickaxe` | 10k–100k commits, 10k–88k files, rare & common tokens across history; packed with `commit-graph`. | `log -S <rare-token> -n 20`; `log -G '<regex>' -n 20`; `log -S <token> -- <subdir>` | `O(commits_changing_matching_blobs)` using tree-OID short-circuit + Bloom filter when path-scoped; `n / 2n / 4n` unchanged sibling files add `O(1)` blob reads. | **`covered-at-scale`** — Linux `mega_p4209_pickaxe_path`, 19.516 / 32.879 ms (exact). |
| **`p4211`** `line-log` | 10k–100k commits, frequently edited 5k-line source file (e.g. `init/main.c` or `kernel/sched/core.c`), `commit-graph` with changed-path Bloom filters (`BIDX`/`BDAT`). | `log -L 1,50:<file> -n 20`; `log -L :func_name:<file> --no-patch` | `O(commits_touching_file * diff_hunk_size)` with Bloom filter skipping non-touching commits; `n / 2n / 4n` unrelated commits add `O(1)` tree opens. | **`covered-at-scale`** — Linux `mega_p4211_line_log`, 1,352.917 / 243.812 ms (exact). |
| **`p4220`** `log-grep-engines` | 100k–1.5M commits with multi-paragraph commit messages (trailers, Signed-off-by), packed. | `log --grep='Signed-off-by:.*@kernel\.org' -n 100`; `log -E --grep='(fix\|revert).*' -n 100`; `log -P --grep='...' -n 100`; `log -i --grep='...'` | `O(scanned_commits * msg_bytes)` with zero tree/blob reads; `n / 2n / 4n` file count adds `O(1)` work. | **`covered-at-scale`** — Linux `mega_p4220_log_grep_ere`, 18.406 / 22.486 ms (exact). |
| **`p4221`** `log-grep-engines-fixed` | Same 100k–1.5M commit corpus as `p4220`, searching fixed literal substrings (`-F`) with and without `-i`. | `log -F --grep='Reviewed-by:' -n 100`; `log -F -i --grep='regression' -n 100` | `O(scanned_commits * msg_bytes)` using SIMD/memmem literal search (faster than regex engine); `n / 2n / 4n` tree size adds `O(1)`. | **`covered-at-scale`** — Linux `mega_p4221_log_grep_fixed`, 14.747 / 15.120 ms (exact). |
| **`p7810`** `grep` | Large worktree (50k–88k tracked files, deep directory tree) + packed bare tree; both worktree and `--cached`/tree-rev modes. | `grep 'pattern'`; `grep --cached 'pattern'`; `grep 'pattern' HEAD`; `grep -n -w 'pattern' -- drivers/` | `O(total_bytes_in_selected_paths / cores)` with parallel workers, single-read buffer reuse, literal prefilter, and directory-FD caching; `n / 2n / 4n` non-matching sibling dirs skipped under pathspec. | **`covered-at-scale`** — wave18 `syn_p7810_grep_worktree`, 286.004 / 77.048 ms (exact). |
| **`p7820`** `grep-engines` | 50k–88k text files (e.g. `linux.git`), regex patterns across BRE (`-G`), ERE (`-E`), and Perl (`-P`), with and without `-i`. | `grep -G 'foo.*bar'`; `grep -E '(foo\|bar)_baz'`; `grep -P '(?<=foo)bar'`; `grep -i -E 'err(or\|no)'` | `O(scanned_bytes / cores)` with literal prefix acceleration; `n / 2n / 4n` file count scales linearly with zero quadratic backtracking. | **`covered-at-scale`** — Linux `mega_p7820_mac_ere_aws`, 1,830.965 / 1,433.625 ms (exact). |
| **`p7821`** `grep-engines-fixed` | Same 50k–88k text file worktree, fixed-string (`-F`) single and multi-pattern (`-e`) searches, case-sensitive and `-i`. | `grep -F 'EXPORT_SYMBOL_GPL'`; `grep -F -i 'copyright'`; `grep -F -e 'foo' -e 'bar' -e 'baz'` | `O(scanned_bytes / cores)` via multi-pattern Aho-Corasick / SIMD memmem; strictly faster than `-G`/`-E` on literals. | **`covered-at-scale`** — Linux `mega_p7821_grep_fixed_head`, 8.325 / 8.347 ms (exact). |
| **`p7822`** `grep-perl-character` | 50k+ UTF-8 & ASCII text files with Unicode/character-class patterns (`\w`, `\d`, `\s`, `\p{L}`) under `-P` / `grep.patternType=perl`. | `grep -P '\b\w+_init\b'`; `grep -P -i '[\p{L}]+'` | `O(scanned_bytes / cores)`; ASCII fast-path for `\w`/`\d`/`\s` without per-byte UTF-8 overhead when input is ASCII. | **`covered-at-scale`** — Linux `mega_p7822_grep_perl_head`, 9.645 / 9.880 ms (exact). |
| **`p8020`** `last-modified` | 100k–1.5M commits, 50k–88k files across wide top-level & nested subdirs; `commit-graph` with changed-path Bloom filters (`BIDX`/`BDAT`). | `last-modified HEAD`; `last-modified -r HEAD -- drivers/net/`; `last-modified --max-depth=2 HEAD` | `O(active_paths * avg_age)` via subtree-OID pruning + Bloom filter skip + early stop when all active paths resolve; `n / 2n / 4n` unrelated subtrees add `O(1)` tree reads. | **`covered-at-scale`** — Linux `mega_p8020_zig_last`, 124.976 / 131.971 ms (exact). |


---

## 3. Merge / Diff / Rename / Apply / Rebase / Stash (7 entries)

| `pXXXX` & Topic | Independent Repo Shape | Black-Box Git Command Lines (`git 2.56.1` vs `rgit`) | Target Complexity & `n / 2n / 4n` Invariant | Status & Existing `rgit` Coverage |
| --- | --- | --- | --- | --- |
| **`p0009`** `diff-pathspec` | 50k–88k tracked files across 1k+ dirs, 100–2,000 pathspec patterns (literal, glob, `:!` negative, `--pathspec-from-file`). | `diff --name-only -- <200 pathspecs>`; `diff-tree -r <A> <B> -- 'drivers/*/Kconfig' ':!drivers/gpu/**'` | `O(matched_subtrees * log(pathspecs))` with prefix trie / directory pruning; `n / 2n / 4n` unmatched sibling subtrees add `O(1)` tree/dir opens. | **`covered-at-scale`** — Linux `mega_p0009_diff_pathspec`, 15.904 / 6.508 ms (exact). |
| **`p3400`** `rebase` | 50k–88k file tree, upstream moves 500 commits ahead, topic branch has 20–100 linear commits touching 1–5 files each; packed + `commit-graph`. | `rebase <upstream>`; `rebase --onto <newbase> <oldbase> <branch>` | `O(topic_commits * (changed_files + log(index)))` via in-memory ORT/3-way merge without per-commit full-worktree checkout; `n / 2n / 4n` unchanged tracked files add `O(1)` work per rebased commit. | **`covered-at-scale`** — Linux `mega_p3400_mega_renames`, 364.396 / 280.655 ms (state). |
| **`p3404`** `rebase-interactive` | Same 50k–88k file tree, 50–200 todo items (`pick`, `reword`, `squash`, `fixup`, `drop`, `update-ref`) driven non-interactively via `GIT_SEQUENCE_EDITOR`. | `GIT_SEQUENCE_EDITOR=... rebase -i --update-refs <upstream>` | `O(todo_items * changed_files)` with single-pass todo validation & incremental index/cache-tree reuse; `n / 2n / 4n` unchanged files do not multiply per-pick cost. | **`missing`** — Only correctness/crash tests exist (`t_matrix_batch1.rs`, `wave20b_audit.rs`); zero perf/scaling coverage |
| **`p3904`** `stash-patch` | Worktree with 10k+ tracked files and 50 modified files / 500 hunks; interactive `stash push -p` hunk staging. | `stash push -p` (interactive TTY hunk filter; non-interactive equivalent: `stash push -- <pathspec>`) | Interactive `-p` is unsupported; non-interactive `stash push -- <pathspec>` should be `O(selected_paths)`. | **`out-of-scope`** — Interactive TTY hunk selection (`stash -p` / `add -p`) is out of scope; non-interactive `stash push -- <pathspec>` is supported but unbenchmarked at scale |
| **`p4000`** `diff-algorithms` | Pair of large source/JSON/generated files (10k–100k lines, repetitive boilerplate + moved/reordered blocks) across 50 commits. | `diff --diff-algorithm=myers <A> <B>`; `diff --diff-algorithm=patience <A> <B>`; `diff --diff-algorithm=histogram <A> <B>`; `diff --minimal <A> <B>` | `O((N + M) + D * min(N, M))` (Myers) / `O((N + M) log N)` (Patience/Histogram); `n / 2n / 4n` repetitive lines avoid `O(N²)` blowup. | **`covered-at-scale`** — Linux `mega_p4000_diff_histogram`, 5,313.011 / 1,748.090 ms (exact). |
| **`p4001`** `diff-no-index` | Two unversioned directory trees (10k–50k files) or two 50 MiB text/binary files outside any `.git` repo. | `diff --no-index <dirA> <dirB>`; `diff --no-index --stat <fileA> <fileB>` | `O(files_visited + changed_bytes)`; identical-size/content scan linear, `n / 2n / 4n` files scales linearly. | **`small-fixture-only`** — wave18 `syn_p4001_diff_no_index`, 11.971 / 9.767 ms (exact). |
| **`p4002`** `diff-color-moved` | Large refactor diff (5k–20k moved lines across 50+ files, repetitive lines) with `--color=always --color-moved=<mode>`. | `diff --color=always --color-moved=zebra <A> <B>`; `diff --color=always --color-moved=dimmed-zebra --color-moved-ws=ignore-all-space <A> <B>` | `O(diff_lines)` expected via hash-indexed line-block matching (no `O(L²)` scan over all removed/added lines); `n / 2n / 4n` diff lines scales linearly. | **`covered-at-scale`** — Linux `mega_p4002_diff_color_moved`, 564,437.209 / 28,696.784 ms (output differs). |


---

## 4. Index / Status / Add / Checkout / Worktree / Sparse / Scalar (13 entries)

| `pXXXX` & Topic | Independent Repo Shape | Black-Box Git Command Lines (`git 2.56.1` vs `rgit`) | Target Complexity & `n / 2n / 4n` Invariant | Status & Existing `rgit` Coverage |
| --- | --- | --- | --- | --- |
| **`p0002`** `read-cache` | 50k–824k tracked files (`winget-pkgs` 124–135 MB v2 index, v4 prefix-compressed index, split index, sparse index). | `ls-files --stage >/dev/null`; `status --porcelain=v1 -uno` (with `GIT_OPTIONAL_LOCKS=0` and `index.skipHash=true/false`) | `O(index_bytes)` zero-copy slab decode + parallel checksum (or skipHash); `n / 2n / 4n` index entries scales strictly linearly with bounded RSS (`< 2×` index bytes). | **`covered-at-scale`** — Linux `mega_p0002_ls_tree_gpu`, 37.229 / 42.379 ms (exact). |
| **`p0004`** `lazy-init-name-hash` | 100k–824k tracked files on case-insensitive filesystem (`core.ignorecase=true`, deep dirs with 50k+ directories). | `status --porcelain=v1`; `add <single-new-file>`; `check-ignore <1000 paths>` | `O(index_entries / cores)` parallel or lazy name-hash construction; `n / 2n / 4n` directory count avoids `O(D²)` collision chains. | **`covered-at-scale`** — wave18 `syn_p0004_status_ignorecase`, 148.587 / 78.035 ms (exact). |
| **`p0005`** `status` | 50k–824k tracked files (`winget-pkgs` + synthetic 150k), 1 modified + 1 staged + 2 untracked; stock, `core.untrackedCache`, and `core.fsmonitor`. | `status --porcelain=v1`; `status --porcelain=v1 -uno`; `status --porcelain=v2 --branch` | Stock: `O(N / cores)` parallel stat; with `fsmonitor`+`UNTR`: `O(index_read + changed_paths)` (independent of total worktree files). | **`covered-at-scale`** — Linux `mega_p0005_status_porcelain`, 106.350 / 50.917 ms (exact). |
| **`p0006`** `read-tree-checkout` | 50k–88k tracked files, switching between two branches differing in 10 vs. 5,000 files; packed with `TREE` cache-tree. | `checkout <branchB>`; `read-tree -m -u <treeA> <treeB>`; `switch <branchB>` | `O(changed_files + index_write)` via unchanged-subtree pruning (`TREE` OID short-circuit); `n / 2n / 4n` unchanged files do not trigger blob reads or leaf writes. | **`covered-at-scale`** — Linux `mega_p0006_checkout_distant`, 5,760.419 / 7,495.117 ms (state). |
| **`p0007`** `write-cache` | 50k–824k tracked files, narrow edit to 1–10 files (staging `add` / `update-index` / `apply --index`), v2 and v4 indexes. | `add <1 modified file>`; `apply --index <small.patch>`; `update-index --refresh` | `O(index_bytes)` raw-record splice/reuse + single streaming checksum (no full-entry re-parse/re-encode of unchanged rows); `n / 2n / 4n` unchanged rows have minimal per-row CPU. | **`covered-at-scale`** — Linux `mega_p0007_apply_cached_index`, 58.796 / 45.911 ms (state). |
| **`p0090`** `cache-tree` | 50k–88k tracked files across 5k+ directories; 1–10 staged file edits invalidating only 1–3 ancestor dirs, followed by `write-tree` / `commit`. | `write-tree`; `commit -m "small edit"` (after `add` or `apply --index`) | `O(invalidated_ancestors * local_dir_entries)` reusing valid `TREE` extension subtrees; `n / 2n / 4n` untouched directories add `O(1)` tree hashes. | **`covered-at-scale`** — Linux `mega_p0090_write_tree_after_apply`, 38.514 / 48.022 ms (state). |
| **`p2000`** `sparse-operations` | 100k–824k tracked files in deep cone hierarchy; cone-mode `sparse-checkout` selecting 1–5% of dirs, with `index.sparse=true` (sparse directory entries). | `sparse-checkout set <cone>`; `status`; `diff`; `add <file>`; `commit -m x`; `checkout <branch>` inside sparse cone | `O(in_cone_files + top_level_sparse_dirs)` — must NEVER expand out-of-cone sparse directory entries; `n / 2n / 4n` out-of-cone files add `O(1)` work. | **`covered-at-scale`** — wave18 `syn_p2000_set_sparse_index`, 257.297 / 237.019 ms (state). |
| **`p3010`** `ls-files` | 100k–824k tracked files + 50k untracked/ignored files + nested `.gitignore` files across 10k dirs. | `ls-files`; `ls-files -s`; `ls-files -o --exclude-standard`; `ls-files -m -d`; `ls-files -- '*.rs'` | Cached: `O(index_entries)` buffered 64 KiB output; `-o --exclude-standard`: `O(dirs + files)` with cached ignore stack & `UNTR`. | **`covered-at-scale`** — Linux `mega_p3010_ls_files_others`, 84.167 / 29.529 ms (exact). |
| **`p7102`** `reset` | 50k–88k tracked files; `reset --soft`, `reset --mixed`, `reset --hard` across 10–1,000 changed files. | `reset --mixed HEAD~10`; `reset --hard HEAD~10`; `reset -- <1 file>` | `--soft`: `O(1)`; `--mixed`: `O(index_write + changed_trees)`; `--hard`: `O(changed_files + index_write)` with `TREE` reuse. | **`covered-at-scale`** — wave18 `syn_p7102_reset_hard`, 607.799 / 455.163 ms (state). |
| **`p7300`** `clean` | 50k–100k tracked files + 10k–50k untracked/ignored files in nested dirs + `.gitignore` rules. | `clean -nd`; `clean -fd`; `clean -fdx` | `O(untracked_dirs + tracked_index_read)` skipping tracked-only subtrees via `UNTR` or sorted index range check; `n / 2n / 4n` tracked files do not cause per-file `lstat` during `clean -fd`. | **`covered-at-scale`** — wave18 `syn_p7300_clean_dry_run`, 29.134 / 38.822 ms (exact). |
| **`p7519`** `fsmonitor` | 150k–824k tracked files (`winget-pkgs`), `core.fsmonitor=true` + `core.untrackedCache=true`, 0–10 dirty paths reported by monitor. | `status --porcelain=v1`; `status --porcelain=v1 -uno`; `diff --name-only` (with active fsmonitor IPC) | `O(index_read + dirty_paths_from_monitor)` — zero full-worktree `lstat`/`readdir` walk; `n / 2n / 4n` clean files add only linear slab-index cost. | **`covered-at-scale`** — [Historical fsmonitor measurements](benchmarks.md#slab-index-reader-pwr-497). No new fsmonitor timing. |
| **`p7527`** `builtin-fsmonitor` | Daemon startup, FSEvents/inotify watcher queue throughput under 10k file-touch storms. | `fsmonitor--daemon start/status/stop` under concurrent worktree churn | N/A — `rgit` does not spawn or host background OS daemons (ADR-0007); it consumes C Git's existing `fsmonitor--daemon` IPC socket read-only. | **`out-of-scope`** — Explicitly out of scope per ADR-0007 ([mega-repo-testing.md](mega-repo-testing.md)) |
| **`p9210`** `scalar` | Monorepo enlistment (100k+ files, deep cone, 50+ registered repos in global `scalar.repo`). | `scalar clone <url> <dir>`; `scalar reconfigure -a`; `scalar diagnose`; `scalar run all` | `clone`: partial + cone sparse `O(cone_files)`; `reconfigure -a` / `list`: `O(registered_repos)` linear. | **`small-fixture-only`** — wave18 `syn_p9210_scalar_reconfigure`, 5.218 / 4.147 ms (state differs). |

---

## 5. Pack / ODB / MIDX / Bitmap / Repack / GC / Fsck (17 entries)

| `pXXXX` & Topic | Independent Repo Shape | Black-Box Git Command Lines (`git 2.56.1` vs `rgit`) | Target Complexity & `n / 2n / 4n` Invariant | Status & Existing `rgit` Coverage |
| --- | --- | --- | --- | --- |
| **`p0003`** `delta-base-cache` | Single pack (500 MiB–5 GiB) with deep delta chains (depth 20–50) across 10k–100k objects (trees + blobs). | `rev-list --objects --all \| cat-file --batch-check`; `log -p -n 200` over deep delta chains | `O(objects_reconstructed)` with bounded LRU delta-base cache (avoiding `O(depth²)` repeated base inflation); `n / 2n / 4n` chain depth keeps base inflations `<= 1` per cached base. | **`covered-at-scale`** — Linux `mega_p0003_cat_file_batch_check_10k`, 51.888 / 26.088 ms (exact). |
| **`p0008`** `odb-fsync` | Bulk object write workload (1k–20k loose objects + pack write) under `core.fsync=none`, `committed,-loose-object` (default), `all`, and `core.fsyncMethod=fsync\|batch`. | `add -A` (10k new files); `hash-object -w --stdin-paths` (10k files); `unpack-objects` / `repack -ad` | Default `committed,-loose-object`: `O(1)` fsyncs for loose objects; `batch`: `O(1)` final barrier instead of `O(N)` per-file fsyncs. | **`covered-at-scale`** — wave18 `syn_p0008_odb_fsync_add`, 68.741 / 70.100 ms (state). |
| **`p1006`** `cat-file` | 100k–10M packed objects (e.g. `linux.git`), querying 50k–500k OIDs via `--batch`, `--batch-check`, `--batch-all-objects`, `--unordered`. | `cat-file --batch-check --batch-all-objects --unordered`; `cat-file --batch --buffer < 50k_oids.txt`; `cat-file --batch-check='%(objectname) %(objecttype) %(objectsize:disk)' < oids.txt` | Header/size queries `O(1)` per OID with **zero** payload inflation; `--batch-all-objects --unordered` streams in pack-offset order; `n / 2n / 4n` blob size adds `O(1)` to `--batch-check`. | **`covered-at-scale`** — Linux `mega_p1006_cat_file_batch_all_unordered`, 23,915.842 / 12,646.242 ms (exact). |
| **`p1450`** `fsck` | 100k–10M objects (single pack + MIDX + commit-graph + 10k refs + `.gitmodules`), clean and with injected corruption. | `fsck --full`; `fsck --strict`; `fsck --connectivity-only`; `verify-pack -s <pack.idx>` | Single-pass pack verification + bounded delta-base cache `O(pack_bytes + edges)` with bounded RSS; `n / 2n / 4n` pack size scales linearly. | **`covered-at-scale`** — Linux OSS `fsck`, 769,881.338 / 142,291.666 ms (exact). |
| **`p1451`** `fsck-skip-list` | 100k–1M objects with a `fsck.skipList` file containing 1k–50k OIDs to ignore during `fsck`. | `git -c fsck.skipList=skip.txt fsck --full` | `O(log S)` sorted-array or `O(1)` hash-set lookup per checked object (never `O(N * S)` linear scan). | **`missing`** — `fsck.skipList` config/benchmark not yet present in `rgit` |
| **`p5302`** `pack-index` | Large packfile (500 MiB–5 GiB, 500k–10M objects, deep OFS/REF deltas) indexed from raw `.pack` stream. | `index-pack --stdin < repo.pack`; `index-pack --threads=8 <repo.pack>` | `O(pack_bytes / cores)` streaming + parallel delta resolution with bounded RSS; `n / 2n / 4n` pack size scales linearly. | **`small-fixture-only`** — wave18 `syn_p5302_index_pack_stdin`, 97.410 / 66.169 ms (state). |
| **`p5303`** `many-packs` | Repository with 10, 50, 200, and 1,000 separate packfiles (both with and without `multi-pack-index` / MIDX). | `rev-list --objects --all`; `cat-file --batch-check < 10k_oids.txt`; `multi-pack-index write` | Without MIDX: multipack Bloom filter avoids `O(P)` negative `.idx` opens; with MIDX: `O(log N)` single binary search independent of pack count `P`. | **`covered-at-scale`** — wave18 `syn_p5303_many_packs_cat_file`, 16.454 / 14.698 ms (exact). |
| **`p5304`** `prune` | 50k–200k loose objects (half reachable, half unreachable/expired) across all 256 `objects/xx/` fanout shards. | `prune --expire=now`; `prune-packed`; `gc --prune=now` | `O(reachable_objects + loose_objects)` with single reachability mark + 256-shard linear sweep; `n / 2n / 4n` loose objects scales linearly. | **`missing`** — `rgit prune-packed` and `gc --prune` exist, but no loose-object `prune` scaling benchmark at 50k+ loose objects |
| **`p5310`** `pack-bitmaps` | 100k–1.5M commits, 1M–10M objects in single pack; generating `.bitmap` (`repack -adb`) and answering reachability queries. | `repack -adbq`; `rev-list --use-bitmap-index --count --objects --all`; `rev-list --use-bitmap-index --disk-usage --all` | Bitmap queries `O(bitmap_words)` (`O(N / 64)`) with zero commit/tree inflation; `n / 2n / 4n` commit count scales as `O(N / 64)`. | **`small-fixture-only`** — wave18 `syn_p5310_bitmap_count_objects`, 4.739 / 6.755 ms (exact). |
| **`p5311`** `pack-bitmaps-fetch` | Bare server with 100k–1.5M commits + `.bitmap`; client fetches recent 10, 100, and 10k commits (`want` minus `have`). | `fetch origin <tip>` (or `upload-pack` with bitmap subtraction over local/HTTP transport) | `O(bitmap_words + delta_commits)` using EWAH bitmap XOR/AND-NOT subtraction without walking shared history. | **`small-fixture-only`** — `pack_transfer_perf.rs` & `perf_pack_reuse_and_apfs_diff.rs` (<=4k objects); no mega-repo bitmap fetch benchmark |
| **`p5312`** `pack-bitmaps-revs` | 100k–1.5M commits + `.bitmap`; `rev-list --use-bitmap-index` with positive + negative tips (`A..B`, `--all --not <tag>`). | `rev-list --use-bitmap-index --count --objects v6.15..HEAD`; `rev-list --use-bitmap-index --objects --all --not v6.0` | `O(bitmap_words + boundary_trees)` avoiding full tree walk for covered ranges; `n / 2n / 4n` excluded history adds `O(1)` tree reads. | **`small-fixture-only`** — `wave5_perf_cliffs.rs` (`bitmap_listing_does_not_replace_disk_usage`) & `perf_bitmap_clone_diff.rs`; no 1.5M-commit `linux.git` bitmap-rev benchmark |
| **`p5313`** `pack-objects` | 100k–1.5M commits, 1M–10M objects; full pack, incremental pack (`A..B`), with/without `--reuse-delta` and `--use-bitmap-index`. | `pack-objects --stdout --revs --all --use-bitmap-index >/dev/null`; `pack-objects --stdout --revs < range.txt >/dev/null`; `repack -ad` | Verbatim pack reuse `O(reused_bytes)` (zero re-inflation/re-compression); delta search `O(N * window)` with hierarchical planner bounded RSS. | **`covered-at-scale`** — Linux `mega_p5313_pack_objects_range_50`, 2,251.355 / 2,352.271 ms (output differs). |
| **`p5314`** `name-hash` | 100k–1M blobs/trees across deep nested paths (testing pack name-hash v1 vs v2 path-hashing for delta window grouping). | `repack -adf --window=10 --depth=50` (measuring resulting pack size AND wall time) | `O(objects * path_len)` hash computation + `O(objects log objects)` sort; hierarchical MST planner (`ADR-0012`) must stay linear-log with equal or smaller pack size. | **`small-fixture-only`** — wave18 `syn_p5314_repack_adf`, 218.721 / 196.819 ms (state). |
| **`p5315`** `pack-objects-filter` | 100k–1.5M commits, 1M–10M objects (mixed small text + 10 MiB blobs) with `--filter=blob:none`, `--filter=blob:limit=1m`, `--filter=tree:0`. | `pack-objects --stdout --revs --filter=blob:none --all >/dev/null`; `pack-objects --stdout --revs --filter=blob:limit=64k --all >/dev/null` | `O(selected_objects)` skipping filtered blobs without inflating payloads (`objectsize` header-only check); `n / 2n / 4n` filtered blob bytes add `O(1)` CPU. | **`covered-at-scale`** — Linux `mega_p5315_pack_objects_blob_none`, 413.301 / 304.333 ms (output differs). |
| **`p5326`** `multi-pack-bitmaps` | 10–100 packs (1M+ total objects) with `multi-pack-index write --bitmap` and `--preferred-pack`. | `multi-pack-index write --bitmap`; `rev-list --use-bitmap-index --count --objects --all` | MIDX bitmap build `O(objects + bitmap_commits * words)`; queries `O(bitmap_words)` across all packs without per-pack fallback. | **`covered-at-scale`** — wave18 `syn_p5326_midx_bitmap_count`, 4.414 / 4.738 ms (exact). |
| **`p5332`** `multi-pack-reuse` | 5–50 overlapping packs covered by a MIDX + MIDX bitmap (`pack.allowPackReuse=multi`), serving full/partial clones. | `pack-objects --stdout --revs --all --use-bitmap-index >/dev/null` across multi-pack MIDX | `O(reused_pack_bytes)` verbatim multi-pack slice copy across pack boundaries without re-encoding deltas. | **`covered-at-scale`** — wave18 `syn_p5332_multi_pack_reuse`, 16.783 / 23.465 ms (output differs). |
| **`p5333`** `pseudo-merge-bitmaps` | 100k–1.5M commits with 10k–100k branch/tag tips (monorepo/forge server shape), `bitmapPseudoMerge.*` config. | `multi-pack-index write --bitmap` (with pseudo-merges); `rev-list --use-bitmap-index --count --objects <random-tip>` | `O(bitmap_words)` even for un-bitmapped tips via pseudo-merge group coverage (avoiding `O(V)` fallback walks on 10k+ refs). | **`missing`** — Readers validate pseudo-merge framing, but writers omit pseudo-merge bitmaps (`docs/compatibility.md:2945`); zero perf coverage |

---

## 6. Refs / Reftable / Packed-Refs (3 entries)

| `pXXXX` & Topic | Independent Repo Shape | Black-Box Git Command Lines (`git 2.56.1` vs `rgit`) | Target Complexity & `n / 2n / 4n` Invariant | Status & Existing `rgit` Coverage |
| --- | --- | --- | --- | --- |
| **`p1400`** `update-ref` | 10k–100k existing refs (both `files` + `packed-refs` and `reftable`), batching 1k–10k creates, updates, and deletes via `--stdin`. | `update-ref --stdin < 10k_updates.txt`; `pack-refs --all`; `refs migrate --ref-format=reftable` | `files`: `O(batch + packed_refs_size)` single atomic rewrite; `reftable`: `O(batch log batch)` new table append + geometric compaction (never `O(N * batch)`). | **`covered-at-scale`** — wave18 `syn_p1400_update_ref_stdin_files`, 7.818 / 12.576 ms (state). |
| **`p1401`** `ref-store-tombstones` | 50k–100k refs created then 90% deleted across multiple `reftable` layers (tombstone-heavy stack) vs `files` backend. | `for-each-ref refs/heads/active/`; `rev-parse --verify refs/heads/active/tip`; `refs optimize --auto` | Point lookup `O(layers * log(block))`; prefix scan `O(live_in_prefix + tombstones_in_prefix)` with geometric compaction retiring tombstones; `n / 2n / 4n` tombstones outside prefix add `O(1)` work. | **`covered-at-scale`** — wave18 `syn_p1401_reftable_tombstone_scan`, 4.800 / 4.089 ms (exact). |
| **`p6300`** `for-each-ref` | 50k–200k refs (branches, tags, PR refs) in `packed-refs` & `reftable`, querying full list, literal prefix (`refs/tags/v6.*`), `--count=20`, `--sort=-committerdate`, `--contains`, `--merged`. | `for-each-ref`; `for-each-ref refs/tags/`; `for-each-ref --count=20 --sort=-committerdate`; `for-each-ref --format='%(refname) %(objectname) %(ahead-behind:HEAD)'` | Prefix query `O(log R + matches)` in-place binary search; `--count=k` without sort `O(k)`; `--merged`/`--contains` share single `commit-graph` walk `O(R + V_visited)`. | **`covered-at-scale`** — Linux `mega_p6300_for_each_ref_all`, 7.508 / 5.918 ms (exact). |

---

## 7. Transport / Clone / Fetch / Push / Bundle / Fast-Import (8 entries)

| `pXXXX` & Topic | Independent Repo Shape | Black-Box Git Command Lines (`git 2.56.1` vs `rgit`) | Target Complexity & `n / 2n / 4n` Invariant | Status & Existing `rgit` Coverage |
| --- | --- | --- | --- | --- |
| **`p5413`** `connectivity-check` | Receiver with 100k–1.5M commits, 50k–100k existing refs, receiving a small incremental pack (10–100 new commits) over `receive-pack` / `fetch-pack`. | `push <receiver> <small-branch>`; `fetch <origin> <small-branch>` (measuring receiver quarantine connectivity check) | `O(new_objects + boundary_trees)` — must NOT walk all 100k receiver refs or rehash unchanged published subtrees; `n / 2n / 4n` unrelated receiver refs/history add `O(1)` work. | **`covered-at-scale`** — wave18 `syn_p5413_push_one_file`, 48.573 / 25.088 ms (state). |
| **`p5516`** `push-delete-refspec` | Remote with 10k–50k refs (`files` & `reftable`), deleting 1, 100, and 5,000 refs in a single `push --delete` / `:ref` transaction. | `push origin :refs/heads/b0001 ... :refs/heads/b1000`; `push --atomic origin --delete <1000 refs>` | `O(deleted_refs + packed_refs_rewrite)` (single `receive-pack` ref transaction, zero pack generation); `n / 2n / 4n` repo object count adds `O(1)` work. | **`covered-at-scale`** — wave18 `syn_p5516_push_delete_refspecs`, 600.797 / 34.294 ms (state). |
| **`p5550`** `fetch-tags` | Remote with 10k–50k tags + 100k commits; client already up-to-date except for 5 new commits + 5 new tags (auto-tag-following). | `fetch origin`; `fetch --tags origin`; `fetch --no-tags origin` | `O(new_commits + new_tags)` with `commit-graph` reachability check for auto-tag following; `n / 2n / 4n` existing local tags do not cause `O(T²)` ref/peel scans. | **`covered-at-scale`** — wave18 `syn_p5550_fetch_tags`, 73.753 / 21.700 ms (state). |
| **`p5551`** `fetch-rescan` | Client with 10k–100k local refs & 100k+ commits fetching from a remote over Smart HTTP/v2 (`ls-refs` + negotiation + ref update). | `fetch origin main` (no-op and 10-commit incremental over Smart HTTP v2) | `O(negotiation_rounds + matched_refs)` using protocol v2 `ls-refs` ref-prefix filtering (avoiding full 100k-ref advertisement). | **`small-fixture-only`** — `bench_rgit_vs_git.py` (loopback HTTP partial/bundle clone on small repo), `pack_transfer_perf.rs`; no 100k-ref Smart HTTP v2 `fetch` benchmark |
| **`p5552`** `push-hidden-refs` | Server with 50k–100k refs and `receive.hideRefs` / `transfer.hideRefs` hiding 90% of refs (e.g. `refs/pull/`, `refs/internal/`), receiving small push. | `push <server-with-hideRefs> main` | `O(visible_refs + new_objects)` — hidden-ref prefix exclusion skips hidden subtrees without loading or advertising them; `n / 2n / 4n` hidden refs add `O(1)` advertisement bytes. | **`covered-at-scale`** — wave18 `syn_p5552_push_hidden_refs`, 53.163 / 30.489 ms (state). |
| **`p5600`** `partial-clone` | Server with 100k–1.5M commits, 1M+ objects, 50k+ files; client runs `clone --filter=blob:none`, then `checkout` (batched promisor fetch) & `log`. | `clone --filter=blob:none --no-checkout <http-url> <dst>`; `clone --filter=tree:0 <http-url> <dst>` | `O(commits + trees)` for `blob:none` (zero blob transfer); checkout batches missing blobs in `O(1)` round-trips; `n / 2n / 4n` historical blob bytes add `O(1)` clone time. | **`covered-at-scale`** — Linux `mega_p5601_clone_blob_depth`, 323.618 / 232.666 ms (state). |
| **`p5601`** `clone-reference` | Local alternate repo with 100k–1.5M commits (500 MiB–5 GiB pack); `clone --reference <alt>` and `clone --reference <alt> --dissociate`. | `clone --reference <alt> --no-checkout <origin> <dst>`; `clone --reference <alt> --dissociate --no-checkout <origin> <dst>` | With `--reference`: `O(delta_objects + refs)` (zero re-copy of alternate pack); with `--dissociate`: `O(pack_bytes)` single-pass repack. | **`small-fixture-only`** — wave18 `syn_p5601_clone_reference`, 9.073 / 12.615 ms (state). |
| **`p9300`** `fast-import-export` | 10k–100k commits, 10k+ files, 100k–500k marks; piping `fast-export --all` into `fast-import --export-marks`. | `fast-export --all > dump.fi`; `fast-import --done < dump.fi`; round-trip pipe `fast-export --all \| fast-import` | `O(commits + changed_blobs)` streaming with `O(1)` mark table lookup and bounded RSS; `n / 2n / 4n` commits scales linearly without `O(C²)` tree rebuilds. | **`covered-at-scale`** — Linux `mega_p9300_fast_export_100`, 130,282.350 / 25,402.023 ms (output differs). |

---

## 8. Harness, Core Primitives & Legacy Rewrite (4 entries)

| `pXXXX` & Topic | Independent Repo Shape | Black-Box Git Command Lines (`git 2.56.1` vs `rgit`) | Target Complexity & `n / 2n / 4n` Invariant | Status & Existing `rgit` Coverage |
| --- | --- | --- | --- | --- |
| **`p0000`** `perf-lib-sanity` | Minimal 1-commit fixture (C Git's internal `perf-lib.sh` harness self-test). | N/A (harness self-check only) | N/A | **`out-of-scope`** — C Git `t/perf/perf-lib.sh` internal harness test (`rgit` uses `scripts/bench_rgit_vs_git.py`, `scripts/bench_upstream_perf_matrix.py`, and Rust scaling harnesses) |
| **`p0071`** `sort` | C Git internal `test-tool mergesort` microbenchmark on random/presorted lists. | N/A (black-box equivalents covered by `p6300` `for-each-ref --sort` and `p0002`/`p0007` index sorting) | `O(N log N)` worst-case, `O(N)` on presorted input (Rust `slice::sort` drift/timsort). | **`out-of-scope`** — Internal C Git `test-tool` microbenchmark |
| **`p0100`** `globbing` | 50k–100k paths with pathological wildcards (`*a*a*a*b`, `**/foo/**/bar/*.c`, deep `.gitignore` rules). | `check-ignore --stdin < 50k_paths.txt`; `ls-files -- '**/a*b*c*.txt'`; `for-each-ref 'refs/**/*/*'` | `O(path_len * pattern_len)` DP/linear wildmatch (zero exponential backtracking on repeated `*` / `**`); `n / 2n / 4n` wildcard repetitions stay linear/polynomial. | **`covered-at-scale`** — wave18 `syn_p0100_check_ignore_glob`, 11,433.477 / 229.102 ms (exact). |
| **`p7000`** `filter-branch` | Legacy shell-script history rewriter (`git filter-branch --tree-filter` / `--index-filter`). | N/A — refused before alias/plugin dispatch | N/A (`rgit replay` is the native in-memory history rewriter). | **`out-of-scope`** — Explicitly refused per ADR-0007 (`docs/compatibility.md:751`) |

---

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

## Historical Wave 16 coverage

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
