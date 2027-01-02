# Compatibility contract

This is an experimental foundation, not a replacement for daily Git workflows.
Inspection commands never write. Experimental local writes include the
initial [local write slice](#local-writes-experimental) and
[daily workflows](#daily-workflows-experimental) and
[repository maintenance](#repository-maintenance-experimental). See
[decision 0003](decisions/0003-local-write-lifecycle.md). The experimental
connected commands follow
[decision 0006](decisions/0006-transport-execution-trust.md). The CLI launchers
follow [decision 0007](decisions/0007-hardened-external-execution.md).

## Supported commands

| Invocation | Contract |
| --- | --- |
| `rgit -C <directory> rev-parse --show-toplevel` | Absolute worktree root; error for bare repositories. |
| `rgit -C <directory> rev-parse --absolute-git-dir` | Absolute per-worktree Git directory. |
| `rgit -C <directory> rev-parse --is-bare-repository` | `true` or `false`. |
| `rgit rev-parse --is-shallow-repository` | Whether the repository has shallow commit boundaries. |
| `rgit -C <directory> rev-parse --verify <revision>` | One object ID; missing/unborn revisions fail. |
| `rgit -C <directory> cat-file -t <object>` | Object type. |
| `rgit -C <directory> cat-file -s <object>` | Uncompressed object byte length. |
| `rgit -C <directory> cat-file <type> <object>` | Raw bytes for blob/tree/commit/tag, with bounded tag/commit peeling to the requested type. |
| `rgit show-ref [--head] [--heads] [--tags] [--verify] [--hash[=<n>]] [--abbrev[=<n>]] [-d] [-q] [<pattern>...]` | List sorted refs matched by complete trailing components. `--head` includes HEAD even when a pattern filters the other names. `--exclude-existing[=<prefix>]` reads candidate lines on stdin. With `--verify`, match full ref names. `--exists <ref>` tests the stored reference and exits 0 when found, 2 when absent, or 1 on lookup failure. |
| `rgit ls-files [--recurse-submodules] [-c] [-o] [-i] [-m] [-d] [--exclude-standard] [-s] [-u] [-z] [<pathspec>...]` | Select cached, untracked, ignored, modified or deleted paths. Unmerged output includes all conflict stages. Standard excludes use the repository ignore cache. |
| `rgit ls-tree [-r] [-d] [-t] [-l\|--name-only\|--name-status\|--object-only\|--format=<format>] [--abbrev[=<n>]] [--full-name] [--full-tree] [-z] <revision> [<path>...]` | List the immediate entries by default. Optional recursion, directory rows and blob sizes. Tree and gitlink sizes are displayed as a dash. |
| `rgit -C <directory> status [--long\|-s\|--porcelain[=v1\|v2]] [--branch] [-z] [--ignored] [-u[no\|normal\|all]] [--no-renames] [--[no-]ahead-behind] [--[no-]show-stash] [-- <pathspec>...]` | Git's long human format by default (see [status formats](#status-formats-and-pathspecs)), or short and porcelain v1/v2 output with tracked, untracked and ignored groups separately sorted. |
| `rgit -C <directory> diff [--cached/--staged] [--name-only\|--name-status] [-z] [--quiet] [--exit-code] [--cc\|-c] [--compact-summary] [--color-words[=<regex>]]` | Index-to-worktree or HEAD-to-index comparison; default output is a patch. Unmerged paths print Git's combined conflict patch. Quiet implies exit-code; changes exit 1, unchanged exits 0, errors exit 128. |
| `rgit -C <directory> merge-base [-a/--all] <left> <right>` | Best common ancestor(s); no base exits 1 with no output. With two covered tips, plain mode selects the first base in generation order. `--all` lists bases by descending committer date, breaking ties in discovery order. |
| `rgit -C <directory> merge-base --is-ancestor <left> <right>` | No stdout; exits 0 if left is an ancestor of right, 1 otherwise. Errors exit 128. |
| `rgit -C <directory> rev-list [--count] <revisions>...` | List or count selected reachable commits. See [history search](#history-search-and-patch-equivalence). |
| `rgit -C <directory> init [-q] [--bare] [--shared[=<mode>]] [-b/--initial-branch <name>] [--object-format sha1\|sha256] [--ref-format files\|reftable] [<directory>]` | Create a repository; the target directory is created if absent. Never reinitializes: an existing repository exits 128 unchanged. |
| `rgit add [-n] [-N] [-u\|-A] [-f] [--renormalize] [--pathspec-from-file=<file> [--pathspec-file-nul]] [--] [<pathspec>...]` | Stage files or directories selected by [pathspecs](#pathspecs) relative to `-C`. `-N` records new paths as intent-to-add without staging their contents. With no path arguments, `-u` stages tracked changes and `-A` also stages untracked paths throughout the repository. `-f` includes ignored paths. Explicit ignored paths exit 1. `--renormalize` restages tracked paths through the current clean conversion, including CRLF text that `-u` would keep; like C Git it needs a pathspec unless `-u` is given. `--pathspec-from-file` reads one pathspec per line (C-quoted lines are decoded, a CR before LF is dropped; `-` is standard input) or NUL-separated names with `--pathspec-file-nul`, and refuses pathspec arguments, `-p` and empty entries as C Git does. |
| `rgit commit [-q] [-a/--all] [-m <message>...] [--allow-empty]` | Commit the index on HEAD's branch, an unborn branch or a detached HEAD. `-a` also stages tracked modifications and deletions. Without a message, use the configured editor. Prints `[<branch> (root-commit) <abbrev>] <subject>`. |
| `rgit -C <directory> merge [--ff\|--no-ff\|--ff-only] [-s ours] [-X <option>]... [--squash] [--no-commit] [--allow-unrelated-histories] [--log[=<n>]] [-m <message>\|-F <file>] <revision>...` | Integrate commits. The default fast-forwards when possible and otherwise creates a merge. See [merge strategies](#merge-strategies-diff-presentation-and-maintainer-commands-pwr-483). |
| `rgit -C <directory> merge --continue [-m <message>]` / `merge --abort` / `merge --quit` | Commit the resolved index, restore the original checkout, or forget a stopped rgit merge while preserving the index and worktree. `commit` also finalizes a stopped rgit merge, using `MERGE_MSG` when `-m` is omitted. |
| `rgit -C <directory> cherry-pick [--ff] [--empty=(drop\|keep\|stop)] <revision>...` / `revert <revision>...` | Replay explicit commits in argument order or expand revision ranges (`A..B`, `^A B`) in C Git topological order (oldest-first for `cherry-pick`, newest-first for `revert`). Accepts `--continue`, `--skip`, `--abort`, and `--quit`. |
| `rgit -C <directory> rebase [--autosquash] [--onto <newbase>] [--keep-empty] [--empty=(drop\|keep\|stop)] [--update-refs] <upstream> [<branch>]` | Replay the selected branch. `--root [<branch>]` includes the root. Accepts `--continue`, `--skip`, `--quit` and `--abort`. See [rebase options](#rebase-options-and-history-edits-pwr-659) and [empty replays](#empty-replays-pwr-599). |
| `rgit -C <directory> pull --ff-only\|--no-rebase\|--rebase [--[no-]verify-signatures] [<remote-or-url> [<branch>]]` | Fetch the advertised remote branch using the connected transport and integrate its exact fetched commit under the requested policy. |
| `rgit log [-n <count>] [-m\|-c\|--cc] [--oneline\|--format=<format>] [--stat\|--name-only\|--name-status\|-p] [--graph] [<revisions>...] [-- <paths>...]` | Walk reachable commits. Default revision is HEAD. See [history search](#history-search-and-patch-equivalence). |
| `rgit show [-m] [--stat\|--no-patch] [--oneline\|--format=<format>] [<object>...]` | Display a commit, annotated tag and its target, tree, or blob. Accepts `rev:path`. |
| `rgit restore [-S/--staged] [-W/--worktree] [-s/--source <tree-ish>] <paths>...` | Restore selected index entries, worktree leaves, or both. |
| `rgit rm [--cached] [-r] [-f] [-n] [-q] [--sparse] [--ignore-unmatch] <paths>...` | Remove tracked files from the index and, by default, the worktree. |
| `rgit mv [-n] [-f] <source> <destination>` | Move one tracked file or directory and its index entries. `-n` previews the resolved destination and tracked children without acquiring the index lock. |
| `rgit commit --amend [--reset-author] [-q] (--no-edit\|-m <message>...)` | Replace HEAD using the index and the original commit's parents. |
| `rgit tag [-l [<pattern>...]]\|[-d <names>...]\|[-f] [-a\|-s\|-u <keyid>] [-m <message>] <name> [<target>]` | List, delete, and write lightweight, annotated, or signed tags on files and reftable refs. Use `-n[<num>]` to list message lines (one by default, zero for names only). Listing also accepts `-i`, `--format`, `--sort`, `--merged`, `--no-merged`, `--contains`, `--no-contains` and `--points-at`; the filters imply `-l`. See [reference formats](#reference-formats). |
| `rgit remote [-v]\|add\|remove\|rm\|rename\|get-url [--push] [--all]\|set-url\|prune [--dry-run] <name>\|update [--prune] [<name>...]` | Manage repository-local remote definitions and conventional tracking refs on both backends. |
| `rgit remote show [-n] [<name>...]`, `rgit remote set-head <name> (-a\|--auto\|-d\|--delete\|<branch>)`, `rgit remote set-branches [--add] <name> <branch>...` | Report URLs, remote HEAD, tracked, new and stale branches and pull/push configuration in Git's layout; maintain `refs/remotes/<name>/HEAD` on files or reftable refs with a `remote set-head` reflog entry; replace or extend `remote.<name>.fetch` under `config.lock`. |
| `rgit config` | Read the config hierarchy, or edit the selected system, global, local or worktree file. |
| `rgit stash [push\|save\|list\|show\|apply\|pop\|drop\|branch\|clear]` | Save and restore worktree and index snapshots using interoperable files or reftable stash entries. `stash push [-u\|-a] [-k] [-m <msg>] -- <pathspec>...` stashes only the selected paths (see [pathspecs](#pathspecs)). |
| `rgit ls-remote [-o <option>] [-b\|-h\|--branches\|--heads] [-t\|--tags] [--refs] [--symref] [--get-url] [--exit-code] [-q] [--sort=<key>] [<remote-or-url> [<pattern>...]]` | Advertised object IDs and ref names, followed by peeled tag IDs. An unborn HEAD has no object ID and produces no row even with `--symref`. Patterns match trailing path components with glob bytes. Sort keys are `refname`, `version:refname`/`v:refname` and `objectname`, optionally negated; the last key is primary. `--exit-code` exits 2 when nothing matches. `--get-url` prints the configured URL after one `insteadOf` rewrite without connecting. |
| `rgit clone [-q] [--[no-]local] [-o <name>] [--server-option <option>] [--revision <rev>] [--[no-]reject-shallow] [-c <key=value>] [--shared] [--depth <n>\|--shallow-since <date>\|--shallow-exclude <ref>] [--[no-]single-branch] [-b/--branch <name>] [--bare\|--mirror] [--no-checkout] [--no-hardlinks] [--reference <repo>]... [--reference-if-able <repo>]... [--dissociate] [--recurse-submodules\|--recursive] [--[no-]remote-submodules] <url-or-path> [<directory>]` | Fetch the selected history and publish a new directory. A mirror is bare and maps all advertised shared refs to their original names with the mirror fetch refspec. The parent directory must already exist. See [object alternates](#object-alternates-reference-clones-and-atomic-push). `--recurse-submodules` sets `submodule.active=.` and then runs `submodule update --init --recursive`; a pathspec value is not accepted. A tree with gitlinks is checked out with empty module directories. |
| `rgit fetch [--all\|--multiple] [-a\|--append] [-q] [-k] [-f] [--[no-]prune] [-t\|--[no-]tags] [--[no-]write-fetch-head] [-o <option>] [--depth <n>\|--deepen <n>\|--shallow-since <date>\|--shallow-exclude <ref>\|--unshallow] [--update-shallow] [<remote-or-url> [<refspec>...]]` | Refresh tracking refs, import objects, write `FETCH_HEAD` and record fetch reflogs. Depth can change even when the remote tip is unchanged. |
| `rgit repack [-a\|--geometric=<factor>\|--cruft [--cruft-expiration=<approxidate>]] [-d] [-f\|--no-reuse-delta] [-l\|--local] [-b\|--write-bitmap-index] [--write-midx] [--max-pack-size=<n>] [--keep-pack=<name>...] [--[no-]pack-kept-objects]` | Store loose objects in a native pack. Include packed objects with `-a` and retire redundant storage with `-d`. Under `rgit.repackPlanner=auto` (default), full repacks (`-a` / `gc`) run a header-only `O(packs)` bloat pre-check over eligible packs (never inspecting `.keep`, `--keep-pack`, `--keep-largest-pack`, or cruft `.mtimes` packs) and automatically promote bloated packs to the deterministic hierarchical packfile v2 planner ([ADR-0012](decisions/0012-packfile-v2-hierarchical-delta.md)) while keeping healthy repos on fast verified reuse. Set `rgit.repackPlanner=hierarchical` to always run hierarchical planning on full repacks or `legacy` to disable auto-promotion; `-f` / `--no-reuse-delta` and `gc --aggressive` always recompute all deltas from scratch, respecting `pack.threads`, `repack.plannerMemoryLimit` (default `2 GiB`), and `pack.windowMemory`. With alternates, `-a` also copies reachable borrowed objects unless `-l` is given. Geometric mode folds the smallest overlapping packs and unpacked loose objects into one pack. It retains kept packs and cruft packs. Factors start at 2. Bitmap output in geometric mode requires `--write-midx`. `--cruft` packs reachable objects into a normal pack and unreachable objects into a separate cruft pack with a `.mtimes` v1 sidecar, expiring unreachable objects with `mtime <= cutoff` (while rescuing objects transitively reachable from newer kept cruft objects) when `--cruft-expiration` is given. New packs write `.rev` v1 reverse indexes when `pack.writeReverseIndex` is enabled (default `true`). |
| `rgit gc [--auto] [--aggressive] [--prune=<date>\|--no-prune] [--[no-]cruft] [--cruft-expiration=<approxidate>] [--keep-largest-pack] [-q\|--quiet] [--no-detach]` | Consolidate packs, refresh MIDX and reachability bitmaps, expire reflogs, pack refs, and update the commit-graph. Under default `rgit.repackPlanner=auto`, ordinary `gc --no-detach` automatically promotes bloated eligible packs to deterministic hierarchical delta recomputation and records emitted pack checksums in private `objects/info/rgit-repack-planned` so repeated `gc --no-detach` runs stay strictly idempotent on the fast retention/reuse path. `--cruft` (or `gc.cruftPacks=true`) packs unreachable objects into a `.mtimes` v1 cruft pack and expires objects older than `--cruft-expiration` or `--prune`/`gc.pruneExpire`. Ordinary `gc` preserves existing cruft packs. |
| `pack-refs` and `refs optimize` | Files pack tags and previously packed names by default. Support `--all`, `--[no-]prune`, `--auto`, `--[no-]include` and `--[no-]exclude`. Excluded loose overrides retain the previous packed value. Reftable compacts whole layers, with geometric suffix selection in automatic mode. Compaction honors explicit block capacity and validates restart interval bounds. The kernel encoder retains its fixed restart spacing of 16 records. |
| `rgit maintenance run [--auto] [--quiet] [--no-detach] [--task=<task>...]` | Run native GC, commit-graph, loose-object packing, incremental repack, pack-refs, and prefetch tasks. |
| `rgit fast-export [--all] [--signed-tags=<mode>] [<revision>...]`, `rgit fast-import [--force] [--done] [--signed-commits=<mode>] [--signed-tags=<mode>]` | Exchange bounded native fast-import streams with C Git. |
| `rgit commit-graph write --reachable [--changed-paths] [--split[=no-merge\|replace]] [--size-multiple=<n>] [--max-commits=<n>]` | Publish a single commit-graph or a split chain from HEAD and refs, including annotated tags. `--changed-paths` writes version 2 first-parent Bloom filters in new layers. Graphs carry generation data v2 (GDA2/GDO2) unless `commitGraph.generationVersion=1`. |
| `rgit commit-graph verify [--shallow]` | Check every graph file's checksum, layout, generation numbers, corrected commit dates and commit metadata. `--shallow` checks only the tip layer of a chain. |
| `rgit fsck [--[no-]dangling] [--unreachable] [--lost-found] [--name-objects] [--cache] [--no-reflogs] [--connectivity-only] [--[no-]full] [--strict] [--verbose] [--tags] [--root]` | Report corrupt, missing, unreachable and dangling objects and validate repository metadata, the commit-graph, the MIDX and reachability bitmaps. Full scans are the default. As in C Git, an absent object is missing only when reachable and not promised by an object in a `.promisor` pack; a ref naming an absent object reports `<ref>: invalid sha1 pointer`; an unreadable loose ref (`badRefContent`, status 10) or invalid loose name (`badRefName`, status 8) is reported without dropping the roots of the other refs. Blobs that a tree names `.gitmodules` (in any ASCII case) are checked as described in [upstream matrix batch 2](#upstream-matrix-batch-2-pwr-598). |
| `rgit clean (-n\|--dry-run\|-f) [-d] [-x\|-X] [-e <pattern>...] [-q\|--quiet]` | Preview or remove untracked entries with explicit intent. Command-line exclusions take precedence and remain active with `-x`. Scope starts at the `-C` directory. `-q` omits the list of selected or removed paths and still reports errors. |
| `rgit push [-u\|--set-upstream] [--all\|--mirror] [--force] [--force-with-lease[=<ref>[:<expect>]]] [--[no-]force-if-includes] [--delete] [--tags] [--atomic] [<remote-or-url> [<refspec>...]]` | Push branch or tag updates with per-ref results. A leading `+` on a refspec forces that destination alone. Rejected or unacknowledged updates exit 1. `--atomic` updates every ref or none. |
| `rgit help [-a\|--all] [--[no-]verbose] [--[no-]aliases] [-g\|--guides] [-c\|--config] [--user-interfaces\|--developer-interfaces] [<command>\|<guide>]` | Built-in top-level usage, categorized command listings aligned with `list-cmds`, built-in concept guides, sorted config keys, and per-command help. External viewers (`-m`/`--man`, `-w`/`--web`, `-i`/`--info`) are explicitly refused per ADR-0007. |
| `rgit scalar [-C <dir>] [-c <k>=<v>] clone\|list\|register\|unregister\|reconfigure\|diagnose\|delete\|run\|version\|help` | Native monorepo enlistment manager with cone sparse-checkout, single-lock atomic config publication, `scalar.repo` registration, fail-closed non-symlink-following deletion, and native maintenance tasks without OS background schedulers (ADR-0003, ADR-0007). |
| `rgit url-parse [-c <component>] [--] <url>...` | Validate Git URLs (explicit `scheme://` and SCP-like `[user@]host:path`) and extract normalized `scheme`, `user`, `password`, `host`, `port`, or `path` components matching C Git 2.56.0 byte-for-byte. |

`-C` accepts one directory. A rev-parse invocation can combine queries. Other
commands/options fail explicitly. JSON output and full Git
revision/config compatibility are outside this contract.
Argument errors exit 2; operation errors exit 128. Diagnostic prose differs from
C Git. A closed output pipe ends without a panic.

## Reference formats

`for-each-ref`, `refs list`, `branch --format` and `tag --format` share one engine in
`rgit-core`. A format is literal text with `%%`, `%xNN` and `%(atom)`
placeholders. Supported atoms:

- Names: `refname`, `symref`, `upstream` and `push`, each with `:short`,
  `:lstrip=<n>`, `:strip=<n>` or `:rstrip=<n>`. Negative counts keep that
  many components from the other end. `:short` uses the shortest
  unambiguous name; with `core.warnAmbiguousRefs` (the default) every other
  expansion must be absent.
- Tracking: `upstream:remotename`, `upstream:remoteref`, `upstream:track`,
  `upstream:track,nobracket`, `upstream:trackshort`, and the same options for
  `push`. Upstreams come from `branch.<name>.remote` and `.merge` through the
  fetch refspec. Push destinations follow `branch.<name>.pushRemote`,
  `remote.pushDefault`, the branch remote and then `origin`, with
  `push.default` modes `nothing`, `current`, `matching`, `upstream` and
  `simple`, and explicit `remote.<name>.push` mappings.
- `HEAD`, `objectname[:short[=<n>]]`, `objecttype`, `objectsize[:disk]`,
  `tree`, `parent`, `numparent`, `object`, `type`, `tag`, `raw[:size]`.
- People: `author`, `committer`, `tagger` and `creator`, with `name`,
  `email[:trim|localpart]` and `date[:<format>]` suffixes. Dates accept the
  `log --date` formats.
- Messages: `subject`, `body`, `contents[:subject|body|signature|size|lines=<n>]`
  and `trailers[:only|unfold|key=<key>|keyonly|valueonly|separator=<s>|key_value_separator=<s>]`.
- Structure: `%(if[:equals=<v>|notequals=<v>])...%(then)...[%(else)...]%(end)`
  and `%(align:<width>[,left|middle|right])...%(end)`. A plain `%(if)` is true
  when the test renders any non-whitespace byte.
- A `*` prefix evaluates an object atom against a tag's fully peeled object.
- `%(color:...)` renders nothing; reference listings are uncolored.

`--merged` and `--contains` keep refs that are reachable from, or contain,
at least one named commit. `--no-merged` and `--no-contains` reject refs
matching any named commit. These filters peel tags and skip refs that do not
resolve to commits. `--points-at` matches a ref or any tag it peels through.
`--sort` keys are atoms, optionally `-` for descending and `version:` or `v:`
for numeric-aware comparison; the last key is primary and refname breaks
ties. Digits after a leading zero compare as a fraction, so `v1.009` sorts
before `v1.09` and `v1.9`. Dates, sizes and parent counts sort numerically.
`--ignore-case` (`-i` for `branch` and `tag`) folds ASCII case for sorting and
for patterns that match a whole name. A pattern that names a directory of
refs keeps its case. Use
`%(ahead-behind:<base>)` for the two commit counts and `%(worktreepath)`
for a checked-out branch. Divergence and upstream or push tracking counts
share a generation-ordered walk across distinct pairs. Invalid commit-graph
checksums, malformed graphs and generation mismatches fall back to commit
objects. Tracking atoms in conditional arms run only for the chosen arm,
so rgit can omit a Git diagnostic about an invalid, unused upstream.
With `--count`, only
output rows need counts unless a sort key uses them. Git's non-commit
diagnostics still cover all selected refs. `%(describe)` supports `:tags[=<bool>]`,
`:abbrev=<n>`, `:match=<pattern>`, and `:exclude=<pattern>` with tag/walk
caching across refs. Mailmap options (`:mailmap`, including combinations with
`:trim` and `:localpart`) are supported on author, committer, and tagger name
and email atoms across `for-each-ref`, `refs list`, `branch --format`, and
`tag --format`.

`refs list` and `for-each-ref` accept patterns from `--stdin`, repeated
`--exclude`, and `--include-root-refs`. `--start-after=<ref>` resumes in
refname order and conflicts with patterns, stdin and custom sorting.
`--shell`, `--perl`, `--python` and `--tcl` quote top-level substitutions.
`--omit-empty` skips empty rows, including in `branch --format`.

As in C Git, `%(symref)` names the end of a symbolic chain, not its first
hop, and `%(HEAD)` marks the branch that the chain from `HEAD` ends at. The
plain `branch` listing does the same for its `*` marker and its `->` target.
A symbolic reference whose chain ends at a missing name or loops is left
out of `for-each-ref`, `show-ref` and `branch` listings and of
`branch --format` and `tag --format` (PWR-917). A plain `tag -l` still
refuses a repository that holds one, where C Git lists the other tags.
When `HEAD` names a branch that is itself symbolic, `status`,
`branch --show-current` and `log` decorations still report the first hop,
where C Git reports the end of the chain.

A listing that read `packed-refs` before another process packed and pruned
loose references reports each of them with the value the newer
`packed-refs` holds. It never falls back to the older packed value that the
pruned loose file had replaced (PWR-917). A reference that the newer file
lacks was deleted, and the listing leaves it out.

A listing limited to literal prefixes reads only those references. A
`packed-refs` file that declares name order is searched in place, so damage
in lines outside the prefixes goes unreported. Resolving a revision by name
searches such a file the same way. `fsck` reads every line.

## Checkout, branch and revision aliases

`checkout`, `branch`, `merge` and `stash push` accept `-q` or `--quiet`
(PWR-1039). Quiet mode suppresses routine progress and success messages.
Requested branch listings, `--show-current` and diagnostics remain visible.
With or without `-q`, a targetless merge uses every `branch.<name>.merge`
entry in the effective configuration. The selected remote's fetch mappings
resolve the destinations. A local remote (`.`) uses each source directly.
An unresolved head stops the merge before any branch moves.

| Invocation | Contract |
| --- | --- |
| `checkout <branch>`, `checkout -b <name> [<start>]`, `checkout -B <name> [<start>]`, `checkout --detach [<revision>]` | Switch between branches and detached commits. A unique remote fetch mapping can create a local tracking branch. Refuse conflicting edits unless forced. Branch checkout replaces ignored regular files by default (also `--overwrite-ignore`). `--no-overwrite-ignore` protects them. Other untracked obstructions are preserved even with force. |
| `checkout --orphan <new-branch> [<start-point>]`, `switch --orphan <new-branch>`, `switch -f\|--discard-changes` | Point HEAD at an unborn branch. See [orphan branches](#orphan-branches-pwr-599). |
| `checkout [<revision>] -- <paths>...`, `checkout --ours\|--theirs -- <paths>...` | Restore the selected worktree paths from the index, a conflict stage, or a tree. Explicit tree checkout stages the selected entries. Conflict-side checkout preserves the index stages. `-m` recreates the conflict. `--conflict=merge\|diff3\|zdiff3` selects its marker style. |
| `branch [-a\|-r] [-v\|-vv] [--list] [-i] [--format=<format>] [--sort=<key>...] [--merged [<commit>]] [--no-merged [<commit>]] [--contains [<commit>]] [--no-contains [<commit>]] [--points-at <object>] [<pattern>...]` | List matching branches with optional upstream status and bounded ancestry filters. `--format`, `--sort`, `--points-at`, `--no-contains`, `-i` and combined filters use the [reference format](#reference-formats) engine; a detached HEAD row always comes first. `-v` and `-vv` combine with every filter and sort: the engine selects and orders the rows and the verbose renderer aligns them, adds `[ahead N, behind M]` or `[gone]` (with the upstream name under `-vv`) and the subject, as C Git does. Colored verbose names are padded inside the color span; the upstream name is blue. `color.branch.<slot>` overrides are not read. `--show-current` prints the attached branch name. |
| `branch [--track[=direct\|inherit]\|--no-track] <name> [<start>]` | Resolve upstream configuration before creating the branch. The ref publishes before the config rename, so interruption can leave a branch without its tracking settings. |
| `branch [-r] -d\|-D <name>...` | Report the deleted tip and remove local branch settings. With `-r`, delete the remote-tracking ref only. |
| `branch -u <upstream> [<branch>]`, `branch --unset-upstream [<branch>]` | Replace or remove the repository-local tracking configuration through one `config.lock` publication. |
| `branch -c\|-C\|--copy [<old>] <new>`, `branch -m\|-M [<old>] <new>` | Copy or rename a branch with its reflog and `branch.<old>.*` settings. See [branch copies](#config-queries-branch-copies-worktree-extensions-and-diff-checks-pwr-508). |
| `branch --edit-description [<branch>]` | Edit `branch.<name>.description` in the configured editor. |

### Packed writes and fast-forward integration (PWR-794)

Write operations share an object reader across paths. A point lookup checks
the pack header and trailer against the index, validates the selected record
and reconstructs its object ID. Ingest, quarantine, `verify-pack` and full
`fsck` still verify the whole pack. See the index cache rules below.

A fast-forward can use the target tree directly. `pull --ff-only` checks
operation and index state before fetching. Once the target is known,
it checks affected paths against the fetched tree. Unrelated attribute
rules do not require running a driver.
A projected file requiring unsupported conversion still blocks checkout.

### Narrow staging and cached commits (PWR-918)

Ordinary add can borrow plain stage-zero v2 records from the validated
index, including their native path bytes. It merges sorted edits with the
original records, clears racy sizes and rebuilds the extension area. Small
equal-width changes reuse the input allocation after byte comparison under
the lock. A change in record length or a large batch uses a sequential
output buffer. Split, sparse and extended entries, resolve-undo records,
untracked-cache policy and commit path projections retain owned decoding.

On APFS a full scan can retain one stat-match flag per index position
instead of retaining every directory's file metadata. Exact path lookup,
generation, baseline eligibility, stat, attributes and filters still gate
reuse. A missing observation falls back to anchored inspection.

### Cache-tree preservation (PWR-1000)

For ordinary checksummed indexes, directory identity comes from the
`TREE` extension. Git stores an entry count and an object ID per valid
directory. The writer derives directory ranges from staged paths and checks
the counts, descendant validity and tree availability. A missing tree or
invalid child requires rebuilding the affected directory and its ancestors.
Conflicts prevent publication. An omitted checksum prevents direct reuse.
Loose objects follow the active `core.fsync` policy.

A whole-tree checkout, reset or read-tree can seed the cache from the
source trees. Staging a different mode, path, object ID or conflict stage
invalidates the affected ancestors. Stat changes alone preserve the cache.
Unchanged directories can therefore keep historical tree modes such as
`100664`, which the flat index represents as `100644`. Rebuilding such a
directory uses the canonical mode, as in Git. A patch introducing a new
`100664` file cannot recover its original mode from the staged rows.

After publishing objects, ordinary commit and write-tree can refresh
`TREE` under `index.lock` if the original index bytes still match.
Ordinary commit releases its reference locks before this optional index
publication. A competing writer can prevent the refresh. A fully valid
cache needs no index lock. When loose-object syncing is enabled, commit
verifies and syncs distinct cached loose trees in bounded batches. Commit
with selected paths keeps the committed projection separate from the
published index.

### Index reuse during add and commit (PWR-858)

For a stage-zero index, `add` looks up paths in index order. A narrow
replacement in a large v2 index can reuse unchanged records after validating
the original image. It re-encodes racy rows whose size must be cleared,
rebuilds the extension area and checksums the complete result. The original
bytes remain intact until comparison under the index lock.

On macOS a complete bulk directory enumeration can supply both names and
stat observations. The [APFS generation checks](decisions/0010-apfs-mmap-detection.md)
still apply. Tracked regular files with no conversion can be hashed in
chunks below the configured packing threshold. This leaves the choice
of loose or packed storage unchanged.

For large batches, `commit` groups duplicate staged IDs during pack ordering
and keeps the first index position for error reporting. It checks each distinct
blob outside reused subtrees and reconstructs tree IDs from staged entries.

### Commit in repositories with loose history (PWR-881)

Commit checks known object IDs through anchored paths. It can skip absent
fanout directories, but does not enumerate their contents to build a filter
for a single commit. A packed miss still retries a skipped loose lookup.
Work still depends on the staged entries, distinct trees and pack catalog.

Existing loose trees are verified and synced in bounded groups before
publishing new objects. Each file and touched directory retains its
durability barrier. Active failpoints keep the serial order.

### Partial pack reuse during push (PWR-919)

The sender plans selected records in physical pack order. Offset deltas
use an exact record start in that pack and can only reuse a base already
written to the output. A forward reference waits for its base. A missing
or unusable dependency still requires reconstruction or a fresh encoding.
A bitmap over a single indexed pack must agree with every object ID and
offset in its forward index. For one potentially loose tip, bitmap
validation can overlap the bounded local selection walk. A malformed
bitmap still aborts the transfer before staging.

An incremental local push or fetch compares each new snapshot with the
snapshots of its protected common tips. A protected tip is a commit the
receiver already published under a ref. For a push it is the old value of
an updated branch, checked again under the ref lock, or a ref held under
its lock. For a fetch it is a local tip offered to the peer. A tree entry
with the same name, kind and object ID as a protected tip's tree at the
same path is accepted without reading the object again. The receiver
published that object and its closure with the tip. Like C Git's
connectivity check, the transfer does not rehash an unchanged published
snapshot, so earlier damage inside one is left for `fsck` to report. The
comparison uses at most eight tips and keeps at most 4 MiB of their
decoded trees. A larger tree is compared but not kept.

Every other object the update names keeps its full check. New commits
and trees are read and hashed. A blob the sender omitted is hashed again
unless a protected tip holds it under the same path, so a moved or
restored blob, and anything outside those tips, is still authenticated
before refs are published. Filtered transfers, shallow pushes, and shallow
fetches whose boundary set changes or has missing boundary commits do not
use the comparison; an incremental fetch whose persisted shallow boundaries
are present locally and unchanged keeps the comparison while enforcing its
shallow boundaries.

A local sender leaves out trees and blobs the receiver already stores.
The receiver may store such an object without its closure, for example
after an interrupted transfer by another tool. Validation then finds a
dependency in neither the pack nor the receiver. Nothing has been
published at that point. The transfer selects again by reachability from
the receiver's refs alone, as C Git does, and validates the new pack. A
damaged stored copy is a different error and is still refused when the
update relies on it. When the pack carries its own valid copy the
transfer succeeds, as with C Git. The damaged loose file remains, and
rgit still reads a loose copy before a packed one.

A local push forked from another branch or tag of the receiver holds that
ref's lock while it validates, for up to eight direct refs under
`refs/heads/` or `refs/tags/`, loose or packed. An annotated tag protects
the commit it names. A packed ref is pinned only when its directory
already exists. A ref locked by another writer is not pinned and its lock
is never removed. The push then checks the history behind that ref
itself. Reftable receivers pin no refs.

Receiver reads keep bounded index pages for the first 1,024 objects.
A longer walk may load whole index tables and share them with parallel
readers. Those readers read small pack windows independently. On Unix,
workers that share positional indexes may also share up to 16 MiB of
decoded offset bases and 8 MiB of intermediate deltas per catalog
generation. Workers interleave small batches from four regions of the
pack. On a wide tree walk, local readers can prefetch up to 128 trees of
at most 32 KiB each. The walk consumes results in discovery order and
retries failed or oversized reads with the ordinary reader. Quarantine
caches at most 16,777,216 same-kind edges for cycle detection and replays
uncached rows from the verified pack or the receiver.

### Staging and initial local push (PWR-851)

An invalid cache-tree parent can retain valid children. Uncached regular
files stream through verified compression during `add`. Without cache-tree
reuse, `commit` checks each distinct staged blob header before publishing
objects.

A local push may select a delta without its original packed base. Private
staging can write the first selected object in full and reuse subsequent
deltas against that object. The receiver checks object IDs, types, limits
and connectivity before publishing the pack.

### Reusing unchanged trees (PWR-830)

Branch checkout and merge can reconstruct directory IDs from stage-zero
names, modes and object IDs. A match with the commit root lets the index
supply unchanged subtrees. A different root falls back to the commit walk
so staged edits still participate in overlap checks. Merge reuses tree
objects from either parent. A short first-parent path can prove a
fast-forward in complete history. An inconclusive search or a shallow
boundary uses the existing graph calculation.

Unchanged packed trees and plain blobs used only for cleanliness checks
need a matching pack record type. Their payloads need not be inflated.
The worktree check hashes the actual file bytes, including under lock
where the operation requires a second check. Loose trees still undergo
verification and sync. Files projected into the worktree still require
the full blob read. A complete incremental local fetch whose target is
already local still compares the target's snapshot with a published
common tip and authenticates what differs (PWR-919).

### Incremental integration and transfer (PWR-849)

Fast-forward-only pull of an existing tracking branch preserves unrelated
local edits, as does a clean two-head merge with a complete worktree.
A complete repository pulling an untracked source keeps the full
preflight. An overlapping worktree edit
still blocks checkout. The fetch can publish tracking refs and
`FETCH_HEAD` before an integration refusal. A non-fast-forward merge
still requires the index to match HEAD. Replay, conflicted merges and
squash merges retain their full cleanliness checks.

For tracked files with forced text conversion, checkout, stash and apply
accept an exact copy of the indexed CRLF or mixed-ending blob even when
current attributes would normalize it on add (PWR-878). Other worktree
bytes still undergo clean conversion. Explicit renormalization is unchanged.

When every parent path from HEAD reaches the incoming tip's linear
prefix, the nearest hit to that tip is the unique merge base. An
inconclusive bounded walk falls back to the full graph. Shallow
repositories always use the boundary-aware graph.

Incremental transfer still verifies the complete snapshot at common
tips. Existing packed blobs can be hashed in chunks, including the
final copy and literal instructions of offset deltas. Intermediate
delta bases can still require their full payload. The receiver checks
the record CRC when present, zlib framing, type, size and object ID.

### Checkout and switch selection (PWR-662)

A single local branch takes precedence over a file of the same name.
`checkout -- <path>` selects the index path. With multiple operands,
`checkout <tree> -- <paths>...` resolves a first operand that could name
either a file or a tree. Without a tree, checkout restores from the index.
`checkout HEAD` keeps the current attachment. An explicit checkout can
leave a detached HEAD whose commit is missing when the index already
matches the destination. The original HEAD still participates in the
compare-and-swap.

Tree checkout defaults to `--overlay`. With `--no-overlay`, selected tracked
paths missing from the source tree are removed from the worktree and index.
Untracked files are preserved. For an unmerged path, `--no-overlay` with
`--ours` or `--theirs` removes the worktree file if that stage is absent.

Both commands honor `--guess`, `--no-guess`, `checkout.guess` and
`checkout.defaultRemote`. A guessed remote branch that also names a file
requires disambiguation in checkout. When creating a branch, `-t` or
`--track[=direct]` sets the upstream using the selected branch and its
fetch mapping. `--track=inherit` copies a single configured upstream,
`--no-track` suppresses automatic tracking and `branch.autoSetupMerge`
controls the default. `switch -d` detaches and `switch -C` creates or resets
a branch. `switch --ignore-other-worktrees` allows selecting an existing
branch already checked out elsewhere without altering the other worktree.

Branch `checkout -m` and `switch -m` carry local edits (both unstaged and
staged) across a branch change. Clean three-way text merges stay unstaged with
the destination blob at stage 0. Overlapping text edits write conflict markers
and record stages 1, 2 and 3. Delete/modify conflicts record stages 1 and 3
(preserving the local file when the destination deletes it) or stages 1 and 2
(checking out the destination file when local deleted it). Binary conflicts
record stages 1, 2 and 3 while leaving the destination binary uncorrupted in
the worktree. The checkout journal saves the physical merge result (including
preserved delete/modify files) for crash replay. Edits requiring conversion or
non-regular mode changes can still be refused. There is no automatic backup
stash. Branch checkout and switch exit 1 for a preflight refusal to
overwrite local changes or untracked paths. Other failures, including an
identity change during publication, remain fatal. Diagnostics can differ.

After removing tracked leaves, the checkout plan prunes observed empty
ancestors from the bottom up (PWR-1069, PWR-1072). It rechecks directory
identity, uses nonrecursive removal and keeps directories with ignored or
untracked entries. Destination gitlinks keep their directories. A permission
denial during optional removal leaves the empty directory in place and
checkout continues. A directory-to-file replacement that would remove the
invocation directory fails before publication. This protection extends to
the effective `-C` directory and its ancestors even where Git allows the
replacement.

Checkout, switch and merge project trees without an aggregate blob-byte
limit (PWR-887). Planning retains path, mode, identity and size information.
Plain local loose blobs, direct pack records and offset deltas stream into
private files. Alternate stores, replacement objects, reference deltas,
conversions and verified copy-on-write donors can require a file-sized
buffer. Existing per-object, conversion, patch and index limits still apply.
Filtered checkout can use temporary disk space proportional to the physical
images needed for recovery.

For a large local fast-forward, preflight deduplicates eligible blob IDs
and orders verification by pack and offset. Each of up to eight readers
can cache 32 MiB of verified regular file data for publication. A file
over 128 KiB streams again. The limits bound this cache only. On macOS
the descriptor limit controls the temporary file batch size. Each file
still receives a barrier before the volume flush and rename. The writer
syncs each affected directory in the batch before index publication.
A failed or interrupted batch can leave some worktree paths updated.
The integration journal and recovery procedure are unchanged.

### Orphan branches (PWR-599)

`checkout --orphan <name> [<start-point>]` points HEAD at the unborn branch
`refs/heads/<name>`. Without a start point the index and worktree are left
exactly as they are; with one, the start point is projected like a detached
checkout (local changes carry over unless they conflict). `switch --orphan
<name>` removes the tracked files and index entries that HEAD records, keeps
untracked files and staged new files, and refuses local changes it would lose
unless `-f`/`--discard-changes` is given; it takes no start point. Both refuse
an existing or invalid branch name before any write, write no reflog entry
(the branch has no object yet), print C Git's `Switched to a new branch` line
and support files and reftable. Both publish through the checkout journal, so
an interrupted projection is completed by the next `checkout` or orphan
`switch`. A refused overwrite exits 1. Removing tracked files prunes
empty ancestors under the same rules as a branch switch.

### Apply options (PWR-658)

`apply` emits `--stat`, `--numstat` and `--summary` in that order. Reports and
`--check` are read-only unless paired with `--apply`. `--allow-empty` accepts
input with no patches. `--recount` derives hunk sizes from the body.
`--binary` and `--allow-binary-replacement` are accepted for compatibility.
`apply` reads stdin and named files in 8 MiB batches, retaining a partial
Git file section across reads (PWR-1097). The aggregate input and the
transaction's retained file images each have a separate 1 GiB limit.
Each preimage or postimage is limited to 256 MiB. A binary section may use
768 MiB for both directions and base85 framing. Text sections retain the
128 MiB and one-million-line limits, including an unterminated final line.
Traditional unified diffs without Git headers share one section. File and
hunk records share a one-million-record limit. Mail input stays at 128 MiB.

Unified patches may contain NUL in hunk body bytes and in source text
after the closing `@@` of a hunk header (PWR-1104). Paths, range fields
and other framing still reject NUL. If either image contains NUL in its
first 8,000 bytes, the patch must supply full old and new object IDs
matching the preimage and the reconstructed postimage. An absent endpoint
uses the full zero ID. Preflight checks both before publication, including
for reversed patches. Patch limits and preservation of unaffected
cache-tree entries are unchanged.

`apply --include=<pattern>` and `--exclude=<pattern>` select whole file
patches in argument order (PWR-1073). The first match wins. An unmatched
file is selected only when there is no inclusion rule. Matching uses the
destination path, or the source for a deletion, after reversal, stripping
and `--directory`. Parsing limits cover all input. Checks, reports and
writes operate on the selection. Recovery finishes the recorded selection
before reading new input. Unknown options and missing filter arguments
exit 129.

Like C Git, `apply` without `--index`, `--cached` or `-N` does not open the
index. A missing, damaged, unmerged or sparse index does not matter, and
attributes that exist only in the index are ignored. The index is read only
for a gitlink patch, for `--reject`, and when an attribute or setting can
convert a touched file (PWR-1001).
A patch that changes `.gitattributes` writes its files under the rules that
held before it. This matches Git when it verifies file contents. With a clean
stat match, Git can first load directory attributes after deleting them and
write LF instead of CRLF. The rgit result is independent of index age.
After reading patch input, rgit reopens
the repository and refuses changes to the common directory or worktree.
On Unix, bulk publication stages new directories in batches sized for the
descriptor limit. Cleanup checks the identities of the private directory
and the entries created inside it before removing them.

On Windows or with `core.fileMode=false`, a regular file's worktree
executable bit cannot block `apply` or its reverse. `--index` takes the
preimage mode from the index and still checks the worktree contents and
file type. Both `--index` and `--cached` record the patch's new mode.
The recovery journal uses the physical worktree mode, always `100644` for
regular files on Windows.

If a file blocks a parent directory needed by a patch, rgit refuses the
whole patch before writing. Git for Windows 2.56.1.windows.2 can instead
report success and apply only the unobstructed changes.

PWR-713 adds `--unidiff-zero` for hunks without surrounding context.
A bare newline can stand for an empty context line. With `--whitespace=fix`,
trailing whitespace differences can match after repair when `blank-at-eol`
is enabled. Exact matches retain the original context.

`--build-fake-ancestor=<file>` writes a separate stage-zero index through
the interchange file lock. It resolves abbreviated preimage blob IDs, uses
the current index for pure mode changes and renames without IDs, and skips
creations. Missing preimages fail before publication. It does not apply the
patch unless combined with `--apply`.

`--ignore-whitespace` and `--ignore-space-change` match runs of whitespace
while preserving context bytes. `apply.ignoreWhitespace=change` enables the
same behavior. `--no-ignore-whitespace` disables it. `--inaccurate-eof` handles
missing end-of-file markers. A marker must occupy a separate line.
The same text in an added line is ordinary file content.
`--whitespace=warn|nowarn|error|error-all|fix|strip`
overrides `apply.whitespace`. Rules come from `core.whitespace`. Per-path
whitespace attributes and exact warning text for every combination are
outside this matrix.

Paths are decoded and checked before stripping components. `--directory`
prefixes the stripped paths. Reports and writes both restrict patches to the
current worktree subdirectory. Rename cycles exchange original images, even
when each destination is another move's source. Rgit refuses unsafe components,
symlinked parents (also with `--index`), unsupported conversions and other
occupied destinations.
An unmatched text hunk or binary preimage exits 1. Some other refusals exit
128 where Git exits 1. `-N` records new paths as intent-to-add unless
`--index` or `--cached` selects ordinary staging.
`--reject` applies matching text hunks, publishes rejected hunks as a
worktree-only `.rej` file through the apply journal, preserves the original
index and exits 1. An occupied
or tracked reject destination, a rejected creation, deletion or rename, or
combining rejects with three-way application fails before publication.

### apply --3way (PWR-599)

`apply -3`/`--3way` implies `--index` unless `--cached` is given. For each
modified file whose `index` line names a preimage blob in the object database,
rgit applies the patch to that blob and merges the result into the index
content with `ours`, `base` and `theirs` labels and `merge.conflictStyle`.
New files and deletions, and files whose preimage blob is missing or whose
patch has no `index` line, are applied directly, with C Git's `Falling back to
direct application...` (and `repository lacks the necessary blob`) lines.
Each merged file reports `Applied patch to '<path>' cleanly.` or `with
conflicts.`; conflicts record stages 1-3, list `U <path>` and exit 1, and
`--check` reports without writing the index or worktree. Modified paths must be
in the index, and with the worktree they must match it. The whole patch is
planned before the first write; publication uses the apply journal, so an
interrupted apply is completed by the next `apply`. Differences: a patch that
cannot be applied exits 128 with rgit's diagnostic, where C Git exits 1 after
per-hunk `error:` lines; `-c merge.conflictStyle` on the command line is not
read (repository configuration is).

`@{u}` and `@{upstream}` resolve the configured upstream of the current or
named branch. Remote upstreams use the configured fetch refspec. `@{-N}`
reads checkout messages from the HEAD reflog in either ref store. Checkout,
switch, merge, branch rename and deletion accept `-` for the previous
checkout. As in C Git, `rev-parse` resolves `@{-1}`, passes a bare `-`
through as an option and rejects `--verify -` without a revision.

Checkout and `commit -a` record pending index or worktree publication in
the per-worktree Git directory. A subsequent checkout replays a pending
checkout before performing another request. `commit -a` publishes the saved
index if the commit was published, or retries staging when HEAD still holds
the expected old value. Recovery compares the observed images to the journal
and refuses unrelated edits. After a process interruption, remove stale locks
only after confirming their owner has exited. Reftable checkout covers main
and linked worktrees. Checkout and switch report tracked edits carried to
the destination as a status letter and path. Path checkout accepts
[pathspecs](#pathspecs). Explicit ignored add operands refuse the whole
command.

## Worktree, reference, history and pack reads (Wave 21, PWR-1287–PWR-1292)

- `checkout` and `switch` probe live reflink support before reading donor
  indexes. The donor policy for `reset` and `worktree` is unchanged. On Linux,
  `status` and an unrestricted root `ls-files -o --exclude-standard` share a
  parallel directory walk. Tracked worktree diffs skip worktree ignore file
  contents but still check root entry types. The shortcut that returns a
  proven clean diff before loading attributes is disabled on macOS.
- `for-each-ref` batches unconditional object headers from 16 rows, respects
  `--count`, evaluates conditional fields on demand and reports missing
  objects required by the format. Indexed reftable lookups cache immutable
  blocks. Bounded pages use 16 KiB read-ahead and a single common layer can
  stream live names. Automatic append-only reflog updates skip prior log
  searches. Deletions still inspect prior log keys and case-folded writes
  still scan the namespace under lock. Pruning checks headers, footer CRCs,
  section positions and stack ranges under lock without decoding records.
- The fast parsers for `log` and `rev-list` handle numeric limits (`-N`),
  `--no-abbrev` and `--no-renames`. The last flag is a no-op for `rev-list`.
  Counts deduplicate equal tips and graph walks allocate bitsets by touched
  block. `merge-tree` shares its reader across base selection and traversal.
  `last-modified` checks changed-path Bloom filters for active paths across
  directories and bounds retained trees. On Unix, eligible packed history
  queries can prefetch the first page in parallel.
- Unix pack scans use up to eight readers. Sparse ref and tree listings
  can use 512-byte or 8 KiB windows. For packs with at least 131,072 records
  and 16 MiB of data, parallel `cat-file --batch-all-objects` header scans
  decode 4,096 records per chunk. `pack-objects --stdout` can reuse verified
  snapshots of packs up to 4 MiB and combine validated disjoint packs
  covered by a multi-pack index.

## Linux history queries (PWR-1070, PWR-1073, PWR-1074)

- `blame --reverse A..B` inverts the relevant parent edges down to the
  generation of A. With `--first-parent`, an unindexed tip follows only
  first-parent edges even above a stale graph. `name-rev --tags --annotate-stdin` resumes one shared
  traversal when later input needs older commits. `--stdin` is the
  deprecated spelling and prints the Git 2.56 warning. Without generation
  data, streaming annotation has no safe timestamp cutoff.
- `describe --tags --match=<pattern>` can count distant ancestors by graph
  position, with object coverage checks. A short object search can finish
  before loading a large graph or walking an unindexed history above a
  small graph.
- Small unfiltered `log -n` pages at one named tip can skip a large
  commit-graph, including with `--decorate-refs`, `--pretty=raw` and
  `--date=format:<format>`. `--date-order` uses generation data checked at visited rows.
  Sparse pack index lookups avoid scanning the full name table. With
  fully peeled packed tags and no replacements or name filters, `describe`
  looks up candidates by peeled ID, opening tags for ties and the winner.
- With a requested diff, `log -m` compares a merge separately with each
  parent. `-S`, `-G` and `--find-object` check the parent comparisons
  before counting a merge against the page limit. Only matching comparisons
  get sections. An unfiltered merge with
  no changes retains one header. The count limit applies to commits and
  filtered decorations repeat on every section. `--first-parent` restricts
  the comparison to the first parent. The last of `-m`, `-c` (combined)
  and `--cc` (dense combined) selects the merge format. Combined log
  output computes `--dirstat` against the first parent and preserves
  the combined patch when requested.

## Linux merges, staging and history (PWR-1081–PWR-1087)

- With a single base, `merge-tree --write-tree` reuses a subtree ID when
  the sides agree or one matches the base. Rename detection can reopen
  changed branches and directory moves can reopen an unchanged destination.
  A nested addition follows the nearest established directory move.
  Multiple best bases still use the virtual-base fold. In a synthetic
  conflict involving a directory move, direct and nested additions and a
  file/directory collision, Git 2.56 can drop `dst/nested/keep`. rgit keeps
  that unchanged file beside the relocated addition. The stages agree,
  but the resulting tree IDs differ.
- `apply --index` and `apply --cached` retain valid `TREE` records for
  unaffected directories. An edit invalidates its ancestors, a rename
  invalidates both paths, and three-way conflicts invalidate the affected
  ancestors. `write-tree` can reuse the remaining subtrees. Unmerged
  stages still block publication, intent-to-add entries stay out of the
  tree and a gitlink records the child commit ID.
- For a short `rev-list --first-parent A..B` range on a large graph,
  reaching A through B's actual first parents proves the cut. Other
  ranges retain full exclusion semantics. A graph-backed `--count` can
  peel an annotated endpoint and advance the negative frontier only as
  far as the current candidate's generation. `merge-base` stops painting
  when either side has no uncovered candidates left. It compares the
  tips, each crossing from uncovered history and each base it reports
  with their commit objects, and uses the rows between them as stored
  (PWR-1123). A mixed annotated and direct range checks both endpoints
  against the commit objects.
- Bounded `log --date-order` delays checking a parent's remaining children
  until its date reaches the front of the queue. A changed-path Bloom
  miss on a merge proves the selected path unchanged against the first
  parent for ordinary history simplification. Equal directory IDs also
  avoid descending a literal path. A bounded topological walk waits for
  all reachable children before emitting a parent. Ordinary walks read
  graph pages as needed under [ADR 0002](decisions/0002-compute-ancestry-from-decoded-parent-edges.md)
  (PWR-1114, PWR-1115, PWR-1116).
- `show -m` compares a merge with each parent separately. It accepts
  paths, patch, raw, name, summary and statistics output, including
  `--numstat`, `--compact-summary` and `--dirstat`. `--first-parent`
  limits comparisons while pretty formats can still print all parents.
  The last of `-m`, `-c`, `--cc` and `--remerge-diff` selects the mode.
  Repeated directory statistics options accumulate in order. With a
  combined diff, `--raw` reports changes against all parents and the
  summary describes the first-parent comparison. Distinct annotated
  tags retain their messages when they name the same commit.
- Rename similarity counts shared bytes in Git's 107,927 span buckets,
  including collisions, before scoring and threshold checks. Only
  size-eligible sources consume the shortlist for a shared span.

## Linux history and worktree queries (PWR-1063–PWR-1068)

- `log --decorate-refs=<pattern>` and `--decorate-refs-exclude=<pattern>`
  match refnames before peeling and shortening, including on reflog walks.
  Patterns may omit `refs/`.
  Explicit inclusions override `log.excludeDecoration`, and command-line
  exclusions win. Tag listing applies name filters before validating the
  selected objects and sorting their versions.
- Pretty formats pad the next field by display columns with `%<(N)`,
  `%>(N)` and `%><(N)`. Add `|` before the opening parenthesis for a
  target column or specify `trunc`, `ltrunc` or `mtrunc` after the width
  to replace the omitted part with two dots. Wide characters and combining
  marks can straddle the cut. Left padding precedes field color escapes.
  `%(describe)` accepts `tags`, `match`,
  `exclude` and `abbrev`. The tag walk can stop when the best candidate
  covers the pending parents. Listings reuse distances along single-parent
  chains for each tag filter.
- If a directory replaces an indexed file, normal porcelain status reports
  the deleted file without a duplicate collapsed untracked directory.
  `-uall` still lists the individual untracked files.
- `restore --ours` and `--theirs` project stages 2 and 3 through the
  checkout journal. They keep the conflict stages and operation markers,
  use stage zero for ordinary paths and remove a file if its side is absent.
  They are worktree-only and incompatible with an explicit source.
  After verifying the starting worktree, cherry-pick, revert and rebase
  recheck changed leaves and retained conflict preimages at checkout.
- `rev-parse --no-revs` suppresses subsequent revisions and revision flags.
  It composes with `--revs-only`, `--flags`, `--no-flags` and `--sq` in
  argument order. A separator ends option processing. Implicit paths are
  checked after applying `--prefix`. Verification and abbreviation suppress
  subsequent flag output.
- `config --replace-all <key> <value> [<value-pattern>]` replaces matching
  entries at the last match, or inserts a new entry. `--fixed-value`
  requests a literal match and selects bare keys too. Options end at the key.
  `--rename-section <old> <new>` changes matching
  headers in one file. Both validate the candidate, compare the original
  bytes under the config lock and publish by rename. Neither action is a
  `config set` option. With linked worktrees, `--worktree` requires
  `extensions.worktreeConfig` to avoid editing the shared file.
- `diff` and `diff-tree` apply `--src-prefix=`, `--dst-prefix=`,
  `--no-prefix` and `--default-prefix` before quoting patch paths.
  Resets and single-side overrides apply in order, including for combined
  patches. Ordinary diff honors `diff.srcPrefix` and `diff.dstPrefix`.
  `--dirstat-by-file` preserves earlier thresholds and cumulative mode.
  Recursive comparisons can skip equal subtrees unless selection needs
  unchanged entries. Tree-to-tree `--dirstat=files` alone counts changed
  pairs without reading blob contents for the statistic. Inexact similarity,
  pickaxe and additional patch output can still require blob reads.

## Repository modes, command options and scaling (PWR-1210–PWR-1221)

The repository-mode tests compare 32 commands in each of 14 configurations
with Git. The following boundaries matter when combining these commands.

- At a shallow boundary, `cherry-pick` and `revert` compare the commit with
  the empty tree, even when its stored object names parents.
- In a cone-mode sparse index, `update-index`, stat refresh and
  `checkout-index -u` preserve unrelated collapsed directories. In a
  superproject, `restore` and `stash push -- <file>` carry unrelated
  gitlinks through the index without changing populated checkouts.
  Unrestricted `stash push` still refuses populated submodules. Recursive
  worktree restore refuses selected gitlinks, and recursive hard, merge
  and keep resets refuse submodule checkouts before changing the parent.
  `mv --sparse` can move a clean file to an absent destination outside
  the cone and mark the destination skipped. Sparse indexes cannot be
  explicitly combined with `update-index --split-index`.
- `commit-graph write --reachable` and `commit-graph verify` can use local
  commit history in promisor packs without materializing every promised
  tree and blob. In partial clones, `fsck` still reports missing objects
  outside the promise. `repack -ad` and `gc --no-detach` keep promisor
  packs separate from ordinary local objects.

`stage` aliases `add`, bringing the CLI to 135 subcommands. `tag -v` selects
`--verify`. `am --quit` discards the stopped session and keeps the current
HEAD. `pull` accepts additional fetch and integration options, including
`--depth`, `--deepen` and `--no-edit`. `range-diff` accepts side selection
and creation factors. `diff-pairs` supports patch suppression and short
statistics, `format-patch` applies rename thresholds and checks the full
numbering range, and `grep` limits selected lines per file before rendering
context. `commit` previews use the prospective index, including pathspec
files and `-a`. The CLI shares option definitions
in `shared_args.rs` for verbosity, abbreviation, NUL output, patch and
stat toggles, sparse selection and dry runs.

Without an integration policy, `pull` allows only fast-forwards. Explicit
policy options take priority over configuration. The current branch's
rebase setting takes priority over `pull.rebase`. Merge autostash restores
both staged and worktree changes and retains the stash if recovery fails.
`pull --edit` and incompatible rebase options are refused before fetch.

The CLI rejects unsupported `pack-objects` selection and resource controls,
`clone --no-tags`, `clone --object-format`, `fetch --prune-tags` and
`range-diff --notes`. `am --show-current-patch` selects the stopped message.
`am` refuses `--keep`, committer and author date overrides and explicit
`mboxrd` input. Branch dry runs refuse rename, copy, upstream and
description changes.

- CLI `rev-list --objects` ranges check blob presence without requiring
  payload reads for every packed blob. Header-only `cat-file --batch-check`
  skips unused pack-index CRC entries. Payload reads retain their integrity
  checks.
- `fast-export` streams blob data and preserves each selected root snapshot.
  The exporter caps work at 128 million units and caches up to 32 MiB of
  snapshot commands. `cherry` and `patch-id` normalize patch lines as they
  feed the hash.
- For local unfiltered ranges covered by a commit-graph, `bundle create`
  can reuse verified packed records and deltas against prerequisites.
  When prerequisite history, payload links or inflated bytes exceed the
  ordinary in-memory limits, standalone
  unfiltered `bundle unbundle` authenticates the boundary snapshots, object
  links and borrowed bases in quarantine before publication. This path
  allows at most 16,777,216 streamed links.
- Ordinary `clean -nd` can skip ignored directories with indexed children.
  Tracked paths stay protected. `-x` includes ignored files and `-X` selects
  only ignored files. Traversal respects nested ignore rules where applicable.
  Reftable batches reuse a small set of verified tips and observations made
  under the publication lock, retaining compare-and-swap and durability checks.

Use `scripts/bench_upstream_perf_matrix.py --only W18` with
`--synthetic-suite --scale wave18` for worktree, index and reftable cases
or with `--linux-repo <path-to-linux.git>` for history and packed objects.

## Pack inventory, checkout and history (PWR-1196–PWR-1208)

- With no loose objects, `count-objects -v` reads one fanout per pack
  index. It probes individual loose names for sparse inventories and
  scans packed names in blocks for dense ones to count duplicates.
  These inventory reads do not verify pack contents. Standalone
  `multi-pack-index write` exits 255 when there are no packs.
- Pack readers evict least recently used handles under descriptor pressure.
  A filtered clone batches ref locks inside the unpublished destination so
  a process with a 256-descriptor limit can clone more than 256 branches.
  Fetch into an existing repository keeps its normal transaction boundaries.
- For configured tracking fetches, `remote.<name>.followRemoteHEAD` overrides
  `fetch.followRemoteHEAD`. The default `create` fills a missing
  `refs/remotes/<name>/HEAD`, `always` also retargets it and `never` skips
  it. The advertised symbolic target must map to the corresponding tracking
  branch. Dry runs and explicit branch fetches or pulls leave the symref
  alone. Its reflog follows the tracking ref policy.
- Checkout can replay a verified verbatim blob even when other paths need
  private converted images. Status skips excluded directory contents during
  untracked discovery while still checking tracked files there.
  `apply --index` exits 1 before publication for a dirty target.
- Basic expressions in `grep` and `log --grep` support `\|`, `\+` and `\?`.
  Put context flags before a positional grep pattern or use `-e`. A flag
  such as `-A2` after a positional pattern can fail as a revision or path.
  The last of `--oneline` and `--format` wins. `--since=30.days` accepts
  a dotted relative date and `%G?` prints `N` for unsigned commits.
  Valid GnuPG signatures with undefined trust print `U`. `%GT` reports
  the verifier's trust level and `%GG` preserves its diagnostic output.
  Topological walks and decoration simplification use Git's tie order for
  the covered equal-time histories. `shortlog --all` selects refs and `range-diff`
  accepts `-s` to suppress patches and `--no-color` to disable color.

## Worktree, history and transfer (PWR-1133–PWR-1144)

- Raw `diff-files` uses the tracked-file checks from status, including the
  racy-file and APFS guards. Cached `diff-index` can skip matching ranges
  of the index `TREE` extension when no replacements are active. The
  pruned walk enforces the tree plumbing depth and entry limits.
  [ADR-0009](decisions/0009-slab-index-reader.md)
  describes when a sparse directory can stay collapsed. Work still grows
  with the number of directory entries in the sparse index.
- `clean -n` reuses the tracked path's parent directory while checking
  aliases. On Linux, forced checkout and hard reset can keep a single-link
  regular file whose tracked entry is unchanged. They compare the bytes
  with the verified checkout image and recheck identity under the held
  parent. Conversion, replacement objects, clone donors and worktree
  fsync exclude this optimization.
- `rebase -q` and `--quiet` suppress progress and the up-to-date notice.
  With `diff-tree -p`, requested `--stat`, `--shortstat` and `--summary`
  output precedes the patch. Patch IDs use the repository's abbreviation
  length unless explicitly overridden, extending ambiguous prefixes.
  Combined merge and remerge output explicitly refuse shortstat and
  summary requests. Histogram diff reuses line IDs and match chains.
- In bare repositories `last-modified` interprets paths from the repository
  root. Entries resolved at the same commit follow Git 2.56.1 path-table
  order. Equal-date merge parents keep discovery order. When `describe`
  finds the last candidate, the next queued commit follows its same-date
  peers for the remaining distance calculation.
  `ls-tree -l` asks for object headers to obtain sizes. Plain
  `rev-list --objects --no-object-names` checks blob presence without
  inflating each payload. A loose hit must be a nonempty regular file.
  Neither listing verifies all object contents.
- Bisect weights reuse topological runs between merges. Short first-parent
  ranges reuse a pack catalog and stop at the range boundary. History and
  merge-base queries share object lookups within a query. Perl grep can
  skip lines missing a required case-sensitive literal.
- For positive revision walks, `pack-objects --filter=blob:none` skips
  blobs reached through tree edges but keeps explicitly requested blobs.
  MIDX bitmap construction and complete pack reuse verify records in
  independent packs and consume the verified chunks. Each worker opens
  one extra scan reader at a time and tracks the last use of delta bases.
  A reference clone can omit transfer when the alternate supplies the
  entire required closure. If a local reference clone discovers a missing
  dependency during validation, it retries without advertising alternate
  tips. The source must supply the complete history on that retry.
- Local push and receive-pack apply `transfer.hideRefs` and
  `receive.hideRefs` in configuration order. A later `!` can expose a ref
  and `^` matches the full name. In a mixed batch, visible updates can
  proceed independently. With `--atomic`, a hidden target rejects the
  entire batch.
  `fast-export` strips commit signatures and other extension headers,
  including continuation lines. Range exports compare trees to the first
  surviving parent and reset the stream between independent roots.
  Encoding limits and the separate `--signed-tags` policy still apply.
- Git 2.56.1 can record an object prefix width in a reftable footer with
  no object blocks, for example after deleting many refs. With `objects == 0`
  the object index must still be absent. The width may be zero or between
  2 and the smaller of 31 and the hash width. Files-backend
  `update-ref --stdin` batches pool directory handles and borrow names
  from one packed-refs image, retaining lock-time comparisons and the
  configured reference fsync policy. Ref and log directory paths are
  limited to 128 components and 4096 bytes. Reftable transactions validate
  layer ordering before point lookups and replan if another publication
  changes the manifest before prepare.

## Linux object listing, ranges and alternate indexes (PWR-1121–PWR-1130)

- With a commit-graph, `rev-list` and `log` ranges paint rows in rank
  order from the wanted and excluded tips and stop when no waiting row is
  wanted only (PWR-1124, PWR-1126). They load the selected rows and the
  excluded parents beside them, not the excluded history. A rank that
  does not exceed its parents' discards the paint. The commit and link
  budgets count rows as they count objects.
- `rev-list --left-right --count A...B` counts from graph positions
  without listing a commit. It and the plain `rev-list --count` compare
  the row of every tip with its commit first, and a row that disagrees
  leaves the answer to the object walk. The plain count also checks
  that the store holds every commit it counts. `--cherry-mark`,
  `--cherry-pick` and `--cherry` use the positional listing when one
  side is empty. The object store must hold both ends and every listed
  commit. Other rows that are only passed or counted are not looked up,
  so a pruned ancestor below the listing goes unnoticed, as in C Git.
- The general `log` walk takes parents, tree and date from graph rows and
  reads a commit when it shows or matches it. It compares the row of each
  covered tip and each shown commit with the commit object and keeps at
  most 64 MiB of commit text read outside the graph. Line history and
  merge rewriting still load the whole history.
- A commit-graph and a pack index are read at explicit offsets and are
  never mapped from the file, so a concurrent truncation is an error and
  not a fault. A walk that keeps returning to one 256 KiB group of a
  commit-graph chunk copies that group into private memory once. A long
  walk copies the tables of a pack index into private memory only after
  it has read as many 4 KiB pages as they hold, within 512 MiB for all
  indexes. A merge or a blame that looks up a few thousand objects leaves
  the index on disk (PWR-1123, PWR-1124). Git maps both files.
- The `cat-file --batch-all-objects` listing, sparse `pack-objects`
  reuse and path deltas are described under
  [storage and object plumbing](#storage-and-object-plumbing-experimental).
  `cat-file --batch --batch-all-objects` prints a replacement's contents
  where C Git prints the stored object.
- `clean` takes no pathspec and no repeated `-f`. Without `-n`, `-f` or
  `-i` it is a usage error and `clean.requireForce` is not read. C Git
  exits 128 with its own message.
- `show`, `log` and `diff-tree` refuse `--histogram`, `--patience`,
  `--minimal` and `--diff-algorithm`. `show` reads `diff.algorithm`.
  `log -p` can ignore it.
- Without `--left-right`, `%m` can print a side marker other than C Git's
  `>`.
- Seeded comparisons with Git 2.56.1 left these differences, which are
  older than this work. `log` in topological order, with `--graph` or
  with `--simplify-by-decoration` reverses tips that tie on commit date,
  and `merge-base` can order or choose among bases of equal date
  differently. `clean -X` does not descend into an untracked directory
  without `-d` and leaves it with `-d`, and `clean -x -X` exits 2 where
  Git exits 128. `stash push -u` leaves empty untracked directories, and
  `stash pop` and `stash apply` print no status summary. `apply --cached`
  exits 128 on an index mismatch where Git exits 1, refuses a mode
  mismatch that Git warns about, and from a subdirectory refuses a
  rename that crosses it.
- `cat-file --batch-check --batch-all-objects` prints the size it decodes
  from a damaged delta header where Git prints `missing`. `pack-objects
  --revs` on a store with one pack and no loose object hashes that pack
  whole for any range.

## History, object enumeration and reference updates (Wave 14)

- A single-tip `rev-list` walk can use changed-path Bloom filters for
  literal paths, including a bounded `--topo-order` page. It skips a
  comparison only when every requested path tests negative. A possible
  match or unavailable filter still requires tree comparison. `log --follow`
  recomputes the key after a rename and checks merge parents separately
  (PWR-1145, PWR-1146, PWR-1156).
- For selective `describe --match` searches, the oldest candidate generation
  bounds the search. Date order still determines candidate discovery and
  distance accounts for unshared history on merged branches. `merge-base
  --independent` shares an oldest-first ancestry walk across tips and emits
  surviving tips in input order (PWR-1148, PWR-1149).
- `repo structure` reports counts, sizes and maxima for reachable objects.
  It accepts `--format=table` (default), `--format=lines`, `--format=nul`,
  `-z` and `--[no-]progress`. The table uses decimal units for counts
  from 1,000 up and binary units for sizes above 1,024 bytes. Lines and
  NUL records retain the original numbers (PWR-1159). Reference counts
  follow Git 2.56.1 on Linux. Git for Windows 2.56.1.windows.2 also
  prints an annotated-tag subtotal, which rgit omits on all platforms.
- `cat-file --unordered` accepts batch requests on stdin and preserves
  request order, including lookups through alternates. For `--batch-all-objects
  --batch-check=%(objectname)`, the packed portion needs only the pack
  indexes or multi-pack index. This enumeration does not verify pack
  payloads (PWR-1150, PWR-1158).
- Files-backend deletions stream large sorted `packed-refs` through the
  lockfile, omitting deleted names and their peeled rows. Under the lock,
  the writer compares file metadata, length and a streaming CRC32 before
  publication. The checksum is a bounded-memory change detector. Small
  and unsorted files retain separate readers. Dense transactions use a
  shared index. Before creating a name, the writer checks apparent misses
  against the full index even if the header claims sorted order (PWR-1151).

Extended `grep -E` expressions support ASCII whitespace (`\s`, `\S`) and
word characters (`\w`, `\W`) with bounded repeats `{m}` and `{m,n}`.
As in Linux Git, `\d` and `\D` match literal letters (PWR-1160).

## History, worktrees and packed objects (Wave 15, PWR-1161–PWR-1173)

- `reflog [show] --date=<fmt>` and `--date <fmt>` use the reflog
  entry's timestamp for dated selectors. An explicit ordinal such as
  `HEAD@{1}` still selects the starting entry and keeps ordinal selectors
  in the output. Without a date option, selectors remain ordinal.
- Bounded `log -L` walks can carry a line range past a first-parent
  changed-path Bloom miss without opening the trees. Possible matches
  still require comparison. When a range splits at a merge, topological
  ordering includes edges that carry no lines. The walk stops when it
  reaches the requested count or no ranges remain.
- Indexed `rev-list --count` and `--bisect` walks resolve range endpoints
  through the commit-graph and check the selected bisect commit. Large
  Linux walks can read active parent pages concurrently. Filtered
  `describe` searches defer peeling packed tags until their names match.
  `for-each-ref --merged` and `--no-merged` share ancestry work across
  duplicate tips on local or borrowed graphs while retaining each
  matching ref. Fixed-string `grep -c` counts matching lines once.
- `repo structure` streams indexed delta families for supported pack
  layouts and uses the general object reader otherwise. For equal maximum
  blob sizes, both readers visit direct files in tree order before
  descending into subdirectories, keeping the first maximum. Table output
  truncates GiB fractions to two digits as in Git 2.56.1. KiB and MiB
  fractions round, and machine-readable sizes remain exact byte counts.
- `rebase --merge` handles bulk directory renames, including the
  65,000-file Linux fixture, on the fast path through a conflict stop
  and resume. A crash while moving detached HEAD to the replayed
  prefix, before starting the conflict checkout, requires `rebase --abort`.
  A completed conflict stop still allows resolution and `--continue`.
  Myers diffstat counts apply frequent-line discard and
  tie-breaking rules for repeated lines. `merge-tree` avoids redundant
  blob header reads and expansion of unchanged directory siblings.
- `clean -nd` can skip per-file metadata reads and `status` batches
  work in flat directories. Checkout preflights blobs in parallel.
  `write-tree` refreshes the cache tree using the first changed index
  offset and can check packed and alternate objects in parallel.
- `multi-pack-index write --bitmap` builds both files from one ordering
  and can reuse a current pair after checking the pack set, preferred
  pack, checksums and ref coverage. A different default preferred pack
  requires rebuilding the pair, including when a different writer chose
  the original order. Sparse `pack-objects --revs` ranges
  can reuse packed records and omit blob inflation for
  `--filter=blob:none`.

## References, partial clones and sparse worktrees (Wave 16, PWR-1174, PWR-1181–PWR-1195)

- Deleting a reftable ref appends a ref tombstone and tombstones for its
  live reflog keys. The stack can be compacted later. Writers retry lock
  contention under the [ref lock timeouts](#local-writes-experimental)
  and check the expected value under lock. An unfiltered, case-sensitive
  `for-each-ref --count=N` in ascending full refname order can stop after
  N live refs. Queries that need the complete set, including shortened
  names, other sort orders and reachability filters, retain the full scan.
- History walks can use a commit-graph from an alternate object directory.
  Reads stay anchored to that store and check pack coverage for borrowed
  rows. Literal `log -S<string>` batches content comparisons and limits
  rename analysis to candidate changes.
- As in Git 2.56.1, blame does not automatically load a root
  `.git-blame-ignore-revs` file unless `blame.ignoreRevsFile` or
  `--ignore-revs-file` is set; relative paths resolve from the worktree
  root (or from `HEAD` in a bare repository). An empty ignore file
  argument or `--no-ignore-revs-file` clears earlier lists. A subsequent
  file starts a fresh list. An
  `[includeIf "hostname:<glob>"]` condition matches the OS hostname without
  consulting DNS or the `HOSTNAME` environment variable.
- `clone --sparse` starts with root files in cone mode. After
  `clone --no-checkout`, `sparse-checkout set` followed by `checkout HEAD`
  materializes the selection. An explicit out-of-cone path to `add`
  returns status 1 with a hint. Use `add --sparse` to stage it.
  `mv`, `cherry-pick` and `restore` accept a cone-mode sparse index and
  preserve unaffected sparse directory entries. `checkout` accepts
  `--progress` and `--no-progress`. `stash pop`, `apply` and `drop`
  accept `-q` to suppress routine output.
- `fetch <remote> HEAD:refs/heads/<name>` maps the advertised HEAD to a
  local branch subject to the normal update checks. Filtered clones can
  omit trees or blobs without walking their omitted contents. Incremental
  pushes check connectivity against the receiver's existing objects before
  publishing refs.
- Smart HTTP accepts `http.<url>.extraHeader` for HTTPS, including
  settings from matching `includeIf "gitdir:…"` files. Matching considers
  scheme, host, effective port and whole path components. The most specific
  URL scope applies alongside global values in config order. An empty
  value resets earlier headers. The client rejects
  reserved transport headers, line breaks, sending extra headers over
  plaintext HTTP and redirects to another origin.
- `fsck --full` and `prune` follow promises transitively from marked packs
  through locally present objects, including lazily fetched loose trees.
  An unrelated missing reachable object still fails connectivity checks.
  `repack -ad` and `gc --no-detach` keep promised objects separate from
  local objects and publish the `.promisor` marker before its pack and
  index. Multi-pack indexes and reachability bitmaps can coexist with
  promisor packs. Geometric repacking preserves marked packs.
  The CLI refuses `repack -A` because unpacking unreachable objects
  from retired packs is unsupported.

## Log, tag verification and status boundaries (PWR-664)

Without `--`, `log` and `rev-list` treat an existing worktree path that
does not resolve as a revision as the start of the path list. A name that
resolves both ways requires a separator. Use `log name --` for the revision
or `log -- name` for the path.

`log` accepts `--topo-order`, `--date-order` and `--author-date-order`.
The date orders select the newest ready commit after its children.
A changed-path Bloom filter can skip the first-parent tree comparison
when every requested literal path has a negative probe. A possible hit
can also be ruled out by probing its immediate directory. Each probe
checks the layer's offset bounds. The walk trusts the filter bits and
checks the commit's tree and first parent. Literal file lookups reuse
directory entries by tree ID and component. Wildcards, replacements,
shallow history, `--follow`, absent graphs and `core.commitGraph=false`
use ordinary tree comparisons. A selected graph that cannot be opened
or decoded stops the query. Version 1 filters are used only for ASCII paths.

`log` and `show` expand message tabs every eight columns in medium, full
and fuller output. Use `--expand-tabs[=<width>]` or `--no-expand-tabs` to
override indented message output. Column counts use Unicode scalar values
and can differ for wide or combining characters. `--encoding` accepts
UTF-8, ISO-8859-1 and none. The default follows `i18n.logOutputEncoding`,
then `i18n.commitEncoding`, then UTF-8. Unconvertible input retains its
original bytes. With `--encoding=none`, template fields preserve stored
bytes on Windows and use UTF-8 on Unix, matching the respective Git
implementations. Raw output preserves stored bytes on both platforms.
`%e` reports the stored encoding. `%al` and `%cl` display
stored email local parts and `%aL` and `%cL` use canonical addresses.
Strict ISO dates use `Z` for UTC.

`verify-tag --format=<format>` renders ref-format fields from each verified
tag. Failed and unsigned objects produce no formatted row. The CLI refuses
`filter-branch` before alias or plugin dispatch, including index and tree
filters. It does not execute shell filters or rewrite history.

`status --ignored` and `--ignored=traditional` collapse wholly ignored
untracked directories in normal mode. `--ignored=matching` shows the
matching files or explicitly ignored directory even with `-uall` and
rejects `-uno`. `--ignored=no` suppresses ignored rows.

## History search and patch equivalence

Human-readable author and committer fields and identity filters in
`log` and `show` use the mailmap by default. Ordinary `show` evaluates
commit predicates after peeling tags and before reading diff inputs.
`--mailmap` and `--no-mailmap` override `log.mailmap`. Pretty tokens
`%aN`, `%aE`, `%cN` and `%cE` request canonical identities. The
corresponding lowercase tokens use the stored fields.

`log`, `rev-list` and `show` accept `--author`, `--committer`, `--grep`,
`--all-match` and `--invert-grep`. The last of `--basic-regexp` (default),
`-E/--extended-regexp`, `-F/--fixed-strings` and `-P/--perl-regexp`
selects the pattern syntax. `-i/--regexp-ignore-case` controls ASCII
case folding independently. The extended matcher preserves anchors inside
groups. Patterns allow up to 128 combinations of alternatives per
expression, single-atom repeats and optional groups.
Repeated groups and multiple `--all-match` message patterns with extended
alternatives are unsupported. `-P` accepts literals and refuses patterns
requiring PCRE with the diagnostic from a Git build without PCRE (PWR-1120).

Repeated patterns within one field are alternatives by default.
`--all-match` requires every message pattern somewhere in the message.
`--invert-grep` selects messages that match none of the patterns. Author,
committer and message conditions combine together. Author and committer filters
match through the closing email bracket. `--since/--after`
and `--until/--before` use committer time. They accept Unix seconds, ISO 8601
and `YYYY/MM/DD` timestamps, RFC 2822 dates, and natural/relative approxidate
phrases (`now`, `today`, `yesterday`, `last week|month|year`,
`N <unit> [...] ago`, `N.days.ago`). Dates without an offset use UTC.
`rev-parse --since/--after/--until/--before=<date>` expands these forms to
`--max-age=<seconds>` / `--min-age=<seconds>`.

Both walkers accept `--first-parent`, `--merges`, `--no-merges`, `--skip`,
`--reverse`, and the ref selectors `--all`, `--branches`, `--tags`, and
`--remotes`. Pagination applies after commit filters and before reversing.
`-S`, `-G`, `--follow` and `--diff-filter` test the commits that remain, so
`--skip=<n>` can pass over commits they would not show. Older commits at a
`--since` boundary stop traversal on that parent line, and `--ancestry-path`
finds no path through them.

`log -S <string>` counts nonoverlapping literal byte matches in changed blobs.
With `-i`, it folds ASCII case before comparing.
It compares rename pairs together and emits matching file changes when a diff
format is requested. `--pickaxe-all` retains all selected paths in a commit
with any matching change, including changes to binary blobs. Equal subtrees are skipped by object ID and
a blob that recurs in neighboring commits is counted once. The limits on blob
bytes and matching steps apply to one file, whose blobs are dropped before the
next file is read, so a search has no limit on the number of commits.
`log --follow -- <path>`
tracks one literal file starting at one commit. At the commit that adds the
path, it continues at a file with the same content in the parent, then at the
most similar file that the commit removed, and then at the most similar of all
other files. As in C Git, a removed file must be among the four most similar
ones, and other added files do not compete for the source.
The limit on tree entries applies to one comparison. In a bare repository the
path starts at the top of the tree.
Across merges each commit is compared at the path that a listed child passed
to it, and otherwise at the path followed most recently, as in C Git.
Similar candidates can still pair differently (see
[known read differences](#known-read-differences-pwr-988)). Explicit `--decorate[=short|full|no]` displays
branch, remote-tracking, tag, stash and HEAD labels. Colored headers and
`%C(auto)%d` use the corresponding `color.decorate` slots even for short
names. Ordinary log and show patches abbreviate index IDs with the repository
abbreviation view. Text patches use the
existing rgit hunk renderer and can group edits differently from C Git.

`patch-id [--stable|--unstable|--verbatim]` reads Git unified patches from
stdin and prints the patch ID and the associated commit ID (all zeros for
unlabelled input). It uses the repository hash, or SHA-1 outside a repository.
All modes skip hunk coordinates. Verbatim uses stable file aggregation and
retains whitespace and missing-newline markers. An explicit mode overrides
`patchid.verbatim` and `patchid.stable`. Combined merge patches are outside this
slice. `cherry [-v] [<upstream> [<head> [<limit>]]]` compares stable patch
signatures for non-merge commits unique to each side. An omitted upstream
uses the current branch's tracking configuration. A limit excludes its
ancestors from the reported side. Untouched subtrees are skipped, and commit
pairs are matched by signature lookup. Gitlinks are outside the patch
signature contract.

## Investigation and interchange (experimental)

| Invocation | Contract |
| --- | --- |
| `blame [--reverse] [-L <first>,<last>] [-p\|--porcelain\|--line-porcelain\|--incremental] [-s] [-w] [-M[<num>]] [-C[<num>]]... [--ignore-rev <rev>]... [--ignore-revs-file <file>]... [--contents <file>] [-b] [--root] [-e] [-f] [-n] [-l] [-t] [-c] [--abbrev=<n>] [--date=<format>] [<revision>] [--] <path>` | Attribute regular file and symlink (`120000`) lines to reachable commits across all parents. Symlinks blame their link target bytes without following the target on disk; history matching keeps regular files (`100644`/`100755`) and symlinks (`120000`) in separate mode classes, follows exact symlink renames, and includes symlinks as `-C` copy sources as C Git does. With no revision, attribute tracked worktree changes to a synthetic uncommitted revision. `--contents` replaces the final contents with a file or standard input. Bounds are positive, inclusive line numbers. An end past the last line stops there. Files with NUL bytes are blamed like any other. Refuse missing files, directories, gitlinks, and external text conversion. |
| `bisect start [--no-checkout] [--first-parent] [--term-old=<old>] [--term-new=<new>] [<new-rev> [<old-rev>...]] [-- <pathspec>...]`, `bisect <term>\|skip [<revision>]`, `bisect terms`, `bisect run <command> [<args>...]`, `bisect reset [<commit>]`, `bisect log`, `bisect replay <file>` | Maintain a session with files or reftable refs under SHA-1 or SHA-256. The terms file has the new term on its first line and the old term on its second. `--term-good` and `--term-bad` are aliases for the old and new options. Start options are logged in the order given. `--no-checkout` records each candidate in `BISECT_HEAD` (a reftable pseudo-ref under reftable) and leaves HEAD, the index and the worktree alone; marks without a revision then name `BISECT_HEAD`. `--first-parent` (`BISECT_FIRST_PARENT`) follows only first parents. Pathspecs are stored shell-quoted in `BISECT_NAMES` and must be given from the top of the worktree. Checkout sessions refuse dirty worktrees and indexes; every session refuses concurrent locks. See [bisect modes and replay](#bisect-modes-and-replay-pwr-553). |
| `reflog [show] [-n <count>] [--oneline] [--date=<fmt>] [--format=<format>] [<ref>]` and `log -g` / `log --walk-reflogs` | Walk one reflog newest first, defaulting to HEAD. Accept an ordinal starting selector and render `%gd`, `%gD`, `%gs`, `%gn` and `%ge` alongside commit fields. Graph selection, multiple refs and path filtering are outside this walk. |
| `reflog delete [--dry-run] [--verbose] [--rewrite] [--updateref] <ref>@{<ordinal>}...` | Select by newest-first ordinal, independent of age. Uses the expiry publication protocol. Selectors apply sequentially. After an interruption check the retained log before repeating a selector because ordinals shift. |
| `shortlog [--max-count=<n>] [-s\|--summary] [-n\|--numbered] [-e\|--email] [-c\|--committer] [--group=author\|committer\|trailer:<key>] [<revision>...]` | Group selected commits by canonical author, committer or trailer values. Multiple groups count each value once per commit. Revisions accept history ranges and default to HEAD. The limit applies before grouping. A short linear range stops at its excluded ancestor even without a commit graph. |
| `reflog expire [--expire=<time>] [--expire-unreachable=<time>] [--all] [--stale-fix] [--dry-run] [--rewrite] [--updateref] [<ref>...]` | Apply age, reachability and connectivity policies to native reflogs. Files publish under the ref and log locks. Standalone reftable publishes the log and any changed direct ref in one stack-list replacement. |
| `bundle create [--version=<n>] <file> <revisions>...`, `bundle verify [-q] <file>`, `bundle list-heads\|unbundle <file> [<refname>...]` | Exchange v2 SHA-1 and v3 SHA-1 or SHA-256 bundles. Creation accepts named tips, `--all`, `--branches`, `--tags`, `--remotes` (including namespace patterns), `--glob=<pattern>`, `--exclude=<pattern>`, `--max-count=N`, `-N`, `A..B`, `--not` and `^base`. Each explicit tip's advertised name and ID come from the same lookup. An advertised annotated tag retains its target unless a prerequisite covers it, even when an exclusion names a disjoint history. Unnamed revisions contribute objects when combined with a named tip. A literal `HEAD` advertises that name. `@` advertises the current branch, or `HEAD` when detached. Incremental verification checks the object format, local prerequisite commits, pack header and checksum. Complete bundle verification and every unbundle also validate delta bases and object links. Unbundle installs objects through quarantine without updating refs. Ref operands filter the printed advertisements by their full names. |
| `archive [--format=tar\|tar.gz\|zip] [--prefix=<prefix>] [-o <file>] [--worktree-attributes] <tree-ish> [<path>...]` | Export directories, regular files, executables and symlinks from committed trees, omitting `export-ignore` paths and expanding `export-subst` placeholders. Tar applies `tar.umask` (default `0002`, or `user` on Unix) to directories and regular files, keeping symlinks at `0777`. The Unix CLI captures the user mask at startup. Library callers must supply `ArchiveOptions.user_umask` for `user`, or archiving fails. Tar uses commit time or epoch for a raw tree, PAX for long names and link targets, and deterministic gzip framing. |
| `diff [<revA> [<revB>]] [--cached/--staged] [--name-only\|--name-status] [-z] [--quiet] [--exit-code] [-- <paths>...]` | Compare index to worktree, one revision to worktree or index, or two committed trees. Path filters are literal files or directories relative to `-C`. |

Local `archive` streams tar, gzip and ZIP to stdout or a locked output
file (PWR-1096). A late read or write error can leave a partial stdout
stream. With `-o`, the complete file replaces the destination by atomic
rename after checking destination identity, metadata and content under
the lock. Memory includes individual member data. Non-UTF-8 PAX path
and link records declare `hdrcharset=BINARY`. ZIP spools its central
directory and uses UTC for DOS timestamps and Unix headers for
non-ASCII names. These headers and the DEFLATE bytes can differ from
C Git. ZIP field widths still apply.

Numeric `blame -L` ranges also accept `start,+count` and `start,-count`.
Both count the starting line. The latter walks toward the start of the file.

`blame --reverse A..B -- path` starts with the file at A, follows lines
through children reachable from B and reports the last revision retaining
each line. A single A implies B is HEAD. The starting revision must be an
ancestor of B. This mode requires committed contents.

Blame aligns raw byte lines with the alignment that text patches use
(PWR-917). The first parent that has the file unchanged takes every line.
Otherwise parents explain lines in order, by line diff, then by moves within
the file (`-M`), then by copies (`-C`). Matching 1024-byte
tail blocks are left out of the comparison. Repeated lines beside a change go
to the same commit as in C Git, by default and with `--minimal`. Attribution
can still differ with the patience and histogram algorithms. Blame always
applies the indent heuristic, also with `diff.indentHeuristic=false`.
`-w` compares lines with all whitespace removed. `-M` compares each run of
unexplained lines with the parent's whole version. The matching block with
the most alphanumeric bytes moves there if it has at least the given number
(default 20), the last one on a tie, and the lines around it are compared
again. Runs that reached a version separately stay separate. `-C` also searches the parent versions of files changed by the commit,
including by mode alone (default 40), and takes the best block of any file. Given twice, it searches every parent file when the commit
creates the blamed file. Given three times, it always searches every parent
file. Copy detection does not apply to the uncommitted revision.
Ignored revisions come from `blame.ignoreRevsFile`, `--ignore-revs-file`,
and `--ignore-rev`. Following `git 2.56.1`, `rgit` does not auto-load a
root `.git-blame-ignore-revs` file when `blame.ignoreRevsFile` is unset
(unlike `git 2.98.0`, which auto-loads `.git-blame-ignore-revs` from the
worktree root or bare `HEAD` tree unless disabled via
`blame.ignoreRevsFile=`, `--no-ignore-revs-file`, or
`--ignore-revs-file=""`). Files list full object names with `#` comments.
An empty file name or `--no-ignore-revs-file` forgets the files named
before it. Lines changed by an ignored commit are remapped into the
first-parent hunk with Git's two-pass fuzzy line matcher (using
byte-fingerprint similarity and exact parent-hunk fallback), matching C Git
attribution across SHA-1 and SHA-256. `blame.markIgnoredLines` and
`blame.markUnblamableLines` add `?` and `*` markers and the porcelain
`ignored` and `unblamable` lines. `blame.blankBoundary`, `blame.showRoot`,
`blame.showEmail` and `blame.date` set the matching defaults. Human blame
uses the effective `core.abbrev` unless overridden by `-l` or `--abbrev`.
With `core.abbrev=no`, `false` or `off`, a boundary caret precedes the full ID, up to a
64-column limit. With `-l` the caret takes the place of one digit.
Author and line-number widths depend on the selected lines, including
for `-e -t -L`. Line alignment follows `--diff-algorithm`, then `--minimal`, then
`diff.algorithm`, as in Git; `--patience` and `--histogram` are not blame
options. The human format adds the file name column when a line came from
another path. A configured textconv driver is refused, since rgit never runs
one; `--no-textconv` blames the raw blob bytes. Incremental
output lists entries in final-line order. Uncommitted lines use the current
time with a `+0000` offset.
Blame and shortlog apply mailmap by default and accept `--mailmap` and
`--no-mailmap`. Archive selects attributes from the exported tree and
`info/attributes`. With `--worktree-attributes` it reads only worktree
`.gitattributes` files and `info/attributes`, without falling back to the
tree or index, as C Git does. `export-ignore` (set only) omits a file
or a whole directory, including directory-only patterns; an explicit path
under an ignored entry still counts as matched and contributes no members.
`export-subst` (set only) expands `$Format:<format>$` in commit and tag
archives after conversion and smudging; the format runs to the next `$`, even
across lines, and tree archives are not substituted. Supported placeholders
are `%H %h %T %t %P %p`, author and committer `n e N E l L d D i I t s`,
`%d %D %s %f %b %B %e %n %% %m %x<hh>`, the `+`, `-` and space modifiers,
the first `%(describe)` in the archive, colors (expanded to nothing) and reflog selectors (empty). Mailmap
placeholders read the worktree `.mailmap` and `mailmap.*` configuration but
not command-line `-c` overrides. Relative and human dates, signature,
layout, options to `%(describe)`, `%(decorate)` and `%(trailers)` placeholders are
refused before any output; other spellings stay literal, as in C Git.
ZIP uses raw DEFLATE or stored data, Unix entry modes, the commit ID as its comment, and UTC DOS and extended timestamps. Tar and ZIP store gitlinks as empty directories. A prefix ending in a slash
creates a directory. An explicit `./` is preserved. Other safe prefixes are prepended literally to member names.
Worktree directory rules match gitlinks before prefixing.
The encoder prepares substituted members before writing stdout or locking
an output file. Their converted bytes spill to temporary storage above
4 MiB. The buffered archive APIs and remote service cap output at 512 MiB
and enforce that limit on tar bytes before gzip compression as well.
Bundle output is buffered and bounded. Bundle creation selects
v3 for SHA-256, `--version=3`, or a supported filter. Supported filters are
`blob:none`, `blob:limit=<bytes>`, and `tree:0`. Filtered unbundle installs a
promisor pack. A later operation that needs an omitted object still requires
a source for that object. Shallow bundle creation is unsupported.

Bisect weighs each candidate by the tested commits it reaches in the
remaining range, itself included. A candidate halves the range when twice
its weight is within one of the range size. A halving merge is chosen first,
then the oldest halving commit that has a parent in the range; otherwise the
commit with the largest smaller half wins, preferring the lighter and then
the earlier committed commit. These rules were inferred from black-box C Git
sessions and match its candidates on seeded merge DAGs with distinct commit
dates. When commits share a timestamp, C Git breaks equal-weight ties by its
internal walk order and rgit by object ID, so the order can differ. Skipped
commits remain in the range but are ineligible for checkout. An ambiguous
result exits 2 and lists the remaining possibilities. The bisect journal records the previous and desired states
before checkout. After an interruption, a fresh mutating bisect command
replays the journal and returns without marking a new commit. After a process
crash, confirm the previous writer is gone before removing its stale locks.
The replay compares each state file under its lock and refuses unrelated
worktree or index values. C Git can resume or reset a completed transition.
`bisect run` uses the checked external execution boundary in [ADR 0007](decisions/0007-hardened-external-execution.md#bisect-test-programs).
Status 0 marks the old state, 125 skips a candidate, and other statuses
through 127 mark the new state. A higher status or a signal stops the run
without marking that candidate. A retry after interrupted publication first
replays the pending transition. Progress text and midpoint ties can differ
from C Git. Each marking invocation accepts one revision.

## Patch exchange, search, notes and plumbing (experimental)

| Invocation | Contract |
| --- | --- |
| `apply -3\|--3way [--index\|--cached] [-R] [--check] [<patch>...]` | Three-way apply. See [apply --3way](#apply---3way-pwr-599). |
| `apply [--check] [--stat] [--numstat] [--summary] [--apply] [--index\|--cached\|-N] [-R] [-p<n>] [--directory=<dir>] [--include=<pattern>\|--exclude=<pattern>]... [<patch>...]` | Read unified diffs from files or stdin. Handle text, Git binary literals and deltas, creation, deletion, explicit renames, binary copies, executable mode, and symlink targets. See [apply options](#apply-options-pwr-658). |
| `format-patch [-o <dir>\|--stdout] [-<n>] [-n\|-N] [--cover-letter] [-v <n>] [--subject-prefix=<p>] [--rfc] [--in-reply-to=<id>] [--thread[=shallow\|deep]\|--no-thread] [-s] [--base=<commit>] [--zero-commit] [--no-stat] [--[no-]signature[=<s>]] [<base>..<tip>\|<revision>]` | Emit UTF-8 patch mail for linear and non-linear history (`rev-list --no-merges --reverse`), width-padded numbering (`[PATCH 01/47]`), empty commits, binary patches, and `--base` (see [patch mail series](#patch-mail-series)). By default, a single revision is the excluded base and HEAD is the tip. With a count, a single revision is the tip. |
| `am [-3] [--whitespace=<action>] [--keep-cr] [--scissors] [-s] [-m] [--empty=(drop\|keep\|stop)] [--continue\|--skip\|--abort\|--allow-empty] [<mbox>...]` | Replay C Git UTF-8 text patch mail while preserving authors and messages, on files refs and reftable, SHA-1 and SHA-256, from a clean starting index and tracked worktree. A stopped patch may be resolved and staged with `add`. See [patch mail series](#patch-mail-series). |
| `grep [--[no-]recurse-submodules] [-p\|--show-function] [-W\|--function-context] [-n] [--column] [-o] [-i] [-l\|-L\|-c] [-v] [-w] [-F\|-G\|-E\|-P] [--all-match] [-A <n>] [-B <n>] [-C <n>] [--heading] [--break] [--cached\|--untracked\|--no-index] [-e <pattern>...] [<pattern>] [<revision>...] [-- <paths>...]` | Search tracked worktree files, index blobs, or committed trees. `--untracked` includes non-ignored untracked files. `--no-index` walks regular files under the requested directory. Output supports counts, filenames, line numbers, context and binary-match notices. Exit 0 when results are selected, 1 when none are selected, 128 on a search or repository error, and 129 on CLI option/usage errors. |
| `notes [--ref <ref>] [list\|show\|add\|append\|copy\|edit\|remove\|prune\|merge]` | Read flat and hexadecimal fanout notes trees and write standard notes commits on both ref backends. Notes accept `-m` and `-F`, default to HEAD, and select the ref from `--ref`, `GIT_NOTES_REF`, `core.notesRef`, then `refs/notes/commits`. |
| `replace [-f] <object> <replacement>`, `replace -d <object>...`, `replace -l [<pattern>]`, `replace --graft <commit> [<parent>...]` | Read and write native replacement refs on both backends. Listing accepts `--format=short\|medium\|long`. Logical object reads follow replacement chains with a depth limit and cycle detection. |
| `hash-object [-w] [-t <type>] [--no-filters\|--path=<path>] ([--stdin] [<file>...]\|--stdin-paths)` | Hash stdin first, then files, or read newline-delimited paths with Git quoting. File and `--path` inputs use built-in check-in conversions for blobs unless disabled. Uses the repository hash, or SHA-1 outside a repository. |
| `mktag [--no-strict]` | Validate the annotated tag header, tagger, target ID and target kind before storing the original bytes as a loose object. `--no-strict` permits missing taggers, invalid tag names and extra headers with warnings. Per-diagnostic fsck severity settings are unsupported. |
| `mktree [--missing] [--batch] [-z]` and `commit-tree <tree> [-p <parent>...] [-m <message>...]` | Read C Git `ls-tree` records and sort and validate direct tree entries. In batch mode an empty record terminates each tree. Write an unsigned commit object using explicit parents and a message from arguments or stdin. |
| `checkout-index [-a] [-f] [-u] [-q] [-n] [--prefix=<prefix>] [--stdin [-z]] [--stage=1\|2\|3\|all] [--temp\|--no-temp] [-- <path>...]` | Materialize selected index entries with working-tree conversions. Leading symlinks and special files are refused. Force can replace an empty directory at the destination. Nonempty directories are preserved. Temporary output lists native filenames and leaves the index unchanged. `--stage=all` requires temporary output. Configured filters use the same trusted launcher as checkout. Index refresh applies only to worktree output without a prefix. |
| `refs verify [--strict] [--verbose]` | Check the reference database across files and reftable. Reports corrupt reference metadata with exit 255. Object reachability is checked by `fsck`. Loose-ref newline and whitespace diagnostics remain warnings. |
| `refs exists <ref>` | Probe the stored name without following symbolic targets, with the same exit codes as `show-ref --exists`. |
| `refs create <ref> <new>`, `refs delete <ref> [<old>]` | Accept `--message` and `--no-deref`. Creation requires absence and accepts `--create-reflog`. A rejected comparison exits 1. |
| `refs rename [--message=<reason>] <old> <new>` | Move a direct ref and its history within `refs/heads/` without changing HEAD or branch config. Refuse symbolic sources, existing destinations and other namespaces. |
| `reflog exists <ref>`, `reflog write <ref> <old-oid> <new-oid> <message>` | Look up an exact log or append a historical entry with full object IDs without moving the ref. |
| `update-ref [--create-reflog] [--no-deref] [-m <reason>] (-d <ref> [<old>]\|<ref> <new> [<old>]\|--stdin [-z])`, `refs update [--no-deref] (<ref> <new> [<old>]\|--stdin [-z])` | Compare-and-swap updates and deletions with files and reftable refs. Batch commands include direct and symbolic create, update, delete and verify. `start`, `prepare`, `commit`, and `abort` delimit transactions. Use `option no-deref` before an individual edit to act on the literal ref. The `refs update --stdin` spelling accepts the same stream as `update-ref --stdin`. Every name in a batch is refused when an existing ref is its leading directory or lies below it, or when two names in the batch nest. A refused single `-d` exits 1. The reference-transaction hook is unsupported. |
| `for-each-ref [--count=<n>] [--sort=<key>...] [--format=<format>] [--merged[=<commit>]] [--no-merged[=<commit>]] [--contains[=<commit>]] [--no-contains[=<commit>]] [--points-at=<object>] [--ignore-case] [<patterns>...]` | List refs with prefix or glob filtering. See [reference formats](#reference-formats). |
| `cat-file (-e\|-p) <object>` and `cat-file (--batch\|--batch-check\|--batch-command)[=<format>] [--buffer] [-Z]` | Check existence silently with -e. Pretty-print a tree in `ls-tree` form and stream raw blob, commit and tag bytes. Batch mode streams one response for each newline-delimited (or, with `-Z`, NUL-delimited) request, including a `missing` response for an unresolved name. `--batch-command` reads `contents <object>`, `info <object>` and, with `--buffer`, `flush`. Formats accept `%(objectname)`, `%(objecttype)`, `%(objectsize)`, `%(objectsize:disk)` and `%(rest)`. Other atoms, including `%(deltabase)`, are refused. Without `--buffer`, each response is flushed. |

Apply checks all patches before publishing the first worktree or index change.
Read-only checks and reports leave repository files untouched. Mutating apply
journals the old and new files and any index transition. A patch to the
worktree alone, or with `-N`, keeps the images inside the journal and writes
no objects. With `--index` the images are stored as objects. A patch to one
path of the worktree is a single rename or removal and needs no journal. A
fresh mutating apply replays a pending journal before reading
another patch. Recovery accepts only the old or already-published value at
each destination. The operator must confirm the old process is gone before
clearing its stale locks. See [ADR 0003](decisions/0003-local-write-lifecycle.md).

For large checksummed index edits, the private `rgit apply 3` journal
can store both versions of each changed 4 KiB block and both index tails
instead of two full copies. Recovery combines these with the unchanged
blocks of the current index, verifies both reconstructed checksums and
then compares the current bytes with the old and new images under
`index.lock`. Recover a pending v3 journal with this build or newer.
Older rgit versions cannot replay it. This build still reads v1 and v2
journals. Git's on-disk formats are unchanged (PWR-1117).

The index writer clears racy sizes before computing the checksum. It
can resume from a verified hash state only for a byte-identical prefix.
When reusing cached subtrees, ordered probes check each distinct packed
tree ID once even if many directories share it.

Mailbox replay records the expected commit before applying its checkout and
updating the ref. Replay recognizes an already-published commit and advances
past it. Its state is private to rgit under `rebase-apply`. Patch mail exchange
covers C Git's Git-style mbox output. Multipart messages, copy patches, merge
commits and empty commits are outside this slice. Reports and patch rendering
can differ in whitespace and hunk selection.

`grep` treats `-diff` and the built-in `binary` macro as binary, and
`diff` as text even with embedded NULs. Unspecified `diff` (including
`!diff`) and named drivers use the first 8,000 bytes for NUL detection.
Worktree and `--cached` searches use worktree `.gitattributes` with
index fallback. Commit searches use worktree rules without index fallback.
Common `info/attributes` wins over per-directory rules. As observed with
Git 2.54 and 2.56, raw tree IDs use content detection alone.

`grep -I` skips binary files and `-a` or `--text` searches all files as
text. As an extension, `--binary-files=binary|without-match|text` selects
the default, `-I` or `-a` behavior respectively. The last option wins.
Positive `--threads` and `grep.threads` values select up to four workers.
Zero asks for automatic sizing, up to eight workers. Searches of the
worktree, `--cached` and commits stream path batches in input order.
Object searches use one worker per 1,024 paths, and a single worker in a
repository with alternates, a promisor remote or replacement refs. Each worker
queues at most three batches while building the next, targeting 2 MiB each. A
single file's matches stay together and may exceed the target. With redirected
output, bare `-O` prints matches. Requests that require an external file pager
are refused.

Basic grep expressions support literals, dot, brackets and ASCII classes,
anchors, and repetition with `*`. Extended expressions add grouping,
alternation and bounded repetition. Word boundaries and case folding are
ASCII in these modes. Repeated `-e` patterns form alternatives. Group
expressions with separate `(` and `)` arguments. `--not` binds more tightly
than `--and`, which binds more tightly than implicit or explicit `--or`.
With `--all-match`, each top-level alternative must match at least one
line in the same file before inversion. `-o` or `--only-matching` prints
non-overlapping, nonempty spans, one per row. An empty first match ends
that line's output. `--column` reports one-based byte positions. Counts
refer to selected lines, and `-v` prints whole selected lines even with
`-o`. Paths accept literal names, directory
prefixes and globs. Grep bounds regex construction, word-boundary retries and
retained lines separately for each file, so repository size does not exhaust
the budget. Other regex searches and patch context matching keep a fixed work
budget for the whole operation.
Grep counts lines present in the file. Some C Git regex searches can also
report a zero-length match after the final newline. Git for Windows omits an
empty last line from matches and context; rgit reports it on every platform.
In text containing NUL bytes, dot and negated classes match a NUL in rgit.
C Git's result depends on the platform regex library, and glibc does not
match one. With `-w`, rgit
always tests the longest match from each start. C Git also leaves that to the
platform library, and on macOS it can miss a longest match of a group with a
bounded repetition such as `(.){1,3}`.
Basic and extended patterns refuse platform-dependent escapes such as
`\b`, `\<`, `\>` and backreferences with exit 128. Outside macOS, extended
patterns accept `\w`, `\W`, `\s` and `\S` as ASCII classes and treat `\d`
and `\D` as literal letters. On macOS these six escapes also return 128.
Use `[[:space:]]` and `[[:digit:]]` for portable whitespace and digit
classes. With `-A`, `-B`, `-C` or
`--break`, C Git 2.56 can omit or reorder binary-match notices; rgit reports
each matching binary file once in path order.

`-m` reasons, including those containing line feeds or carriage returns,
are recorded in C Git's one-line form in both reference backends. The
message ends at NUL, and each run of space, tab, line feed or carriage
return becomes one space, with leading and trailing runs dropped.

Files-ref batches prepare all checks and acquire publication locks before
committing. Each files-ref rename remains separately visible to readers and
a crash between renames may expose a prefix of the batch. A reftable batch
publishes through one stack-list rename. Symbolic HEAD targets the current
branch, and other symbolic ref mutations are outside this slice. The
plumbing commands use raw object bytes and bypass checkout conversion.

## Tree and index plumbing (experimental)

Object lookups accept `:path` for the staged object and `:0:path` through
`:3:path` for an explicit index stage. Paths here are repository-relative.
`ls-files --deleted` omits files replaced by directories, which still appear
under `--modified`. With `--directory --no-empty-directory`, directories
containing only excluded files are omitted.

| Invocation | Contract |
| --- | --- |
| `merge-tree --write-tree [--merge-base=<commit>] [--allow-unrelated-histories] [--name-only] [--[no-]messages] [-z] [-X <option>\|--strategy-option=<option>]... <branch1> <branch2>` | Merge two commit trees in memory. Print the resulting tree ID and exit 0 for a clean merge or emit conflict stages or names and exit 1 for conflicts. Conflicted text is stored with markers. Accepts `-X` / `--strategy-option` (`ours`, `theirs`, `patience`, `histogram`, `diff-algorithm=*`, whitespace options, `renormalize`/`no-renormalize`, `no-renames`, `find-renames[=<n>]`, `rename-threshold=<n>`). Paths added under a directory the other side renamed follow `merge.directoryRenames` as `merge` does. Loose blobs and trees are the only writes, including in bare repositories. |
| `range-diff (<base> <rev1> <rev2>\|<range1> <range2>\|<rev1>...<rev2>)` | Compare non-merge commits as two patch series. Print corresponding, changed, removed and added commits and byte-preserving inner diffs. |
| `write-tree [--missing-ok] [--prefix=<subpath>/]` | Store the staged tree or subtree and print its ID. Refuse unmerged entries. Validate referenced blobs unless missing objects were explicitly allowed. A literal dot prefix reports `prefix . not found` and exits 128. Core path checks still apply before any index refresh (PWR-1042). |
| `read-tree [--recurse-submodules] [--no-sparse-checkout] [-n\|--dry-run] [--empty\|--reset\|-m\|--prefix=<subpath>/] [-u] [<tree-ish>...]` | Empty, replace or combine the index, including two-tree carry-forward and conflict stages with up to six merge bases. `-u` projects a merge, prefix or reset into the worktree. Dry runs validate obstructions without publishing an index or worktree changes. |
| `update-index [--verbose] [--add] [--remove] [--force-remove] [--cacheinfo <mode>,<oid>,<path>] [--chmod=+x\|-x] [--[no-]skip-worktree] [--[no-]assume-unchanged] [--] [<path>...]` | Batch literal path edits, cache entries and per-path flags in one index publication. Cache entries require present blob objects except for gitlinks. A nested repository with a directory or a gitfile pointing into the common modules directory stages its HEAD as mode 160000. |
| `update-index (--again\|-g) [<pathspec>...]` | Re-stage selected stage-zero entries whose mode or object ID differs from HEAD, including new entries. An explicit `--remove` drops a skipped entry without reading its worktree contents. |
| `update-index [-z] --index-info` | Apply a stream of cache records, removals and numbered conflict stages in one index publication. New staged blobs must exist. Newline-delimited input accepts C-quoted paths. NUL-delimited input uses literal path bytes. |
| `update-index [--[no-]split-index] [--untracked-cache\|--no-untracked-cache\|--force-untracked-cache]` | Write the index as a split index with a fresh shared base, as a complete index, or with an empty or no untracked cache. The last cache option wins. A request against `core.splitIndex` or `core.untrackedCache` prints Git's warning. |
| `update-index --test-untracked-cache` | Probe that directory modification times change on create, delete and rmdir inside the worktree, print Git's `Testing mtime in '<worktree>' ...... OK` report, and exit 1 when a check fails. The index is not written. |
| `update-index --show-index-version` | Print the stored format version, or zero for an absent index. |
| `rev-parse --shared-index-path` | Print the verified split-index base path, or nothing for a complete index. |
| `update-index [--ignore-missing] [--unmerged] [--ignore-submodules] --refresh\|--really-refresh` | Recheck tracked bytes before refreshing clean entries' cached stat data. Reports dirty or unmerged paths and exits 1 when those paths remain. The staged object IDs and modes are preserved. A dirty entry with a racy timestamp gets a zero cached size when rewriting the index. `--really-refresh` checks assume-unchanged paths and clears the flag for dirty paths. |
| `diff-tree [-r] [--root] [--no-commit-id] [--raw\|--name-only\|--name-status] [--numstat] [--stat] [-z] [--quiet\|--exit-code] [-M[<n>]] [--stdin] [<tree-ish> [<tree-ish>]] [-- <paths>...]` | Compare trees or a commit and its single parent. With `--stdin`, accept commit IDs, a commit ID with a replacement parent, or pairs of tree IDs. |
| `diff-index [--cached] [--raw\|--name-only\|--name-status] [--numstat] [--stat] [-z] [--quiet\|--exit-code] <tree-ish> [-- <paths>...]` | Compare a tree with the index or tracked worktree files. |
| `diff-files [--raw\|--name-only\|--name-status] [--numstat] [--stat] [-z] [--quiet\|--exit-code] [-- <paths>...]` | Compare the index with tracked worktree files. |
| `check-ref-format [--[no-]allow-onelevel] [--refspec-pattern] [--normalize] <refname>` and `check-ref-format --branch <name>` | Validate native reference bytes using the kernel rules. Full-name validation exits 0 or 1. A full-name operand beginning with a dash is a usage error (129). Branch validation prints the valid name or exits 128 for an invalid branch. `@{-n}` uses prior checkout records in the HEAD reflog. |

Both hashes and reference backends are supported. Raw diffs use full-width IDs
and NUL-delimited paths under `-z`. Path filters are literal files or directories.
Summary output includes binary sizes in `--stat` and dash counts in `--numstat`.
Diff statistics for unmerged entries and gitlinks are outside this slice.
`diff <merge> <parent>...` and `diff <merge>^!` print combined merge diffs
(see [combined diffs](#combined-diffs)). Contextual worktree
conversion uses the existing inspection policy. Refresh is a standalone mode
and refuses gitlinks.

Merge-tree uses the kernel entry selection and text merge engine, and uses the
shared rename detector. Automatic selection folds multiple best common
ancestors as described under [history integration](#history-integration-experimental),
and short-circuits identical left and right trees without writing objects.
Supply `--merge-base` to select a base explicitly. Both commands accept
`--allow-unrelated-histories` to use an empty base for unrelated tips.
Both preserve the original stage for a split rename, resolve split renames
into occupied destinations as add/add merges alongside the rename/rename
conflict, and perform a nested three-way merge when both sides modify a
renamed source whose destination collides with another path (using width-8
inner markers when the nested merge conflicts, and keeping the destination
unmerged whenever the inner merge conflicted even if the colliding side is
empty or matches the conflict-marked bytes). Similarity, conflict marker
placement, and messaging can differ for ambiguous changes. Custom merge drivers and conflict marker settings are refused when a
content merge would use them.

Range-diff skips equal subtrees when collecting changed paths for each patch.
Explicit two-dot operands whose endpoints resolve to the same commit are a
usage error (129). An empty traversal between distinct endpoints remains valid.
Range-diff first matches identical normalized patches. Approximate matching
scores a window of eight older-series candidates on either side of each ordinal
for up to eight paths and the commit subject, with at most 1,024 line hashes
per signature. The candidate budget is at most 144 per newer patch. Patch
metadata and normalized hunk content are retained for inner diffs. Matching
can differ from C Git's global assignment on dense, ambiguous or heavily
rewritten series.

Index writes support complete v2, v3 and v4 indexes. Set
`update-index --index-version 2|3|4` to rewrite the index in one
transaction. Writers honor `index.version`, keep an existing v4 index when
the setting is absent, and use v4 for new indexes under `feature.manyFiles`.
For a configured version of 2 or 3, writers use v3 when extended flags
are needed and v2 otherwise. Writers that preserve split-index policy honor
`index.skipHash` (default true with `feature.manyFiles`) by leaving a zero
trailer on the main index. The shared base retains its identifying checksum.
Version-only rewrites smudge retained racily-clean entries so a newer index
timestamp cannot hide content changed without a metadata transition.
Version 4 uses Git's path-prefix compression, including repeated paths at
different conflict stages. Readers accept `EOIE` and `IEOT` as optional
extensions. Writers rebuild both extensions for a nonempty v4 index. They publish through
`index.lock` after comparing the previously read index. A worktree projection
verifies the tracked preimage for a merge and preserves unrelated untracked
files. Reset permits an already materialized target with matching content.
At process interruption the index is wholly old or new, and some worktree
leaves may already be updated. Clear only a lock known to belong to the
interrupted process and repeat `read-tree --reset -u <tree-ish>` against the
desired tree. With sparse checkout enabled, a worktree update applies
the active patterns to stage-zero entries. `--no-sparse-checkout` bypasses
that recomputation and can leave unchanged skipped paths absent. A read-tree rewrite can expand a sparse
index to full entries. `checkout-index --ignore-skip-worktree-bits` can
materialize excluded paths. Refreshing a compressed sparse index through
checkout-index and unsupported checkout conversions remain unavailable. Split indexes are read and written as described in [split
index and untracked cache](#split-index-and-untracked-cache).

A hard reset keeps the assume-unchanged flag for an unchanged staged
object. When the target changes that object, rgit verifies the worktree
preimage before replacing it and clears the flag on the new entry.

For replacement and empty reads, `read-tree` accepts a missing or empty
`GIT_INDEX_FILE` under the worktree or directly in its Git directory. It
locks and compares that file independently. Alternate-index merges and
worktree updates are refused.
`apply --cached` patches the index that `GIT_INDEX_FILE` names, wherever
it lies, and takes a relative name from the top of the worktree
(PWR-1130). It leaves the repository's own index, the worktree and the
apply journal alone. New blobs are stored first. The file is then locked
as `<name>.lock`, compared with the image the patch was planned on and
replaced by one rename. A lock name, a directory and a missing or damaged
file are refused before any object is written. With an alternate index,
`apply --index`, `--3way`, `--intent-to-add` and `--reject` exit 128 as
unsupported before any write. A worktree-only `apply` reads no index.
Naming the repository's own index selects the ordinary apply. Other
commands that read or write the index, such as `write-tree`, use the
repository's own index whatever the variable names.
Repositories using `extensions.compatObjectFormat` remain unsupported.
Index writers require valid object IDs even when Git's test-only null-ID
override is set.

## Split index and untracked cache

Every index reader (status, diff, ls-files, add, commit, checkout, reset,
restore, rm, mv, stash, merge, write-tree and the plumbing commands) accepts
a split index. The `link` extension's delete and replace EWAH bitmaps are
applied to the entries of `sharedindex.<oid>` read through the index's own
Git directory (the per-worktree directory for a linked worktree). The
shared file must be a regular file whose trailing checksum equals the
linked object ID and which carries no nested link. A missing, corrupt,
symlinked or mismatched base, a bitmap beyond the base, a renaming or
doubly marked replacement and an unnamed addition all fail the read with
exit 128 and leave the index unchanged.

`add`, `commit` (including `-a`), `update-index`, `read-tree`, `reset`,
branch and path `checkout`, `restore`, `rm` and `mv` keep the split mode:
`core.splitIndex=true` or `false` forces it on or off, and an unset value
keeps the current mode. They reuse the current base while the replaced,
added and deleted rows stay within `splitIndex.maxPercentChange` percent
(default 20; 0 always writes a new base, 100 never does), and otherwise
write a new base. Replaced rows use Git's empty-name form, bitmaps use
Git's exact sizes, and both indexes keep the configured index version.
A new `sharedindex.<oid>` is written to its lock, synced and renamed
without replacement before the index lock that names it is written, so a
published or pending index only names a durable base. An identical
existing base is reused. Other index writers (merge, rebase, cherry-pick,
apply, am, bisect, submodule and sparse-checkout) publish a complete
index, which drops the link and the untracked cache; Git reads it normally.
rgit never deletes old shared indexes; Git's `splitIndex.sharedIndexExpire`
cleanup removes unreferenced ones.

The `UNTR` untracked cache is decoded and re-encoded byte for byte. A fresh
cache from `update-index --untracked-cache` matches Git's bytes, including
the `Location <worktree real path>, system <kernel name>` environment
string. The same writers that keep the split mode keep the cache: under
`core.untrackedCache=true` they create it when it is missing, under `false`
they drop it, and under `keep` or no setting they keep it. When a write
adds or removes a tracked path, every cached directory from the root to
that path's parent is marked invalid and its untracked list cleared, so Git
rescans exactly those directories. A cache rgit cannot decode is replaced
by a fresh one. Normal status reuses the cache as described below and
rescans directories these writers invalidated.

Differences: `--test-untracked-cache` runs rgit's own six directory-mtime
checks in a scratch directory named `.rgit-mtime-test-*`; the failure report
is rgit's. Sparse indexes are never combined with a split index: a sparse
writer publishes a complete index.

## Portable path components

The kernel rejects raw components ending in a dot or ASCII space on every
platform to avoid ambiguous Windows names. This is stricter than the index
policy observed with C Git 2.56.0 on macOS. With `core.protectNTFS=true`,
`git update-index --add --cacheinfo` accepted both `foo.` and `foo `, and
`git ls-files -z` preserved both spellings. This comparison covers index
entries only. It makes no claim about native Windows checkout.

## Pathspecs

PWR-488 adds one byte-preserving pathspec engine (`rgit-core::pathspec`) for
`status`, `diff`, `diff-tree`, `diff-index`, `diff-files`, `log`, `grep`,
`ls-files`, `add`, `rm`, `restore`, `checkout -- <pathspec>` and
`stash push -- <pathspec>`.

- **Wildcards.** Default items use Git wildmatch where `*` and `?` also match
  `/`; `:(glob)` follows pathname rules (`*` stops at `/`, `**/`, `/**` and
  `/**/` span directories). Brackets, character classes and backslash escapes
  are supported, and `:(literal)` disables them. An item first matches its
  exact spelling and leading directories literally, so `[x]` and `star*` select
  files with those names. Matching is dynamic programming over pattern and path
  bytes, bounded by their product; no pattern backtracks exponentially.
- **Magic.** Long form `:(top,literal,glob,icase,exclude,attr:...)` and short
  forms `:/`, `:!`, `:^` and `::` are accepted. Unknown, unimplemented and
  incompatible magic (`glob` with `literal`) refuse with C Git's message before
  any read. Items are joined to the `-C` directory unless `top` is given; that
  prefix stays literal and case-sensitive under `icase`. `attr:` requirements
  (`NAME`, `-NAME`, `!NAME`, `NAME=VALUE`, space-separated) are evaluated with
  the anchored worktree `.gitattributes` and `info/attributes` engine.
  `GIT_LITERAL_PATHSPECS`, `GIT_GLOB_PATHSPECS`, `GIT_NOGLOB_PATHSPECS` and
  `GIT_ICASE_PATHSPECS` apply with C Git's precedence and incompatibility
  errors.
- **Exclude-only lists.** As in C Git, `ls-files`, `grep` and `rm` include the
  current directory implicitly; the other commands include the whole tree.
- **Untracked directories.** `status` collapses an untracked directory only
  when an item selects the whole directory; otherwise selected files are
  listed. As in C Git, `attr:` items never collapse a directory, and a wholly
  untracked directory is entered only when an item without attributes may
  select below it or an item's attributes hold for the directory itself.
- **Tree walks.** `log` and tree diffs also match a glob against the rest of a
  path whose leading directories equal the pattern's leading bytes, as C Git's
  tree walk does.
- **Historic file modes (PWR-880, PWR-1093).** Repository readers accept
  octal modes with leading zeroes or extra permission bits. The file type
  selects directories, symlinks, gitlinks or regular files. Only the owner
  execute bit selects `100755` for a regular file. For example, `100664`
  reads as `100644`, and `040000` names a directory. Malformed digits,
  overflow and unknown types still fail. Reads and repacking preserve
  stored bytes and IDs. New trees use canonical modes, the kernel parser
  stays strict and `fsck` checks the original spelling.
- **ls-tree** accepts only literal items with `top` and `literal` magic; glob
  characters are literal and other magic refuses with C Git's wording.
  A trailing slash, dot or parent component selects directory contents.
  Gitlinks match `-d` and a trailing slash but are never traversed.
  Output modes are mutually exclusive (exit 129). Formats accept
  `%(objectmode)`, `%(objecttype)`, `%(objectname)`, `%(objectsize)`,
  `%(objectsize:padded)`, `%(path)`, `%%` and `%xHH`. With `-z`, each record
  ends in NUL. The built-in templates emit raw paths while a path atom in
  a custom format retains Git quoting. A missing blob prints `BAD` under
  `-l` and fails an explicit size lookup. The listing honors
  `core.maxTreeDepth` (default 2048) when entering a subtree. A limit
  failure returns 1 and retains earlier rows. A missing or malformed
  subtree still fails before any output. This limit applies here to
  `ls-tree` only. Other walkers retain their own resource limits.
- **Partial stash.** The index commit records the whole index and the worktree
  commit records the index with the selected paths' worktree content; with
  `-u`, only selected untracked files are saved. Selected paths then return to
  `HEAD` in the index and worktree, while other paths keep their staged and
  unstaged changes. The workflow is the existing stash lifecycle: objects
  first, stash ref and reflog under locks with compare-and-swap, worktree
  cleanup, then the index. Items matching nothing refuse with C Git's
  `:(prefix:N)` wording before any write.
- **Differences.** Lexical `..` past the worktree root always refuses (C Git
  silently ignores `:(top)../x`). `.git` components refuse instead of matching
  nothing. `attr:` items in `grep` and the diff plumbing commands refuse with
  an unsupported-capability error. `log --follow` requires one literal path.
  Unmatched restore and checkout items report a pathspec error and exit 1.

### File input, selection and removal (PWR-663)

`add`, `checkout`, `restore`, `rm`, `stash push`, `reset` and `commit` share
`--pathspec-from-file=<file>` (use `-` for stdin). Lines accept C quoting
and CRLF. With `--pathspec-file-nul`, records keep quotes and newlines.
Both forms still interpret pathspec magic. Mixing a file with path
arguments or patch selection fails before changing repository state.
Global `--literal-pathspecs`, `--glob-pathspecs`, `--noglob-pathspecs` and
`--icase-pathspecs` apply the same defaults as their environment settings.
Bare history queries use a root-relative prefix. With `core.quotePath=false`,
name listings preserve high bytes and still escape quotes, backslashes
and control bytes. NUL output always preserves the original bytes.

- A path reset replaces matching index rows from the requested tree and
  leaves HEAD and worktree files alone. An initial tracked path can omit
  `--` when it does not resolve as a revision. After `--`, unmatched items
  are ignored.
- A path commit uses worktree content for selected tracked files and HEAD
  for other paths. `--include` includes other staged content. Both use
  the existing commit-all recovery journal for the real index. The
  temporary index for hooks and the committed tree use the selected view.
- `add -n` and `rm -n` preview changes without publishing them. `rm`
  skips paths outside the sparse checkout unless given `--sparse`.
  A selection confined to skipped paths exits 1 unless `--ignore-unmatch`
  is set. Sparse removal supports full indexes and cone sparse indexes.
- Standalone `replay` explicitly refuses before external command dispatch.
  `commit -p` uses the same hunk prompts as `add -p`. A pathspec limits
  the offered changes. The commit includes existing staged changes and the
  accepted hunks. Staging and committing are separate operations, so a
  later commit failure can leave accepted hunks staged. The interactive
  menu and combining patch mode with other selection modes are unsupported.
  Non-quiet commits report the shortstat and mode summary of the published
  tree relative to the first parent or the empty tree.
- Branch checkout, switch and merge record the stat data of every file they
  install, including symlinks and converted files, so `git diff-files` finds
  them clean without a refresh. The journal plans the index without it.
  They also record the cached trees. As in C Git, they first refresh the
  rows they carry over: a file that was touched or copied but not edited
  gets its new stat data. The list of carried changes is skipped when the
  new index equals HEAD and all stat data still matches.
  Split and sparse indexes leave inode and timestamps unset until refresh.
- Stash patch selection
  uses the tracked-file capture and publication lifecycle described below.

## Index, status and diffs

Status applies `core.ignoreCase` from the full configuration stack, including
`-c`, to both untracked path comparisons and the untracked cache.

Index reads verify present checksums and structural ordering; Git's all-zero
checksum omission is accepted. Symlink and special index files are refused.
Missing indexes are
empty. A split index is combined with its verified `sharedindex.<oid>`
base. Sparse v3 and v4 images with an empty
`sdir` extension use stage-zero tree entries with a trailing slash and
SKIP_WORKTREE. Full-index consumers expand those trees from the object store.
`ls-files --sparse --stage` lists stored directory entries without opening
their trees when no pathspec or worktree selection is given. Trees and index
paths retain byte ordering and conflict stages. Malformed paths fail.
Read-only commands decode the index into one contiguous byte image with
fixed-size row offsets ([ADR-0009](decisions/0009-slab-index-reader.md)).
That reader accepts exactly what the owned reader accepts. For indexes of
4 MiB or more it verifies the checksum alongside row decoding while status
and diff resolve their comparison trees. Status analysis begins only after
both checks succeed. Diff compares beside the checksum and returns nothing
until it matches. Index-to-worktree diff borrows paths
from the slab and keeps owned rows for changed paths, conflict stages and
explicit copy searches. Large unrestricted worktree diffs use up to 12
workers for no-follow stat checks and content verification. APFS directory
observations can be prefetched by up to 18 workers.
Nothing derived from the index is used unless the checksum
matches, and a mismatch is reported before structural errors.
Status, diff and listing never refresh or write an index, store a Git blob, or
acquire an index lock. Tests snapshot repository and worktree bytes around inspection;
those snapshots do not detect same-byte rewrites or metadata-only touches.

Status, worktree diff and ordinary `add` use the Git index stat cache.
A matching stage-zero entry can skip a content read when its mtime in
whole seconds precedes the index mtime. Equal or later mtimes are racy
and cannot establish a stat match. Checks include type, size, mtime,
ctime, Unix inode and the executable bit. Git's stat comparison ignores
device numbers, which can change on remount. APFS generation baselines
still require the same device and full file ID. `core.fileMode=false`
ignores the executable bit and `core.trustctime=false` ignores ctime.
`core.checkStat=minimal` limits the metadata comparison to size and
whole-second mtime while retaining type and mode checks. As in Git, edits
that preserve the compared fields may go undetected. Git for Windows
records creation time for ctime, so an in-place rewrite can preserve it.

On macOS APFS, a stat or monitor match for a regular file also requires a
positive live write generation. A fresh C Git index needs no sidecar or
initial content scan. A writable shared mapping forces a read even when
all stat fields match. After final unmap, ctime normally advances. An
existing `rgit-apfs-gen` baseline also checks the generation when ctime
is ignored. Status and worktree diff can seed a baseline when a stat
mismatch leads to verification of unchanged raw bytes. A stat match
alone never seeds one. `rgit.apfsGenCache=false` or `never` disables
sidecar reads and writes while retaining the live guard. Setting
`GIT_OPTIONAL_LOCKS=0` prevents sidecar publication and preserves existing
baseline checks. On large worktrees status can reuse complete APFS directory
observations from the untracked walk for the tracked scan. Incomplete
listings fall back to ordinary directory enumeration.
[ADR-0010](decisions/0010-apfs-mmap-detection.md) describes the evidence
and per-worktree publication protocol.

With a precise filesystem monitor reply and a decodable `FSMN` bitmap,
status and worktree diff can skip monitor-valid rows that the monitor
did not report. In normal mode without `--ignored`, status reuses the
`UNTR` untracked cache when its identity, exclude sources and directory
list still match. It rescans directories
that are reported or whose stat data changed. A changed `.gitignore` falls
back to the full walk. `-uno` skips the untracked walk entirely.
Status leaves the index and its extensions intact. rgit
connects to the builtin monitor daemon by the socket's absolute path. When
`.git/fsmonitor--daemon.ipc` is longer than the platform's Unix socket path
limit (104 bytes on macOS), rgit cannot connect. It then declines the
monitor and checks every row's stat data, while C Git still uses the
daemon. rgit reads
no global excludes file, so it does not reuse a cache that consulted one.
Stat comparisons include nanoseconds, so rgit can read a file that a
seconds-only C Git build trusts.

Status and cached diff compare the selected tree (HEAD by default) with
the index through the `TREE` extension. They skip
any directory whose cache-tree node equals the corresponding tree. Without
a usable extension, they hash the index's trees in memory and read only
differing directories. Tree-to-tree diff skips equal subtree IDs and
directories outside the selected paths. With `--find-copies-harder`, an
addition can require unchanged sources from the old tree.

Builtin text/EOL/ident conversions and clean filters participate in worktree
comparisons. Custom attributes/excludes paths are refused. Status inspects
populated gitlinks: see [submodule inspection](#submodule-status-and-diff). Status includes untracked directory collapsing,
intent-to-add, mode/type changes and all seven conflict stage combinations.
Status detects renames by default and accepts `--no-renames`. Status accepts
[pathspecs](#pathspecs) in every output format.

Diffs support text patches, binary change notices, modes and symlink targets.
`diff --binary` emits reversible Git binary patches with full object IDs.
For inputs up to 256 KiB it tries the pack writer's bounded delta matcher
and emits a delta when smaller, otherwise a literal. Match choices and
compressed bytes can differ from Git. `apply` accepts Git binary literal
and pack-delta hunks, including binary copies. A copy reads the original
source without consuming it. Text copy patches remain unsupported. Before
publication, apply checks full binary preimage and postimage IDs and
verifies that a supplied reverse hunk restores the original bytes. `-R`
exchanges the two directions. For copies, it exchanges the endpoints
and refuses to overwrite an existing destination. Invalid binary data
aborts the entire plan, even when Git diagnoses a corrupt hunk and exits
zero. A NUL after the first 8,000 bytes of either image may appear in a
text hunk. Patch framing still rejects NULs.
Unmerged paths print combined conflict patches. Gitlinks render as in
[submodule inspection](#submodule-status-and-diff). See
[revision diff and literal path filtering](#investigation-and-interchange-experimental). Name output can report conflicts
as U; requesting an unsupported patch is an error before any stdout is written.
`--no-ext-diff` and `--no-textconv` are accepted; drivers and textconv are never
executed. Output and file contents
are buffered; there is no total-memory bound for large files or patches yet.

With the default Myers algorithm and with `--minimal`, text patches mark the
same lines as changed as Git 2.56 (PWR-917). The search order and
tie-breaks, the lines left out of the search, the cost limits of an
expensive comparison, the sliding of changes and the indent heuristic were
fitted to black-box runs of C Git. `--no-indent-heuristic` and
`diff.indentHeuristic=false` turn the heuristic off. With `-U0` and no
function context, an identical tail is ignored in 1024-byte blocks before
the comparison, as in Git. The cost limit grows with the file size and is
verified up to nine million lines. `--minimal` searches exactly for 2^32
steps and then applies the default limits. Git has no such bound.
`--patience` and `--histogram` count common leading and trailing lines
when selecting anchors. Even a pure insertion or deletion can change
which run histogram selects. When a histogram change slides next to a
change on the other side, rgit waits for merges on the moving side to
finish. It then searches each resulting replacement once with Myers,
starting with the side that moved (PWR-1007).
Histogram recurses without a depth limit. A run whose rarest line occurs
more than 64 times on the old side of a range is not an anchor, and a
range without a usable run is searched with Myers, as in Git (PWR-1128).
The scan is exact for 2^32 steps per file pair and then leaves the
remaining ranges to the default search. Git has no such bound.
`--patience` and `--anchored` stop recursing at 24 levels, or once the
ranges they visit exceed 32 times the combined line count, and search
the rest with Myers.
With `--function-context` or `--ignore-blank-lines`, hunk ranges can differ
from Git for the same changed lines. Combined diffs, word diffs and patience merges
use the same search and sliding without the indent heuristic, and can differ
from Git. `log -L` applies the heuristic, but prints no heading text and can
still select another range beside a change. `log -p` and `show` with default
options do not use this alignment yet. Tests that do not compare patch text
apply the result with C Git and compare resulting tree IDs.

Revision diffs accept `A..B` to compare both endpoints and `A...B` to
compare the merge base with `B`. Omitted endpoints denote `HEAD`. A
three-dot range with multiple bases warns and uses the first base in the
same traversal order as C Git, including commit-graph priority. Unrelated
histories fail. Pathspecs after `--` and diff output options apply to the
selected comparison. `--cached` refuses ranges.

Before reading worktree content or attribute/ignore metadata, inspection rejects
symlinked tracked parents, special tracked leaves and symlink/special metadata
files. Status conservatively scans directory entries, including ignored
directories, without following symlinks or descending into nested repositories.
It refuses more than 33,554,432 entries or metadata files over 8 MiB. This may
refuse a repository that Git accepts. `-uno` skips the walk for untracked paths. With
`--ignored`, a directory whose entries are all ignored is listed file by file;
C Git collapses it to the directory. Porcelain v2 sorts unmerged rows with
the other tracked rows by path; C Git lists them after the changed rows.
Preflight is not a race-free filesystem sandbox: a concurrent writer can replace
paths between checks and reads. Race-resistant file access remains a requirement
before claiming safe inspection of actively hostile worktrees.

## Local writes (experimental)

Files ref writers retry contended HEAD and loose ref locks for
`core.filesRefLockTimeout` (default 100 ms) and packed-refs locks for
`core.packedRefsTimeout` (default 1000 ms). Repository and worktree
configuration values are in milliseconds. Zero means one attempt and
-1 waits indefinitely. Only an existing lock triggers a retry. Ref values
are still checked under the acquired lock. Reftable list locks use
`reftable.lockTimeout`, falling back to `core.packedRefsTimeout` when unset.
Explicit reflog writes retry their log lock under `core.filesRefLockTimeout`.
Index and config locks are outside these settings.

`init`, `add` and `commit` follow decision 0003: objects are written before any
index or reference names them; the index, `HEAD` and loose refs are replaced
only through an exclusively created `<file>.lock`, written and renamed;
reference updates compare the expected value while holding the lock. A held
lock refuses the operation (exit 128, naming the lock) and is never removed by
rgit. Power-loss durability follows Git-compatible `core.fsync` (default
`committed,-loose-object`, syncing `pack`, `pack-metadata`, `commit-graph`, and
`derived-metadata` while skipping `loose-object`, `index`, `reference`, and
`worktree`), `core.fsyncMethod` (default `fsync`, plain `fsync(2)` on Unix and
macOS; also `writeout-only`, `batch`, and explicit `full` for `File::sync_all()`
/ macOS `F_FULLFSYNC`), and deprecated `core.fsyncObjectFiles`
(`true`/`batch`/`false`, overridden by `core.fsync`). Set `core.fsync=all` to
sync every component and parent directory on Unix (`core.fsync=none` issues zero
syncs). Windows has no directory sync, so its guarantees are atomic visibility
only. Hooks never run.
The commit encoder accepts UTF-8. After message cleanup, even with
`--cleanup=verbatim`, it converts malformed bytes and the bytes of Unicode
noncharacters from Latin-1 to UTF-8 in the commit payload. The reflog
subject keeps its input bytes. Git's encoding warning is not emitted.
The SSH signature support below applies to `commit`, `commit --amend`
and annotated tag creation.

With `core.symlinks=false`, checkout projects tracked links as regular files
containing the target bytes. Staging an edited target preserves mode `120000`.
An actual symlink is read without following it.

An ordinary commit omits intent-to-add paths and leaves them in the index.
Their containing directories stay invalid in the cache-tree. A staged gitlink
records mode `160000` and the child commit ID without importing child objects.
`mv` carries index flags with renamed files. `rm`, `checkout -b` and `switch -c`
preserve intent-to-add, assume-unchanged and skip-worktree on retained rows.
Directories containing only intent rows contribute no subtree. Updating one
of those paths rebuilds its ancestors while retaining valid siblings
(PWR-1037). A null gitlink ID prevents tree and commit publication even
with `write-tree --missing-ok` (PWR-1038).

Every refusal below is a capability, format or input check that happens before
the first object or index write. Lock contention is different: it is detected
when the lock is taken, after the operation has written the new objects it
needs, so a refused `add` or `commit` behind a held lock can leave new complete,
unreferenced loose objects (existing objects, refs, index and worktree are
unchanged). This follows the objects-before-names rule.

- Repositories: bare repositories for `add` or `commit`, unsupported extensions
  at discovery, and `index.version` outside 2 through 4.
  With sparse checkout enabled, add skips paths outside the rules and
  refuses an explicitly named excluded file.
  rgit refuses in-progress merge, cherry-pick, revert, rebase or
  sequencer state started by another implementation. See [History
  integration](#history-integration-experimental) for rgit's stopped operations.
- Paths: absolute paths and paths leaving the worktree, pathspecs matching
  nothing, explicitly named ignored paths and any pathspec
  under an ignored directory (C Git stages tracked content there but exits 1;
  rgit refuses the whole call), symlinked parents, explicitly named special
  files (FIFOs/sockets found while walking a directory are skipped), paths inside
  nested repositories, unborn or missing nested repositories, skip-worktree
  and assume-unchanged entries,
  and case-fold or Unicode-normalization spelling
  collisions when `core.ignorecase`/`core.precomposeunicode` is set.
  CLI `add` with an explicit pathspec, `-A`, `-u` or `--resolved` can
  resolve plumbing-created conflict stages. The library's default `AddOptions` still refuses them.
- Content: unsupported or malformed encodings, irreversible line-ending
  conversion with `core.safecrlf=true`, and executable filters outside the CLI
  launch policy.
- Commit: unmerged entries, a HEAD outside
  `refs/heads/`, symbolic or symlinked branch refs, identities containing `<`,
  `>`, newline or NUL, a NUL in the message, and an unchanged tree without
  `--allow-empty`.

Differences from C Git:

- `init` refuses an existing repository instead of reinitializing it. Its
  config mirrors C Git's probes (filemode, symlinks, ignorecase,
  precomposeunicode) but writes no hooks, description or `info/exclude`.
  The default branch is `master` because global `init.defaultBranch` is not read.
- `add` skips matching non-racy tracked files after the stat and APFS
  checks above. Active conversions, filters, conflicts and explicit
  transformations such as `--renormalize` require verification.
  Regular files larger than
  `core.bigFileThreshold` (default 512 MiB) with no active conversion or
  filter stream into a pack. Files at the threshold, smaller files and
  converted content use the buffered path. Repository diffs classify
  content above the threshold as binary. Existing object reader size
  limits still apply. Racily clean entries are smudged unless the
  worktree file is proven unchanged, as C Git does. Plain files above
  256 KiB are streamed into loose objects.
  Resolve-undo and fsmonitor extensions are dropped when the
  index is rewritten (after an rgit `add`, `git update-index --unresolve` and
  `git checkout -m` can no longer restore a resolved conflict). No `safecrlf` warnings are printed.
- `commit -m` applies C Git's default `whitespace` message cleanup and trims
  identities like C Git (leading/trailing whitespace and `,:;<>"'`; inner
  `<`, `>` and newlines removed), so identical inputs produce identical commit
  IDs; tests compare them byte for byte. It never runs hooks or editors.
  During rgit history integration, regular `commit` can finalize a stopped
  merge with a fully resolved index. Amend requires an idle repository.
  Identity comes from `GIT_{AUTHOR,COMMITTER}_{NAME,EMAIL}` or
  repository-local `user.*` only. Without `GIT_*_DATE` both timestamps use one
  reading of the current time with a `+0000` offset (no local time zone).
  Dates accept `[@]<seconds> <±hhmm>`, ISO 8601
  `YYYY-MM-DD[T ]HH:MM:SS[.fraction]` with `Z`, `±HH:MM` or `±HHMM`, and
  RFC 2822 dates with an explicit time zone; zone-less dates and approximate
  dates are refused for commit identities. Nothing to commit and an empty message exit 128, not 1. `commit` reads the index without taking
  `index.lock`, so it commits the index snapshot it read; a concurrent `add`
  published after that read is not included.
- Objects are always written loose (zlib level 1); there is no packing or
  auto-maintenance. Reflog lines are appended under the reference lock before
  the rename, in C Git's order, so a crash between the two leaves a line for
  an update that never became visible; see decision 0003 for the failure
  table. Every error says whether the reference was updated.
- Ignore and attribute rules come from the worktree, `info/` and
  repository-local config only, consistent with isolated discovery.
- `add` refuses absolute paths even inside the worktree, and `path/` must name a
  directory. A conflicted path is refused even without in-progress operation
  state (for example after a conflicting `git stash pop`), where C Git would
  resolve it. `add` can replace conflict stages during a stopped rgit history
  operation. Any skip-worktree, assume-unchanged or gitlink entry under the
  pathspec refuses the whole call.
- An empty directory left where a reference must be created (for example
  `refs/heads/a/` after `refs/heads/a/b` was deleted) is a conflict; C Git
  removes it and proceeds.
- A logged update of a branch takes `HEAD.lock` (as C Git does) to decide
  whether `HEAD`'s log receives the line, so a held `HEAD.lock` refuses it.
- Power-loss durability follows `core.fsync`, `core.fsyncMethod`, and
  deprecated `core.fsyncObjectFiles` resolved in standard Git precedence
  (system, global, local, worktree, `GIT_CONFIG_*`, CLI `-c`). When
  `loose-object` syncing is enabled, rgit syncs loose objects it writes plus a
  commit's parent/trees and the object `update_ref` publishes before
  publishing. Blobs another program wrote are checked for presence, not synced;
  packed objects written by rgit are synced by default (`pack` is enabled).
  Unlike C Git (which warns and ignores unknown `core.fsync` /
  `core.fsyncMethod` tokens), rgit fails closed with exit 128 on malformed
  values while keeping `rgit config` permissive so operators can inspect or
  `--unset` broken entries. rgit also accepts `worktree`, `multi-pack-index`,
  and `bitmap` in `core.fsync`, `full` in `core.fsyncMethod`, and `batch` in
  `core.fsyncObjectFiles`. A symlink or special file at a loose object path is
  refused.

Publication never replaces an existing entry: objects, `HEAD` and a new Git
directory are published by `hard_link` or an atomic no-replace rename
(`renameat` with `RENAME_EXCL`/`RENAME_NOREPLACE` on macOS and Linux). Where
neither is available the operation is refused or, for `init` on Windows, uses
exclusive directory creation; there is no check-then-rename fallback.
Filesystem access for these writes follows decision 0004. On Unix (the
anchored backend, reported by `rgit_core::write::filesystem_hardening()`), the
worktree, the per-worktree Git directory and the common Git directory are each
opened once as a directory descriptor. Every path below them is resolved one
component at a time without following symbolic links, and each operation
(`open`, `lstat`, create, rename, link, unlink, `mkdir`) is performed relative
to the descriptor of its parent directory. Files are opened without following
a final symlink and without blocking on a FIFO, and the opened descriptor is
validated before its bytes are used. Locks hold their parent directory's
descriptor from creation to rename or removal. A lock is published or removed
only while the entry at its name is still the file this process created, and
the published name must still be reachable from the repository root.
`.gitignore`, `.gitattributes`, `info/exclude` and `info/attributes` (from the
common directory only), the index, loose objects and pack metadata are read
through the native filesystem boundary.

The guarantee is descriptor-root identity, not a sandbox:

- Root paths are resolved by name and may follow symbolic links. Replacing a
  root before rgit opens it can change the repository selected.
- Pack indexes and pack contents are opened relative to the object directory
  anchor. Each alternate object directory is a separate read-only root,
  resolved by name like a repository root. Incremental multi-pack-index
  chains are refused.
- A lock is checked and then renamed or removed by name. A replacement in the
  instant between the check and the operation is not detected, as in C Git;
  the held descriptor only rules out reuse of the lock's inode.
- A directory moved elsewhere while rgit holds its descriptor is still that
  directory: operations stay inside the opened root's identity. Where a
  published name is no longer reachable from the root, the error reports
  publication as uncertain; it is never reported as "unchanged".
- Concurrent swaps are tested at deterministic pause points derived from the
  source. Those tests show behaviour at those points; they do not prove that
  no other interleaving between system calls exists.
- Read-only commands (`status`, `diff`, inspection) keep their preflight model
  (PWR-196).

Windows uses the legacy path-based backend, selected at compile time
(`LegacyPath`), and makes no anchoring claim. Its `init`, `add`, `commit` and
reference updates keep their previous behaviour. File identity there is
(volume serial number, file index), read from a handle opened on the entry
itself; `add` and the lock checks now compare it, where earlier releases used
size and modification time (files) or presence (locks). On NTFS this is
equivalent or stronger. On volumes whose file index is unstable or zero (some
network or FAT volumes) or wider than 64 bits (ReFS), it can report a file as
changed while being added, or a lock as not ours, where earlier releases
proceeded. The index stat `ctime` field holds the creation time, which an
in-place edit does not change. A held lock cannot be
deleted while it is open, but it is closed immediately before `MoveFileExW`
renames it by path; a safe handle-relative rename is proposed separately
(PWR-197). The legacy lock compares its file identity with the lock path
before `MoveFileExW` (a mismatch refuses, nothing published) and with the
target after it; a mismatch after the rename is reported as an uncertain
outcome (`RenameOutcomeUncertainError`) and is never rolled back. Its
`ObservedTarget` takes the identity and content from one handle, reports
absence only for a not-found lookup, and reports a sharing, permission or
read failure as unavailable with its error kind. This detects some
replacement outcomes only and does not close the close-before-rename window.
An object that already exists is not re-synced (it is read-only, and syncing
would need a writable handle), so its durability relies on its writer.
`init` uses exclusive directory creation because no atomic no-replace
rename is available.

Recovery after interruption: a fresh process sees each of the index, `HEAD`
and the branch ref either completely old or completely new. Abrupt termination
bypasses cleanup, so a crash can leave the lock(s) the process held; they
refuse later rgit and C Git writers until removed. For a commit on a branch
interrupted after the branch rename, that is `HEAD.lock` (the branch is
already published and its own lock is gone). An interrupted `init` leaves no
`.git`, only one private `.git.rgit-init-*` (bare: `.<name>.rgit-init-*`)
directory; a later `init` succeeds and leaves that directory untouched, so it
appears as untracked until deleted. A bare `init` into an existing empty
directory populates it in place (preserving its inode, mode and ownership) and
publishes `HEAD` last; interrupted before `HEAD`, the directory holds `config`,
`objects/` and `refs/` but is not a repository, and a retry refuses it as
non-empty until it is emptied manually. Errors that occur after a repository
was published are reported as such ("the repository was created at ..."). rgit has no proof of staleness and never
deletes a lock or temporary directory it did not create in the same process:
remove one manually only after confirming that no rgit or Git process is still
running against the repository. Errors handled without a crash clean up their
own locks and temporary directories. A write error is not proof that nothing
changed: errors after a rename mean the new value is already visible. On
Unix such errors are typed: `RefPublishedUnsyncedError` and
`LockPublishedUnsyncedError` (published, durability unknown) and
`RefPublishedUnreachableError` and `LockPublishedUnreachableError` (renamed
inside the original directory, which its name no longer reaches; the state is
uncertain). None of them reports the update as not made.

Native macOS APFS tests check that `rgit add` and `rgit commit` capture
edits through a closed-descriptor `MAP_SHARED` mapping both while live
(unchanged mtime and ctime) and after final unmap (advanced ctime).
Same-second edits after `add` remain visible to `status` and
the next `add`. Crash durability on power loss is not tested.

## Working-tree conversion (experimental)

For regular files, `add`, `status`, `diff`, checkout, switch, merge, apply and
archive share built-in line-ending and encoding conversion. Git blobs store
the canonical input after decoding and line-ending normalization. Checkout
and archive apply line-ending expansion before encoding output. Symlink
targets stay byte-preserving.

Supported attributes are `text`, `-text`, `text=auto`, `eol=lf`,
`eol=crlf`, `working-tree-encoding` and `ident`. The CLI conversion pipeline resolves
`core.autocrlf`, `core.eol` and `core.safecrlf` from its configuration
stack, including `-c`. `ls-files --eol` displays explicit conversion
attributes before configuration defaults. Legacy `crlf`, `-crlf` and
`crlf=input` apply when `text` has no recognized action. `-text`
suppresses `eol` and only lowercase `lf` and `crlf` select an ending. Automatic classification
preserves binary content and respects pre-existing CRLF in indexed text.
An indexed binary blob does not protect new text from normalization.
Automatic conversion and `ls-files --eol` classify the entire file, including
NUL, bare CR and control-byte density. A final Ctrl-Z is exempt. Ordinary
worktree patches instead look for NUL in the first 8,000 bytes of each
side unless `diff` or `-diff` overrides detection. The built-in `binary`
macro sets `-diff` and `-text`.

Unrecognized `core.eol` values use the native ending. After a change to
`.gitattributes`, ordinary add and index checkout can skip files whose
non-racy index stat data still matches. Use `add --renormalize` to reprocess tracked files,
including previously indexed CRLF text, without a round-trip check.
Stash saves canonical blobs and checks the original bytes before cleanup.
`core.safecrlf=true` rejects an irreversible line-ending conversion during
staging, and `warn` reports the change while staging it. Worktree diff uses the
same warning for a changed file when `core.safecrlf` is unset, true or warn.

Encoding names are matched case-insensitively. The supported names are
`UTF-8`, `UTF-8-BOM`, `UTF-16`, `UTF-16LE`, `UTF-16BE`,
`UTF-16LE-BOM`, `UTF-16BE-BOM`, `UTF-32`, `UTF-32LE` and `UTF-32BE`.
Plain UTF-8 passes bytes through, including any BOM. Empty input stays
empty in both directions. For nonempty files, generic UTF-16 and UTF-32
require a BOM and accept either byte order. Explicit LE and BE names forbid
a BOM unless the name ends in `-BOM`. Generic output follows native byte
order on Linux and big-endian order on macOS and Windows. C Git builds
can vary with their iconv implementation, including support for explicit
BOM aliases. Malformed wide input, incorrect BOMs and unsupported encoding
names are refused. The built-in encoding codec runs in Rust. Configured
filter drivers use the existing trusted launcher and its required-driver
policy.

A set `ident` (not `ident=<value>`) applies to text and binary content.
Check-in replaces each `$Id:<value>$` whose value stays on one line with
`$Id$`; an unterminated or multi-line candidate is kept. Checkout replaces
`$Id$` and each single-line `$Id:<value>$` with `$Id: <blob> $`, naming the
canonical blob with 40 hexadecimal digits for SHA-1 or 64 for SHA-256. The
exception is a foreign expansion such as `$Id: one two $`, which checkout
preserves. The keyword step runs after decoding and before line-ending
normalization on check-in, and after line-ending expansion and before
encoding on checkout. Cleaning a preserved expansion can still differ
from the indexed blob. Sparse checkout still refuses paths with any active
built-in conversion, including `ident`. rgit status re-cleans content, so a
worktree file whose expanded keyword changed length but collapses to the
indexed blob is clean; C Git reports it modified from the size change alone.
When `checkout -- <paths>` rewrites a file from the index, it keeps the
entry's previous stat data. C Git may report an expanded file as modified until a
command such as `reset --hard` rewrites the index.

With a configured filter, check-in sends working-tree bytes to the clean
driver before decoding to UTF-8 and normalizing line endings. Checkout,
apply and archive expand line endings and encode the result before sending
those bytes to the smudge driver.
Checkout and apply keep raw filter images in their private journals and
recovery projects the captured bytes without invoking a filter.

## History integration (experimental)

Integration supports SHA-1 and SHA-256 worktrees using files refs or a
standalone reftable stack. It requires an existing HEAD. A non-squash
fast-forward applies only the paths that differ between HEAD and the target.
It keeps unrelated staged additions, edits and deletions and leaves their
worktree contents alone, including on abort. Staged overlaps (including
file/directory collisions) and dirty incoming paths are refused before
publication, even if a staged change matches the target. Other integrations
require the index to match HEAD and check all tracked contents. Checkout
checks include same-size APFS mapped writes. Unrelated untracked files
are permitted. An untracked or ignored path that would be
overwritten is refused. Changed files keep their native path bytes within
the checkout path policy. Rebase detaches HEAD for replay, then publishes the
new branch tip and reattaches HEAD after the last step.

For inexact rename detection, `merge.renameLimit` takes precedence over
`diff.renameLimit`. Zero removes the matrix limit. During eligible linear
rebases, exact tree IDs pair moved subtrees. Sequential picks reuse the
base-to-ours rename cache and build intermediate commits in memory. A clean
sequence ending in a rewritten pick checks out once. The journal records
both HEAD identities before detaching. Stops, ambiguous rename matches
and trailing drops use per-pick publication. Conflicts expose the stopped pick for
`--continue`, `--skip` or `--abort`. Objects precede names and locked
publication follows [ADR-0003](decisions/0003-local-write-lifecycle.md)
(PWR-1147).

A merge records its remaining target names and the fast-forward or
strategy action in the HEAD and branch reflogs when logging is enabled
(PWR-1071). This includes ort, recursive, ours, octopus, subtree and
resolve, with an in-index action for trivial resolve or octopus merges.
`GIT_REFLOG_ACTION` can replace the default `merge <targets>` prefix.
Publication recovery retains the normalized action across files and
reftable. Completing a stopped merge uses `commit (merge)` and the
message subject.

For criss-cross merges with multiple best common ancestors, `merge`,
`merge-tree --write-tree`, and multi-head octopus `merge` fold the best common
ancestors in memory in reverse `merge-base --all` order (and short-circuit
identical two-head trees). Each step uses the ancestry of all previously folded
tips and prunes unreferenced intermediate virtual blobs between fold levels. A
conflicted text base uses temporary branch labels and two extra marker
characters per nesting level under `merge.conflictStyle` (`merge`, `diff3`,
`zdiff3`). Virtual-base conflict handling matches C Git's `ort`/`recursive`
rules: `-X ours` and `-X theirs` apply only to the outer merge, while
whitespace (`-X ignore-space-*`), `-X patience`, `-X renormalize`, and rename
threshold options propagate into inner virtual merges; binary add/add uses an
empty blob at the merged mode; same-content executable mode add/add keeps the
first virtual branch's mode; symlink-vs-regular type splits and directory-rename
relocations are suppressed inside inner virtual merges. Only virtual blobs
referenced by the final tree or reported conflict stages are written to the
object store. The fold allows eight levels, 64 virtual merges and 64 MiB of
live virtual blob data; exceeding a limit stops planning before publication.
`merge -s resolve` resolves multiple best common ancestors (up to 64 bases) by
matching each side against any common ancestor per path without renames, falling
back to the newest common ancestor containing that path for three-way merges. Linear `rebase` over
criss-cross histories selects `upstream..HEAD` by reachability without requiring
a unique merge base. Unrelated top-level histories remain refused unless
`--allow-unrelated-histories` is given.

`merge-tree --write-tree` and `merge` share conflict handling for CRLF
add/add markers, competing renames and directory moves onto an added
destination (PWR-1095). Even identical additions can leave conflict stages.
Text conflict refinement and merges that exceed the kernel's line work
budget use linear-space alignment with histogram and a bounded Myers
fallback for repeated lines. Checkout and switch can retry file merges
with Myers. Standalone `merge-file` still reports a work limit error.
Space grows with the input lines and output. Dense changes can still
require more than linear time.

A conflict exits 1 and leaves stage 1 (base), 2 (ours), and 3 (theirs) for
the sides present. Text edits separated by unchanged lines are combined.
Overlapping or adjacent text edits can leave `<<<<<<<`, `=======`, and
`>>>>>>>` markers, laid out by `merge.conflictStyle` (see
[conflict styles](#conflict-styles)). The first
8,000 bytes of each input are checked for NUL. For a binary content conflict,
`merge` and `merge-tree` keep the current side's bytes. If only the incoming
side changed the executable bit, both use the incoming mode for the result.
Modify/delete, add/add, conflicting file modes and
file/directory conflicts retain their unmerged index entries. A file that
obstructs a merged directory is relocated to a conflict sibling. Hunk
selection and conflict names may differ from C Git. Stage the resolution
with `add`, which removes the conflict stages for the selected path.

Both ref backends keep `ORIG_HEAD`, with a reftable record in a reftable
repository. A stopped merge records `MERGE_HEAD`, `MERGE_MSG`, and
`MERGE_MODE` (`no-ff` for a no-fast-forward policy). Conflicted merges
and squashes include a commented list of unmerged paths in `MERGE_MSG`.
Picks, reverts and rebases still omit that list. Pick and revert record `CHERRY_PICK_HEAD` or `REVERT_HEAD`
and `MERGE_MSG`. Rebase records `rebase-merge/{head-name,orig-head,onto,msgnum,end}`,
its todo and completed picks, and, on conflict, `REBASE_HEAD`,
`rebase-merge/stopped-sha`, and the message. C Git can finish or abort a
stopped rgit merge. rgit recovery commands are for operations rgit started.

The per-worktree `rgit-integration` journal records the original HEAD, the
expected current tip, the current replay position, and the prepared
worktree tree or pending commit before checkout or reference publication.
Objects are durable before indexes or refs name them. Index and ref writes
compare expected state under their publication locks. An interrupted
checkout can leave complete files from different phases. After identifying
and clearing only the interrupted process's stale locks, use the original
command's `--abort` to restore the checkout, index and original HEAD. A
stopped conflict can instead be resolved and continued. If the ref moved
before the progress record was updated, `--continue` recognizes the
already published commit. Handled failures retain recovery metadata. These
are process-recovery guarantees under the [write lifecycle](decisions/0003-local-write-lifecycle.md).

Pull checks the local starting state before fetch, uses the same approved
endpoint and pack quarantine as fetch, and integrates the commit advertised
for the selected branch. It uses the current branch's configured remote and
merge branch when omitted, with `origin` and the current branch name as
defaults. A valid fetch can remain published after integration refuses a
non-fast-forward or stops on conflicts.

`pull --no-rebase` identifies the fetched branch and URL in its merge
message. `--log[=<n>]` includes up to `n` incoming non-merge subjects
(default 20).

With `pull --verify-signatures`, the merge verifier checks the exact fetched
commit before integration, including a fast-forward. The explicit flag or
`--no-verify-signatures` takes precedence over
`merge.verifySignatures`. Verification failure leaves the local branch and
checkout in place. The fetched refs and `FETCH_HEAD` can remain visible.
Rebase with verification enabled is refused before fetch.

### Commit, replay, staging and reset (PWR-696)

- `commit -C <commit>` reuses the message and author including the author
  date. `-c` also edits the message. `--reset-author` selects the current
  identity instead. `--author="Name <email>"` and `--date` override the
  corresponding fields independently. Dates accept Git timestamps with a
  numeric offset and ISO timestamps with a zone. Author pattern lookup and
  natural-language dates are unsupported.
- `-F <file>` accepts `-` for standard input. `-t` or `commit.template`
  seeds an editor when no explicit message is supplied. `--[no-]status`
  controls the commented status report. This report describes the current
  index before any implicit staging. With status enabled, `-v` appends the
  staged diff and `-vv` also appends the unstaged diff below a scissors line.
  The editor context is removed before publication. `commit.verbose` sets
  the default. Hints and spacing can differ from Git. `--cleanup` and
  `commit.cleanup` select `default`, `strip`,
  `whitespace`, `scissors` or `verbatim`. `--allow-empty-message` permits a
  blank message independently of `--allow-empty`. An amend that would
  produce an empty single-parent change requires `--allow-empty`.
- `-s` signs off using the committer. Repeated `--trailer` arguments use
  the built-in trailer interpreter and its configured aliases and placement.
  External trailer commands are refused.
- Cherry-pick and revert accept `-s`, signing overrides and the built-in
  `ort` and `recursive` strategy names. Cherry-pick accepts `-x` to record
  the full source object ID. Recovery remembers the options in the journal.
  A signed sequence requires signing to be enabled again on resume. A
  reftable stop records the replay pseudoref in the worktree stack as well
  as the recovery file. `--quit` retires the stopped operation's metadata
  and leaves HEAD, conflict stages and working files in place.
- `add --chmod=+x` and `--chmod=-x` change the staged regular-file mode
  independently of `core.filemode`. `--resolved` selects only unmerged
  paths and refuses remaining conflict markers. `--ignore-errors` skips
  permission-denied worktree reads and reports failure after staging the
  remaining files. Repository, conversion and publication errors still
  fail the operation. `show :path` and `show :<stage>:path` select an index
  object using a repository-relative path.
- `reset --merge` replaces paths that differ between the index and target
  and refuses overlapping unstaged edits. `--keep` compares HEAD with the
  target. Mixed reset with `-N` retains removed entries as intent-to-add,
  including path-limited reset. Path resets preserve unrelated stages and
  leave ORIG_HEAD alone. Whole-tree hard, mixed and merge reset can retire
  a stopped rgit merge or replay after publication. Foreign sequencers
  remain unsupported.

Plain `commit --fixup=<commit>` and `commit --squash=<commit>` create a
title from the target subject. Optional `-m` paragraphs follow the title.
`rebase --autosquash` matches earlier replay commits by subject, hash, or
subject prefix. The private journal retains the reordered plan and fold
actions across restarts. Fixup preserves the target message. Squash appends
the additional message paragraphs and retains the target author. This is
a non-editor workflow. Skipping a stopped target leaves its following fold
actions in the replay plan, as in C Git. An `amend!` title uses the marked
commit's replacement message. `--fixup=amend:<commit>`
starts with the target message for editing. `--fixup=reword:<commit>` also
keeps the current tree and leaves staged content for a later commit.

Merge accepts up to 32 heads. It plans an octopus in memory, refuses
conflicted steps before publishing state, and writes one commit with the
remaining parent IDs in argument order. Each step requires a single best
base. The existing integration journal records and recovers the final
publication.

`merge.directoryRenames` accepts `false`, `true` and `conflict` (default).
When file rename pairs establish a directory move, additions from the other
side can follow that move. In conflict mode the proposed destination holds
the file and the index records the adding side's unmerged stage. Detection
uses bounded file similarity and unambiguous directory destinations.
Ambiguous mappings and occupied destinations are left at their original
paths.

As in C Git, a removed file is a candidate for an inexact rename only if the
move can matter: the other side changed the file, or added files to a
directory that no longer exists on this side (PWR-1001). Other removals and
additions merge the same way with or without a pair, and their contents are
not read.

Three-way text merges use histogram anchors and linear-space Myers search
for regions without rare matches (PWR-879). Standalone `merge-file` uses
Myers directly. Both limit each input to one million lines and share a
budget of 16 million search steps across the two alignments and conflict
refinement for one kernel merge. Sparse changes can span large files.
High edit distance and repeated scans of ambiguous regions can still
exhaust the budget. Equally valid alignments can differ from C Git.

The union driver refines conflicts before joining their sides in merge
and zdiff3 styles. Both share the trailing context. The diff3 style keeps
both complete sides (PWR-1103). If repeated lines obscure a match, the
repository merge can retry histogram alignment around an established
anchor. Each split charges both input slices against a budget of eight
times the initial combined line count per alignment. Histogram no longer
stops at a depth or scan limit (PWR-1128), so a retry is expected only
for a range that it leaves to Myers. When a file rename
on one side overlaps a directory move on the other, the merge resolves
the split rename destinations before assigning conflict stages. Occupied
destinations keep both sides for add/add resolution. File/directory
conflicts name the file sibling after its originating side.

History replay is limited to 10,000 steps. Octopus merge replay, revision
ranges for pick/revert, custom merge drivers and
custom conflict styles remain outside this slice. Clean and smudge filters
and built-in conversions apply during integration. Clone,
fetch and pull retain the transport capability exclusions. See
[empty replays](#empty-replays-pwr-599) for commits that replay to the
current tree. Status and diff
retain their command-specific contracts above, including the combined
conflict patch exclusion.

## Daily workflows (experimental)

- **History and objects.** `log` accepts one revision or an exclusive
  `A..B` range. Either omitted range endpoint denotes HEAD. History accepts
  literal files and directory prefixes after `--`, recognizes shallow
  boundaries and commit grafts, and refuses replacement refs. The walk buffers
  reachable commit data within the graph limits and a 512 MiB commit-data
  budget. When paths are supplied, a merge whose selected paths match a
  parent follows the first such parent. `--graph` uses topological order
  and a compact ASCII lane display (see [`log --graph`](#known-read-differences-pwr-988)).
  `show` computes a merge commit's patch against its first
  parent. Combined patches, rename detection, decoration, color, mailmap,
  multiple revision arguments, and three-dot ranges are outside this slice.
- **Pretty formats.** `oneline`, `short`, `medium`, `full` and `raw` are
  available. `--oneline` abbreviates IDs. Templates expand `%H`, `%h`,
  `%s`, `%an`, `%ae`, `%at`, `%ai`, `%P`, `%p`, `%B`, `%n` and `%%`.
  Other percent sequences are literal. Tree listings are nonrecursive and
  blobs are byte-exact. Patch hunk selection, stat bars, and display widths
  can differ from C Git.
- **Path edits.** Pathspecs use native bytes, with globs and magic as
  described in [pathspecs](#pathspecs). Restore's
  default source is the index for worktree-only restore and HEAD when
  `--staged` is given. Explicit worktree restore discards edits to selected
  tracked leaves. Untracked collisions and
  file/directory conflicts refuse the operation. `rm --cached` keeps the
  worktree and requires the staged entry to match HEAD or the worktree
  unless forced. Ordinary `rm` checks present tracked content and staged
  changes. `mv` moves one path at a time and preserves unstaged edits. It
  rejects special files and nested repositories in a moved directory.
  An unpopulated gitlink can move as an empty directory if there is no
  tracked or working `.gitmodules` file. Moving a configured or populated
  submodule would require updating additional metadata and is refused.
  Restore applies supported clean and smudge filters and built-in conversions. Other checkout conversions,
  unmerged or special indexes, submodule entries, and descent through symlinked
  parents are unsupported.
- **Amend.** The new commit preserves all parent IDs and the original
  author and author date unless overridden. With no explicit message,
  `--no-edit` reuses the original message bytes.
  The committer changes independently. The replacement drops extra commit
  headers, including old signatures. An unborn HEAD is refused. Publication
  uses the ordinary commit compare-and-swap and appends `commit (amend):`
  to applicable reflogs.
- **Tags, local config and remotes.** Tags support shell-style patterns and
  SHA-1 and SHA-256 object targets. Tag reflog creation is unsupported. Config uses only the shared repository-local
  config, matches section and variable names case-insensitively, and keeps
  subsection case. Mutations preserve unrelated config bytes and comments.
  Single-value writes and unsets refuse repeated keys. Includes, global
  and system config scopes, URL rewrite rules, and custom refspec
  destinations are outside the supported remote workflow. Remote rename
  and remove support the conventional tracking namespace on both backends,
  including packed refs, reflogs and a symbolic remote HEAD.
- **Stash.** `push` and `save` take an optional message, `-u` or
  `--include-untracked`, and `-k`/`--keep-index` (the last of it and
  `--no-keep-index` wins). Keep-index records the same entry and then
  cleans the worktree back to the index, leaving staged changes in both
  unless combined with `--staged`.
  `-u` excludes ignored files. `-a` or `--all` saves them with the other
  untracked files in the third parent. A push whose commit equals the current stash
  tip (same content and timestamps) adds another entry, where C Git adds
  none. `list` enumerates the
  reflog newest first. `show` defaults to a diffstat against the first parent.
  `stash.showStat` and `stash.showPatch` select the default outputs. Explicit
  `--stat` or `-p` selects the requested formats. Patches use abbreviated blob IDs.
  `stash.showIncludeUntracked` and `show -u` include the third parent.
  `--only-untracked` limits output to that parent.
  `push --staged` (`-S`) saves the index and reverses the staged patch,
  preserving unrelated worktree edits. Like Git, `-S -k` reverses the
  patch on disk but retains the index, so a staged addition becomes an
  unstaged deletion as well. For a partial staged push, rgit restricts
  cleanup to selected paths even where Git also reverses unselected
  staged edits on disk. A clean selection creates no entry. If reversal
  fails, the entry remains available and the worktree and index stay unchanged.
  `push -p` asks which regular text hunks to save, keeps the index by
  default and leaves the unselected edits in the worktree. It refuses
  binary files, symlinks and combinations with `-u` or `-a`. Entry selectors use `stash@{n}` or an
  integer, where zero is newest. The saved commit has the original HEAD,
  a commit of the index, and an optional untracked commit as parents.
  The messages of these commits name the base by its automatic
  abbreviation, which follows the object count and `core.abbrev` as in
  Git (PWR-1125). `push`
  takes a tracked regular file from the index without reading it when the
  index stat data proves it unchanged. Racily clean entries are compared
  by content, and on APFS the stat match needs the same write-generation
  evidence as status. The 512 MiB content limit counts changed files only.
  If a file settled by stat data changes before the entry is published,
  the push exits 128 and saves nothing.
  Apply keeps pre-existing staged paths and stages files added by the
  stash. It combines compatible changes by path and refuses overlapping
  incompatible content or index changes before applying. `apply --index`
  and `pop --index` also reinstate the recorded staged changes. Each
  affected index entry must still be the stash base or already the
  recorded result. Otherwise the command fails with `conflicts in index. Try
  without --index.` before writing. Unlike C Git, `--index` keeps unrelated
  staged paths instead of refusing them. `stash branch <name> [<stash>]`
  checks out a new branch at the entry's first parent, applies it with
  `--index`, and then drops it. It refuses before creating the branch when
  the branch exists or a recorded path has conflicting local changes.
  After `stash push -u -k`, the retained index and matching worktree
  content can be reused. `stash list --format=<format>` walks the stash
  reflog, including selectors and subjects via `%gd` and `%gs`. C Git
  creates and checks out the branch first, and then fails the application.
  The post-checkout hook runs after the whole command. Pop, drop and branch
  name the dropped entry as Git does (`stash@{n}` as given, otherwise
  `refs/stash@{n}`). Apply, pop and branch print no status summary.
  In-file merges are unsupported. With `-k -u` and an explicit untracked
  path, rgit preserves staged changes even when C Git fails to restore them
  after saving the entry. A conflicting or interrupted application keeps the
  stash. Pop and branch drop the selected entry only after successful application
  and after comparing the observed ref and log again under their locks.

Worktree effects publish before the prepared index. An interrupted restore
or rm can leave some worktree leaves changed and a whole old index. After
an interrupted mv, the complete destination can coexist with the old
index. Once the dead process's locks have been identified and removed,
moving the destination back and retrying reapplies the original index move.
Config replacement is whole-file. Remote-tracking refs and config publish
separately, so an interruption can require restoring the old remote names
before retry. Stash saves its ref and log before cleaning files. As with
other files refs, the ref and reflog can disagree after a crash between
their publication steps. Stash commands refuse this state and preserve
both files for recovery. The locks acquired by a crashed process may
remain at each interrupted phase under decision 0003. An interrupted
`stash branch` leaves the new branch checked out at the stash base with
the entry still listed. Before application, finish with `stash pop
--index`. After application, finish with `stash drop`.

## Connected commands (experimental)

| Transport | ls-remote | clone and fetch | push |
| --- | --- | --- | --- |
| Smart HTTP | Git v2 or v0/v1 refs | Git v2 or complete-history v0/v1 fetch | Smart receive-pack with per-ref acknowledgment |
| Smart HTTPS | Same protocols with server certificate verification | Same fetch protocol | Same receive-pack protocol, with optional explicit credentials |
| SSH URL or SCP-style SSH | Git v2 or v0/v1 via the authenticated server | Git v2 or complete-history v0/v1 fetch | `git-receive-pack` on the authenticated server |
| Local paths and `file://` | Read anchored refs | Copy an eligible pack or generate and validate the selected closure in process | Validate a native pack and update the target using anchored locks |
| `git://` daemon | Git v2 `ls-refs`, or the v0/v1 advertisement when the daemon ignores `version=2` | Git v2 or complete-history v0/v1 fetch | Refused (read-only) |
| Remote helpers and dumb HTTP | Refused | Refused | Refused |

The pack services accept `--http-backend-info-refs` as an alias for
`--advertise-refs`. HTTP remote helpers (`remote-http`, `remote-https`,
`http-push`, `http-fetch`) and WebDAV publishing remain unsupported and
cannot fall through to Git plugins.
Smart HTTP uses native requests without curl verbose traces or external
one-time scripts. A 429 response ends the exchange immediately. Configurable
HTTP retries and proxy routing are outside the supported transport policy.

On platforms exposing per-socket `TCP_CONGESTION` (Linux, FreeBSD, illumos,
Fuchsia), Smart HTTP and Smart HTTPS client sockets apply best-effort TCP
congestion control immediately upon connect via `rgit.httpCongestionControl`
(default `auto`). Leading and trailing ASCII spaces and tabs are trimmed; an
empty (or space/tab-only) value selects `auto`. `auto` (also `true`, `yes`,
`on`, `1`) probes `bbr3` -> `bbr2` -> `bbr` and silently falls back to the OS
default on `EPERM`, `ENOENT`, `ENOPROTOOPT`, or unsupported kernels without
failing the connection. Set `rgit.httpCongestionControl` to `default`, `off`,
`none`, `false`, `no`, or `0` to leave the socket on the OS default without
issuing `TCP_CONGESTION` socket options, or specify an explicit algorithm name
(1–64 ASCII alphanumeric, `_`, `-`, or `.` characters, such as `cubic` or
`bbr`), which likewise falls back silently to the OS default when unavailable
or disallowed. Values outside that grammar—including internal whitespace,
newlines or other control characters, non-ASCII bytes, or tokens longer than 64
bytes—fail before connecting. macOS/XNU exposes no per-socket `TCP_CONGESTION`
option, and Windows manages congestion providers (including `bbr2`) at the
system/template level via `netsh`/`Set-NetTCPSetting`, so both platforms
cleanly leave client sockets on their OS/template defaults.

`update-server-info [-f]` writes the static `info/refs` advertisement,
including peeled tags, and the local pack list in `objects/info/packs`.
This is a publishing command for repositories served to other clients.
Each file uses its own lock and rename. An interrupted update can leave
the new refs advertisement beside the old pack list. After checking that
any leftover locks are abandoned, remove those locks and rerun the command.
Without `-f`, matching bytes preserve the existing file.

Complete plain-path clones of a self-contained object store can transfer
physical pack/index pairs and loose objects into the private destination.
Same-volume transfers from a locally owned store use anchored hard links
where supported.
`--no-hardlinks` and cross-volume transfers copy bytes. Symlinked object
files are refused. Clones that use hard links share changes made in place to
the source object files. Before publishing refs, rgit verifies checksums, record
CRCs, reconstructed object identities and connectivity in the destination.
Plain-path clones with shallow cuts, filters, single-branch selection,
references, or dissociation use the transport path. `file://` can stream a
single indexed pack when all its objects belong to the selected history.
[Git clone options](https://git-scm.com/docs/git-clone)

### Serving Git streams and credentials

- `http-backend` serves stateless Smart HTTP (`GET /<repo>/info/refs?service=git-upload-pack|git-receive-pack`,
  `POST /<repo>/git-upload-pack`, `POST /<repo>/git-receive-pack`) and safe
  read-only dumb-HTTP endpoints (`GET`/`HEAD` `/<repo>/HEAD` and `/<repo>/info/refs`)
  as a native CGI program over `rgit`'s `upload-pack` and `receive-pack`
  engines, without invoking C Git or a shell. It anchors repository resolution
  strictly inside `GIT_PROJECT_ROOT` (refusing `..` traversal, NUL bytes,
  double slashes, backslashes, and symlink escapes outside `GIT_PROJECT_ROOT`),
  enforces `git-daemon-export-ok` unless `GIT_HTTP_EXPORT_ALL` is set,
  enforces `http.uploadpack` (default enabled), `http.receivepack` (default
  disabled unless authenticated via `REMOTE_USER`), and `http.getanyfile`
  (default enabled), negotiates `HTTP_GIT_PROTOCOL`/`GIT_PROTOCOL` across
  Protocol v0/v1/v2, enforces `Content-Length` and bounded request sizes,
  accepts `identity` and bounded `gzip` `HTTP_CONTENT_ENCODING`, and rejects
  unsupported content encodings (`415`) and `GIT_NAMESPACE` (`500`).
- `fetch-pack [--all] [--stdin] [--stateless-rpc] [--depth=<n>] [--deepen-relative] [--shallow-since=<date>] [--shallow-exclude=<rev>] [--thin] [-k|--keep] [--lock-pack] [--no-progress] [-q|--quiet] [-v] [--include-tag] [--filter=<spec>] [--negotiation-tip=<rev|glob>] [--upload-pack=<service>] [--refetch] [--check-self-contained-and-connected] <repository> [<refs>...]`
  negotiates and fetches missing objects into the local object database over
  local paths, `file://`, `git://`, `ssh://`, and `http(s)://` without
  modifying local refs or `FETCH_HEAD`. It supports Protocol v0/v1/v2,
  SHA-1 and SHA-256, files and reftable repositories, honors
  `fetch.fsckObjects` and `transfer.fsckObjects` in quarantine, writes
  crash-safe `.keep` files for `--keep` (`keep\t<hash>`) and `--lock-pack`
  (`lock <path>`), allows default `git-upload-pack`/`rgit-upload-pack`
  identities on local endpoints while refusing arbitrary external shell
  commands per ADR-0007, and supports `--stateless-rpc` against `http(s)://`
  URLs (refusing legacy stdio remote-helper pipe mode cleanly).
- `upload-pack [--strict] [--timeout=<seconds>] [--stateless-rpc] [--advertise-refs] <repository>`
  serves v2 ref discovery and fetch or legacy v0/v1 upload-pack. Clients
  can request shallow history and supported filters. Enable filtering
  with `uploadpack.allowFilter`. The CLI timeout bounds idle input reads.
- `receive-pack [--stateless-rpc] [--advertise-refs] <repository>`
  serves Git’s legacy push exchange, with per-ref status, optional
  push options, and trusted receiver hooks. It accepts thin packs and
  stages a validated self-contained pack before publishing names. Reftable
  publishes atomic batches through one stack-list replacement. Files
  copies the old logical values of loose destinations into packed-refs,
  removes their loose copies under lock, and publishes the batch with
  one packed-refs replacement. `receive.denyCurrentBranch=updateInstead` requires a clean
  standalone worktree and index. A batch that also projects the
  checked-out branch requires one ref when atomic was requested.
- `archive --remote=<url> [--exec=<program>]` uses the local file,
  `git://` daemon or external SSH service. The local path uses the built-in encoder.
  SSH accepts a literal executable name or path and the explicit
  `rgit upload-archive` service spelling. `upload-archive` accepts named refs and their subtrees by
  default, with tar, tar.gz or ZIP output. Remote `upload-archive` retains
  the 512 MiB buffered output limit.
- `credential fill|approve|reject` uses configured helpers and the
  existing execution trust checks. A blank helper entry resets the chain.
  A complete fill preserves its input path regardless of `useHttpPath`.
  An incomplete fill with no remaining helper fails without prompting.
  The built-in `credential-store`
  uses the usual home and XDG credential files or an explicit path.
  On Unix it publishes plaintext files at mode 0600. `credential-cache`
  uses a private Unix socket and expiring in-memory entries. The daemon
  puts each accepted socket in blocking mode (BSD systems inherit the
  listener's non-blocking flag), and both sides retry `EAGAIN`, `EINTR`
  and per-call timeouts with exponential backoff capped at 250 ms inside a
  10-second exchange deadline. A daemon that has read a whole request may
  reply and close first; macOS then answers the client's half-close with
  `ENOTCONN`, and the client still reads the reply. A daemon that exits
  before it replies counts as absent: a store starts another, up to three
  times. Windows
  reports that credential-cache is unsupported. A Unix cache miss on
  get, erase or exit does not start a daemon. External helpers, when
  enabled, run only through the CLI execution boundary.

Receiver hooks run in the CLI’s audited launcher and receive push metadata
over environment and stdin. The wire servers accept byte streams after
the caller has authenticated the peer. The stateless switches let a web
server provide the HTTP transport. Repository namespaces, configured
hidden refs and specialized receiver hooks are explicitly refused.
In particular, `receive.procReceiveRefs` fails before advertisement or
status reporting. The CLI cannot negotiate a proc-receive report.
A process killed while holding a ref lock can leave the usual stale
lock. The operator must establish that the writer has exited before
removing its lock. [External execution boundary](decisions/0007-hardened-external-execution.md)

SHA-1 and SHA-256 require matching formats at both ends. Local paths and file
URLs can point at a standalone files-ref or reftable repository. Clone defaults
to files refs and accepts `--ref-format=reftable`. Fetch and push support both
backends. Relative paths are
resolved from the command directory, including `-C`. A file URL accepts an
empty authority or `localhost` and percent-encoded path bytes. Local transport
refuses repository pointer files and configured execution capabilities. A
source with alternates is read through them, and its pack is never copied
verbatim. Local push also refuses receive hooks, receive or
transfer configuration, linked worktrees, updates to a checked-out branch,
and deletion of the branch named by remote HEAD. The exception for
`receive.advertisePushOptions` allows a local receiver to accept options
without running receiver hooks.

### Fetch selection and multiple push URLs (PWR-714)

An explicit fetch records merge candidates in refspec order. With no
explicit refspecs, a configured upstream outside the remote’s fetch mapping
is fetched for `FETCH_HEAD` alone. Without an upstream, a first literal
mapping selects a merge candidate, a wildcard does not, and a remote
without mappings defaults to HEAD. Auto-follow applies to mappings with a
destination, including tags added later to objects already present locally.
An explicit source alone can update an existing tracking mapping without
enabling tag auto-follow. `--tags` and `--no-tags` override the default.

Push checks protocol and helper policy for every configured `pushurl`
before connecting. Without push URLs it uses all configured `url` values.
Each destination publishes independently in configuration order. A later
transfer failure can leave earlier updates in place. The limit is 256
destinations per remote. `--atomic` and `send-pack` require a single URL.
`ls-remote --symref` includes symbolic branch aliases and fetch resolves
them to their advertised object IDs. Local receive
continues to refuse writes through symbolic destination refs.

Smart HTTP clients can fetch and push between files and reftable
repositories using native `rgit http-backend` or a C Git CGI server.
`ext::` URLs and external remote helpers remain explicitly refused. The
reftable reader also has a JGit 7.2 v1 fixture for a SHA-1 tag pointing
at a blob.

### Remote groups, clone selection and tracking (PWR-705)

A group name selects the configured members of `remotes.<group>` in order.
`fetch --multiple` and `remote update` accept a list of remotes and groups.
Without names, `remote update` uses `remotes.default` when configured,
otherwise the same remotes as `fetch --all`. Default selection honors
`remote.<name>.skipDefaultUpdate` and `skipFetchAll`. Explicit groups and
lists are limited to 256 members. rgit checks names and protocol policy
before the first transfer. Remotes then publish independently. The first
successful fetch replaces `FETCH_HEAD`, later successes append under its
lock. `--append` retains existing entries from the start. A group cannot
take refspecs or `--set-upstream`.

`clone` infers the parent name for paths ending in `/.git` and drops
`.bundle` on plain bundle files. Selecting one tag with `--single-branch`
sets a forced tag-to-tag fetch mapping and leaves HEAD detached.
With `--recurse-submodules`, `--remote-submodules` selects child remote
tips using the same rules as `submodule update --remote`. The gitlinks in
the parent index retain their recorded values.

### Clone selection and transport policy (PWR-693)

`clone -o <name>` or `--origin=<name>` overrides `clone.defaultRemoteName`
for remote configuration, tracking refs, upstream settings and filtered
transfers. With no remote argument, fetch and ls-remote use the current
branch’s configured remote, then a sole remote, then `origin`.
Repeated `clone -c key=value` assignments persist in order.
Positive fetch mappings for the selected remote can add advertised refs.
Clone refuses configuration that would replace the repository layout,
enable unsupported execution, or redirect the remote.
`--reject-shallow` and `--no-reject-shallow` override `clone.rejectShallow`
for shallow local sources. For a network source, the client can detect
a new shallow boundary on an otherwise complete fetch. A requested depth
can itself create boundaries.

`--revision=<ref-or-full-id>` checks out the selected commit with a
detached HEAD, no default fetch mapping and no automatic branch or tag refs.
It conflicts with branch and mirror selection. `--shared` or `-s` borrows
a plain local source through the same mechanism as `--reference`. Repeated
references to the same store are recorded once. Use `--dissociate` before
removing the source. A plain bundle file supports discovery, clone and
fetch. Bundle prerequisites must already be available and incoming packs
pass quarantine before ref publication. Filtered bundles and shallow
bundle transfers are unsupported on this path.

Clone uses the advertised default branch unless `--branch` names a branch or
tag. Tag selection detaches HEAD. Depth implies single-branch selection
unless `--no-single-branch` requests every branch. `--no-local` selects the
negotiated object closure even for a plain path. `--local` and `-l` retain
the default eligibility checks for physical copies.
Fetch supports exact and single-wildcard branch tracking mappings into
`refs/remotes/` and negative sources prefixed with `^`. Command-line
refspecs select advertised refs for `FETCH_HEAD` and can also target
`refs/remotes/`, `refs/tags/` or an unchecked-out branch. Branch destinations
require a branch source and a fast-forward or explicit force. Repositories
with linked worktrees refuse branch destinations.
A missing literal source exits 128. A conflicting tracking path exits 1.
A literal URL can fetch objects without updating tracking refs. Fetch
already retains incoming packs, so `-k` needs no extra storage step.
A complete local object closure can satisfy a new tracking ref without
downloading the same pack again.

With explicit fetch refspecs, `--prune` removes stale mapped destinations
after applying negative source patterns, including for literal URLs.
`fetch --porcelain` reports changed refs with a status flag, full old and new
object IDs and destination. `--dry-run` validates the transfer in temporary
storage and leaves packs, shallow boundaries, refs and `FETCH_HEAD` unpublished.
It skips bundle seeding and submodule updates. Human-readable fetch output
retains rgit's own format.

`fetch --set-upstream` and `pull --set-upstream` record the remote and a
single explicit branch for the checked-out branch. A detached HEAD or
multiple source branches leave tracking unchanged. The config update uses
the branch config lock after fetch publication. If it fails, fetched refs
remain visible and the command can be retried.

Network fetch offers verified previous branch tips by default. It
prioritizes changed destinations and samples first parents at increasing
distances with `fetch.negotiationAlgorithm=skipping`. The `noop` algorithm
omits previous tracking tips. Protocol v2 can request a thin pack when
it offers local bases. For larger sets it uses bounded acknowledgment
rounds on servers advertising `wait-for-done`. A `ready` response bounds
the final offer to that round. An unfiltered fetch into a partial clone
requests full history for its wants, as does a fetch that discovers a
missing parent during negotiation. Unchanged mapped tips are checked
locally before writing `FETCH_HEAD`. The client does not
reproduce Git's adaptive history walk or packet scheduling.

Files-backend batches of at least 32 remote-tracking and tag updates
without deletions use a single packed-refs rename to change logical
values. Loose destinations are packed at their old values before cleanup.
Both packed images must fit the reader limits of 1,000,000 entries and
128 MiB before object publication.
A failed fetch can leave additional reflog entries, as with loose refs.
A retry checks the expected values again.

`--prune` and `remote prune` remove stale destinations covered by a
named remote's tracking refspecs. `remote prune -n` or `--dry-run` reports
the same plan without publishing edits. Fetch uses the first configured
URL. `remote get-url --all` lists configured URLs in order. With `--push`
it prefers explicit push URLs and falls back to fetch URLs.
`remote update` fetches configured remotes or
the names supplied. Fetch leaves the branch, index and worktree in place.

Fetch and pull publish `FETCH_HEAD` in the worktree's Git directory through
`FETCH_HEAD.lock` after the pack and the tracking refs are visible. Records
use C Git's layout and LF on every platform: the object ID, a tab, an empty
field for merge candidates or `not-for-merge`, a tab, and `branch '<name>'
of <url>`, `tag '<name>' of <url>`, `remote-tracking branch` or the full
ref name, with trailing slashes and `.git` removed from the URL. A literal
URL records the remote `HEAD` as `<id>\t\t<url>`. Merge candidates come first:
the current branch's `branch.<name>.merge` when its `branch.<name>.remote`
names the fetched remote, the pulled branch, or a literal URL's HEAD. Records
follow the matched branches in advertisement order, then `--tags` tags or
tags followed with new history. `--no-write-fetch-head` keeps the previous
file. `rev-parse`, `merge` and other revision readers resolve `FETCH_HEAD`
to its first record. Merging every candidate of a multi-record file is not
implemented.

Fetch records one reflog line per updated tracking ref or tag when
`core.logAllRefUpdates` creates or the log already exists. The message is
`GIT_REFLOG_ACTION`, else the command and its arguments (`fetch origin`,
`pull --ff-only`), followed by `storing head`, `fast-forward`,
`forced-update` or `storing tag`. Fast-forward classification walks parents
from the fetched pack and the local object store before publication. The
identity is `GIT_COMMITTER_NAME`/`GIT_COMMITTER_EMAIL`, then repository
`user.name`/`user.email`, else `rgit <rgit@localhost>`, with a UTC offset.
Files refs append each line under the held ref lock after the pack is
visible and before that ref's rename; reftable writes the log records in
the same table as the refs. Failpoints `transport.ref-logged` and
`transport.fetch-head-before-rename` mark those boundaries.

`remote show` without `-n` lists the remote once. `set-head -a` follows the
advertised HEAD symref and prints Git's created, unchanged or changed
message; a branch argument must name an existing tracking ref. `set-head`
uses the symbolic-ref transaction on files or reftable refs. `set-branches`
writes bare `+refs/heads/<branch>:refs/remotes/<name>/<branch>` lines
inside the remote's section and removes previous fetch lines unless
`--add` is given.

The `git://host[:port]/path` transport opens one TCP connection per service
exchange to port 9418 by default, sends `<service> <path>\0host=<host>\0`
and, for upload-pack, `\0version=2\0`. Connects are bounded to 15 seconds
per resolved address (at most eight) and each read or write to 60 seconds;
pkt-lines, control sections and packs keep the existing size limits. The
URL admits only an ASCII host name, an IPv4 or bracketed IPv6 literal, an
optional nonzero port and a visible-ASCII path, and refuses user info,
queries and fragments. The daemon is unauthenticated, so push is refused
before any connection and credentials are rejected. `archive --remote`
uses the daemon's `git-upload-archive` service without `--exec`.

Every endpoint is subject to `GIT_ALLOW_PROTOCOL` (a colon-separated
allowlist), then `protocol.<name>.allow`, then `protocol.allow`, with Git's
defaults: `http`, `https`, `ssh` and `git` are `always`, and local paths
(`file`) are `user`, which `GIT_PROTOCOL_FROM_USER=0` disables. Values are
`always`, `never` and `user`. Other values are refused. Unconditional
`always` grants require protected configuration (system, global or command
scope). Repository and worktree settings may restrict access. Transport
also refuses repository-local `core.askPass`. Clone rejects both settings
in the configuration it would write to the new repository. Push parses
all configured destination URLs before contacting the first peer (PWR-726).

Shallow boundaries are stored in the common Git directory as sorted full
object IDs. Log, ancestry queries, fsck and GC treat those commits as roots.
Fetch can set a new depth or request complete history. A shallow source may
limit the available history. Smart HTTP, HTTPS and SSH negotiate shallow
history using Git v2. In a shallow clone, an interrupted fast-forward
can be recovered with `merge --abort` or, once the index is installed,
`merge --continue`. Recovery checks the journal and ancestry against the
shallow boundary. Pack checksums, IDs, deltas and connectivity are verified
before a transfer publishes refs. See [decision 0006](decisions/0006-transport-execution-trust.md)
for publication order and interruption behavior.

Clone, fetch, and upload-pack accept `blob:none`, `tree:0`,
`blob:limit=<n>[kmg]` (bytes, or binary units such as `4k`, `4m` and `4g`),
`sparse:oid=<blob-ish>`, and
`combine:<filter>+<filter>[+...]`. The server resolves sparse rules through
its local object database with an 8 MiB cap. Combined filters can include
`tree:<depth>` and one sparse expression. Network peers must advertise the
Git v2 `fetch` filter feature. Filtered fetch requires a configured remote and
subsequent fetches reuse that remote's saved filter. Filtered clones set
repository format version 1, `extensions.partialClone`, and the remote's
`promisor` and `partialclonefilter` settings. A partial pack's matching
`.promisor` marker is durable before either the pack or its index is published.

Reads can retrieve missing full object IDs from a configured promisor over
the same local, git://, HTTP(S), or SSH transport policy as fetch. A tree request can
materialize its tree closure while leaving blobs promised. Lazy reads verify
the response in quarantine and materialize verified loose objects without
growing the pack catalog. Checkout and history
diffs batch missing blobs when their IDs are known in advance.
`cat-file --batch` groups full IDs already read from stdin and still flushes
each response. Setting
`GIT_NO_LAZY_FETCH=1` makes a promised-object miss fail offline. The same
condition occurs when the configured transport cannot be reached, with its
transport cause reported in the error. Pack and object limits still apply.
See [Git's partial clone design](https://git-scm.com/docs/partial-clone).

`backfill [--no-sparse] [<revision-range>]` batches missing objects from
the selected history (default HEAD) through the existing promisor client.
Sparse checkout requires `--no-sparse`. Sparse selection, batch tuning and
edge-selection switches are unsupported.

Bundle seeding is opt-in. Use `rgit -c transfer.bundleURI=true clone …`,
set `transfer.bundleURI=true` in the receiving repository for fetch, or
give `clone --bundle-uri=<https-url>` to select a bundle directly. Git v2
advertisements can list multiple bundle files, optional matching filters, and
creation tokens. rgit verifies each downloaded bundle and its prerequisites
before pack installation. Only verified commit tips enter the incremental
fetch negotiation as `have` lines. Ref publication still uses the origin's
advertisement. See the [Git protocol v2 specification](https://git-scm.com/docs/gitprotocol-v2#_bundle_uri).

Bundle URLs require absolute HTTPS with an unambiguous authority and path.
Credentials, redirects, query strings, fragments, and relative or traversing
paths are refused. Bundle downloads carry no Git server credentials. The
downloader shares four connections across every bundle in a list. It splits a
sufficiently large object into byte ranges when the server supports them and
supplies a known size and a strong ETag or usable Last-Modified validator. Each
partial response must agree on the validator and exact byte interval.
Unsupported ranges trigger a fresh single-stream download of that bundle.
Bundle scratch space is limited to 520 MiB per operation, including downloads
that are later discarded, with a lower limit available through the library.
Bundles use the same lazy platform TLS agent as Smart HTTPS.
See [HTTP Semantics](https://www.rfc-editor.org/rfc/rfc9110.html#name-if-range).

With `bundle.heuristic=creationToken`, rgit reads the list from the highest
token down in either mode and stops at the first bundle whose prerequisites
are already present, as Git does. It then installs the bundles in any order
that satisfies their prerequisites, so it can use some lists that Git
abandons. Older bundles can start downloading before that bundle's header
arrives. They are then abandoned and their failures ignored, so a server can
see up to three more requests than it would from Git. A stalled response is
abandoned when its next read returns or times out. Without the heuristic,
`all` needs every bundle and `any` needs the first.

Seeding supports advertised or explicit bundle files. Nested provider lists,
persistent creation-token caches, and seeding shallow history are outside this
contract. Invalid bundle URLs, inconsistent ranges, unverified bundles, and
unsatisfied prerequisites fail the operation. A fetch may retain an earlier
verified seed pack if a later step fails. Standalone `bundle verify` and
`bundle unbundle` recognize the supported v3 filters without consulting a
remote.

With no refspec, push uses the selected remote’s configured push mappings,
then `push.default` (`current`, `simple`, `upstream`, `matching` or `nothing`).
Without either setting rgit retains its current-branch default. Git defaults
to `simple`. `--all` and `--branches` select local branches. `send-pack` uses the same
transport and publication checks and accepts newline-delimited refspecs
through `--stdin` in addition to positional refspecs. Without a selection
it sends matching branches. `send-pack --mirror` and signing push
certificates are unsupported. `--signed` refuses before sending updates. `--signed=if-asked`
can send an unsigned push only when the receiver does not request a certificate.
`--no-signed` selects unsigned operation. Repository execution restrictions
still apply.

Push reads ordered `push.pushOption` values. An empty value clears earlier
ones and command-line options replace the list. `push <group>` expands
`remotes.<group>` to named remotes and pushes independently in order.
An error on one receiver cannot undo earlier updates. Multi-remote
`--atomic` is refused. HTTP push uses a self-contained pack even when
`push.negotiate` is set.

`push --mirror` and `remote.<name>.mirror=true` force the sender's shared
refs and delete advertised shared refs absent locally. Receiver HEAD
protections still apply. Explicit mappings can target `refs/namespaces/`.
`push -u` records branch tracking for accepted and up-to-date branch
mappings in a single local config update after acknowledgement. A local
config failure leaves the remote result in place. Fast-forward-only pull
accepts `--no-rebase` and needs only a reflog identity.
Single-target `pull --ff-only` and `merge --ff-only` accept unchanged or
fast-forward tips in the visible history. A two-head merge, including
`pull --no-rebase`, can use a shallow boundary itself as the common base.
If the cut hides every base, the merge refuses before checkout. Recovery
with `merge --continue` or `merge --abort` rechecks the visible ancestry
and the parents of a pending merge commit. Shallow octopus merges, squash,
the ours strategy and explicit unrelated histories remain unsupported.
Rebase walks the visible history and treats commits at the shallow
boundary as roots without reading their hidden parents.
Integration still refuses grafts and replacements.

Push prefers the configured push remote.
`--porcelain` prints the destination URL and tab-separated per-ref results on
stdout, with up-to-date refs first and rejected refs last. `--dry-run` or
`-n` plans the push against the advertisement without sending updates or
publishing tracking refs. Use `--no-verify` to skip the pre-push hook.
Push accepts branch or tag mappings, deletions and `--tags`. A plain push
requires fast-forward branch updates and permits new tags. `--force` can
replace either. `--force-with-lease` compares the advertised ref to its
tracking value, or to an explicit local revision or object ID. An empty
explicit expectation requires an absent destination. For tracking leases,
`--force-if-includes` or `push.useForceIfIncludes` also checks whether the
remote tip is reachable from a source branch reflog entry. The additional
check has no effect with an explicit expected ID or without a lease.
The receiver still
checks the advertised old value during publication. A network push
requires a complete report with one status per requested update before any
local tracking change. An early flush or truncated status leaves local
tracking refs unchanged, even after an earlier success line. In a complete
report, successful acknowledgments can advance or delete a named remote's
local tracking ref. A local tracking
failure is reported separately. Network interruption after a push begins can
leave the server outcome indeterminate.

Fetch and push report differing tag IDs from their pre-transfer snapshots as
`tag <local-id-or-> <remote-id-or-> <refname>` in refname order. Fetch follows
missing tags included in the fetched history. `--tags` also requests tags
outside that history. `fetch --no-tags` disables automatic tag following.
An explicit flag overrides `remote.<name>.tagOpt`. Fetching an existing
tag with a different ID requires `--force` or a leading `+` on its refspec.
`fetch --deepen=0` leaves the depth unchanged.

For HTTPS Basic credentials set `RGIT_HTTP_USERNAME` and
`RGIT_HTTP_PASSWORD`. For bearer authentication set `RGIT_HTTP_BEARER_TOKEN`.
Both require `RGIT_HTTP_CREDENTIAL_ORIGIN` with the exact HTTPS scheme and
authority. HTTPS uses Rustls with Ring for classical TLS key exchange and
verifies chains and hostnames using the native trust store. macOS uses
Security.framework, Windows uses CryptoAPI, and Linux loads its system CA
bundle or the PEM roots selected by `SSL_CERT_FILE` and `SSL_CERT_DIR`. The
library can supply explicit DER trust anchors in place of the system trust
store. The first default HTTPS request configures the shared agent, and the
first TLS connection initializes its verifier. On Linux a running process
keeps the roots it first loaded.

Smart HTTPS and `bundle-uri` downloads advertise ALPN `h2` and `http/1.1`
by default and multiplex concurrent requests and parallel bundle range
fetches over a single HTTP/2 TLS connection per origin (PWR-1364). When a
server negotiates `http/1.1` or omits ALPN, rgit reuses the already
established TLS stream for HTTP/1.1 without a second handshake. Setting
`http.version` or URL-scoped `http.<url>.version` to `HTTP/1.1` restricts
negotiation to HTTP/1.1; `HTTP/2` selects HTTP/2 preference with HTTP/1.1
fallback on plaintext HTTP or HTTP/1.1-only servers. Unknown `http.version`
values fall back to the default, matching C Git. Sensitive headers
(`Authorization`, `Cookie`, and `http.extraHeader`) use HPACK Never-Indexed
encoding (RFC 7541 §6.2.3). Automatic HTTP redirects remain disabled.

Network clients request Git v2. When a server or intermediary drops
`GIT_PROTOCOL`, ls-remote, clone and fetch also accept v0/v1 advertisements.
Legacy fetch offers up to 32 prior tracking or seed tips in one round and
accepts side-band-64k or raw, self-contained packs. Shallow history, partial
clone filters and server options require v2. A fetch that negotiated
`ref-in-want` refuses a downgrade before sending named wants.

For SSH, `clone`, `fetch` and `ls-remote` accept `--upload-pack=<path>` or
`-u <path>`. Push accepts `--receive-pack=<path>`. These override the named
remote's `uploadpack` or `receivepack` setting. A local setting requires
repository execution trust. Use a literal executable or the matching
subcommand, for example `--upload-pack='/opt/remote tools/rgit upload-pack'`.
Only absolute directory components may contain spaces. Additional arguments
and shell syntax are refused. Other transports refuse service overrides.

The CLI uses external SSH by default. `RGIT_SSH`, `GIT_SSH_COMMAND`,
`core.sshCommand`, `GIT_SSH` and `ssh` on `PATH` are considered in
that order. Repository-local executable settings require ownership or a
protected `safe.directory` allowance. Commands accept literal arguments
and POSIX quoting without local shell interpretation. Setting
`RGIT_SSH_KEY` selects the in-process client and uses
`RGIT_SSH_KNOWN_HOSTS` (default `~/.ssh/known_hosts`). The SSH runner
contract and service selection rules are in
[decision 0007](decisions/0007-hardened-external-execution.md).

External SSH runs protocol v2 discovery, bundle lists, negotiation and the
final fetch in one session, as Git does. A session idle for 15 seconds or more
is closed and replaced before the next command. Every session must exit
successfully before rgit seeds bundles, publishes refs or prints a ref listing.
Bundle seeding ends the discovery session, and the fetch then opens another.
Protocol v0 and v1 use a session for discovery and another for the fetch.
In-process SSH opens another channel on the same authenticated connection, or
reconnects if the server refuses one. Its receive window is fixed at 256 KiB by
the SSH library, and credit is returned in halves, so one round trip carries
128 to 256 KiB. Prefer the external client on links with high latency.

HTTP, HTTPS, local transport and in-process SSH refuse ambient Git
execution and configuration overrides. Connected commands refuse enabled `core.gitProxy`,
`GIT_PROXY_COMMAND`, `GIT_CONFIG_PARAMETERS` and `GIT_SSL_NO_VERIFY`.
The library cancellation token is checked before network operations,
throughout pack receipt and verification, and before publication.
A blocking HTTP operation remains subject to its I/O timeout.

An invalid or incomplete fetched pack leaves no published index or ref for
that pack. Publication makes the pack available through its index before
updating refs.
See [decision 0006](decisions/0006-transport-execution-trust.md) for supported
redirects, crash visibility, and pack and ref limits.

## Storage and object plumbing (experimental)

Commit preflight checks the existence and kind of every distinct staged
blob, including unchanged paths. It shares the object header reader with
reference type and size atoms and simple `cat-file -t`, `-s` and
`--batch-check` queries. Packed records supply their type and length
directly. Delta records inherit their base kind and declare the source
and result lengths in their compressed prefix. The reader checks source
lengths, cycle, depth and instruction limits. A header lookup cannot detect
damage confined to the payload or authenticate its object ID. Full reads,
`verify-pack` and `fsck` retain their integrity checks. Commit still reads
parent commits and reused trees in full and syncs loose copies before
publishing the ref (PWR-829).

| Invocation | Contract |
| --- | --- |
| `count-objects [-v] [-H]` | Report loose objects and disk use. Verbose output includes the number of indexed packs and packed objects, combined pack and index size, duplicate loose copies and garbage. |
| `verify-pack [-v \| -s] <idx-or-pack>...` | Decode pack v2 and verify its trailer, object IDs and each index v2 CRC. Verbose output includes physical record sizes and delta bases. Both report modes include a chain-depth histogram and perform full verification. |
| `index-pack [--index-version=2[,<offset>]] [--[no-]rev-index] [--stdin [--fix-thin]] [-v] [-o <idx>] [--strict] [<pack>]` | Validate and index a self-contained pack. Stdin is spooled to private storage. Without an explicit pack path, stdin publishes a content-addressed pack under `objects/pack`. `--fix-thin` reads missing REF_DELTA bases from the object database and appends them as full objects, so the published pack is self-contained. `-v` is accepted; no progress is printed. Standalone file indexing defaults to SHA-1. Writes a `.rev` v1 reverse index when `--rev-index` or `pack.writeReverseIndex` (default `true`) is enabled. An existing read-only pack index can be atomically replaced on supported Windows filesystems. |
| `unpack-objects [-n] [-q] [-r] [--strict]` | Check stdin and resolve both delta forms before writing loose objects. REF_DELTA bases can come from the existing object database. Dry-run validates without writing. `-r` writes every object that decodes, skipping damaged records and unresolvable deltas, then still exits 128 for a damaged pack. |
| `pack-objects (--stdout \| <base-name>) [--revs] [--all] [--stdin-packs] [--cruft [--cruft-expiration=<time>]] [--incremental] [--include-tag] [--delta-islands] [--filter=<spec>] [--missing=<action>] [--index-version=2[,<offset>]] [--thin] [--delta-base-offset] [--no-reuse-delta] [--no-reuse-object] [-q]` | Read object IDs or revision lines from stdin. Revision mode selects the reachable objects, with `--all` including refs. Write a pack v2 stream or a named pack and index v2 pair (plus `.mtimes` v1 for `--cruft` and `.rev` v1 when `pack.writeReverseIndex` is enabled). `--delta-base-offset` enables bounded OFS_DELTA selection. `--thin` (with `--stdout --revs`) may emit REF_DELTA records against blobs and trees of each excluded `^` commit without sending those bases. |
| `multi-pack-index write [--[no-]incremental] [--[no-]bitmap] [--preferred-pack=<pack>]\|compact [--incremental] [--[no-]bitmap] [--preferred-pack=<pack>] (--incremental-from=<hash> --incremental-to=<hash> \| <from> <to>)\|verify` | Write a standalone or incremental MIDX chain from physical pack indexes, compact contiguous incremental layers under `multi-pack-index-chain.lock` with CAS checks, or verify mappings against packs and indexes. Without a bitmap or preferred pack, a standalone MIDX is v2, which Git 2.54 or later can verify. `--bitmap` writes an embedded reverse index (RIDX/BTMP) and `multi-pack-index-<checksum>.bitmap` readable by C Git. |
| `cat-file (--batch \| --batch-check)[=<format>] --batch-all-objects [--unordered] [--buffer] [-Z]` | Enumerate all distinct loose and packed objects, including unreachable objects. OID order is guaranteed without `--unordered`. With it, loose objects come first, then each pack from newest to oldest in offset order. `--batch-check` reads stored headers without inflating payloads and, like Git, describes each object as stored without substituting a replacement. When a pack is known only to a multi-pack index, it looks each object up instead. |

`pack-objects --compression=<n>` accepts -1 (zlib default) and 0 through 9.
The command line overrides `pack.compression`, then `core.compression`.
This applies to newly encoded objects and deltas. Use `--no-reuse-object`
to recompress existing packed records. Cyclic REF_DELTA lookups fail.

Local indexed `verify-pack` and streaming `pack-objects` support up to
64 GiB and 16,777,216 objects per pack (PWR-1091, PWR-1092). Decoding
allows 256 MiB blobs, 64 MiB metadata and delta instructions, and delta
depth 64. Encoder depth and window limits are separate. Verification
streams records in dependency order, including forward references, and
keeps O(object count) metadata (PWR-1107). Readers cache only delta bases,
with one large predecessor allowed beyond each 16 MiB cache. `-s` counts
verified depths without formatting individual records. `-v` reports records
in physical order. When one indexed pack covers the walk and reuse options
permit it,
`pack-objects --revs` marks reachable ordinals and reuses verified
records. A single-pack bitmap can supply the selection. The same object
and pack integrity checks still apply. Revision ranges exclude the trees
of boundary parents. Shared trees are visited once per walk. Stdout is
spooled until source verification completes.
A selection of at most one eighth of the objects stored in packs is
copied without hashing those packs (PWR-1122). This applies when a pack
index is large enough to be read by position and no replace ref exists.
Each copied record is checked against its index CRC and rebuilt and
hashed to the selected name, and a delta is reused only after its base
record was copied the same way. Damage outside the copied records then
goes unnoticed. `verify-pack` and `fsck` still check whole packs.
When the revision walk lists the objects, which is the case for
`--filter`, for `--missing` and for an excluded revision that neither a
bitmap nor single-pack reuse answers, newly encoded trees and blobs of
one path are stored as deltas against each other within the window
(PWR-1122). Without `--delta-base-offset` these deltas name their base
by object ID. Paths are kept for the first 4,194,304 listed objects, and
later ones are stored in full. `--delta-islands` and `--thin` keep their
own delta selection.
Pack byte limits include the checksum. The buffered `pack_objects` API
retains its 512 MiB limit. Untrusted ingress and quarantine retain their
existing limits. Strict pack receivers validate stored author and
committer dates before publication.

The PWR-692 fixtures exercise both hash formats. The following limits apply.

- `cat-file` accepts `-z` for NUL input with newline output and `-Z` for NUL
  input and output. Batch filters support `blob:none`, `blob:limit=<n>` and
  `object:type=<kind>`. A filtered request reports `excluded`. Enumeration
  omits filtered entries. `remote-object-info <remote> <id>...` queries
  full IDs at local peers with `transfer.advertiseObjectInfo=true`. Network
  object-info is unsupported. Remote queries leave disk size blank.
- `pack-objects` accepts `--non-empty`, `--depth` and `--window`. Depth
  applies to reused records too. A zero window disables new delta searches.
  The encoder caps depth at 50 and the search window at 16. `--sparse` and
  `--no-sparse` use the ordinary revision walk. `--cruft` (with `--stdout` or
  `<base-name>`) selects loose objects and objects from packs marked with `-`,
  excluding surviving packs, writes `.mtimes` v1 (`MTME`) sidecars when
  publishing named packs, and supports `--cruft-expiration=<time>` (expiring
  objects with `mtime <= cutoff` while rescuing older objects reachable from
  newer kept cruft objects). `repack --cruft [--cruft-expiration=<time>]` and
  `gc --cruft` / `gc.cruftPacks` write native cruft packs, while ordinary
  `repack` and `gc` preserve existing cruft packs.
- `index-pack --verify` and `--verify-stat-only` check existing pack/index
  pairs. They also check an existing reverse index by default. The
  `--[no-]rev-index` flag overrides `pack.writeReverseIndex` (default `true`)
  for both verification and `.rev` v1 (`RIDX`) writing across `index-pack`,
  `pack-objects`, `repack`, and `gc`. `fsck` checks both `.rev` and `.mtimes`
  sidecars unless restricted to connectivity.
- Object reads, `fsck`, and `multi-pack-index verify` accept incremental
  chains. `multi-pack-index write --incremental [--bitmap]` appends new layers
  under `objects/pack/multi-pack-index.d/` and atomically updates
  `multi-pack-index-chain` under `multi-pack-index-chain.lock` with CAS.
  `multi-pack-index compact` merges contiguous layer ranges and retires
  superseded layers after chain publication. Each layer must match the digest
  listed in the chain. Pack slots are local to the layer. The existing byte and
  pack limits apply to the whole chain.
- `pack-objects --include-tag` adds annotated tags that peel to selected
  objects, including intermediate tag objects. With `--delta-islands` the
  writer emits independent full records to prevent cross-island dependencies.
  This trades compression for isolation.
- `repack -m` requests a MIDX. `repack -a --drop-filtered --dry-run
  --filter=blob:limit=<n>` lists matching promisor blobs and refuses if
  any are in the current index. Removing filtered objects is unsupported.

Pack plumbing uses the native SHA-1 and SHA-256 codecs, with bounded pack
and decompressed payload sizes, object counts, and delta depth.
`--strict` checks the structure of commits, trees and tags and requires their
object links to exist and have the declared kinds. Git's optional fsck
diagnostic severity overrides are outside this command set. Pack and index
publication uses a synced pack before an index becomes visible. Loose object
publication is immutable and can be retried with the same stream after an
interruption. See [Git's pack format](https://git-scm.com/docs/gitformat-pack)
and [decision 0003](decisions/0003-local-write-lifecycle.md).

`pack-objects`, ordinary repacks and unfiltered uploads can copy compressed
records from a local v2 index and pack. The reader checks both file digests,
the exact record CRC, the zlib stream and the reconstructed object ID.
A reused delta needs a base in the source pack and earlier in the output.
The writer updates relative offsets or uses a base ID when the receiver
does not accept offsets. Records without a usable index or base follow
ordinary object encoding. `--no-reuse-delta` restricts copying to full
objects and `--no-reuse-object` disables both forms. Upload reuse covers
full clones and bitmap selections without shallow boundaries, filtering,
extra annotated tags or promisor objects.

`rev-list --objects` lists commits and their reachable objects. `--count`
includes those objects in the total. For symmetric ranges, `--left-right`
marks each side, `--cherry-mark` marks or counts patches that appear on both
sides, and `--cherry-pick` omits both copies. `--left-only` and `--right-only`
keep one side, and `--cherry` is `--right-only --cherry-mark --no-merges`.
Patch comparison uses the same stable patch signatures as `cherry`. Commits
that change nothing count as equivalent to each other, also in `cherry`, but
`rebase` still keeps them. Only commits that change the same files as a commit
on the other side have their patches compared.

For path-limited `log` and `rev-list`, `--full-history` walks all merge
parents. `--simplify-merges` rewrites parents through unchanged commits,
then removes redundant ancestry. `--simplify-by-decoration` also preserves
commits named by HEAD, branches, tags, remote-tracking refs or the stash.
Without paths it shows an undecorated root only when its tree is not
empty, as Git does.
The commits keep the order of the unsimplified history. A rewritten parent
outside the range stays a parent, and `--first-parent` leaves the other
parents of a merge unchanged.
Separate paths from revisions with `--`. Merge simplification with line
history or rename following is unsupported.

`--topo-order`, `--date-order` and `--author-date-order` never show a parent
before a child among the listed commits. Topological order follows one line
of history at a time, starting from the newest tip. The date orders pick the
newest available commit by committer or author time. `--ancestry-path` keeps
listed commits that descend from an excluded bottom commit. `--boundary`
appends `-<id>` lines for excluded parents of the listed commits.
`--objects-edge` implies `--objects` and prints `-<id>` for each excluded
parent of a selected commit before the commits.

`--filter=blob:none`, `--filter=blob:limit=<n>[kmg]` and
`--filter=tree:<depth>` require `--objects` and omit reachable objects;
explicit objects are shown unless `--filter-provided-objects` is used.
A tree first seen at or
beyond the depth limit is expanded again if it is later reached nearer the
root. `--missing=allow-any` skips absent objects and `--missing=print` lists
them after the objects as `?<id>`; both check presence without asking a
promisor remote. Explicit `--missing=error` and the default fail the walk.
`--disk-usage[=human]` reports the storage bytes of the selected commits and
objects: the loose file length or the packed record length, header included.
`--filter=sparse:oid=<blob-ish>` reads non-cone sparse-checkout patterns from
a blob in the object database, never from a filesystem path, and omits blobs
whose root-relative path the patterns do not select; trees are kept. A
missing object reports `unable to access sparse blob in '<spec>'`, and a
non-blob or a blob over 8 MiB reports `unable to parse sparse filter data in
<id>`. `--filter=combine:<f1>+<f2>[+...]` omits an object when any sub-filter
omits it. Sub-filters may nest and are percent-decoded (`%2b` for `+`, `%25`
for `%`); the characters ``~`!@#$^&*()[]{}\;'",<>?`` must be encoded, as in
Git. Empty sub-filters are ignored. C Git shows no trees when two
`sparse:oid` sub-filters combine; rgit refuses that combination. Bundles accept
`blob:none`, `blob:limit=<n>`, and `tree:0`.
Repeated size and depth filters combine. `rev-list --objects` also accepts
a top-level `--filter=object:type=<type>` for commits, trees, blobs or tags.
`--filter-print-omitted` prints each object omitted by `--filter` as `~<id>`
after the emitted objects (excluding objects emitted via another path).
`--objects-edge-aggressive` implies `--objects-edge` and additionally emits
explicit excluded tips as `-<id>` while marking their trees uninteresting.

With `rebase --update-refs` or `rebase.updateRefs=true`, eligible local branches
follow rewritten commits. Branches checked out in another worktree are
skipped. `--no-update-refs` overrides the configuration. In interactive
mode, `update-ref` todo steps record the current replay tip at their position.
The rebase journal retains expected and rewritten OIDs for the final CAS
transaction.
A reftable batch publishes together. Files refs publish individually after
all locks and expectations are checked. After interruption during final ref
publication, `--continue` recognizes refs already at their expected rewritten
OID and refuses unrelated edits. A rebase that has started moving auxiliary
refs must finish with `--continue`. Initially empty picks are kept by
default, and ordinary picks that become empty are dropped.

### Empty replays (PWR-599)

`cherry-pick --empty=<mode>` and `rebase --empty=<mode>` decide what happens
to a commit whose replayed tree equals `HEAD`. `drop` skips it, `keep` records
an empty commit with the original message and author, and `stop` (`ask` for
rebase, with C Git's deprecation warning) stops with `MERGE_MSG` and the usual
stop markers, prints C Git's "The previous cherry-pick is now empty" text to
standard error and exits 1. `rebase -i` implies `stop`, as in C Git. For
rebase, `--empty` only applies to commits that became empty; commits that
started empty follow `--keep-empty`. Cherry-pick defaults to `stop`.
A cherry-pick that started empty stops even with `--empty=drop` unless
`--allow-empty` is set. `--empty=keep` keeps both types of empty pick. The mode is kept in the
integration journal (`empty-drop`, `empty-keep` or `empty-stop` header
tokens), so a stopped sequence resumes with it. At an empty stop, `--skip`
and `--abort` behave as for a conflict. `--continue` with an index equal to
`HEAD` stops again for cherry-pick (exit 1) and drops the commit for rebase,
as C Git does. Unknown rebase values exit 128 with C Git's diagnostic.
Differences: rgit does not print C Git's status block after the empty-stop
text, nor the `dropping <commit> ... -- patch contents already upstream`
line, and an empty rebase stop records rgit's rebase stop markers, where C Git
also writes `CHERRY_PICK_HEAD`.

`rerere [status | diff | remaining | clear | forget <pathspec>... | gc]`
uses C Git's per-worktree `MERGE_RR` and shared `rr-cache` with the
repository's object hash. Merge, rebase, cherry-pick and revert record and
reuse resolutions when `rerere.enabled` is true or the cache already
exists. Reuse updates regular worktree files and, unless auto-update is on,
leaves conflict stages for the user to stage. `forget` matches literal paths or directories with
unmerged index entries. Cache expiry uses `gc.rerereResolved` and
`gc.rerereUnresolved`. `rerere.autoUpdate`, or `--rerere-autoupdate` on
`rerere`, `merge`, `rebase`, `cherry-pick` and `revert`, stages reused
resolutions; `--no-rerere-autoupdate` overrides the configuration.
Staging uses `add`, so it is refused before any replay while C Git owns
the stopped integration.
Concluding a stopped integration with `commit` or `--continue` records the
resolutions. Rerere reports recorded, reused, staged and forgotten paths on
standard error with C Git's wording.

## Repository maintenance (experimental)

Reflog expiry accepts `never`, `all`, `now`, Unix and ISO dates, and
relative time with `ago`. `gc.reflogExpire` and `gc.reflogExpireUnreachable`
control the 90-day and 30-day defaults and support ref-pattern subsections.
GC uses the first matching pattern in configuration order. Later settings
for the same pattern replace the corresponding values in place. A matching
pattern disables any expiry cutoff it leaves unspecified. When a creation
entry still points to the ref's current direct commit, expiry validates
each distinct tip once per run without walking its entire ancestry. Moves to a different
commit still require reachability checks.
`--rewrite` links retained entries oldest first. `--updateref` sets a
direct ref to the newest retained entry. Expiry does not move another
worktree's detached HEAD. Files recovery after a log rename
can complete the ref update by repeating the request after removing the
interrupted writer's stale locks. Linked-worktree reftable expiry is outside
the supported repository shapes.

Pruning keeps objects reachable from every worktree's HEAD, index and private
refs (`refs/bisect`, `refs/worktree`, `refs/rewritten`), including when run
from a linked worktree. C Git 2.56 can prune objects reachable only from
another worktree's private refs; rgit retains them.

- Native maintenance supports SHA-1 and SHA-256 with files or reftable refs.
  Repack writes pack v2, index v2 with 64-bit offsets where required, and
  optional v1 multi-pack indexes. Repack, GC, bundle and transport share a
  deterministic OFS_DELTA encoder for newly encoded objects. It sorts bounded batches by type,
  available tree names, and size. It tries up to four earlier bases of the
  same type and caps depth at 50.
  Entries use a delta when it saves at least 12 bytes in the encoded pack.
  Non-aggressive repack can retain a verified pack that already covers the
  selection. If a pack named in the MIDX lacks a per-pack index, inventory
  reconstructs the index in memory from the bounded pack stream, including
  duplicate objects hidden by the MIDX. It checks the pack checksum, MIDX
  offsets and object names. Full fsck also checks any reverse index against
  that reconstructed order. This costs a pack scan and leaves the repository
  unchanged. A full repack publishes a physical index for its output so
  C Git can read it. A corrupt physical index still fails verification.
  When combining packs, repack can reuse verified compressed records
  with full contents or a previously emitted delta base. [Git pack format](https://git-scm.com/docs/gitformat-pack)
  `-a -d` preserves permanent `.keep` pins and existing cruft packs.
  The transport pin exception is described below. If an index already exists at `multi-pack-index`,
  repack refreshes it. Ordinary repack builds the MIDX from installed
  output and retained original packs, including the first pack in a
  loose-only repository. A pack added concurrently outside that snapshot
  stays on disk and need not be in this MIDX. Repack publishes the MIDX
  before its optional bitmap, then prunes redundant loose copies before
  retiring obsolete original packs. Pack and MIDX tables support up to 16,777,216
  objects. The file budget accommodates SHA-256 names, 64-bit offsets and
  reverse order. Forward indexes share a 2 GiB catalog budget. Large files
  undergo header and length checks before the reader allocates their tables.
  Bitmaps are capped at 256 MiB including optional name hashes and trailers.
  Full `fsck` tracks distinct objects and forward references in one table,
  sorted by object ID, with one 32-bit state for each stored object.
  The 16,777,216-object resource limit includes unresolved targets. Repeated
  tree entries do not consume additional slots. There is no aggregate link
  limit. Reports that need reachability or paths reread non-blob objects.
  On Unix, stores with at least 1,024 packed objects or 16 MiB of packs are
  checked by up to 12 threads. Each takes a run of neighbouring records and
  keeps its own delta bases. Findings appear in pack order and loose-object
  name order, and a fatal error is the one that a single thread would meet
  first. `--verbose` uses one thread.
  Commits and tags may end after their last header line, as in C Git. An
  unterminated header or a NUL in one is an error with or without
  `--strict`; `--connectivity-only` does not check headers. A NUL in a
  commit message, Git's `nulInCommit`, is not reported.
  A link to an object of another kind exits 2 with the expected and actual
  kinds. C Git's message and exit bits depend on which reference it reads
  first.
  `--unreachable`, `--root` and `--name-objects` follow trees whose modes
  the scan only warns about.
  Loose blobs and large direct pack blobs are hashed in chunks. Delta
  reconstruction and checks of `.gitmodules` still need bounded payloads.
  Strict checks warn about historic tags that lack a tagger.
- `repack -b` writes a v1 reachability bitmap for a complete pack. With
  `--write-midx` or an existing MIDX, it writes a bitmap for the new MIDX.
  `multi-pack-index write --bitmap` writes the same MIDX bitmap for the
  existing packs. Its pseudo-pack order puts the preferred pack first; the
  default is the oldest pack by modification time. The bitmap is skipped,
  with a warning, when the packs do not hold every object reachable from the
  refs. Readers check the source and file checksums and support EWAH, XOR
  entries, name-hash caches and lookup tables. Readers validate pseudo-merge
  extension framing, group bitmaps and lookup offsets. Queries use ordinary
  commit bitmaps or walk uncovered tips. Writers omit pseudo merges.
  The writer selects up to 32
  commit tips. `rev-list --use-bitmap-index` answers `--count`, `--count
  --objects` and `--objects` listings from the bitmap when it covers the
  requested roots. Work grows with the bitmap words read, not the number of
  commits walked. Listings print object IDs without path names, in bitmap
  order (commits, then trees, blobs and tags), as C Git does. Counts and
  listings for depth-limited or filtered history, roots outside the bitmap
  and repositories with replacement refs use the regular walk.
  `--no-use-bitmap-index` requests the regular walk explicitly.
  Revision-mode `pack-objects` uses a covered pack or MIDX bitmap. For
  exclusions it selects commits from the bitmap and walks trees at the
  exclusion boundary to preserve the ordinary pack's object set.
  `upload-pack` uses bitmap subtraction for covered wants and haves without
  shallow cuts or filters (subtracting the full `have` reachability closure,
  while the non-bitmap frontier walk excludes boundary trees, matching C Git).
  `repack -a` can use a bitmap when collecting
  reachable objects for alternate consolidation. A corrupt candidate is
  reported as an error. `pack.useBitmaps=false` disables these shortcuts.
  `pack-objects` also accepts `--[no-]use-bitmap-index`. Filtered revision
  streams use the ordinary object walk and the same filter grammar as
  `rev-list`. Repeated filters intersect. With `--revs`, `--missing` accepts
  `error`, `allow-any` or `allow-promisor`. Permissive missing-object modes
  use the ordinary walk. On a loose tip over a bitmapped pack with a missing
  blob, C Git 2.56.1-dev failed to read that blob with `--missing=allow-any`
  unless `--no-use-bitmap-index` was explicit. The ordinary walks agree.
  `--incremental` omits packed IDs.
  `--stdin-packs` (also `--stdin`) reads local pack basenames and subtracts
  objects in packs prefixed with `^`. Both `index-pack` and `pack-objects`
  accept `--index-version=2` with an optional maximum inline offset from
  12 to 2147483647. Lower limits would force every entry into the large
  table, producing an index C Git cannot reopen.
- A synced pack is published before its index. The index and replacement MIDX
  are visible before retirement starts. The bitmap is synced before the MIDX
  names its checksum. Pack, index, bitmap, MIDX and commit-graph
  publication follow decision 0003. An interrupted process may leave a
  complete pack without an index or a private staging file. These files do
  not become object lookup candidates. A retry can reuse the complete pack
  once the operator has removed the interrupted writer's stale locks.
  Readers reload the pack catalog up to twice when maintenance removes a
  discovered index or pack before it opens. Persistent missing MIDX packs
  and invalid pack data remain hard errors.
- GC traverses HEAD, refs, reflogs and the index, including sparse trees
  and linked worktrees on both ref backends when run from the main worktree.
  Maintenance walks can process up to 268,435,456 roots and child links
  combined across 16,777,216 objects. The pending stack and the retained
  child lists each remain bounded at 67,108,864 entries. Wide histories
  can exceed the cache budget because the walk still checks every child
  and the bitmap writer rereads any discarded list from the object store.
  Commit-graph writing has a separate limit of 67,108,864 tips and parent
  links combined. If the estimate using all GC roots exceeds this limit,
  GC checks the exact set reachable from refs before repacking or expiring
  logs. This excludes index and reflog roots from the graph writer's count.
  GC removes reachable loose copies after
  verifying their packed replacements. Unreachable loose copies observe a
  14-day default grace period. `gc.pruneExpire` and `--prune` accept Git
  timestamps, ISO dates, relative dates with `ago`, `now`, `all`, and
  `never`. Expired unreachable objects are retained in the new pack before
  unlinking their loose copies. This keeps objects that a concurrent writer
  names after the root snapshot addressable. Packed unreachable objects are
  retained. `--aggressive` grows the bounded delta window from 4 to 16.
  Ordinary GC preserves permanent pins and existing cruft packs.
- **Orphaned transport pins (rgit extension).** Unlike C Git, GC and
  deleting full, cruft and geometric repacks can recover obsolete transport
  pins on ordinary packs in their selection. Only the exact single line
  `fetch-pack <pid> on <host>\n` or `receive-pack <pid> on <host>\n` qualifies.
  The PID must be canonical positive decimal through 2147483647. The host
  must match the OS hostname byte for byte (1–255 ASCII letters, digits,
  dots, underscores or hyphens). The local OS must confirm the PID is gone
  both at discovery and just before removal. A live or reused PID, access
  denial, uncertainty, foreign host, empty file, legacy PID-only note or
  other comment leaves the pin intact. Symlinks and non-regular pins
  refuse maintenance. New `rgit fetch-pack` notes include the host when it
  can be represented safely. Otherwise they remain permanent PID-only pins.
- `gc.staleFetchKeepExpire` defaults to `1.day.ago`. The marker mtime must
  be strictly older than the cutoff. Set it to `never` to disable recovery,
  including with `-c gc.staleFetchKeepExpire=never`. A future cutoff is
  refused. `--no-pack-kept-objects` disables recovery, and `--keep-pack`
  and `--keep-largest-pack` protect their selected packs. An additive repack
  leaves pins in place. For a permanent administrative pin use an empty
  file or a distinct comment. On shared stores with identical hostnames or
  different PID namespaces use `never`, since the marker cannot distinguish
  those environments.
- Recovery verifies all objects from each eligible pack against the published
  local survivors before removing any marker. Even unreachable objects in
  those packs survive this pass of cruft expiration. Cruft expiry also follows
  dependencies from retained packs, so an independently pinned tree cannot
  lose its only child. Recovery adds a full pack verification pass only when
  stale pins are being reclaimed. Its final per-marker comparisons inspect
  the replacement packs that cover that source, plus the published metadata.
- GC also removes old unindexed `objects/pack/tmp_pack_*` and `tmp_idx_*`
  regular files with a nonempty alphanumeric suffix. This uses the separate
  `gc.pruneExpire` cutoff (default two weeks), honors `--prune=<date>`,
  and skips cleanup with `--no-prune` or `never`. It leaves sidecars, locks,
  symlinks and directories alone. Stop active writers before destructive
  maintenance, especially with `--prune=now`.
- GC honors command-line overrides of `gc.reflogExpire` and
  `gc.reflogExpireUnreachable` after repository and worktree configuration.
  When both global values are `never`, GC skips reflog expiry entirely,
  even with matching ref patterns. Explicit `reflog expire` still applies
  those patterns.
  GC expires reflogs, packs direct files refs with peeled tag entries or
  compacts the main reftable stack, and writes the reachable commit-graph unless
  disabled by configuration. `--auto` runs in the foreground using
  `gc.auto` and `gc.autoPackLimit`. Linked reftable worktree logs contribute
  reachability roots and retain their entries during GC.
- `maintenance run` takes `objects/maintenance.lock` plus the advisory guard for the task sequence and
  supports repeated `--task` options. The loose-object task first observes
  which objects already have a packed copy, then packs a bounded batch and
  prunes only the previously packed copies. The incremental task combines
  the two smallest eligible packs and refreshes the MIDX. Prefetch uses the
  native transport policy and writes only under `refs/prefetch/`, without
  updating tracking refs, tags or `FETCH_HEAD`. Task scheduling and
  registration are outside this scope.
- Commit-graph writes produce generation v1 levels and generation data v2
  corrected commit dates (GDA2, with GDO2 for offsets above 2^31-1) and
  encode octopus parents. `commitGraph.generationVersion=1` omits GDA2.
  Legacy GDAT/GDOV chunks are ignored. `--split` writes a new tip layer under
  `info/commit-graphs/` and merges it with lower layers while a lower layer
  holds at most `--size-multiple` (default 2) times the new commits, or
  while the tip exceeds `--max-commits`. `--split=no-merge` always adds a
  layer and `--split=replace` writes one layer. A split write over a single
  graph converts it into the base layer. A non-split write replaces a
  chain with a single file. Layer files are published before the chain file;
  superseded files are removed afterwards. Results are byte-identical to C
  Git for the same commits and options. For `--changed-paths`, `rgit`
  honors `commitGraph.changedPathsVersion` (`-1` default preserves an
  existing graph's Bloom version or defaults to v1, `1` writes v1, and `2`
  writes v2), matching C Git byte-for-byte on both v1 and v2. The
  maintenance commit-graph task
  writes a split chain; GC writes a single file. Verification checks every
  layer's layout, chain checksums and commit objects, including corrected
  dates and Bloom filter bounds. MIDX chains remain outside
  the maintenance write boundary. Maintenance reads borrowed objects through
  alternates but never writes into an alternate store. Reachability bitmaps
  are not written while a pack borrows from alternates. Commit-graph
  operations skip shallow repositories. For changed paths, each commit is
  compared to its first parent. More than 512 distinct paths including
  directory prefixes produce an all-positive Bloom filter. Each comparison
  allows up to 16 million tree rows and 64 MiB of changed path bytes.
  Writes refuse grafts, replacement
  refs and timestamps outside the format's unsigned 34-bit range.
  `merge-base` and `rev-list` derive ancestry from parent edges.
  Ancestor checks prune below the target generation, preferring corrected
  dates on all-v2 chains. Shallow history, replacements, missing coverage
  or an entry row that disagrees with its commit can require object walks.
  `merge-base --is-ancestor` warns and retries on inconsistent generations.
  Other graph read or decode errors remain fatal for this command.
  Library `is_ancestor` and ambiguous three-dot diff ordering propagate
  graph errors. On a malformed header, missing listed layer or invalid
  visited row, `rev-list` discards the speculative result, warns and walks
  objects (REQ-DAG-933). The library retains the cause in
  `RevList::graph_warning`. Filesystem and physical coverage errors
  propagate (PWR-723).
- Fsck checks the original mode bytes. It warns once per tree for
  `badFilemode`, exempting `100664` unless `--strict` is set. This warning
  leaves the exit status unchanged. `zeroPaddedFilemode` is a warning by
  default and an error under `--strict`. Connectivity-only walks skip
  these diagnostics.
- Default, `--full` and `--strict` fsck inspect original author and
  committer dates (PWR-1094). The zone must have a sign followed by
  exactly four digits. Other spellings report `badTimezone`. A negative
  timestamp or one missing its following space reports `badDate`.
  Both default to errors and honor the configured `fsck.badTimezone`
  and `fsck.badDate` severities.
  `--connectivity-only` skips these diagnostics.
- Fsck checks physical loose objects and each indexed pack, including
  duplicate copies. It checks refs, reflogs, the index and its cache-tree,
  MIDX mappings, the commit-graph (single file and every chain layer,
  including GDA2/GDO2, OID order and checksums) and the MIDX and pack
  bitmaps. `--connectivity-only` skips blob payload checks for known
  reachable blobs and skips full auxiliary verification. Reachability starts
  from refs, HEAD, reflogs (unless `--no-reflogs`) and the index, including
  valid cache-tree nodes. Broken links, missing, unreachable and dangling
  objects, `--tags`, `--root` and `--name-objects` names match C Git's
  output. `--lost-found` implies `--no-reflogs` and writes dangling commits
  to `lost-found/commit/` and other dangling objects to `lost-found/other/`
  through lock-then-rename. `--cache` is accepted; the index is always a
  root. `--verbose` progress lines on stderr and corruption diagnostics
  differ from C Git. Status bits cover corruption (1), connectivity (2), refs
  and the index (8) and commit-graph failures (16). Fatal setup or index
  failures exit 128.
- Clean uses the index and anchored worktree entries. It protects tracked
  files, gitlinks, nested repositories and special files. Symlinks are
  eligible as leaves and their targets stay outside traversal. `-d` permits
  untracked directory removal. `-x` includes ignored entries and `-X`
  selects only ignored entries. Ignore matching uses in-tree `.gitignore`
  files and repository-local `info/exclude`. Interactive clean (`-i`) supports
  pattern filters, numbered selection, per-item confirmation and quit.
  Selection narrows the original plan. Publication rechecks the index and
  candidate identities after prompting. Pathspecs, custom excludes files
  and double-force removal of nested clones are unsupported.

## Commit ancestry

History walks and commit-graph generation use the stored timestamp even
when a historic timezone is malformed (PWR-1094). Log and show preserve
the raw identity. The Rails offset `+051800` displays as `+51800` or
`+518:00` in formatted dates. Graph verification and history traversal
remain independent of the zone diagnostics in `fsck`.

For large graphs a short verified chain of object parents can prove
`merge-base --is-ancestor` directly. For `rev-list --count --first-parent A..B`
the probe must reach A along first parents and counts only selected commits.
An inconclusive probe continues with normal traversal. Ref listings share ancestry marks across tips for
`--[no-]contains` and `--[no-]merged`. A damaged optional graph falls back
to object traversal for these filters (PWR-1040).

Ranged `rev-list --objects` walks mark boundary tree entries once for
cross-path duplicate suppression. A changed root can still require scanning
the excluded tree's metadata. `--filter=tree:0` can skip tree expansion.
Positional disk usage verifies the selected compressed intervals by CRC,
using a checked reverse index if present. A positional blob excluded by
size still needs that check. Loose objects and ordinary pack indexes
require a verified object read for a size exclusion. A canonical empty
tree with no backing record contributes zero bytes. Bare mailmaps read
the selected tree and blob by object ID. Commands using a worktree
mailmap report a skipped symlink. Revision grep prunes unrelated directories.
These reads do not audit unrelated pack records.

Graph queries peel annotated tags to commits and treat declared shallow
commits as roots. Missing or malformed history encountered during traversal
is an error. Iterative validation rejects cycles without recursion. With
a usable graph, merge-base compares the rows it enters through and each
base it reports with their commit objects. It uses the rows between them
as stored and stops when the remaining work is covered by known common
ancestors.
A covered symmetric range shares one generation frontier across both tips.
It excludes shared ancestors even under clock skew. In a reduced case
with a low-dated common merge, Git 2.56.1 reported `3 1` for
`rev-list --left-right --count` where the parent sets give `2 1`.
rgit returns the set difference. Covered independent tips and symmetric
ranges can use graph positions without inflating commit objects.

The default `GraphLimits` allows 1,879,048,191 commits (below the reserved
0x70000000 parent sentinel) and uses the host size range for parent links.
Library callers can set smaller limits. The shallow file allows up to 66
bytes and one record per permitted commit. A split file may identify up to
255 base layers. Topological levels saturate at 0x3fffffff.

Ordinary `merge-base`, `merge-tree` base selection, `rev-list`, `log` and
`describe` open each graph layer through the objects directory anchor.
They check header and chunk layout, object format, fanout order and total,
base links and split-layer trailer identities. Each open handle survives
replacement by rename. Private pages are filled on demand, with copies
for records spanning pages. A short read after truncation is an error.
Walks decode visited edges and check levels and corrected dates against
immediate parents before using them as priorities or cutoffs.

A single-file trailer mismatch alone does not invalidate an ordinary
query. Plausible interior changes, incorrect Bloom bits and unvisited
damage can go undetected. A well-formed file with an untrue row between
the tips and a merge base gives the answer the file implies, as in C Git.
A commit that is missing or damaged there goes unnoticed while the file
covers it (PWR-1123). `commit-graph verify` and `fsck` still check the
entire graph and checksum. `blame` and `name-rev` retain exhaustive
verification when they use a graph. A malformed selected graph, including
an empty file, can stop `log` before output. `merge-base` can fall back to
object parents. Set `core.commitGraph=false` to bypass the cache.

For a single positive revision outside the graph, `rev-list --count`
walks commit objects until reaching covered history. It checks the tree,
parents and timestamp at each crossing, counts shared ancestors once and
checks that visited graph commits are present in the object store.

Counts use the same visited-row checks regardless of graph size.
A bad visited generation or parent position discards the count and
selects the object walk. Blame can walk a graph of 4,096 or more commits
beside full verification. It also checks
the Bloom layout of the requested path before the first row. Damage outranks
any result or error of the walk and is reported. For a committed symlink
at a single-parent tip, blame can rule out an earlier origin by checking
the parent tree and exact rename candidates directly. In this case it
does not open the commit-graph.

Shallow boundaries and grafts disable commit-graph acceleration for
ancestry queries, including `merge-base --is-ancestor` and `--independent`.
The full walk uses the effective parents described below. A plain
merge-base may choose a different valid best base than C Git.
The independent oracle compares sets because traversal order is unspecified.

Roots and shallow boundaries are loaded once per query. There is no claim of an
atomic snapshot against concurrent repository mutation or object pruning.

## Reference migration and machine-readable status

`init --ref-format=files|reftable` selects a reference backend with either
object format. Reftable uses the format-v1 extension, a physical HEAD
marker and a native table for the initial symbolic HEAD. Reftable
supports add, commit and amend, restore, rm, mv, stash, bisect,
remote tracking changes and the worktree lifecycle.

### Linked worktrees and qualified refs (PWR-608)

With files or reftable, use `main-worktree/HEAD` or `worktrees/<id>/HEAD`
to name another checkout's tip. The ID is the single directory name below
`$GIT_COMMON_DIR/worktrees`. The same selectors work with private root refs
and `refs/bisect/`, `refs/worktree/` and `refs/rewritten/`. Use shared names
such as `refs/heads/topic` directly. As in Git, `show-ref --exists` accepts
a selector and `show-ref --verify` requires a stored ref name.

A linked reftable checkout reads private refs and their logs from
`$GIT_DIR/reftable` and shared refs and their logs from
`$GIT_COMMON_DIR/reftable`. The common stack's private records belong to
the main checkout. Git's multi-record `MERGE_HEAD` and `FETCH_HEAD` files
remain in the individual Git directory. Revision lookup reads the first
object from each. Git 2.56 accepts worktree selectors for those two files
only with the files backend. rgit accepts them with either backend.

Writers lock the common list before the linked list, compare both sets of
expected values under lock and stage complete tables before publication.
Each list rename is atomic. A crash between renames can leave a shared
branch advanced with the previous private HEAD log, or a branch rename
published with HEAD still naming the old branch. Inspect both lists and
the affected refs before retrying. Remove stale locks only after confirming
that the writer has exited. The failpoints `reftable.table-written`,
`reftable.after-common` and `reftable.after-local` cover these boundaries.

### Concurrent reftable publication (PWR-504)

On Unix and Windows, a second writer can replace `tables.list` between
the first writer's rename and its observation of the target. The first
writer acknowledges its update only if the original directory is still
reachable and the observed list is complete and valid. The stack must
contain the named table with its staged contents, or a compacted table
whose update range strictly contains the staged range. Compaction must
retain each staged ref or show a newer update of that ref, and retain the
staged log records. A later index alone cannot establish publication.
Missing or unreadable evidence, including a list larger than the 64 KiB
observation limit or a table pruned before validation, leaves the outcome
uncertain. No writer rolls back the replacement.

### Migration

`refs migrate --ref-format=files|reftable [--dry-run]` copies live refs,
symbolic targets and ordered reflogs. Dry runs validate without changing
repository files. Run migration with other Git processes idle. Linked
worktrees, in-progress operations, held locks and source names that the
destination cannot represent cause refusal. The config rename selects the
fully prepared store. If interrupted, the selected store remains readable
and private directories, locks or inactive backend files may remain.
Recovery of the inactive layout and stale locks requires confirming that
all writers have stopped before cleaning those paths. Append, stash reflog
edits and bisect ref batches use a reftable list rename under its own lock.
Reflog deletions and rewrites can target a log key from an earlier table.
During compaction, the latest published value for that key wins, including a
deletion marker carried forward in a partial stack.

`status --renames`, `--no-renames` and `--find-renames[=<score>]` (also
`-M[<score>]`) override the repository rename setting.

`status --porcelain=v2 --branch` emits full-width IDs and modes, unmerged
stages, branch/upstream information, and exact or similarity-based rename
scores. `-z` uses raw path bytes and destination-first rename fields.
`diff -M[<n>]` and `--find-renames[=<n>]` use the same matcher in name
status, patches and diffstats. Identical OIDs match first. Similarity uses
shared content spans and a deterministic bounded shortlist, which can
miss candidates in collections with many repeated spans. The score is an
estimate and can differ from C Git. `--no-renames` disables pairing.

## Queries, sparse checkout and submodules (experimental)

| Command | Supported surface |
| --- | --- |
| `describe [<commit-ish>...]` | Annotated tags by default, `--tags` for lightweight tags, and `--all` for refs in other namespaces. Supports `--contains`, `--debug` (Git-compatible stderr search trace), `--match`, `--exclude`, `--first-parent`, `--always`, `--exact-match`, `--long`, `--abbrev=<n>`, and `--dirty[=<mark>]` or `--broken[=<mark>]` for the implicit HEAD. Explicit commits conflict with these marks outside `--contains`. Combining `--long` with `--abbrev=0` exits 128. |
| `name-rev [--tags] [--refs=<pattern>] [--exclude=<pattern>] [--name-only] [--always] [--all\|--stdin\|--annotate-stdin\|<commit-ish>...]` | Name reachable commits and named objects. Prefer tag names and then distance. Prefer first-parent expressions for a chosen ref. Equidistant refs and overlapping merge paths can yield a different valid name from C Git. `--all` lists in rgit revision-walk order. Stdin annotation recognizes full hexadecimal object IDs. Unknown names print `undefined`. |
| `check-mailmap [--stdin] [<contact>...]` | Apply repository-root `.mailmap`, `mailmap.blob`, and `mailmap.file`, in order. Bare repositories default to `HEAD:.mailmap` for the blob. |
| `interpret-trailers [--trailer <key>[=:]<value>] [--where <position>] [--if-exists <action>] [--if-missing <action>] [--only-trailers] [--only-input] [--unfold] [--parse] [--in-place] [<file>...]` | Read or edit the final trailer block and preserve any patch after the divider. In-place edits use a lock and atomic rename. External trailer commands are refused. |
| `var [-l\|<variable>]` | Read the author and committer identities, editor, sequence editor, pager and default branch. Direct queries also support the global and system config and attributes paths and `GIT_SHELL_PATH`. `-l` also prints configuration. Editor and pager values are returned as text. |
| `rev-list [<revision>...]` | `--timestamp`, `--no-object-names`, `--all`, `--branches`, `--tags`, `--remotes`, `--first-parent`, `--merges`, `--no-merges`, `--max-count` / `-n`, `--skip`, `--reverse`, `--left-right`, `--left-only`, `--right-only`, `--cherry-mark`, `--cherry-pick`, `--cherry`, `--boundary`, `--ancestry-path`, `--full-history`, `--simplify-merges`, `--simplify-by-decoration`, `--topo-order`, `--date-order`, `--author-date-order`, `--count`, `--objects`, `--objects-edge`, `--filter=<spec>`, `--missing=<action>`, `--disk-usage[=human]`, `--[no-]use-bitmap-index`, two-dot and three-dot ranges, and exclusions with `^`. |
| `rev-parse [<query-or-revision>...]` | Full or unique abbreviated IDs, full or abbreviated symbolic ref names, per-worktree and shared Git paths, worktree prefix, parent and superproject paths, location predicates, local environment variable names, and hash/ref formats. `--sq-quote` quotes arbitrary arguments without repository discovery. |
| `symbolic-ref [-q] [--short] [--no-recurse] [-d] [-m <reason>] <name> [<ref>]` | Read through symbolic chains or report only the immediate target with `--no-recurse`. Set or delete using the files or reftable lock and snapshot rules. Explicit reasons record a reflog update when the target resolves to an object. Like Git, switching HEAD without `-m` logs an entry with an empty message when `core.logAllRefUpdates` is `always` or true, unset in a non-bare repository, or when HEAD already has a log. Without a configured identity that entry uses `rgit <rgit@localhost>`, as `switch` does. |
| `check-ignore [-q] [-v] [-n] [--no-index] [-z] [--stdin] [--] <path>...` | Read index tracking and anchored ignore rules. Verbose output includes source, line and rule, including negated matches. |
| `check-attr [-a] [-z] [--stdin] [--cached] [--source=<tree-ish>] [<attr>...] [--] <path>...` | Read anchored attributes with index fallback for missing files. `--cached` reads `.gitattributes` only from the index, also in bare repositories. Named attributes include unspecified values. |
| `submodule [--quiet] [status] [--cached] [--recursive] [--] [<path>...]` | Report indexed gitlinks as uninitialized, clean, different or unmerged, with paths relative to the current directory. `--cached` reports and describes the recorded commit. Initialized gitdirs must live inside the nested checkout or the parent repository's anchored modules directory. |
| `submodule init [--] [<path>...]` | Register indexed modules with `active=true` (unless a `submodule.active` pattern selects them), the resolved URL and a copied `update` strategy. Preserve existing repository-local values. |
| `submodule sync [--recursive] [--] [<path>...]` | Refresh active module URLs and each populated child's default remote. |
| `submodule set-url <path> <url>` | Edit the named module's URL in the worktree copy of `.gitmodules` and synchronize it if active. |
| `submodule set-branch (-b <name>\|--default) <path>` | Set or clear the branch for remote updates without staging the file. |
| `submodule summary [--cached\|--files] [-n <limit>] [<revision>] [-- <paths>...]` | Compare recorded and checked-out gitlinks and show first-parent subjects for available commits. The default compares HEAD with child checkouts. `--cached` compares with the index and `--files` starts from the index. |
| `submodule absorbgitdirs [-- <paths>...]` | Move standalone embedded Git directories to the anchored modules directory. Preserve the checkout, its index and local history. Already absorbed and unpopulated modules require no move. |
| `submodule--helper get-default-remote <path>` | Report the populated child's branch remote, sole remote or `origin` fallback. |
| `submodule add [-b <branch>] [--name <name>] [-f\|--force] [--depth <n>] [--reference <repo>] [--dissociate] <remote> [<path>]` | Install a module under `.git/modules/`, publish its checkout, and stage the gitlink and `.gitmodules` together in the index. |
| `submodule update [--init] [--recursive] [--remote] [--no-fetch] [--reference <repo>] [--dissociate] [-f\|--force] [--checkout\|--merge\|--rebase] [--depth <n>] [--] [<path>...]` | Check out the recorded commit with a detached HEAD, or merge or rebase the module's current branch with it. Flags override `submodule.<name>.update`; `none` skips the module. A fresh clone is always checked out. |
| `submodule deinit [-f\|--force] (--all \| <path>...)` | Clear selected checkouts and remove their local configuration while retaining absorbed repositories. Refuse dirty contents without force. |
| `submodule [--quiet] foreach [--recursive] <command>` | Run an operator command in each populated module, depth first, through the audited CLI launcher. |
| `sparse-checkout init\|set\|add\|list\|reapply\|disable\|check-rules` | Cone and non-cone rules, stdin for set and add, NUL-framed rule queries, SKIP_WORKTREE and optional cone-mode sparse directories. |

For `check-attr`, the lowest-priority explicit source is
`core.attributesFile`. Protected configuration can name an absolute
external file. Repository-selected paths must stay under the anchored
worktree or bare repository. Per-directory `.gitattributes` overrides that
source and common `info/attributes` wins per attribute. Top-level macros
expand when set. `--source`, global `--attr-source=<tree-ish>` (and
`--attr-source <tree-ish>`), `GIT_ATTR_SOURCE` and `attr.tree` select a tree
for the per-directory files. `--cached` takes precedence over a valid source.
An invalid explicit source fails. A named `builtin_objectmode` query
reports the worktree mode or, with `--cached`, the stage-zero index mode.
`core.ignoreCase` also applies to the attribute patterns when set with
`-c`. This diagnostic does not implicitly
load system or XDG attributes. The diagnostic's file access does not
extend to writes or status, which retain their restrictions on custom
repository attribute files.

The commands support SHA-1 and SHA-256. Queries understand files and reftable
references wherever repository discovery supports those formats. Date-ordered
history walks cache commit parents and stop at declared shallow boundaries.
`rev-list` and `rev-parse` expand `^@`, `^!` and `^-<n>` parent sets.
`--glob`, `--branches`, `--tags` and `--remotes` accept patterns. Each
`--exclude` applies to the next ref selection. Branch, tag and remote
exclusions match names relative to that namespace. `--exclude-hidden` reads
`transfer.hideRefs` and the selected fetch, receive or uploadpack rules for
the next `--all` or `--glob`. Only the listing adds HEAD to `--all`.
`show-branch --merge-base` and `--independent` use the n-way base and
independent-tip queries. `describe --contains` uses the revision name walk.

`rev-list --stdin` accepts newline-delimited revision operands up to 16 MiB.
`--maximal-only` selects tips unreachable from another selected tip.
`--exclude-first-parent-only` limits the walk from excluded commits. For all
range exclusions (including `--exclude-first-parent-only`), rgit computes exact
parent-edge reachability (ADR 0002) even under large committer-date skew, where
C Git's date-ordered priority queue can stop negative traversal early or leak
non-first parents.
`--parents` follows rewritten paths through omitted commits. `--in-commit-order`
prints newly encountered objects after the commit that introduces them.
`--no-kept-objects` stops at commits in packs with a keep marker.
`--unpacked` also omits packed objects reached from loose trees.
`--missing=print-info` includes known paths and types. `--missing-only`
requires a reporting mode and rejects counts and disk usage.
Bitmap listings can filter by object type, blob size or tree depth zero.
Deeper tree filters use the path-aware object walk. Explicit roots survive
filters unless `--filter-provided-objects` is set.

For `merge-base`, branch reachability filters, ahead/behind counts,
`log`, commit `show` and `rev-list`, each valid `info/grafts` record replaces
the listed commit's parents. A lone ID makes a root. Shallow boundaries
take priority even when the parent objects are available locally.
Malformed records fail
before output, whereas C Git can diagnose a bad record and continue.

Full and limited `log` walks bypass stored commit-graph edges and changed-path
Bloom filters when grafts or shallow boundaries apply. `%P`, `%p`,
`log --parents` and merge headers show effective parents. `--first-parent`
limits traversal and graph lanes while preserving the other parent IDs in
the header. Path simplification with `--graph` or `--parents` can rewrite
the displayed edges. `--pretty=raw` retains the stored parent headers.

`rev-list --parents` displays effective edges. `--objects --no-object-names` emits IDs
alone. `--pretty` and `--format` use the log formatter with rev-list headers,
including `--oneline` and headerless templates via `--no-commit-header`.

`rev-parse` and `rev-list` accept checkout and tracking selectors, numbered
reflogs, absolute ISO dates and message searches rooted at one commit or all
refs. For `@{push}`, rgit checks configured push refspecs in order and maps
the first matching destination through the selected remote's fetch mapping.
Message expressions use the bounded extended grep engine. Relative
natural-language dates are outside this slice. `rev-parse --disambiguate`
lists matching local objects. A colliding abbreviation can use an object
kind from `core.disambiguate` or the peel operator. `--prefix` applies to
paths after `--`. `--resolve-git-dir` accepts a directory or a gitfile.
`--parseopt` reads option descriptions from stdin without opening a repository
and supports short and long names, required and optional values,
`--keep-dashdash`, `--stop-at-non-option` and `--stuck-long`. Help layout
and abbreviated long option names are outside this slice.

Tag choice uses reachable commit distance and date-ordered discovery
within ten candidates.
Automatic history abbreviation estimates the length from the number of
packed objects, with a minimum of seven digits. A configured numeric
abbreviation is extended when required for uniqueness.

Point reads of large physical indexes search the fanout and OID tables
through anchored file handles. If all packs in a large standalone MIDX
have physical indexes, these reads can use the latter directly. They
check the selected pack trailer, record CRC and reconstructed object ID.
Whole-index checksum, ordering, and reverse-map validation remain part of
inventory and verification. Long blame walks can retain up to 128 MiB
of hot positional index tables per catalog after repeated page misses.
Ref listings that request only names and direct IDs do not load objects.
Type-only formatting can follow packed delta headers without reading
the payload. Large header batches can use up to six readers.

Ignore and attribute diagnostics use repository-local sources. Global config,
custom metadata paths, pathspec magic and embedded repository traversal are
outside their scope. Submodule inspection reads `.gitmodules` as configuration
data and admits local paths, SSH shorthand, and HTTP, HTTPS and SSH URLs.
Helper syntax, other URL schemes, unsafe path components and gitdir redirects
outside the held roots fail closed. Inspection never contacts a submodule URL.

Activity follows `submodule.<name>.active`, then the include and exclude
pathspecs in `submodule.active`, then the presence of a local URL.
An absent worktree `.gitmodules` falls back to its stage-zero blob for
inspection, init and update. Configuration edits require the worktree file.
With `extensions.submodulePathConfig`, registration records the conventional
`.git/modules/<name>` path. Custom gitdir locations are refused at discovery.
Absorption refuses linked worktrees, nested module stores, alternates, an
existing `core.worktree` setting and occupied destinations. It operates on
the selected level only.

Submodule writes accept literal paths and use the in-process transport policy
for native local paths, local `file://`, Smart HTTP/HTTPS, and SSH. A
transport that a submodule operation starts follows Git's protocol allow
policy for a request not made by the user: `GIT_ALLOW_PROTOCOL` is an exact
list; otherwise the last `protocol.<scheme>.allow`, then `protocol.allow`,
decides, and `user` denies. Unset, `file` (native paths and `file://`) is
denied and the network schemes are allowed. Allow rules count only from
system, global and command configuration (including `GIT_CONFIG_COUNT`
and `-c`). Repository-local `protocol.*` settings apply only to transports
the user starts directly. For example, `-c protocol.file.allow=always`
permits a local clone unless a protocol list excludes it. Submodule add
checks the resolved transport before creating module directories (PWR-1038).
Module names and worktree paths are confined to anchored roots. URL resolution
uses the superproject remote for dot-relative module URLs, including
scp-like `[user@]host:path` remotes and URLs without a path. A relative URL
that climbs above the remote's root is refused, where C Git would produce a
URL such as `ssh://sub`. Checking out modules (`add`, `update`) from a
linked worktree is refused before any write: rgit keeps no per-worktree
module repositories under `worktrees/<id>/modules`. New modules use
the superproject's object and ref formats. Checkout uses the indexed Gitlink
even when the remote's default branch has advanced. Submodule-specific
writes refuse worktree-specific configuration. Updating an existing
checkout requires an absorbed module. See [the write lifecycle](decisions/0003-local-write-lifecycle.md#submodule-writes).

For a fresh module, `--reference` uses an existing repository as an object
alternate. With `--dissociate`, rgit validates the reference and transfers
the required history directly so the checkout remains independent.
`update --no-fetch` uses local objects in existing modules. With `--remote`
it selects the cached remote-tracking branch or `origin/HEAD`. A missing
checkout can still require an initial clone.

`.gitmodules` is read from the worktree, falling back to the index. The
library can also read it from a revision. A symlinked or special
`.gitmodules` entry is refused. Module names and paths must be valid
repository paths with no `.`, `..` or `.git` aliases, no separator other than
`/`, no control bytes and no component starting with `-`. A path cannot start
with `.gitmodules`. Checkout, merge, submodule writes and transport
retain strict URL validation. They reject a leading `-`, control bytes,
helper syntax and SSH hosts spelled as options. Duplicate paths, unknown `update` or
`ignore` values and `update=!<command>` are refused, including in repository
configuration, where C Git would run the command. `--depth` is also honored
for native local paths, where C Git ignores it with a warning. A shallow
module clone follows only the selected branch. Merge and rebase strategies
use the caller's identity and a `Merge commit '<id>'` message; C Git also
prints its merge summary. `init` reports registrations on stderr and `update`
reports `Submodule path '<path>': checked out|merged in|rebased into '<id>'`.
`sync` and `deinit` print nothing.

`foreach` runs a single argument with `/bin/sh -c` (`sh.exe` from `PATH` on
Windows) and several arguments as a literal argument vector, in the module
worktree. It exports `name`, `sm_path`, `displaypath`, `sha1` and `toplevel`,
sets `GIT_DIR=.git`, removes the superproject's repository-location variables
and prints `Entering '<displaypath>'` unless `--quiet` is given. A failing
command stops the walk with exit status 128, as in C Git. rgit never selects
C Git for the command, but an operator command may run any program.

### Submodule status and diff

Read-only gitlink inspection in `status` and `diff` discards historical
`.gitmodules` URL values (PWR-1105). It retains the file-kind and size
checks, path and name validation, and option checks. These records cannot
supply a transport URL.

Status and worktree diffs open each populated gitlink through the held roots
and compare its HEAD with the recorded commit. Under the default ignore mode,
tracked changes and untracked files inside the module are reported,
including changes in nested modules. Short status shows ` M` for a moved
commit, ` m` for modified content and ` ?` for untracked content only.
Porcelain v1 shows ` M` and porcelain v2 reports `S<c><m><u>`. An
unpopulated or uninitialized gitlink is unchanged, and a missing checkout
directory is a deletion. `--ignore-submodules[=none|untracked|dirty|all]`
overrides `submodule.<name>.ignore` from repository configuration, then
`.gitmodules`, then `diff.ignoreSubmodules`. In `status`, configured
`ignore=all` hides worktree dirt. Only explicit `--ignore-submodules=all`
also hides staged gitlink changes. As in C Git, diff ignores untracked
module content unless `none` is selected, `status -uno` hides untracked
content inside modules, and each nested module keeps the `ignore` setting
from its own superproject. The outer mode only limits how deeply a module
is scanned.

Patches show `Subproject commit <id>` lines, with `-dirty` for a modified
checkout and no index line when the commit is unchanged. Statistics count
only a commit change. Raw rows keep the recorded ID for a dirty checkout at
the same commit. `--submodule=log` and `diff.submodule=log` print the module
header, the `(new submodule)`, `(submodule deleted)`, `(rewind)` or
`(commits not present)` markers, and first-parent subjects marked `<` and
`>`. `--submodule=diff` prints the module's own patch with prefixed paths,
including for added, removed and nested modules. A missing checkout uses the
absorbed module under `modules/<name>`. Gitlinks never take part in rename
detection.

### Superproject commands with gitlinks (PWR-666)

A gitlink records a commit in another repository. Branch checkout, linked
worktree creation, `read-tree -u` and clean history replay retain that ID
in the index without reading a blob from the superproject. A new linked
worktree starts with empty module directories. An ordinary pin change
leaves the populated checkout alone. File-to-gitlink type changes and
recursive removal of populated modules are outside this slice.

- `add` stages the checked-out commit of a populated gitlink or newly
  embedded repository without importing its objects. An explicitly named
  tracked pin remains stageable when its checkout matches an ignore rule.
  New repositories
  trigger a warning unless `--no-warn-embedded-repo` is given. A pathspec
  inside a gitlink is refused. Intent-to-add for a new gitlink is unsupported.
- `bisect` moves the parent index between pins without requiring a matching
  child HEAD at every step. Three-way merge accepts a descendant pin when
  both sides advance from the recorded base and the child history proves
  the ordering. Divergent pins stay unmerged. Replacing a gitlink with a
  regular file requires an empty directory or a clean absorbed checkout
  at the recorded commit. Local changes block replacement even where
  C Git would discard them.
- `grep --recurse-submodules` and `submodule.recurse`
  search active populated checkouts using superproject-relative pathspecs.
  `--cached` reads child indexes. Revision searches use recorded commits.
  `--no-recurse-submodules` overrides configuration. Recursive search
  with `--untracked` is refused. External text conversion is unsupported.
- `ls-files --recurse-submodules` expands active populated indexes for
  cached and staged output. Pathspecs see the prefixed paths.
- `checkout --recurse-submodules` and `read-tree -u --recurse-submodules`
  project active populated modules at the target pins. Recursion requires
  a main worktree. A non-forced checkout conservatively refuses local
  edits in modules that must move. Individual path checkout is excluded.
- `branch --recurse-submodules` requires `submodule.propagateBranches=true`
  in the repository. It creates child branches at the pins in the start
  tree. It does not change the checked-out branches.
- `rev-list --objects <tip> -- <module>` traverses the selected parent
  trees without listing unrelated sibling blobs or following child commits.
- `apply --index` and `am` accept gitlink updates expressed as
  `Subproject commit` lines. They verify the old pin against the index
  and leave child files and HEAD unchanged.
- `fetch --recurse-submodules` fetches the default remotes of active
  populated modules. `pull --recurse-submodules` also checks out the
  recorded pins after successful integration. These explicit flags do
  not implement Git's automatic on-demand fetch scheduling.
- For branch pushes, `--recurse-submodules=check` checks pins in the
  outgoing history against locally known remote-tracking tips of populated
  children. `on-demand` can publish the current child branch to its
  matching named remote when it contains the required pins. Detached
  child publication,
  custom child refspecs and recursive tag pushes are outside this slice.
- `clone --recurse-submodules --shallow-submodules` requests depth one
  for each child, independently of the parent depth. The normal submodule
  protocol policy applies.

Sparse checkout enables `extensions.worktreeConfig` and writes its options
to `config.worktree`. Migration refuses common `core.worktree` or
`core.bare=true`. Dirty content and obstructions in a path being pruned
or materialized are detected in preflight. Gitlinks and intent-to-add
entries stay in place. Unmerged and split indexes, in-progress history
operations and checkout conversions remain outside projection changes.

Branch and path checkout, switch, add, reset, merge and rebase use the same
rules and preserve paths outside the worktree projection. Merge and rebase
can materialize conflicted paths outside the rules so they can be resolved.
A normal worktree writer can publish an expanded index while leaving `index.sparse`
enabled. `sparse-checkout reapply` collapses eligible directories again.
A regular file recreated at a skipped path keeps its bytes on reapply or
disable. After the index is refreshed, reapply can prune a clean file.
Stash records complete trees while leaving absent skipped paths outside the
worktree. Cleanup preserves the sparse-directory index. Applying a stash may
materialize changed paths outside the current cone, expanding the affected
sparse-directory entries.

Sparse checkout records the intended projection in `.git/rgit-sparse-checkout`
before changing the worktree. It then publishes patterns, configuration and
the index under their respective locks. Each file is published whole, with
no claim of atomicity across them. Once a stopped writer is confirmed gone,
remove only that writer’s stale locks and run `rgit sparse-checkout reapply`.
Recovery preserves untracked data and rechecks actual content before pruning.
Large local projections verify blobs in pack order. Projection updates
collapse duplicate sparse settings in the worktree config so Git can still
disable sparse checkout after a recovery or a later init.
The journal is removed after the projection is published. Named interruption
boundaries are `sparse-checkout.prepared`, `sparse-checkout.journaled`,
`checkout.after-leaf`, `sparse-checkout.worktree`,
`sparse-checkout.patterns`, `sparse-checkout.config` and
`sparse-checkout.index`.

## Text plumbing and resolve-undo (PWR-460)

| Invocation | Contract |
| --- | --- |
| `merge-file [--object-id] [-p] [-q] [-L <label>...] [--diff3\|--zdiff3] [--ours\|--theirs\|--union] [--marker-size=<n>] <current> <base> <other>` | Three-way merge of three files, inside or outside a repository. With `--object-id` the inputs name blobs. Print the result with `-p`, otherwise store it and print its ID. Inside a repository the default style is `merge.conflictStyle`; an invalid value exits 128. Without `-p`, replace `<current>` through `<current>.lock` and an atomic rename that keeps its permissions and refuses if the file changed after it was read. Exit with the conflict count, at most 127. A missing or binary input exits 255 and more than three labels exit 129. |
| `stripspace [-s\|--strip-comments] [-c\|--comment-lines]` | Clean up stdin as Git's message cleanup does, or comment every line. The comment string comes from `core.commentChar` (or `core.commentString`), with `#` for `auto` or outside a repository. |
| `update-index --unresolve <path>...` | Restore the conflict stages recorded for each resolved path and drop its record. Paths without a record are left unchanged. |
| `checkout -m\|--merge -- <path>...` | Re-create conflicted merges from the index stages. A resolved path with a resolve-undo record is first unmerged. Conflict text uses `ours`, `base` and `theirs` labels and `merge.conflictStyle`. Other paths are checked out from the index. |

Index readers parse the `REUC` extension and validate its paths, modes and
object IDs for SHA-1 and SHA-256. Writers that edit the index in place keep
the records and record each conflict stage that leaves the index: `add`
during a stopped rgit merge or mailbox replay, `rm`, `mv`, `restore`,
`checkout [<tree-ish>] -- <path>`, `commit`, and every `update-index` mode.
Like Git, `read-tree`, `reset --hard`, branch checkout and merges that
rebuild the index from trees discard the records; a mixed `reset` keeps them
and records the conflict stages it drops. Records are sorted by path, with an
absent stage written as mode `0`. Version 4 indexes include the extension
header in the end-of-index-entry hash. `rm` resolves a conflicted path
without a content check and removes its worktree file unless `--cached`.
`add` still resolves conflicts only while an rgit merge, replay or mailbox
replay is stopped.

`merge-file` follows Git's default zealous conflict refinement: changes
that touch or overlap conflict, shared lines leave the markers, and
conflicts separated by at most three lines or by lines without letters or
digits are joined. `--diff3` shows the base without refinement, and
`--zdiff3` also moves shared leading and trailing lines outside. Markers
use CRLF when the first line of the current (or other) file ends in CRLF.
Line alignment can still differ from C Git on ambiguous repeated lines.
`checkout -m` stores the re-created conflict text as a loose blob before
the worktree update, so the blob may later be reported as dangling.

Interrupting `update-index --unresolve`, `checkout -m` or `rm` before
publication leaves the old index. `merge-file` publishes only after its
lock is synced, so `<current>` is wholly old or new. Named interruption
boundaries are `update-index.before-publish`,
`checkout.paths-before-worktree`, `rm.before-worktree` and
`merge-file.before-publish`. See
[decision 0003](decisions/0003-local-write-lifecycle.md).

## Listings, merge replays, merge bases and graph filters (PWR-503)

| Invocation | Contract |
| --- | --- |
| `ls-files [--deduplicate] [--error-unmatch] [--with-tree=<tree-ish>] [--exclude-per-directory=<name>]` | Collapse repeated plain names, report unmatched includes after printing matches, add historical names without replacing current rows, or read a per-directory exclusion file. Tree overlays cannot be combined with stage, unmerged or recursive submodule output. |
| `ls-files [--format=<format>] [--debug] [--resolve-undo]` | Format object mode, name, type, size (including padded size), stage, path, EOL data and attributes. Debug adds stat fields. Resolve-undo lists saved conflict stages separately and cannot be combined with format. |
| `ls-files [-c] [-o] [-i] [-m] [-d] [-u] [-k] [-s] [-t\|-v] [--exclude-standard] [-x <pattern>]... [-X <file>]... [--directory [--no-empty-directory]] [--full-name] [--abbrev[=<n>]] [-z] [--eol] [<pathspec>...]` | Others, then killed paths, then index rows (cached, deleted, modified). `-t` tags rows `?`, `K`, `H`, `M` (unmerged), `S` (skip-worktree), `R` (deleted) and `C` (modified); `-v` lowercases tags of assume-unchanged entries. Paths display relative to the `-C` directory unless `--full-name`. `-i` needs `-o` or `-c` and an exclude source, with C Git's diagnostics. |
| `cherry-pick\|revert [-n\|--no-commit] [-m\|--mainline <n>] <commit>...` | A merge needs `-m`; `-m <n>` diffs against parent `n`. A non-merge or root commit accepts only `-m 1`. A missing `-m` or parent reports C Git's `error:`/`fatal: <command> failed` lines and exits 128. `revert -m` of a merge adds C Git's "reversing changes made to <parent>" text. By default a pick whose result equals `HEAD` stops and exits 1. `cherry-pick --empty=drop\|keep\|stop` matches C Git (see [empty replays](#empty-replays-pwr-599)); an unknown value exits 129, and `revert` has no `--empty`. |
| `merge-base [-a] <commit> <commit>...` | Best common ancestors of the first commit and a hypothetical merge of the others. |
| `merge-base [-a] --octopus <commit>...`, `--independent <commit>...` | Folded n-way bases; the given commits not reachable from another, in first-seen order. |
| `merge-base --fork-point <ref> [<commit>]` | Uses the reference's current value and its reflog values on files and reftable backends. Prints a best common ancestor only when it is one of those values, otherwise exits 1. A missing reference prints `No such ref: '<ref>'` and exits 128. |
| `log`/`rev-list` `--min-parents=<n>`, `--max-parents=<n>`, `--no-min-parents`, `--no-max-parents` | Parent-count bounds; `--merges` and `--no-merges` are the 2-minimum and 1-maximum forms, and the last of each family wins. |
| `log`/`rev-list` `--ancestry-path[=<commit>]...`, `--left-only`, `--right-only`, `--cherry`, `--cherry-pick`, `--cherry-mark`, `--boundary` | Ancestry paths keep commits that are, descend from, or are ancestors of a named commit (default: the range bottoms). `--boundary` lists every unshown parent of a shown commit: in reverse discovery order with children before parents. `log` marks oneline and medium headers with `-`, `<`, `>`, `+` or `=`; templates show no mark. |

Exclusion precedence follows gitignore(5): `--exclude` patterns, then
per-directory `.gitignore` files, then `--exclude-from` files and
`info/exclude`. A per-directory `.gitignore` or `.gitattributes` behind a
missing parent, or a parent replaced by a file, holds no rules; a linked
parent is still refused. `--eol`
classifies index blobs and worktree files as `lf`, `crlf`, `mixed`, `none`
or `-text` and reports the `text` and `eol` attributes.

With `cherry-pick --ff`, each pick whose selected parent is the current
tip reuses the original commit. Other picks replay normally. The option
is incompatible with `-x`, `-s` and `-n`.

The sequencer journal records the mainline, no-commit mode and the tree
staged by completed `-n` steps. A single conflicted `cherry-pick -n` leaves
ordinary conflict stages without a sequencer or `CHERRY_PICK_HEAD`. For a
multi-commit pick, `--continue` refuses to overwrite a staged resolution,
and `--skip` restores the index and worktree to `HEAD`. Interrupting a
resolution at `integration.no-commit-before-advance` leaves its locks.
See [decision 0003](decisions/0003-local-write-lifecycle.md).

A clean final `revert -n` leaves `REVERT_HEAD` and the proposed message for
an explicit commit or `revert --continue` and retires the private journal.
Further edits can be staged. Unmerged index entries or a conflict list
in the message prevent adoption of an external Git revert. Abort and
skip require a live journal.
On reftable the loose recovery copy may be absent, but any copy must
match the stored target before publication and removal.
After Git resets or aborts a stopped replay, rgit checks the published
markers before retiring stale state. An interrupted publication or a
mismatched reftable recovery copy still blocks a new operation.
Conflict labels for cherry-pick, revert and rebase use unique object prefixes
with the repository's configured or automatic abbreviation.
A manual commit can also finish a single
conflicted cherry-pick. An empty revert exits 1 without writing a commit or
`REVERT_HEAD`. In a sequence, `--continue` proceeds to the next item.

Differences include requiring the index to match `HEAD` at the start of
`-n` and omitting `MERGE_MSG` after a successful `cherry-pick -n`. Every commit of a sequence
is checked against `-m` before the first write, where C Git may apply
earlier commits first. `--fork-point` reads the values a reflog moved the
reference to, not the values it moved from. `log --graph --boundary` is
refused, and `log` boundary entries carry no diff. The set of boundary
commits matches C Git, but C Git's order among several of them follows
its object table rather than the graph, so rgit's order (excluded parents
newest first, then unshown reachable parents) can differ. `ls-files -i -o
--directory` does not repeat the files of an ignored directory after the
directory row. Invalid `-m` values are argument errors (exit 2).

## Fast stream interchange (PWR-451)

`fast-import` handles blobs, commits, annotated tags, resets, file
modification, deletion, copy, rename, tree clearing, byte-count and heredoc
data, marks, checkpoints and `done` across both object formats and ref
backends. Paths and payloads retain native bytes, including C-style quoted
paths. A prepared pack becomes addressable before refs are published under
their compare-and-swap locks. Before the first checkpoint an invalid stream
leaves refs and the visible object store unchanged. Marks paths are supplied
by the invoking process. Stream features that choose a filesystem path or
enable forced ref updates without `--force` are refused.

`fast-export` supports `--all`, `--branches`, `--tags`, `--remotes`,
named revisions, two-dot ranges and caret exclusions. Both directions accept
`--signed-tags` with `abort`, `verbatim`, `warn-verbatim`, `strip` and
`warn-strip`. Import preserves signatures by default and export aborts by
default. These modes operate on signature text without verifying it. `--reencode=no` keeps
commit encoding headers. `--reencode=yes` recognizes UTF-8 and Latin-1.
`--no-data` expects blobs to exist at the destination. Full rev-list
option coverage, commit signature interchange, shallow histories, nested
empty trees on export, and alternate ref names for an annotated tag are
outside this surface.

The exporter visits changed directories and skips identical subtrees already
validated through an emitted parent. Changed paths share a bounded work budget.
Blob marks follow byte order. For modifications, a path precedes its exact
prefix. Deletions still come before modifications to preserve file-to-directory
changes on import, so mixed command streams can differ in order from Git.

Fast import stages payloads in a private directory feeding the native
pack writer. Command lines have a 64 KiB ceiling, individual payloads a
64 MiB ceiling, and marks, refs, staged bytes, ancestry and tree expansion
have independent limits. File-ref batches validate all destination refs
before publishing the pack. An interruption during the final files-ref
renames can leave a subset of refs advanced, each connected to durable
objects. Reftable publishes the ref batch in one manifest replacement.

## Rebase options and history edits (PWR-659)

By default, rebase flattens a fork and join in parent-first order.
`-r` or `--rebase-merges` reconstructs two-parent merges with labels, resets
and merge instructions. `--no-rebase-merges` disables the Boolean
`rebase.rebaseMerges` setting. Octopus merges in a preserved graph, parents
outside the selected range other than the common base, and combining merge
reconstruction with autosquash or ref updates are refused. The merge
backend accepts `-m` and `--merge`. The apply backend remains unsupported.
`--whitespace=fix` and `strip` repair added lines using the existing patch
whitespace rules during linear replay. This uses the merge backend and
does not implement apply-backend patch context or recovery.

`--onto A...B` requires a unique merge base. An omitted endpoint means
the current HEAD. Explicit `--fork-point` uses the upstream reflog to
exclude abandoned upstream commits. `--no-fork-point` uses graph ancestry.
`-x` and `--exec` insert literal commands after picks and completed
autosquash groups. These follow the interactive runner's trust and
argument restrictions. Shell syntax is unsupported.

For imports into a known directory, `-Xsubtree=<prefix>` prefixes the old
base and incoming tree of each pick. Automatic prefix detection and removal
are unsupported.

Ordinary picks can reuse the original commit when its parent is unchanged.
`-f`, `--force-rebase` and `--no-ff` recreate picks. `--ff` cancels that
choice. `--signoff` and repeatable `--trailer` force replay and add trailers
to the messages of picks, including picks resumed after conflict. Rebase
uses the existing commit signing policy for `-S`, `--gpg-sign` and
`--no-gpg-sign`. For an explicitly signed rebase, repeat the signing option
to resume if signing is disabled by default.

`--autostash` or `rebase.autoStash=true` saves tracked edits before checkout.
`--no-autostash` overrides the setting. The saved entry is visible on the
stash stack during replay. Completion or abort reapplies it without restoring
staging. If the stash tip changed or the edits cannot be applied, the command
reports an error and leaves the stash for manual recovery. `--quit` forgets
the stopped sequence, keeping the detached checkout, conflict stages, current
patch markers and any saved stash. A damaged original head marker must be
repaired before abort.

Experimental `history reword <commit>`, `history drop <commit>`,
`history fixup <commit>` and `history split <commit> -- <path>` rewrite
a linear suffix on the current branch or detached HEAD. Split selects
one whole repository-relative path for the first commit. Fixup incorporates
the staged delta. Drop and fixup refuse overlaps with later changes to
the same paths. Only the current tip is updated. `--dry-run` prints the
proposed update and may leave unreachable objects. Multi-branch updates,
hunk-level split and `history squash` are unsupported. Interactive rebase
offers a squash instruction.

## Interactive rebase and patch selection (PWR-447)

`rebase -i [<upstream>]` opens a todo for the selected linear commits.
An omitted upstream uses the current branch's tracking configuration.
Commands are `pick`, `reword`, `edit`, `squash`, `fixup` (including `-c`
and `-C`), `drop`, `break`, `exec`, `label`, `reset`, `merge`, and `update-ref`, with
their Git single-letter aliases. `merge` accepts one earlier label and
optional `-c` or `-C` to take the source commit's message and author. `-c`
opens the message for editing. `--edit-todo` edits remaining
steps. At an `edit` stop, stage the desired changes and use `commit --amend`
before `--continue`. The private journal records step progress, labels,
and rewrites. `--abort` restores the original checkout, and `--skip` skips
stopped conflict steps. The command-line `rebase --exec` accepts direct
commands. Shell syntax such as output redirection is refused before replay
starts. A failed or interrupted `exec` can be continued or skipped. See [ADR-0007](decisions/0007-hardened-external-execution.md).
An `update-ref` todo line naming a branch that does not exist yet is
refused with exit 128 before any ref or rebase state changes; C Git creates
the branch. A todo with an unknown command is likewise refused with exit 128
before any write; C Git stops with exit 1 so `--edit-todo` can repair it.

Interactive mode accepts explicit commit IDs in the todo. A root rebase
without `--onto` must start with the original root commit. A split made
at an `edit` stop can continue when the detached
replacement chain leads back to the edited commit's original parent.
Shell grammar in `exec` is outside this slice.

`add -i` offers status, update, revert, add untracked, patch and diff.
The line-oriented add and clean menus support numbers, ranges, `*` and
negative selections. Their layout, hints and status columns differ from
Git's. Paths selected by number retain their literal native bytes.
`add -p` can stage a pending intent-to-add entry without clearing other
pending entries. An empty interactive diff succeeds without publication.

`add -p`, `reset -p`, `checkout -p`, and `restore -p` select text hunks
from regular tracked files with `y`, `n`, `q`, `a`, `d`, `s`, `j`,
`k`, and `?`. Navigation with `j` and `k` visits undecided hunks. The `a`
and `d` commands apply to the current and later undecided hunks in the
file. Selections verify the captured destination bytes before
publication. Recovery uses the existing apply journal and its prepared
images. A two-destination patch requires corresponding index and
worktree preimages to agree. Interactive selection skips binary paths.
Combined and type-changing patches are refused. Entering end-of-file keeps
previously accepted selections. Text hunks operate on canonical content and
write back through the regular attribute conversion pipeline.

The pre-command `-p`/`--paginate` and `-P`/`--no-pager` flags control
terminal paging. `log`, `show`, `diff`, and branch listings page by default.
`GIT_PAGER`, `pager.<command>`, `core.pager`, and `PAGER` can select
a literal command. Color accepts `--color[=auto|always|never]`,
`--no-color`, `color.ui`, and the `color.diff`, `color.status`, and
`color.branch` settings. Branch names and verbose upstream names use the
`current`, `local`, `remote`, `worktree` and `upstream` slots under `color.branch`.
Status porcelain and NUL-delimited output stay
plain. `commit` and `tag -a` use the configured editor when a message is
needed. Tag message cleanup defaults to `strip`, which removes comment
lines and normalizes whitespace. `--cleanup=whitespace` keeps comments.
`--cleanup=verbatim` preserves the message bytes, including a missing
final newline on an unsigned annotation. A stopped merge retains its
prepared message.

## Object signatures and linked worktree lifecycle (PWR-375, PWR-447, PWR-655)

`commit -S[<key>]` and `--gpg-sign[=<key>]` sign the commit or amended
commit when `gpg.format=ssh`. `commit.gpgSign` enables the same behavior
without a flag. `--no-gpg-sign` overrides the setting. Pass `-a` with
the signing flag to stage tracked changes and sign the resulting commit.
`tag -s`, `--sign` and `-u <keyid>` sign an annotation. `tag.gpgSign` and
`tag.forceSignAnnotated` apply to configured tag creation. `--no-sign`
disables signing.

With `gpg.format=ssh`, set `user.signingKey` or pass an explicit key.
An unencrypted OpenSSH private key signs locally on all platforms.
Relative key and trust-file paths start at the worktree root or the bare
Git directory. On Unix, rgit can also select an identity from the
agent at `SSH_AUTH_SOCK` using any of these key forms.

- An OpenSSH public key file such as `~/.ssh/id_ed25519.pub`.
- A literal public key such as `key::ssh-ed25519 <base64>`.
- An encrypted OpenSSH private key file such as `~/.ssh/id_ed25519`.
  rgit reads the public key from the `openssh-key-v1` header without
  decrypting the file or looking for a sibling `.pub` file.

The agent must already list the exact key. If necessary, check
`SSH_AUTH_SOCK` and run `ssh-add ~/.ssh/id_ed25519` with your private key.
rgit does not prompt for a passphrase, load keys from Keychain, or run
external SSH programs for signing. It requests RSA-SHA2-512 for RSA keys,
accepts RSA-SHA2-512 and RSA-SHA2-256 signatures, and verifies each
agent response before using it. Agent signing is
unsupported on non-Unix platforms. SSH verification is independent of the
agent and refuses certificate authorities and a configured revocation file.

`gpg.format=openpgp` uses `gpg` by default, with `gpg.program` and
`gpg.openpgp.program` as aliases. `gpg.format=x509` uses `gpgsm` or
`gpg.x509.program`. `user.signingKey` or a flag can select the external
key, otherwise GnuPG selects its default. Verification dispatches by the
signature armor and requires a successful process and matching signature
and key records. `verify-commit --raw` and `verify-tag --raw` print status
records. `merge --verify-signatures` verifies each non-redundant incoming
commit before writing, and uses marginal trust by default. `gpg.minTrustLevel`
overrides the configured threshold.

Commit signatures use the native hash's `gpgsig` or `gpgsig-sha256`
header. Annotated tag signatures follow the tag message. SSH signatures use
the Git namespace and support Ed25519, ECDSA P-256 and RSA-SHA2.
`verify-commit`, `verify-tag`, `log --show-signature` and
`show --show-signature` use the repository's `gpg.ssh.allowedSignersFile`.
Verification requires both a valid signature and a matching allowed key.
Namespace patterns and signer validity windows are evaluated against the
object's committer or tagger timestamp. For timestamps in allowed signers
files, use UTC with the `Z` suffix or run with an explicit UTC `TZ`.
Display reports verification results without changing the command's exit
status. Explicit verification reports a nonzero status for any failed object.
SSH diagnostics are the same in raw mode. Unsigned tags report a missing
signature. Unsigned commits omit the extra message in raw mode.

Worktree lock and unlock use an administrative marker. A locked worktree
is protected from pruning and requires two `--force` flags to move or remove.
Prune keeps existing worktrees and stale registrations with indexes newer
than `--expire`. It accepts `now`, `never`, Unix seconds, ISO dates,
and relative seconds through weeks. Dry runs leave bytes unchanged. A move
uses an anchored, same-filesystem directory rename with no replacement.
Submodules, the main worktree, and the relative-worktree repository extension
are refused for moves. Repair accepts moved paths, or repairs known links
from the main checkout with no arguments.

| Failpoint | Observable state |
| --- | --- |
| `worktree.before-lock`, `worktree.before-unlock` | The marker retains its prior state. |
| `worktree.after-unlock` | The marker is absent. |
| `worktree.before-move` | The source checkout and registration remain in place. |
| `worktree.after-move` | The checkout is at its new path and its forward Git pointer works. Repair that path to update the administrative pointer. |
| `worktree.before-repair`, `worktree.after-repair-gitfile` | Links are individually complete. Repair can be retried after an interrupted publication. |
| `worktree.before-prune`, `worktree.after-prune` | The prior registration is intact or its directory has moved to a private name outside the registry. |

After a process abort, confirm all writers have stopped before cleaning any
stale lock or private prune directory. Signed object publication uses the
existing commit and tag locks and failpoints. An interrupted write may leave
an unreachable signed object.

## Config queries, branch copies, worktree extensions and diff checks (PWR-508)

`config` reads support `--get`, `--get-all`, `--get-regexp <key-regex>
[<value-regex>]`, `--get-urlmatch <section>[.<key>] <url>` and `--list`.
The `config <key>` form without a value reads the key. `--unset` and
`--unset-all` accept an optional value pattern and exit 5 if nothing
matches. Patterns match the complete value, including embedded newlines.
A leading `!` selects non-matching values. Key patterns are POSIX
extended expressions. The section and name parts of a key pattern are
case-folded. Subsections stay case-sensitive. An invalid pattern exits with
status 6. `--name-only`, `-z`/`--null`, `--show-origin` and `--show-scope`
format reads. `--default <value>` applies only to `--get`.

`--type=bool|int|bool-or-int|path|expiry-date|color` (and `--bool`, `--int`,
`--bool-or-int`, `--path`, `--expiry-date`) canonicalize read values. Integers
accept C-style radix prefixes and `k`, `m` and `g` units. Expiry dates accept
`never`, `now`, `all`, Unix seconds, `<n>.<unit>.ago` and ISO dates. Colors
render ANSI SGR sequences, including 256-color and `#rrggbb` values. Typed
writes store canonical booleans and integers, and store other types as given
after validation. `--file <path>` and `--blob <revision:path>` read one source
in the command scope. Origins are reported as `file:<path>` and
`blob:<revision:path>`. `--file` edits use the same lock and compare-and-swap
protocol as repository config. Blob writes are refused.

`--get-urlmatch` follows the git-config URL rules. Scheme, host and
port must match, with default ports normalized. A `*` host label matches one
label. A path matches at a slash boundary. A longer matching path wins, then
a configured user name. A tie goes to the later entry, and the plain
`<section>.<key>` has the lowest precedence. Percent-encoded unreserved bytes
and dot segments are normalized before matching.

Diagnostic wording for typed values can differ from C Git. Exit statuses
match.

`branch -c`, `--copy` and `-C` copy a branch. The new branch gets the source
reflog, then one `Branch: copied <old> to <new>` entry. Copied
`branch.<old>.*` settings are written in a new section after the source's
last setting. `branch -m` and `-M` move the reflog and rename the
`branch.<old>` section headers. Their reflog entry is `Branch: renamed <old>
to <new>`, also written to `HEAD` for the current branch. A new name that
nests with an existing branch is refused, as in C Git. The source itself may be a parent or child of the destination.
Files refs move through a packed snapshot. The name change publishes in one
packed-refs replacement. The reflog, HEAD and config use separate lockfiles
and can be interrupted between publications. Reftable moves both names and
the log in one stack transaction. `-C` and `-M`
replace an existing branch only if no worktree has it checked out. With the
files backend, the replaced reflog is overwritten by the source history. With
reftable, the replaced branch's entries are kept and the source history is
merged by update index. Both behaviors match C Git.

A files copy holds the worktree advisory guard, `HEAD`, the new ref, `packed-refs`,
the source ref and reflog locks. It publishes the new reflog and then the
reference by lock-then-rename. Reftable copies and renames publish the ref,
reflogs and `HEAD` in one replacement per affected stack. Configuration
follows through one `config.lock` publication. An interruption between the two leaves
the complete reference without its settings, which is reported as an
interrupted copy. Copying a branch onto itself is a no-op; C Git
appends a self-copy reflog entry.

| Failpoint | Observable state |
| --- | --- |
| `branch.copy-before-publish` | Files copy: new ref and reflog locks are written but not renamed; refs, reflogs and config are unchanged. |
| `branch.reftable-before-publish` | Reftable copy or rename: the stack is locked; refs and reflogs are unchanged. |
| `config.before-publish` (during a copy or rename) | The new ref and reflog are published; branch settings are not yet copied. |

`branch --edit-description` opens the description with C Git's template in
the editor chosen by the audited launcher (`GIT_EDITOR`, `core.editor`,
`VISUAL`, `EDITOR`). Comment lines and surrounding blank lines are stripped.
An empty result removes the description.

`worktree add --orphan [-b <branch>] <path>` registers a worktree on an
unborn branch with an empty index and no reflog. Without `-b`, the path's
final component names the branch. `--orphan` refuses a start commit and an
existing branch. `worktree add --lock [--reason <text>]` writes the `locked`
marker into the private registration before publication. Its default reason
is `added with --lock`. Worktree add stages administrative files under the
common directory, outside `worktrees/`, so an interrupted checkout cannot
expose a partial reftable stack to either implementation's fsck. Publication
uses a no-replace rename into the registry and syncs both directories. `worktree prune [-n] [-v] [--expire <time>]` reports
removals on standard error and never removes a locked or present worktree.
That invariant is proven as REQ-WRITE-375.

`worktree list` keeps the main worktree first and sorts linked entries by
current path after a move. Human output uses dynamic object ID abbreviations
by default. `branch` marks branches checked out elsewhere with `+ ` and
`branch -vv` includes `(<worktree-path>)`. `worktree list --verbose`
expands lock and prune reasons.
`--porcelain -z` preserves raw path and reason bytes. A linked worktree
that detaches HEAD during bisect or rebase still reserves its original
branch against checkout, reset by `checkout -B`, addition and deletion.

`diff --check` applies `core.whitespace` (including `-c` overrides) and the
`whitespace` attribute for each path. Supported classes are `blank-at-eol`,
`space-before-tab`, `indent-with-non-tab`, `tab-in-indent`, `blank-at-eof`,
`trailing-space`, `cr-at-eol` and `tabwidth=<n>`. A width outside 1 to 63 is
ignored. C Git warns about it, and rgit does so for `diff`. A set attribute enables
every class except `tab-in-indent` and `cr-at-eol`. An unset attribute
disables them. A string attribute starts from the defaults. Leftover conflict
markers are always reported. Combining `tab-in-indent` with
`indent-with-non-tab` is refused. Attributes come from the worktree and
index. A bare repository uses `core.whitespace` only.

`diff --color-moved[=no|default|plain|blocks|zebra|dimmed-zebra]` and
`diff.colorMoved` color moved lines when color is active. Moves are detected
across all files in the patch. `plain` colors any line whose exact content is
removed and added elsewhere. The block modes group moved lines greedily and
ignore blocks with fewer than 20 alphanumeric bytes. `zebra` (the default)
alternates the color of adjacent blocks. `dimmed-zebra` dims interior lines.
Git's default moved colors are used unless customized via
`color.diff.{old,new}Moved{,Alternative}{,Dimmed}`. `--color-moved-ws` and
`diff.colorMovedWS` support `no`, `ignore-space-at-eol`,
`ignore-space-change`, `ignore-all-space`, and `allow-indentation-change`
(refusing combinations of `allow-indentation-change` with other whitespace
modes, as C Git does).

## Copy-on-write checkout and worktree reshare (PWR-579)

rgit-only behavior; C Git has no equivalent. See
[decision 0011](decisions/0011-cow-reflink-checkout-reshare.md).

- `checkout`, `switch`, `reset --hard`, `read-tree -u`, `worktree add` and the
  checkout of a local `clone` can turn a regular file into an APFS
  `clonefile` or Linux `FICLONE` clone of the same path. The source is
  another worktree of the repository, or of the local repository named by
  `remote.origin.url`, on the same volume. A clone is used only if the donor
  index records the same blob and mode and the private clone reads back
  as exactly the recipient's output after EOL, `ident`, encoding and smudge
  or LFS conversion. PWR-668 allows differing donor attributes and
  `config.worktree` settings. Recipient filters still run, including delayed
  retrieval, and required failures remain fatal. Both hydrated LFS files
  and `GIT_LFS_SKIP_SMUDGE=1` pointers can share matching bytes. A mismatch
  tries the next eligible donor before falling back to an ordinary write.
- `rgit.cowCheckout`: `auto` (default) or `true`; `always`, which refuses
  before the first write when the destination cannot clone; `never` or
  `false`. Any other value is an error. When unset, `checkout.reflink`
  accepts `true`, `auto` or `false`.
- PWR-667 tries main worktrees first and searches linked worktrees by
  administrative ID on a miss, including failed byte verification. It admits
  up to four same-volume donors in total with 256 MiB for their index views.
  Donors needing split or sparse index expansion are skipped.
- `worktree add --reflink-source=<path-or-id>` pins one donor and records its
  administrative ID for later checkouts. This option overrides
  `checkout.reflinkSource`, which overrides the recipient's `reflink-source`
  marker. Off-volume or unverified pins yield ordinary writes.
- PWR-669 samples up to 50 evenly spaced index entries after successful
  `switch` or branch `checkout` on macOS and Linux. One shared extent or
  fresh shared lineage stops the probe. Five private stat-clean matches
  with same-volume donors and no shared sample trigger verified repair of
  the current checkout, including unsampled files. This heuristic can miss
  private copies. Repair reloads the index under lock and leaves its bytes
  intact. A busy lock or repair failure leaves checkout successful.
  `rgit.cowCheckout=never` or its `checkout.reflink=false` alias disables
  the probe. APFS checkout batches clone mode and timestamps in one call
  and exempts only the exact `com.apple.provenance` xattr from cleanup.
- `rgit worktree reshare [-n|--dry-run] [-v|--verbose]` replaces clean
  tracked files that are byte-identical across worktrees on one volume with
  clones of one canonical copy. Each replacement uses an atomic name exchange
  and is proven byte for byte. The target keeps its permission bits and
  modification time, and its inode changes. Dirty, conflicted, untracked,
  hard-linked, foreign-owned, flagged and extended-attribute files are never
  touched. `--dry-run` prints `would reshare N files, B bytes` and writes
  nothing. Files already shared, as recorded in the non-authoritative
  `rgit-cow-ledger` in the common directory, are not counted again. A live
  run holds the CoW ledger advisory guard. Interrupted runs leave
  `.rgit-reshare-v2-<original inode>-<clone inode>-<digest>` entries.
  Recovery requires an untracked private name and a tracked peer with
  the recorded identities and content. It retains and reports older or
  unproven entries.
  Reshare never launches an external filter. It verifies raw blobs,
  built-in conversions and hydrated `filter=lfs` payloads whose SHA-256
  and length reproduce the indexed canonical v1 pointer. It skips other
  filtered images it cannot verify. Content hashing detects a same-size
  `MAP_SHARED` edit even when `lstat` is unchanged. Native APFS
  live and final-unmap gates cover this.
- Differences and limits: macOS ACLs are inherited from a donor. Windows
  has no reflink path, so `always` and `reshare` are refused there. On macOS
  and Linux, `reshare` can start in a linked reftable checkout.
  `worktree add` projects the target tree's attributes, including built-in
  conversions and permitted smudge filters, before publishing the worktree.
  Checkout with `checkout.workers` and `checkout.thresholdForParallelism`
  configured is tested for equivalent results. The general projection engine
  publishes files serially.

## Command selection and diagnostics (PWR-698)

Leading `-C` options resolve in sequence, ignoring empty arguments.
`--git-dir` and `--work-tree` override `GIT_DIR` and `GIT_WORK_TREE` and
resolve relative to the final directory. An explicit Git directory can
also name a gitfile. Implicit discovery and ownership checks observe
`GIT_CEILING_DIRECTORIES` and stop at filesystem boundaries unless
`GIT_DISCOVERY_ACROSS_FILESYSTEM` enables crossing. `repo info` reports
repository paths and formats, including NUL-delimited output. Layout
queries can resolve a configured `core.worktree` relative to the Git
directory. Writes to a different checkout require an explicit work tree.

`init` accepts branch, object and ref format defaults from configuration
and the corresponding environment overrides. It refuses explicit Git
directory and work tree selectors. `--shared` records the sharing policy
and fast-forward restriction and applies Unix permissions during files
backend initialization. Ordinary `add` respects the policy for the index,
new loose objects and their fan-out directories. Shared reftable init,
pack creation and some later writes lack this permission handling.

Help and completion list native commands and a selection of configuration
keys. There is no manual viewer. `--no-advice` suppresses long status
hints and the empty pathspec advice from `add`. Explicitly enabling
`advice.addEmptyPathspec` omits the extra hint about disabling it.
On Windows, `core.unsetenvvars` lists comma-separated inherited environment
variables to remove for shell aliases, `bisect run` and `rebase --exec`.
The default is `PERL5LIB`. External subcommands inherit these variables
on all platforms, including Windows.
Autocorrection can execute a unique
built-in one edit away. `for-each-repo --config=<key> [--keep-going]`
dispatches non-recursive built-ins in configuration order.

`bugreport` writes a text questionnaire without launching an editor.
`diagnose` and `bugreport --diagnose` create a statistics ZIP. Names use
UTC by default and existing files are never replaced. Explicit
`--diagnose=all` or `--mode=all` also archives private Git metadata
including config, hooks and logs. Check the archive before sharing it.
Links and lock files are excluded.

Trace2 normal, event and performance output covers command start, parent
process names, command name and exit. Linux reads at most 16 ancestors
from procfs. If unavailable, including on macOS and Windows, the ancestry
list is empty. No parent arguments are read. Performance output uses the brief pipe-delimited form and
elapsed time since trace setup. It omits source locations, nested
regions and per-thread timings.
System or global configuration can select stderr, an absolute file or a
directory. `GIT_TRACE2`, `GIT_TRACE2_EVENT` and `GIT_TRACE2_PERF` override
the corresponding targets, including `trace2.perfTarget`.
`GIT_TRACE2_MAX_FILES` limits new files in directory sinks. Trace records
omit user arguments, environment data, config values and performance regions.

### CLI and configuration boundaries (PWR-711)

`column` reads lines from standard input. Use `--mode=row` to fill across,
`--mode=column` to fill down or `--mode=plain` to keep one item per line.
The `dense` modifier uses per-column widths. `column.ui` and
`column.<command>` supply styles for `--command`. Automatic mode leaves
piped output unformatted. Explicit width, indent, padding and line endings
are supported. The default width uses `COLUMNS` or 80, less one column.
Display widths account for basic ANSI colors, common combining marks
and East Asian wide characters. Other grapheme sequences can differ.
The internal numeric `--raw-mode` option is unsupported.

Identity dates accept an optional fraction after ISO seconds and a
space before the time zone. Only whole seconds are stored. Missing values
for leading `-c`, `-C`, `--git-dir`, `--work-tree` and `--config-env` exit 129.
Both `--config-env key=variable` and `--config-env=key=variable` supply
command configuration. URL queries reject missing non-file hosts, ports
outside 1–65535, bad percent escapes and paths above the URL root.

The clean-room matrix exercises C and POSIX locale output, UTF-8 index
paths and Latin-1 log conversion. Translated message catalogs are outside
this coverage. Repository tests cover both object hashes with files and
reftable refs. They compare `repo info` with Git when available and check
the native framing independently on older installations.

## Configuration and client extensions

The CLI checks ownership before reading repository configuration during
implicit discovery. A foreign checkout, Git directory or shared directory
requires a protected `safe.directory` entry from system, global or command
configuration. An absolute path names the checkout root or bare repository.
A dot names the invocation directory. A trailing `/*` permits descendants, `*` permits every repository, and an
empty value clears earlier allowances. The stronger checks for running
external commands from repositories with gitfiles still apply.

`rgit config` supports `get`, `list`, `set` and `unset` with the legacy
selectors, plus `--add` and `set --append` for multiple values. A leading
`--config-env=<key>=<variable>` supplies a command-scope value. `GIT_CONFIG`
selects a file for the config command. Typed path reads skip missing
`:(optional)` paths before choosing the last value. File input accepts a
UTF-8 BOM. Blob input diagnoses it as a bad first line.

`rgit config` accepts `--system`, `--global`, `--local`, and `--worktree`
as file selectors. Reads of the hierarchy expand includes by default.
An explicit file selector defaults to no expansion. `--includes` and
`--no-includes` override that default, and `--show-origin` and
`--show-scope` add provenance to reads. Relative includes start from the
including file and `~/` expands to the operator's home. Supported include
conditions are `gitdir:`, `gitdir/i:`, `onbranch:`, and
`hasconfig:remote.*.url:`.

Config syntax treats only space, tab, carriage return and line feed as
whitespace. Form feed is an ordinary byte, so it is kept in values and makes
a name or header invalid. A comment may follow a value but not a bare key:
`flag #note` and `flag;note` are syntax errors, as in C Git. Section, key and
first-key bytes follow the Anneal-verified `rgit_kernel::config` predicates.

There is no built-in `hook run`, Scalar registration or clone command,
shell completion generator or shell prompt. With no matching alias or
extension, `hook`, `scalar`, `completion` and `prompt` report an unknown
command (exit 128). Reading `hook.*`, `maintenance.repo` or
`completion.commands` via `config` does not run anything. A caller can
query `rev-parse --git-path hooks/<name>` with `core.hooksPath` or
`symbolic-ref --short HEAD` without launching hooks or sourcing shell
scripts. Bash and Zsh scripts are outside this project.

For the PWR-711 hook families, an executable `pre-rebase` stops a new
`rebase` before publication. Explicit `rebase --no-verify` skips this
check. Local push refuses receiver-side `update`, `post-update` and
`post-receive` hooks. The existing command-specific launchers for
`post-checkout`, `pre-push` and `prepare-commit-msg` remain available.
The matrix checks path selection, refusal of direct dispatch and of
missing `core.hooksPath` values. It adds no hook execution support.

For PWR-715, merge refuses an executable `post-merge` before publishing,
including with `--no-verify`. The CLI also refuses `post-index-change`
before add, commit, checkout, switch, reset, read-tree, update-index,
restore, rm, mv, merge, rebase, cherry-pick and revert. These checks use
`core.hooksPath` or the common hooks directory and recognize executable
files on Unix and either extensionless scripts or native `.exe` files on
Windows. Neither hook runs.

Unknown commands can use ordinary and shell aliases, or external
`rgit-*` and `git-*` programs. The CLI supports commit message hooks,
post-commit, pre-push, post-checkout, post-rewrite,
applypatch-msg, and pre-applypatch. Commit, merge, push, and am bypass their
verifiable hooks with `--no-verify`. For push, `-n` selects a dry run. Commit,
merge, and am accept `-n` for `--no-verify`. An automatic merge commit runs pre-merge-commit and the
message hooks against the staged merge. A rejected hook leaves a stopped
merge with the original HEAD. Finishing a stopped merge runs the commit hooks and
post-commit. Rebase sends the old and new commit IDs to post-rewrite
once it has published its branch and cleared the journal. Hooks
that replace the temporary index during `commit -a` are refused.
Windows native programs use executable files with the `.exe` extension.

Smart HTTP/HTTPS can use the username and password returned by Git
credential helpers after an authentication challenge. Helper operations
include get, store, and erase. The hierarchy supports an empty helper
reset, matching credential URLs, and useHttpPath. This transport accepts
Basic helper credentials. Other helper authentication schemes and URL
userinfo are outside the contract. See [ADR-0007](decisions/0007-hardened-external-execution.md)
for the ownership and execution policy.

## Clean and smudge filters

The CLI resolves a named filter from `.gitattributes` and the Git config
hierarchy. `filter.<driver>.process` takes precedence over single-shot
`clean` and `smudge` commands. One process per driver handles protocol v2
requests during the command. Checkout batches delayed smudges and retrieves
them before worktree publication. For BOM-marked encodings, the delayed
retry sends the encoding's BOM as its payload. A filter error preserves the
input for an optional driver and fails the command for a required driver.
A per-file `error` leaves the session usable. `abort` retires the driver
for the command. Malformed framing or a broken pipe closes the process
and permits a fresh session on a later request.

`add` and `commit -a` store the canonical bytes after clean filtering and
built-in conversions. `status` and worktree `diff` use the same pipeline to
compare working files with the index. `checkout`, `switch`, `reset --hard`,
`restore`, `merge`, `rebase`, `apply`, `am` and `archive` materialize smudged
bytes. Existing command, layout and built-in conversion limits apply.
Reftable reset supports main and linked worktrees. Archive uses the exported tree's
attributes, or worktree attributes with `--worktree-attributes`, and requests
smudging synchronously before `export-subst` expansion. Git LFS can use
`git-lfs filter-process` or the installed `git-lfs clean -- %f` and
`git-lfs smudge -- %f` commands. Local filter support leaves connected
transport execution restrictions in effect.

Commands accept literal arguments with POSIX quoting and escapes.
Single-shot `%f` substitution puts the native pathname directly in an
argument after parsing. Pathnames containing ASCII control bytes are
refused for this substitution. Filter output and checkout preparation are
bounded. Checkout and apply recovery store filtered worktree images in
private journals outside the Git object database and replay those exact
bytes after interruption. See [ADR-0007](decisions/0007-hardened-external-execution.md)
for execution trust and compatibility limits.

## Repository and platform boundaries

The test matrix covers SHA-1 and SHA-256, loose and packed objects/refs, nested
discovery, bare repositories and linked worktrees. Standalone reftable repositories support the documented local, investigation
and connected commands that select the reftable backend. See the backend
limits below. Unknown mandatory extensions also fail.

Native discovery uses anchored local metadata to decide repository format,
worktree layout, and ref backend. Config queries, extension dispatch, and
the CLI transport layer use the config hierarchy. When protected
configuration (system, global or `-c`) sets `safe.bareRepository=explicit`,
implicit discovery refuses a bare repository unless its Git directory
is named `.git` or lies below `.git/worktrees/` or `.git/modules/`.
Explicit Git directories are allowed. Standalone config commands naming a
system, global or specific file skip discovery unless expanding includes.
The runtime dependency
graph is free of Gitoxide. Pager, editor, and remote transport helper
launchers are outside this contract. CI checks the lockfile, manifests and
runtime source policy.

Native revision lookup supports refs, full and unique abbreviated object IDs,
common parent and peeling suffixes, and paths within a tree. Unix arguments
and paths retain non-UTF-8 bytes. Windows paths passed through the Git byte
interface must be representable as UTF-8.

Object inspection verifies decoded content before returning metadata or data.
Packed reads use the native store's object, index and delta limits. Raw
content and patches are buffered, and graph queries retain all visited nodes
and edges within their per-query limits.

## Dependency policy

Rust 1.100.1 is the minimum supported Rust version and the pinned toolchain. SSH
transport and signing currently stay on `puressh` 0.1 (originally kept on 0.1 for Rust 1.94 compatibility).
Cargo.lock records the versions tested by CI.

CI and local checks use [scripts/license_tools.py](../scripts/license_tools.py)
to build the pinned huntharo forks with their committed lockfiles. Both use
`huntharo/spdx` at `5fa04540eb0284a3b7502f1998d1b3746d40f847` for license scanning.
The script checks Cargo's Git source and revision and verifies the cached
executables by SHA-256 and Rust host target. It passes `--target <host>` to
Cargo and runs each build directly from its own
`.local/license-tools/<target>/<revision>` directory so checkouts shared across
host OSes, architectures, or ABIs do not reuse incompatible binaries.

cargo-deny 0.22.3 audits the locked workspace dependency graph for the six
targets in `deny.toml`. Third-party dependencies must come from crates.io and
use approved permissive licenses. RustSec vulnerabilities, unmaintained crates
and unsound crates fail the gate unless a specific advisory has a documented
exception. Duplicate versions and yanked crates produce warnings. The
workspace policy script rejects `gix` and every `gix-*` crate across all
manifests and the lockfile.

Release archives include `THIRD_PARTY_LICENSES`, generated by cargo-about
0.9.3 from the default-feature dependency graph in `about.toml`. Update it
with dependency changes. See [AGENTS.md](../AGENTS.md) for the commands.

## Required next gates

1. Consumer command inventory and full machine-readable compatibility matrix.
2. Remaining G1 workflows: branch/switch, documented reset variants and
   linked-worktree add/remove, each with the lifecycle oracle.
3. Reftable interoperability, corruption handling and recovery contracts;
   reftable is required before any write-enabled release.
4. Preserve native live writable-mmap and fresh-process final-unmap APFS
   regressions, then extend the correctness gate to each future write-enabled
   workflow; no withdrawn broad ctime workaround.
5. Preserve fail-closed execution tests and verify each new transport capability at the native boundary.

The source of product requirements is the
[Rust Git engine project](https://linear.app/pwrdrvr/project/rust-git-engine-36a81e321166).

## History display and diff output

An empty revision exits 128 before any history output (PWR-1108–PWR-1112).
Bare `..` can start an implicit path list subject to worktree bounds.
Each subsequent literal path must exist relative to the invocation
directory. An explicit `--` permits unmatched pathspecs. A path alone
does not provide a revision source for `rev-list`. Bare
`...` is a symmetric range with both endpoints defaulting to HEAD.
If a path of that name exists, including the Win32 current-directory
alias, `show`, `diff` and `rev-list` require `... --` to select the range.
`log` and `rev-parse` still accept the range without the separator.
`rev-parse` preserves a leading `--` and treats all following arguments
as literals, applying the selected output masks.
For `rev-parse`, an operand that names no revision is a path when it
exists (PWR-1129). An operand made only of `.`, `..` and separators that
does not start with a separator always exists, so `rev-parse ..` prints
`..` and exits 0. A range whose ends do not resolve, such as
`nosuch..HEAD`, is tried as a path as well. Before a `--` it remains a
bad revision. With `--verify` it fails with `Needed a single revision`,
which `-q` silences. Outside a worktree, in a bare repository or a Git
directory, existence is one `lstat` from the invocation directory, and
an empty operand names no path. `.` and `..` after a name exist only
when that name is a directory or a link, so `file/..` and `missing/.`
name nothing. On Windows such a name is reduced before the lookup, a
name of three or more dots is the current directory, and outside a
worktree a name is looked up without the separators that end it, so
`HEAD/` names the file, as in Git for Windows.
With `--prefix`, a path is looked up below the top of the worktree.
`--default <rev>` is printed before the first path it stands in for. A
later implicit path without wildcard characters that does not exist
fails with Git's `no such path in the working tree` message.
`rev-parse` still differs from Git in these forms: `--short` leaves
range ends unabbreviated, `^@`, `HEAD^/..` and absolute operands are
refused, a name that climbs above the top of the worktree is refused,
`--default HEAD --` prints the default after the separator, and a link
before `.` or `..` counts as a directory whatever it points to, because
the lookup never follows a link: Git refuses `link/..` when the link
leads to a file or to nothing. In a worktree on Windows a name is
looked up as written, where Git for Windows drops the dots and
separators that end it and takes `f.`, `f..`, `f/` and `sub/....` as
the file or directory before them.

Negative history counts mean unlimited and negative `--skip` means zero.
A negative `--abbrev=` selects full IDs in `log`, `show`, `diff` and
`rev-list`. In `describe` and `rev-parse --short=` it selects the minimum
length of four. Ranges and explicit counts make `show` walk history.
These walks retain the source tip for `%S` and count matches after
`--diff-filter`. Without a walk, `--skip` counts distinct peeled commits
and preserves tag messages and non-commit objects. Plain `show` uses dense
combined patches for merges. Merge statistics compare the first parent
and name listings use the intersection of changes against all parents.
`log`, `show`, `rev-list` and `diff` validate each pretty format and use
the last valid selection. `diff` also parses revision limits.
A single-tree comparison, including implicit
HEAD with `--cached`, rejects explicit counts other than `-1`.

`log`, `show` and `diff-tree` apply `--diff-filter` to classified pairs,
including detected renames. Uppercase status letters include, lowercase
letters exclude, and `*` keeps the whole change set when a pair matches.
Filtering precedes statistics and output formatting (PWR-1039).
Log and show use the effective `diff.renames` setting unless `-M` enables
rename detection explicitly. Both endpoints must be in the selected paths.
A broken rewrite uses filter class `B` and still displays a scored `M`.

A combined diff evaluates `*` against each parent's changes before
intersecting paths. A selected merge header can survive an empty
intersection. A remerge diff instead compares the replay with the
recorded tree. In a filtered log, graph lanes advance across hidden
commits and matching boundary commits appear outside the count limit.

Human `blame --abbrev=0` uses the full hash width. Git 2.56 reserves a
marker column only when the displayed lines need it. In the non-boundary
samples this gives 12 digits on Linux history and 7 in a small repository,
where Git 2.43/2.54 could show 13 and 8. These are examples, since object
counts and uniqueness also affect width. Bare diffs follow the Git 2.56
attribute rules below. Use `--attr-source=HEAD` to select HEAD explicitly
(PWR-1041).

`log --numstat` prints added and deleted line counts. The separate
`--raw` mode emits modes, object IDs, status and paths. It supports
`-c` and `--cc` for combined merge records, `--no-abbrev` for full IDs
and `--no-renames` to disable pairing. Combining `--raw` with `--numstat`,
`--stat` or `--follow` is refused. With `--ignore-missing`, `log` and
`rev-list` discard unresolved revisions, including an entire range with
a missing endpoint. If no supplied revisions survive and no ref selector
is active, output is empty (PWR-1152, PWR-1153, PWR-1154).

`log --follow` traces one literal path across renames and copies.
`log -S <string>` selects changes in occurrence count. `--pickaxe-regex`
counts matches of a byte-oriented extended expression. `log -G <regex>`
matches added and removed text lines. `--pickaxe-all` retains other changes
in a selected commit. Extended expressions support alternation, groups,
ASCII POSIX character classes and bounded repetition. Backreferences and
locale-specific collation are outside this contract.

`log -L <start>,<end>:<path>` and `-L <start>,+<count>:<path>` trace a
numeric line range backward from a single starting revision, following
renames, in topological order. The log shows the changed part of the history
with range-relative patch hunks. A merge that changes the range against every
followed parent is listed without a patch. `-s`
suppresses the hunks. Line history accepts one range on a regular text file.
The form `-L:<funcname>:<path>` uses the path's diff driver from
attributes to find the matching header and the next header, with the
default header rule when no driver applies (PWR-1155).
Regex endpoints can anchor a range, as in `log -L /regex/,+3:path`.
Pickaxe combinations and diffstats are outside this contract. Line
alignment can differ on ambiguous edits.

With a commit-graph, `--graph`, `--topo-order`, `--date-order` and
`--author-date-order` read only the commits ranked above the oldest parent of a
shown commit, so `-n` and `--skip` bound the walk. A range reads its own
commits and those as new as its bottom. Commits newer than the commit-graph are
read first. Without a commit-graph these orders read the whole history, as in
C Git. Plain `log --ancestry-path A..B` prunes at the lowest excluded
generation and propagates reachability from the bottoms. Single-path `-L`
can stop after enough matching changes. Both check visited generation
metadata and tolerate a single-file trailer mismatch. Multiple simultaneous line claims, `--boundary`,
`--cherry-mark`, `--left-right`, path-based merge simplification, grafts,
shallow boundaries and replacements retain the general walk.

For a single covered tip, `rev-list --author-date-order -n <n>` uses graph
generations to find eligible commits and reads their author times from the
objects. Path filters and object listings use the general walk. Without a
path filter, `log --simplify-merges` can stop at the requested count.
`log --follow` also works in bare repositories and reuses decoded path
positions only while tree names and modes agree. For explicit targets,
`name-rev` and `describe --contains` prune older graph generations. Without
a graph they allow a day of timestamp skew. Grafts and replacement objects
disable these naming shortcuts (PWR-1018).

`log --graph` lays out topologically ordered commits with ASCII parent lanes.
It supports two-dot and symmetric ranges, octopus merges, decoration, custom
formats and count limits. After the history walk, lane work is proportional
to the active width for each row. Rows match C Git for histories whose merges
have two parents. When several octopus merges cross, lanes can join a row
earlier than in C Git; this affected 8 of 80 random histories dense with such
merges. C Git also indents some commits that come after a commit without
parents, and rgit does not. Shallow boundaries end the displayed parent edges.

`log` and `show` accept `--pretty=` and `--format=` with the `oneline`,
`short`, `medium`, `full`, `fuller`, `raw` and `reference` presets and
`format:` or `tformat:` templates. Templates can display object and parent
IDs, author and committer identities and dates, message fields, ref
decorations, the source revision, literal bytes and ANSI color directives.
`%as` and `%cs` use the recorded author and committer offsets for short
dates. `%(trailers)` displays the final trailer block. Each `key=` implies
`only`, so a later `only=false` preserves text such as a cherry-pick origin
line. The formatter also accepts `unfold`, `keyonly`, `valueonly`,
`separator=` and `key_value_separator=`. `log --dirstat` uses the directory
modes and thresholds described below and yields to name listings. It counts
the selected changes after pickaxe filtering and follows renamed paths across
commits. Unknown
options exit 128 for `show` and `log`, 129 for `diff` and `grep` (PWR-1017).
`--abbrev=<n>` sets a minimum unique abbreviation, and `--no-abbrev-commit`
prints a full ID in an `--oneline` header. `--date=` supports `default`,
`iso`, `iso-strict`, `short`, `unix`, `raw`, `rfc2822`, `relative` and
`format:<pattern>` with C-locale date fields. The stored offset applies to
the corresponding author or committer timestamp. `show <rev>:<path>`
prints blob bytes or immediate tree entries. Commit output can select
`--no-patch` (`-s`), `--stat`, `--numstat`, `--shortstat`, `--name-only`
or `--name-status`. For ordinary commits `show -p` appends the patch to
statistics or raw output. A pathspec selects the commit even with `-s`.
See [Combined diffs](#combined-diffs) for merge output.

`diff` supports those statistics and name outputs plus `--raw`, `-U<n>`
(`--unified=<n>`), `-w`, `-b`, `--ignore-space-at-eol`, `--ignore-cr-at-eol`,
`--ignore-blank-lines`, `--diff-filter`, `--summary`, `--dirstat`,
`--word-diff` and `-p` (see
[PWR-483](#merge-strategies-diff-presentation-and-maintainer-commands-pwr-483)).
Porcelain diff detects renames by default. `diff.renames`, `--no-renames`,
`-M` and `--find-renames` control pairing. `diff`, `log`, and `show` also accept `-C`,
`--find-copies[=<n>]`, `--find-copies-harder` and
`--break-rewrites[=<n>[/<m>]]` (`-B`). Similarity candidate work is bounded,
so ambiguous or low-overlap pairs can differ from C Git.

For `diff`, `diff-tree`, `log` and `show`, `-l<N>` overrides `diff.renameLimit`
(default 1000, zero unlimited). After exact moves and eligible basename
matches, rgit skips exhaustive similarity detection only when the number
of remaining sources times the number of remaining destinations strictly
exceeds the square of the nonzero limit. It retains earlier matches and
warns once with the largest required limit across all displayed sections.
With `--find-copies-harder`, if the changed sources alone fit, rgit searches
those sources and warns that it restricted the search. Quiet comparisons
suppress these warnings. Combined parent comparisons enforce the limit
without printing a warning. Merge configuration and the merge write path
are unchanged (PWR-1120).

Sources that tie on similarity for one destination pair as C Git's candidate
slots decide (PWR-917). Git keeps four candidates for each destination. It
offers every source in path order, whatever its type or size, and a source
takes the worst slot only when its score, or at an equal score a shared
basename, is strictly better. Equal candidates pair in slot order, and equal
scores across destinations pair in destination order. Scores rank on Git's
60000-point scale, so two sources that print one percentage can still rank
apart, and a source whose size alone rules out the threshold scores zero.
rgit replays the slots for a destination offered more than four sources
whose candidates rank alike or share a blob. It never replays over more than
1024 sources, and stops once one detection has spent 2^20 chunk lookups on
replays. Past either cap, equal candidates keep path order. With `-C`,
modified, unchanged and exactly renamed sources hold slots too, and a replay
reads them within the same caps. `merge` and `diff --no-index` keep path order
for ties.

Exact matches pair first, in destination order, and prefer a source with the
same basename. Then a deleted and an added file that alone share a basename
pair at half the usual distance from the threshold. `-B` skips this step once
it has broken a file. `-B<n>/<m>` breaks a file of at least 400 bytes when it
changed by `n`. The new half can then come from another file, and the old
half becomes a source if `m` of it is gone. In CRLF text the counted side
ignores each CR, as in C Git, so a mode change alone can count as an edit of
an unstaged CRLF file.

For patch output, `diff` refuses `diff.external` and `GIT_EXTERNAL_DIFF`
before running any external command. Use `--no-ext-diff` to request the built-in
renderer. Quiet and name-only comparisons stay internal.

Ordinary two-sided patches use the path's `diff` attribute to choose the
text after each hunk's `@@` range. Repository-local `diff.<driver>.funcname`
(basic) or `diff.<driver>.xfuncname` (extended) expressions come first. The
last setting wins. The bounded grep engine selects the matched text and
honors leading exclusion expressions. Capture-group extraction is outside
this surface.

Without such a setting, every built-in driver name that gitattributes(5)
lists selects the same lines and text as Git 2.56 (PWR-917): `ada`, `bash`,
`bibtex`, `cpp`, `csharp`, `css`, `dts`, `elixir`, `fortran`, `fountain`,
`golang`, `html`, `java`, `kotlin`, `markdown`, `matlab`, `objc`, `pascal`,
`perl`, `php`, `python`, `ruby`, `rust`, `scheme`, `swift` and `tex`. Their
rules are hand-written matchers derived from black-box probes, which
`crates/rgit-core/src/diff_options/funcname_corpus/` records. Driver names
are case-sensitive. Any other name uses the default rule (a line that
starts with a letter, `_` or `$`). Git 2.54 has other `scheme` rules and no
`swift` driver, so its headings differ for those two names.

The rules match bytes, as C Git's do in the C locale. In a UTF-8 locale C
Git selects no line that holds malformed UTF-8, and rgit still does. As in
C Git, the heading is cut to 80 bytes, loses trailing blanks and ends before
the first malformed UTF-8 sequence.

As in C Git 2.46+ / 2.56.0, diff attributes (`diff`, `-diff`, `diff=<driver>`)
come from `core.attributesFile`, `.gitattributes` files, and `info/attributes`
in increasing precedence (PWR-1008). Without an explicit tree source, worktree
`.gitattributes` files apply (with index `.gitattributes` entries standing in
for missing worktree files only in comparisons that read the index), and a bare
repository consults `info/attributes` and `core.attributesFile` without
implicitly reading `HEAD` (matching upstream Git's revert of the Git 2.43.0
bare-repo `HEAD` default). Global `--attr-source=<tree-ish>` (or
`--attr-source <tree-ish>`), `GIT_ATTR_SOURCE`, and `attr.tree` (in that
precedence order) read per-directory `.gitattributes` regular blobs from the
selected tree instead of the worktree or index, ignoring symlink, directory,
and gitlink `.gitattributes` entries and traversing only ancestor directories
along the diffed paths. An unresolvable explicit `--attr-source` or
`GIT_ATTR_SOURCE` fails with exit 128 when attributes are consulted, while an
unresolvable `attr.tree` falls back cleanly and a valid non-tree object uses an
empty attribute tree. Driver settings (`diff.<driver>.xfuncname`, `funcname`,
and `binary`) are read from the full configuration stack, including `-c`
overrides. An unsupported `core.attributesFile` path (such as a repo-local path
escaping the repository) is refused explicitly, while a missing or unreadable
attribute file (a symbolic link, a directory, an oversized or unreadable file)
holds no rules for headings. C Git also warns about some of these.

When comparing the worktree with the index (`diff`) or a tree (`diff <tree>`),
the same source selection and precedence govern `text`, `eol`, `crlf`, `ident`,
`working-tree-encoding` and `filter` before comparing file contents. The
selected tree replaces only the per-directory rules. `info/attributes` still
overrides them and `core.attributesFile` supplies defaults. Conversion
refuses unsafe metadata reads and retains the existing filter execution
and required-driver policies.

`diff`, ordinary `show` patches and `format-patch` use driver headings,
including configured `xfuncname` expressions. Mail output shares a
changed-tree walk for the patch and diffstat, limits the stat to 72 columns
and folds long sender addresses (PWR-1014). `diff.renames=false` shows
deletions and additions in both individual messages and the cover letter.
Ordinary `diff-tree -p` uses the default rule. `log -p` prints no heading text.

`--ignore-cr-at-eol` ignores one CR before LF and preserves other
whitespace and unterminated lines. `--ignore-blank-lines` drops a change of
blank lines unless it lies within the context of a change that stays. The
whitespace options and `--check` treat space, tab, CR and LF as whitespace.

`diff` selects line alignment with `--diff-algorithm` (`myers`,
`minimal`, `patience`, or `histogram`), the aliases `--minimal`,
`--patience` and `--histogram`, or the repository's `diff.algorithm` setting.
Explicit options override configuration. Large adversarial inputs may use
a coarse replacement hunk after the alignment work budget. `--check` reports
added conflict markers and whitespace errors under `core.whitespace` and the
`whitespace` attribute. `--color-moved[=<mode>]` colors moved lines (see
[PWR-508](#config-queries-branch-copies-worktree-extensions-and-diff-checks-pwr-508)).
It sets exit-status bit 2. `--exit-code` and `--no-index` set bit 1 when
differences are found. A repository diff with only `--summary --exit-code`
prints metadata changes and exits 0. Adding `-p`, statistics or `--quiet`
restores change reporting.

`diff --no-index <pathA> <pathB>` works without a repository. It opens the
explicit paths relative to `-C`, holds directory anchors for traversal and
compares regular files, symlink targets and directory trees. Traversal never
follows symlink entries. Files larger than 64 MiB and special files are
refused. Empty directories have no diff entries. Unix path and content bytes
are preserved. Inside a repository, blob IDs and rename candidates use its
object format. Patch and raw IDs honor `core.abbrev` and `--abbrev`,
including packed-object sizing and collision checks for unstored blobs.
Outside a repository the default is SHA-1 with seven hex digits.

### Known read differences (PWR-988)

Seeded comparisons with Git 2.56.0 and 2.56.1 leave these differences:

- `--histogram`, `--patience` and `--anchored` can still select different
  matches on ambiguous inputs. In particular, `--patience` and
  `--anchored` fall back to Myers when they reach the anchor recursion or
  scan limit. `--histogram` keeps only its bound of 2^32 scan steps
  (PWR-1128).
- `rev-list A..B -- <path>` and `log A..B -- <path>`, also with
  `--full-history`, `--boundary` or `--ancestry-path`, can list or omit a
  merge, or keep a parent, that C Git treats otherwise. This needs a
  merge in the range with an excluded parent other than `A`, or commits
  dated before their parents. It affected up to 3 of 100 random ranges
  over small, merge-heavy histories.
- `log --graph` can draw other lanes for octopus merges beside ranges and for
  `--first-parent` with several tips, where C Git leaves some lanes
  unconnected.
- `log --until` with `--topo-order` can order several starting points
  differently when it leaves some of them out. `log --since` with
  `--author-date-order` can list commits that C Git hides behind an older
  child. Together with the range difference above, this affected 6 queries over
  60 random repositories whose commit dates are partly out of order.
- `log -S` and `-G` with `--parents` or `--children` and a path compare a merge
  with its first parent. C Git compares it with the parents left after
  simplification, so it can list a merge that rgit omits.
- `log --graph` with a filter that hides parents, such as `--no-merges` or
  `--author`, does not indent the commits that this leaves without parents.
- `--first-parent --full-history -- <path>` can omit a merge.
- `--boundary` with `--topo-order` or `--simplify-merges` can list boundary
  commits in another order.
- `--first-parent --topo-order A...B C` can order commits differently. This
  affected 1 of 2,560 random queries that combined ordering options.

### Diff and history selection (PWR-712)

`diff-index` and `diff-tree` share the rename, copy and rewrite thresholds
used by `diff`. Repeating `-C` includes unchanged copy sources.
`diff-tree -r -t` includes changed directory entries alongside their children.
`diff.suppressBlankEmpty` removes the space prefix of empty context lines
in `diff` patches. Added and removed empty lines retain their signs.
A configured textconv driver is refused for binary rewrites too.
Use `--no-textconv` to compare the stored bytes.

`--find-object` selects changed pairs by either endpoint ID in `diff`,
`diff-tree` and `log`. Tree history includes changed subtree IDs.
`log --since-as-filter` applies its lower date bound when selecting output.
Traversal continues across older commits to find ancestors with newer dates.
`log --cc --stat -p` shows first-parent statistics before the dense merge
patch. `--color-moved` classifies lines within each displayed patch.
`blame --first-parent` follows the mainline in forward and reverse history.

`grep -p` or `--show-function` includes the preceding function heading.
`-W` or `--function-context` expands matches to the enclosing function.
Both reuse the path's diff heading rules and coalesce overlapping context.
Inside a worktree, `--no-index` can use those rules even for untracked
files below the current directory. It still selects paths from disk.
Like Git for Windows, Windows omits a final empty line from trailing
function context.
With `-W -o`, only matching spans print, while context still affects
separators (PWR-1073).

`grep -P`, `--perl-regexp` and `grep.patternType=perl` use an internal
ordered matcher. It accepts grouping, alternation, greedy and lazy repeats
(including `{,n}`),
positive and negative lookahead and fixed-width lookbehind, captures and
backreferences `\1` through `\9`, word boundaries, bracket ranges, `\w`,
`\s`, `\d` and their complements, and inline `(?i)` and `(?-i)` switches.
UTF-8 locales use Unicode character classes and case comparisons. Other
locales match bytes with ASCII classes and case folding. Byte positions
and original output bytes are preserved. Unicode database versions and
invalid UTF-8 handling can differ from PCRE2. Pattern nesting, expansion,
saved backtracking state and match work are bounded. Unsupported constructs
such as recursion, callouts and variable-width lookbehind, or an exhausted
limit, return a capability error. No external matcher is launched.

With `core.autocrlf=true`, `am -3` retains LF blobs and checks out CRLF
text. The replay journal precomputes its index image before checkout, so
C Git's stat-based `diff-files` can report a modification immediately after
rgit applies a mailbox. C Git's `update-index --refresh` repopulates the stat
fields. rgit verifies contents directly. The archive comparison covers member
bytes under `true` and `input`. Tar headers and compression streams can differ.

### Diff, blame and grep parity (PWR-704)

Two blob operands compare their contents directly. A `revision:path` operand
supplies the patch label and a bare ID uses its spelling on the command line.
A complete `-B` rewrite appears in `--summary`. Reusing its previous contents
at another path can produce a copy while the source remains a rewrite.

Ordinary repository diffs accept `--relative[=<prefix>]`, `--no-relative`
and `diff.relative`. `-S` compares non-overlapping occurrence counts,
`--pickaxe-regex` uses extended expressions, and `-G` searches changed text
lines. `--pickaxe-all` keeps the entire change set after a match.

Two-sided patches honor `diff.context`, `diff.interHunkContext` and
`--inter-hunk-context`. `-W` or `--function-context` extends hunks to
function boundaries using the same heading rules as patch headers.
A working repository patch that selects a configured textconv driver
refuses the external program. `--no-textconv` compares the raw bytes and
leaves the textconv cache untouched.

### Diff selection and rendering (PWR-679)

`diff`, `diff-tree` and `diff-index` accept `--merge-base` to select
a unique common ancestor. This form refuses multiple bases. Two-tree
name listings support `--max-depth` with literal paths. At the depth
limit, a changed directory appears as a tree entry.
Index and worktree comparisons reject depth limits.

`diff` supports order files (`-O` and `diff.orderFile`), `--rotate-to` and
`--skip-to`. Order patterns apply to paths and directory prefixes.
`--anchored=<prefix>` favors unique matching lines in patience alignment.
Patch index lines use unique prefixes with the repository's `core.abbrev`
default, including automatic sizing from packed object counts. The indent
heuristic is on by default. Use `--no-indent-heuristic` to disable scoring.
Ambiguous blocks can still align differently. `--stat` accepts width,
name width and count limits. `--ws-error-highlight` selects old, new
and context lines for whitespace error coloring. Standalone comparisons
support `-R` and `--stat -p`.

On the selected lines, colored `diff` output marks the errors that
`core.whitespace` enables and leaves the tabs of an indent uncolored, byte
for byte as Git 2.56 (PWR-917). The `whitespace` attribute does not change
the coloring yet, and new blank lines at the end of a file are not marked.
`log -p` and `show` color whole lines. Colored output prints every extended
header line in bold, and colors the `--stat` graph and the sizes of a
binary change, also in `log` and `show`.

`--binary` prints full object IDs only on the index line of a binary patch;
text patches keep the abbreviated IDs unless `--full-index` is given.
`-p --raw` prints the raw rows, a blank line and then the patch.
`--name-only` and `--name-status` refuse `-p` and `--stat`, and
`--patch-with-raw` and `--patch-with-stat` are refused where C Git accepts
them. `diff --compact-summary` implies a diffstat and includes creation,
deletion and mode labels in the name column (PWR-1073). For combined
comparisons, the compact summary compares against the first parent
independently of the combined patch.

`diff --color-words[=<regex>]` selects colored word output. An explicit
expression uses the bounded extended matcher and overrides the path's
word driver. The matcher shares suffix work within each line and preserves
character boundaries on valid UTF-8 lines in a UTF-8 locale. An empty
expression matches no words on Linux and Windows. macOS rejects it
as invalid, matching the local Git implementation. A following
`--word-diff=porcelain` colors changed runs including their prefixes.
Later color switches can disable ANSI escapes while retaining word grouping. Without an expression, `--word-diff` and `--color-words`
recognize the built-in `cpp`, `rust` and `dts` word boundaries. Other
drivers and configured word patterns still use whitespace, so tokenization
can differ from Git (PWR-1015).

`diff-tree`, `diff-index` and `diff-files` support patch output and raw
ID abbreviation. Read-only tree listings preserve duplicate file entries
in occurrence order. Rename matching is disabled for duplicate paths.
`diff-tree -C -C` considers unchanged copy sources.
`diff-pairs -z` renders full-ID NUL-delimited file pairs
from tree diffs. `diff-tree -p`, `show` and `log` support `--remerge-diff`
for two-parent commits by comparing an in-memory merge plan to the recorded
tree. Octopus replay is unsupported. Conflict presentation can differ for
renames, binary files and non-default merge drivers.

`difftool` can check an empty selection. If paths require comparison it
refuses external execution. It never runs a configured tool or shell.

## Merge strategies, diff presentation and maintainer commands (PWR-483)

`merge`, `rebase`, `cherry-pick` and `revert` accept `-X`
(`--strategy-option`) with `ours`, `theirs`, `ignore-space-change`,
`ignore-all-space`, `ignore-space-at-eol` (`ignore-cr-at-eol`),
`renormalize` and `no-renormalize`. A later value overrides an earlier one.
`ours` and `theirs` resolve each conflicting hunk, and a binary conflict,
to that side. Modify/delete and other entry conflicts still stop. The
whitespace options compare lines with the chosen whitespace ignored. When
one side has no remaining edits, the result is the other side's file. Hunks
that become equal keep our bytes. `renormalize` passes all three versions of
a content merge through the built-in checkout and check-in conversion before
merging. Filter drivers are refused. The options are recorded in the
integration journal so `--continue` applies them to later steps. Other
options are refused before any write except the explicit rebase
subtree prefix described above. `-X patience` uses
the patience diff alignments to separate independent edits. Overlapping
regions still use the kernel text merger, so conflict boundaries may differ.

For `merge`, `-X find-renames[=<n>]`, `-X rename-threshold=<n>` and
`-X no-renames` override rename detection during initial planning.
The default similarity is 50%. The built-in `merge=binary` and
`merge=union` attributes select whole-file conflict handling and
combination of conflicting text, respectively. `merge.renormalize` sets
the default for the renormalization option.

`merge.ff` supplies the fast-forward default. The current branch's
`mergeoptions` can specify fast-forward, commit, log and strategy options
as whitespace-separated switches. Explicit command-line choices win.
`merge.log`, `--log[=<n>]` and `--no-log` control the local branch
shortlog. `-F <file>` reads a merge message from a file or from standard
input for `-`. The input limit is 16 MiB.

`merge --no-commit` leaves a non-fast-forward merge ready to commit.
Fast-forwards still advance HEAD. `merge --quit` forgets a stopped rgit
merge without restoring the checkout or discarding index stages.
Merge modes that do not create a commit (`--no-commit`, `--no-ff --no-commit`,
`--squash`, conflicted stops, fast-forward merges, up-to-date merges,
`--abort`, and `--quit`) do not require a configured `user.name`/`user.email`
commit identity (PWR-1006); fast-forward reflogs honor `core.logAllRefUpdates`
and fall back to `rgit <rgit@localhost>` when committer identity is unset,
matching `checkout`, `switch`, and `pull --ff-only`. Merges and
`merge --continue` invocations that create a commit still require author and
committer identity and fail cleanly before mutating objects, markers, the
index, the worktree, or `HEAD`.
`mergetool`, including `--tool-help`, explicitly refuses external tools
without probing or launching configured commands. An unknown strategy in
`merge -s <name>` is refused before checkout. rgit does not look for an
external `git-merge-<name>` helper. Both refusals exit 128.

`merge --signoff` adds the committer's trailer to an automatic merge commit.
The last of `--signoff` and `--no-signoff` wins. A fast-forward creates no
commit and `--no-commit` leaves the message unsigned. `--no-progress` is
accepted and progress remains disabled.

With `core.ignoreCase`, a merge can change the ASCII case of a tracked
regular filename in place. On a case-insensitive filesystem the two
spellings must identify one directory entry. A separate occupied destination
still blocks checkout. Sparse partial clones can fetch missing merge blobs
through the configured promisor.

`merge -s ours` records every named head as a parent and keeps the current
tree. It never fast-forwards. `-s ort`, `recursive` and `octopus` select the
built-in merge. `-s resolve` uses two-head merging without rename detection
and refuses multiple merge bases. For two-head merges, `-s subtree` and
`-Xsubtree` look for a top-level directory shift that increases path
overlap. Automatic alignment can differ from Git on ambiguous layouts.
Use `-Xsubtree=<prefix>` for an explicit directory.

`merge --squash` merges into the worktree and index without moving HEAD
or writing `MERGE_HEAD`. It writes `ORIG_HEAD` and `SQUASH_MSG`, which holds
`Squashed commit of the following:` and the medium log of the merged
commits. A conflicted squash exits 1, keeps the conflict stages, and writes
the conflict list to `MERGE_MSG`. `--squash` conflicts with `--no-ff` and
`-m`. A squash with nothing new prints `Already up to date. (nothing to
squash)`. Without `-m`, `commit` uses `SQUASH_MSG` followed by any
conflict list as the editor template. The commit has a single parent. A
successful `commit` or `reset` removes `SQUASH_MSG`, and also `MERGE_MSG`
unless a merge or rgit integration still owns it. The checkout and index
use the integration journal; see
[ADR-0003](decisions/0003-local-write-lifecycle.md#squash-merges-pwr-483).

`diff --word-diff[=plain|porcelain|color|none]` re-renders each run of removed
and added lines as words selected by the path's driver, with `[-…-]` and `{+…+}`
markers that close at line breaks, or porcelain `-`/`+`/` `/`~` lines.
The `color` mode uses ANSI red and green for changed words.
`--summary` lists creations, deletions, mode changes, renames and copies.
`--dirstat[=changes|lines|files,
cumulative|noncumulative,<limit>]` reports per-directory shares truncated to
permille. A directory below the limit (3% by default) is folded into its
parent unless `cumulative` is given, and files in the root directory count
toward the total but are never listed. `lines` and `files` follow C Git.
The default `changes` estimate counts bytes of newline-delimited chunks that
are not carried across, with at least one per changed path. It ignores the
whitespace options, as in C Git. Lines longer than 64 bytes count in pieces. Statistics replace the patch unless `-p` is
also given. As for line patches, word alignment can differ on ambiguous
reorderings.

`fmt-merge-msg [--log[=<n>]|--no-log] [-m <message>] [-F <file>]
[--into-name <branch>]` reads `FETCH_HEAD` records from stdin or the file.
It skips `not-for-merge` records, heads contained in another listed head,
and heads already merged into HEAD. It groups branches, remote-tracking
branches, tags and other refs per source and adds `into <branch>` unless
`merge.suppressDest` (default `main` and `master`) matches. Annotated tag
messages follow the title; signatures in them are not verified. `--log` and
`merge.log` list non-merge subjects per head with `# By` author counts and
`# Via` committers, omitted when the only person is the current identity.

`whatchanged` prints non-merge commits that change files, each followed by
its raw diff against the first parent (root commits against the empty tree).
It accepts the log pretty options, `-n` and paths. rgit does not require
C Git's `--i-still-use-this` acknowledgement, but accepts it.

`merge-index [-o] [-q] <program> (-a | -- <path>...)` checks literal index
paths. Resolved paths succeed without running the program. Missing paths
fail. Any selected conflict stage requires external execution, which rgit
refuses before changing the index or worktree.

`show-branch [--all|--remotes|--list|--merge-base|--current|--more=<n>|--no-name|
--sha1-name|--sparse] [<ref>...]` compares up to 25 tips. Commits appear in
graph order and output stops after the first commit common to every tip,
or `<n>` more. Merges reachable from one tip are hidden unless `--sparse`.
Names follow first-parent chains (`name~<n>`) and then other parents
(`name^<n>`). `--merge-base` prints the common bases of all selected tips.

`request-pull [-p] <start> <url> [<end>[:<remote-end>]]` uses the merge base
of start and end, finds the end commit among the refs advertised by the
connected `ls-remote` transport, and prints the summary, shortlog, diffstat
with `--summary` and, with `-p`, the patch. When `<end>` resolves to an
annotated tag, the summary emits the `tags/<name>` prefix and includes the
annotated tag body block with PGP/SSH signatures stripped. A missing ref
prints C Git's warnings and exits 1 after the summary.

## Protocol options, notes display, replacement reads, and fsmonitor

The HTTP, SSH and daemon clients honor `protocol.version` for discovery.
Version 2 remains the default for upload. Version 1 also works for
receive-pack where push is permitted. With `transfer.advertiseSID`,
the native services advertise a session identifier. Trace2 recording
and client session correlation are outside this coverage. V2 upload-pack
supports `object-info` size and type queries with
`transfer.advertiseObjectInfo`. The server and local reader expose
configured bundle records with `uploadpack.advertiseBundleURIs`.
Client opt-in and HTTPS download restrictions still apply.

The `git-remote-*` helper interface, `remote.<name>.vcs`, `ext::` commands
and `git shell` are refused. A protocol allowlist cannot enable them.
Use the native upload-pack and receive-pack services for Git streams.
The clean-room tests cover selected behaviors in each of the 24 batch
three suites. They do not run the upstream scripts.

Protocol v2 upload-pack advertises `ref-in-want` when
`uploadpack.allowRefInWant` is true. It resolves wanted names together from
the visible fetch snapshot (applying `transfer.hideRefs` and
`uploadpack.hideRefs` rules in configuration order, including `!` negations,
and validating refnames fail-closed), rejects unknown, hidden, duplicate or
disabled `want-ref` lines before any `wanted-refs` or `packfile` section, and
emits sorted `wanted-refs` before `packfile`. The client refuses changed
mappings between discovery and fetch so the original update plan cannot
publish stale refs.

`uploadpack.advertisePromisorRemote` (or `promisor.advertise`) opts into
advertising configured promisor names and URLs. Optional
`partialCloneFilter` and `token` fields require explicit selection in
`promisor.advertiseFields` (or `promisor.sendFields`). Client
`promisor.acceptFromServer` defaults to `none`. `knownName` requires a
configured promisor, `knownUrl` also requires byte-identical URLs, and
`all` acknowledges all valid advertised names. Acknowledgment never
installs endpoints or credentials and does not relax pack validation.

Protocol v2 upload-pack requests use the advertised object format, opt into
`agent` and `wait-for-done` when offered, and send ordered `-o` /
`--server-option` arguments when supported. Clone reserves `-o` for the remote name and accepts only the long `--server-option` spelling. Push uses receive-pack's
`push-options` capability for `-o`, `--push-option`, or `--server-option`.
The direct file transport handles upload options as opaque no-ops and honors
`receive.advertisePushOptions` for push. Shallow-since accepts Unix timestamps
and ISO dates. Shallow-exclude identifies a remote ref and can be combined
with shallow-since. Normal fetch requires `--update-shallow` to introduce a
boundary from a shallow source. Cut changes are compared under `shallow.lock`.
An `--unshallow` request can leave the client shallow when the source is
itself shallow. Protocol v2 advertises existing cuts separately from wanted
tips. A local source can fill disconnected cuts only when it has the
corresponding commits and complete history.
Walkers and maintenance treat registered boundaries as roots.

`log` and `show` accept repeated `--notes[=<ref>]`,
`--show-notes[=<ref>]` and `--no-notes`. Default log and show layouts can
display the default notes ref and additional `notes.displayRef` refs.
`%N` inserts note text in custom formats. Manual notes merges leave
resolution files in `NOTES_MERGE_WORKTREE`. Use `notes merge --commit`
to publish or `notes merge --abort` to discard the pending merge.
`notes add` and `notes append` clean up message input by default.
`--no-stripspace` preserves input bytes and separates successive messages
with a single LF. `--stripspace` restores cleanup.
`notes get-ref` prints the effective ref. An explicit merge strategy takes
precedence over `notes.<short-ref>.mergeStrategy`, then `notes.mergeStrategy`.
The default is `manual`. Other strategies are `ours`, `theirs`, `union` and
`cat_sort_uniq`. A pending manual merge prevents another worktree from
starting a conflicting resolution for the same notes ref. On refusal rgit leaves
the competing worktree clean. C Git 2.56 can leave a private conflict directory
in that worktree.

Use `--no-replace-objects` or `GIT_NO_REPLACE_OBJECTS` to read original
objects. `GIT_REPLACE_REF_BASE` changes the prefix used for replacement
names. Pack maintenance, fsck, and push transfer the original object bytes.

`status` and worktree `diff` use filesystem monitor paths to validate the
metadata of reported dirty paths during refresh. Clean and unreported
paths use the Git stat cache, monitor validity and APFS generation
checks described in [Index, status and
diffs](#index-status-and-diffs)). The builtin daemon closes its connection
after replying. On macOS the client tolerates the resulting `EINVAL` when it
re-arms its read deadline. Built-in mode
queries an existing daemon using the local socket or Windows named pipe.
Hook mode uses the audited CLI launcher after the repository ownership
check. Unavailable monitors, malformed replies, and repositories outside
the ownership boundary use the ordinary worktree scan. These commands
leave the index and its monitor token on disk unchanged.

## Object alternates, reference clones and atomic push

[PWR-509](https://linear.app/pwrdrvr/issue/PWR-509) reads objects through
`objects/info/alternates` as described in
[gitrepository-layout](https://git-scm.com/docs/gitrepository-layout).
Blank lines and lines starting with `#` are skipped. A line starting with `"`
uses C-style quoting; an invalid quoted line is a literal path. A relative
entry is resolved against the object directory that lists it. Whitespace and
carriage returns are part of the path. Missing or non-directory entries are
ignored, and a store listed again, directly or through a cycle, is read once.
As in C Git, the alternates of a store nested more than five levels deep are
not read; that store still contributes its own objects. rgit refuses a
symlinked or special alternates file and more than 256 reachable stores
(C Git reports an error for nesting and has no store bound). Alternate stores
are opened as separate read-only roots. Objects are read locally first, then
from alternates in breadth-first order, then from a promisor remote.
Abbreviated IDs are ambiguous across stores. `cat-file` and
`rev-list --alternate-refs` accept `GIT_ALTERNATE_OBJECT_DIRECTORIES` for
object queries, including quoted paths and paths relative to the command
directory. These extra stores never supply the transport quarantine or
publication checks. `rev-list --alternate-refs` reads the tips of alternate
repositories and honors local `core.alternateRefsPrefixes`. Use
`rev-list HEAD --not --alternate-refs` to exclude that history.
External `core.alternateRefsCommand` programs are refused.

`clone --reference <repo>` writes the absolute object directory of each
reference repository into the private clone's alternates file and offers the
commits named by its refs as haves. A local source then omits every object
reachable from those haves; a network source negotiates with them. The
reference must be an exact local repository with the remote's object format.
`--reference` refuses an unusable repository, naming it; `--reference-if-able`
skips it silently. `--dissociate` repacks every reachable object into the
clone and removes the alternates file before the clone directory is renamed
into place, so another process never observes a published clone that still
borrows objects.

`repack -a` without `-l` copies reachable objects that only an alternate holds;
with `-l`, and in `gc`, those objects stay external. Redundant local loose
objects are removed only when the local pack itself holds them.

`push --atomic` requests receive-pack's `atomic` capability and refuses a
receiver that does not advertise it. A ref rejected before transfer
(non-fast-forward, stale lease or unsupported deletion) withholds every other
command and reports it as `atomic push failed`; nothing is sent. The receiver
applies the batch or nothing. A local path receiver publishes the batch through
one reftable list rename, or, for files refs, through one packed-refs
replacement after preserving the logical values of loose destinations.

Shallow `--deepen`, `--shallow-since` and `--shallow-exclude` fetches and
`--shallow-since`/`--shallow-exclude` clones use Git v2 `deepen`,
`deepen-since` and `deepen-not` over HTTP(S) and SSH, and the same cut
computation for local sources and `rgit upload-pack`.

## Status formats and pathspecs

`status` prints Git's long human format unless `-s`/`--short`,
`--porcelain[=v1|v2]` or `status.short` selects another format; `-z` alone
selects porcelain v1. The long format reports the branch, a detached HEAD
"at" or "from" the last checkout in the HEAD reflog (a tag or
remote-tracking name when it still names that commit), upstream
up-to-date/ahead/behind/diverged/gone states, `--no-ahead-behind` and
`status.aheadBehind=false`, the in-progress merge, `am`, rebase (including the
done and remaining todo lines and edit/split stops), cherry-pick, revert and
bisect states, "No commits yet", and the staged, unmerged, unstaged, untracked
and ignored sections with Git's hints, label widths and footers.
`advice.statusHints=false` drops the hints and `--show-stash` or
`status.showStash` reports the stash entry count. It reads states created by
C Git or rgit, including reftable pseudo-refs. Long and short output show
paths relative to the current directory unless `status.relativePaths=false`;
porcelain output is repository-relative. Porcelain v2 lists unmerged entries
after the other tracked entries, as Git does.

Every format accepts [pathspecs](#pathspecs), resolved against the current
directory.

## Conflict styles

`merge.conflictStyle` accepts `merge` (the default), `diff3` and `zdiff3`
for `merge`, `cherry-pick`, `revert`, `rebase`, `merge-tree` and `am -3`; an
unknown value is refused before any write. `merge` and `zdiff3` move lines
both sides share at the start or end of a conflict outside the markers;
`diff3` keeps both sides whole. Like C Git, the `merge` style also splits a
conflict at every run of lines both sides share, then joins conflicts that
at most three shared lines, and no clean change from either side, separate;
the joined markers carry those lines on both sides. Rerere conflict IDs are
computed from this text, so `rr-cache` entries interchange with C Git. `diff3` and `zdiff3` add the base range after
`|||||||` with Git's labels: the abbreviated merge base for merges and
`merge-tree`, `parent of <commit> (<subject>)` for cherry-pick and rebase,
`<commit> (<subject>)` for revert and `constructed fake ancestor` for `am -3`.
When one side renames a file and the edits conflict, `merge` and `merge-tree`
append each side's path to its marker label. The base marker uses the old
path. If both sides use the same name, the labels omit paths.
Markers end with CRLF when the line before them does, or, at the start of a
file, when the first line of every side does. Conflict hunk selection inside
a region still uses rgit's line aligner and may differ from C Git where
repeated lines make alignments ambiguous.

## Combined diffs

Each parent aligns against the result with zero context before the
combined patch adds display context (PWR-1106). This also applies to
octopus merges with repeated lines and long common tails.

`show --cc`, `show -c`, `diff-tree --cc` and `diff-tree -c` compare a
merge commit with all its parents. The full form shows each change to
a path that differs from every parent. Dense output suppresses a run
that simply chooses between two variants. Name and raw listings use
the path intersection. Later parents need only visit directories that
can contain remaining candidates, unless rename detection needs other
paths (PWR-1016). First-parent statistics can include paths that match
another parent. NUL-delimited rename counts preserve both pathnames.
Combined patches honor per-path binary attributes. `--find-object` matches
any side of a combined row. Depth limits can expose tree entries in raw and
name output. A combined patch containing a tree entry or requesting copy
or rewrite detection is refused.

Unmerged worktree paths print Git's dense combined patch (`diff --cc`,
the default, or `diff -c`) of the worktree against the "ours" and "theirs"
stages. A path missing either stage prints `* Unmerged path <path>`, and a
deleted worktree file prints its `deleted file mode` header. `diff <merge>
<parent>...` and `diff <merge>^!` compare a result commit with two to 32
parents and show only paths that differ from every parent. `--cc` omits each
run of changes (separated by fewer than the context length of unchanged
lines) in which the result matches one parent; `-c` shows them. A binary
conflict or binary merge result prints its header, index line and
`Binary files differ`.
Combined hunks end an unterminated line without Git's two-way
`\ No newline at end of file` marker, as C Git does. `diff --check` checks
an unmerged path's "ours" stage against its worktree file and exits 2 on
leftover conflict markers. Against a tree (`diff HEAD`), an unmerged path's
worktree file is compared like any other; against the index (`diff
--cached`), a patch names it as `* Unmerged path <path>`. Diffstat outputs
(`--stat`, `--numstat`, `--shortstat`) report unmerged paths (`| Unmerged`,
`0\t0\t<path>`, plus stage-2-vs-worktree stats for index-to-worktree diffs) and
gitlink commit changes, as well as first-parent statistics for combined merge
diffs. Raw listings of unmerged paths against the index or worktree remain
refused. Combined merge-commit patches (`--cc` and `-c`) support added,
deleted, mode-changed, symlink, gitlink, and binary files (`new file mode`,
`deleted file mode`, `mode ...`, `Binary files differ`). Combined name listings
include these paths when they differ from every parent. Repeated lines can
align differently from C Git.

## Bisect modes and replay (PWR-553)

A no-checkout session writes `BISECT_HEAD` with the start HEAD and then each
candidate; reset removes it and leaves HEAD where it was. `bisect run` in a
no-checkout session runs the program in the current worktree; the program
reads the candidate from `BISECT_HEAD`. With a pathspec, a commit is tested
only if it changes a selected path relative to a parent; a merge that keeps
the selected paths as one parent had them follows only that parent, as
Git's default history simplification does. A `start` whose pathspec leaves
no commit to test prints `No testable commit found.` and exits 4 without
recording a session; a later mark that empties the range keeps the session
and also exits 4.

`bisect replay <file>` accepts the lines `bisect log` writes: comments, one
`git bisect start` line and marks of the form `git bisect <term> <revision>`.
Words may be single-quoted with Git's `'\''` escape or bare. rgit parses the
whole file and resolves every revision before writing, refusing unknown
directives, shell syntax, a missing or repeated `start`, marks without
exactly one revision and unknown terms. C Git resets an active session
first and stops partway through a bad script; rgit refuses to replay over an
active session. Like Git, replay chooses a candidate after the start and
after the last mark only.

Each transition, including no-checkout and path-limited ones, uses the
bisect journal described above, so failpoint and native APFS gates cover the
same publication order.

## Patch mail series

`mailsplit -o<directory> [--keep-cr] [-b] [<mbox>...]` splits ctime-style
mbox records into numbered files starting at 0001 in an existing directory.
The envelope is included. Use `-b` for input without an envelope.
Existing outputs are never overwritten. `mailinfo [--scissors] <msg> <patch>`
reads single-part UTF-8 patch mail from stdin, prints the decoded author,
email, subject and date when present, and writes the log body and patch
separately. A message without a diff produces an empty patch file.
The same header and transfer decoding rules apply to `am`. Each output file
is published atomically. Earlier files remain if a later publication fails.

`format-patch` numbers a series automatically (`-n`/`-N` and
`format.numbered` override), writes `v<n>-` file names and `[PATCH v<n>]`
subjects for `-v`, honors `--subject-prefix`, `--rfc` and
`format.subjectPrefix`, and folds long ASCII subjects and RFC 2047 `Q`
encoded headers as Git does. File names keep Git's sanitized slugs under 64
bytes. `--cover-letter` writes Git's template with a shortlog (wrapped at 72
columns), combined diffstat and summary. Threading follows Git:
`--thread`/`format.thread` emits `Message-ID` headers of the form
`<commit.timestamp.git.committer-email>`, shallow threads reply to the cover
letter, the `--in-reply-to` message or the first patch, and deep threads to
the previous message with accumulated `References`. `--base` appends
`base-commit` and stable `prerequisite-patch-id` lines to the cover letter or
first patch. `--base=auto`, `format.useAutoBase=true` and
`format.useAutoBase=whenAble` take the merge base of the current branch's
upstream and the series tip; it must precede the first patch and must not be
one of the patches. Without an upstream, `--base=auto` fails with Git's
`failed to get upstream` message; `whenAble` omits the lines instead. The
last `--base` or `--no-base` wins, and an invalid `format.useAutoBase` is an
error even when the command line overrides it. Diffstats include Git's create,
delete, mode and rename summary lines, and index lines use unique
abbreviations. Bodies are not `>From`-quoted. rgit's default signature is
`rgit <version>`; `--signature`, `--no-signature` and `format.signature`
replace it. The legacy `-n <count>` spelling remains a count.

`am --whitespace=fix` (or `strip`) corrects added lines using the
`apply` whitespace rules. A patch that becomes empty after correction still
produces a commit. `error` and `error-all` stop replay with a single diagnostic
for the offending patch. `nowarn` preserves the added bytes. The session
retains the selected action across stops.

For single-part `text/plain; format=flowed` mail, `am` warns about possible
whitespace loss. After transfer decoding it removes one stuffing space and
joins soft-wrapped lines in the message and diff, retaining the joining space
unless `delsp=yes` is set. The signature separator stays on its own line.

`am` drops each CR before LF while splitting the mailbox unless `--keep-cr`
or `am.keepcr` is set, cleans messages like Git's `stripspace`, and applies
in-body `From:`, `Subject:` and `Date:` lines. `--scissors` drops the body up
to the last scissors line (a dash run of at least eight columns with a `>8`,
`8<`, `>%` or `%<` mark). `-m`/`am.messageid` appends the `Message-ID`
header, and `-s` the committer's `Signed-off-by` trailer. A mail without a
diff stops by default; `--empty=drop` skips it, `--empty=keep` records an
empty commit and `--allow-empty` records a stopped empty patch. As in Git,
`--empty` applies to the invocation that meets the patch. `-3`/`am.threeway`
rebuilds the preimage from the abbreviated blob IDs on each `index` line when
a patch does not apply, applies it there and merges the result into HEAD.
A conflict records the stopped session before it publishes stages 1-3 and
the marked worktree through the apply journal, then exits 128; resolve with
`add` and `--continue`, or leave with `--skip`/`--abort`, which restore the
conflicted paths. Recorded options (`-3`, `--keep-cr`, `--scissors`, `-s`,
`-m`) carry over to resumed sessions. On reftable, HEAD is pinned to the
replayed branch and checked under the stack lock, like the files backend.
The session directory includes Git's `applying` marker so C Git reports an am
session.

## Upstream matrix batch 2 (PWR-598)

These behaviors were found or confirmed by the clean-room audit in
[upstream-test-matrix.md](upstream-test-matrix.md).

- **Reset on an unborn branch.** `reset`, `--mixed` and `--hard` reset to the
  empty tree, as in Git: the index is emptied, `--hard` removes the tracked
  files, and the branch stays unborn with no `ORIG_HEAD`. `--soft` changes
  nothing. HEAD is held but never written. Path resets can unstage selected
  additions. `reset --keep` requires an existing HEAD.
- **Empty directories after checkout.** Reset, switch and checkout prune
  emptied parents while preserving the invocation directory.
- **Discovery inside a submodule.** A Git directory whose `core.worktree`
  resolves, relative to that directory, to the very checkout discovery
  entered through is admitted. This is how `git submodule` records a
  submodule's checkout. A different `core.worktree` is permitted for
  `rev-parse` and `repo info` layout queries.
- **`.gitmodules` checks in fsck.** Errors exit 1 with Git's message IDs:
  `gitmodulesName` (an empty name or a `..` component under `/` or `\`),
  `gitmodulesPath` (a path starting with `-`), `gitmodulesUrl` (a URL starting
  with `-`, or a relative or HTTP(S)/FTP(S) URL that decodes to a line break),
  `gitmodulesUpdate` (an `update` command starting with `!`),
  `gitmodulesSymlink` and `gitmodulesBlob`. An unparsable blob is the warning
  `gitmodulesParse`. NTFS and HFS spellings of `.gitmodules` other than ASCII
  case variants are not recognized.
- **Incoming object checks.** When `fetch.fsckObjects` (or, when unset,
  `transfer.fsckObjects`) is enabled, `fetch`, `pull` and `clone` run strict
  incoming object validation inside quarantine before any pack, index, ref or
  `FETCH_HEAD` entry is published: malformed commit/tag headers and identities,
  zero-padded or bad tree filemodes, unsorted or duplicate tree entries,
  disallowed tree paths (`.git`, `.`, `..`, empty, `/`), and `.gitmodules`
  symlink, non-blob, name, path, URL, update and parse findings are checked in
  the existing quarantine pass without re-hashing objects. `fetch.fsck.<msg-id>`
  (`ignore`, `warn`, `error`) overrides per-message severity without falling
  back to `fsck.<msg-id>`, matching C Git; non-empty `fetch.fsck.skipList` is
  refused explicitly. `receive-pack` and local push still refuse unsupported
  `receive.*` and `transfer.*` configuration.
- **`merge --abort`, `cherry-pick --abort` and `revert --abort`** keep unstaged
  edits to paths whose index entry already matches the restored tree, as
  `git reset --merge` does. An unstaged edit to a path the operation changed
  refuses the abort before anything is written. `rebase --abort` still
  restores every path.
- **Local push reflogs.** A local push records Git's `push` reflog line on
  the receiver for each updated reference, subject to the receiver's
  `core.logAllRefUpdates`, across both single-ref and atomic multi-reference
  pushes on files and reftable receivers (SHA-1 and SHA-256). Atomic multi-ref
  files pushes stage receiver reflogs via lock-then-rename under the held ref
  locks with fail-closed rollback before `packed-refs` publication.
- **fast-import.** `from 0000…` starts a commit without a parent, and resets a
  branch so that it is deleted unless a later commit recreates it.
  `--signed-commits=verbatim` (the default), `warn-verbatim`, `strip`,
  `warn-strip` and `abort` handle `gpgsig <hash-algo> <format>` headers as Git
  does: kept signatures are stored SHA-1 first after any `encoding`, each
  payload line continued with a space; a repeated algorithm keeps the first
  signature with Git's warning. Warnings that precede a fatal error are not
  printed. rgit always keeps imported objects in one pack, where Git unpacks
  an import below `fastimport.unpackLimit` (100 by default); compression
  settings do not change the stored objects' readability. The `N`
  (notemodify) command is refused before any publication.
- **fast-export** always marks annotated tags, as Git's `--mark-tags` does,
  so nested tags export; Git without that option refuses them.
  `--anonymize` and `--signed-commits` are refused.
- **merge-base `--all`** lists the bases by object ID; Git lists them newest
  first.
- **Protocol v2 server.** `upload-pack` advertises `ref-in-want` when
  `uploadpack.allowRefInWant` is true, resolves `want-ref` against visible refs
  (honoring `transfer.hideRefs` and `uploadpack.hideRefs` with `!` negation and
  fail-closed refname validation), emits sorted `wanted-refs` before `packfile`,
  and rejects disabled, unknown, hidden or duplicate `want-ref` lines before
  any response section. `uploadpack.advertisePromisorRemote` /
  `promisor.advertise` remain opt-in. Malformed packet lengths, unknown
  commands, arguments without a delimiter, unknown arguments, a client
  response-end packet and unknown wants fail before any response.
- **Octopus merge replay, history edits, stash conflict commits, and combined patch IDs (PWR-779).**
  - `rebase --rebase-merges` supports multi-parent octopus merge instructions
    (`merge -C/-c <commit> <label1> <label2> ...`), sequentially merging all
    additional parents and refusing cleanly on conflict without mutating
    worktree, index, refs, or journal.
  - `log --remerge-diff` and `show --remerge-diff` sequentially re-merge
    3+-parent octopus commits strictly in memory without writing loose objects.
  - `rgit history squash <commit> [--ref-action=branches|head] [-m <msg>]`
    squashes a non-root commit into its first parent and replays linear
    descendants, updating sibling branches pointing into the rewritten range
    when `--ref-action=branches` is passed. `rgit history split` supports
    non-interactive pathspecs and 1-based hunk selections (`--hunks 1,3`,
    `--hunks 1-2`, `--hunks <path>:1`).
  - `stash apply` and `stash pop` three-way merge diverged committed changes
    into the worktree and record unmerged stages 1/2/3 on conflict while
    retaining the stash entry; once resolved and staged with `rgit add`,
    `rgit commit` finalizes the commit cleanly.
  - `rgit patch-id [--stable|--unstable|--verbatim]` hashes Git `diff --cc`
    and `diff --combined` unified merge patches while preserving multi-column
    prefix bytes so differing parent columns never collide.

## Native replay, last-modified, annotate, and standalone plumbing (PWR-776)

- **`rgit replay (--onto <newbase> | --advance <branch>) [--contained] [--ref-action=update|print] <revision-range>...`**
  Replays linear commit ranges purely in memory without touching any worktree or
  index (safe in bare repositories) across SHA-1 and SHA-256 and both `files`
  and `reftable` reference backends. Preserves original `author`, `encoding`,
  and message, strips signatures on rewritten commits, reuses commits whose
  parent does not move, keeps originally-empty commits, and drops commits whose
  changes are already present on the new base. `--ref-action=print` (the default
  when omitted) emits `update <refname> <new-oid> <old-oid>` lines on stdout
  without mutating refs; `--ref-action=update` atomically publishes all updated
  refs under ADR-0003 compare-and-swap locks. Merge commits in the range are
  refused before any write, and tree-merge conflicts exit 1 without mutating any
  ref.
- **`rgit last-modified [-r|--recursive] [-t|--show-trees] [--max-depth=<n>] [-z] [<revision>] [--] [<pathspec>...]`**
  Resolves the last-modifying commit for each selected entry in the target tree,
  pruning unchanged subtrees and stopping as soon as every active path is
  resolved. Supports merges (TREESAME simplification), bounded revision ranges
  (prefixing boundary-resolved entries with `^`), trailing-slash directory
  pathspecs, and NUL-delimited `-z` output. With `-t`, forced ancestor
  directories appear even at `--max-depth=0`. Changed-path filters can
  skip history unchanged under the active paths' common prefix (PWR-1157).
- **`rgit annotate`**
  Delegates to native `blame` in Git's compatibility tabular format
  (`<abbrev>\t(<author>\t<date>\t<lineno>)<line>`) with option parity (`-L`,
  `-s`, `-w`, `-M`, `-C`, `--porcelain`, `--reverse`, `--contents`, `-e`, `-l`,
  `-t`, `--abbrev`).
- **Standalone plumbing commands:**
  - `rgit prune-packed [-n|--dry-run] [-q|--quiet]`: removes loose objects
    already stored in packfiles (and empty fanout directories) under ADR-0004
    anchored `fsx` and the maintenance lock, refusing `extensions.preciousObjects`.
  - `rgit show-index [--object-format=sha1|sha256]`: reads a pack `.idx` v2
    stream from stdin with full bounds and checksum validation, emitting
    `<offset> <oid> (<crc32>)` lines inside or outside a repository.
  - `rgit unpack-file <blob>`: writes a blob's raw contents to a unique
    `.merge_file_XXXXXX` file in the invocation (`-C`) directory and prints its
    filename.
  - `rgit get-tar-commit-id`: reads a tar archive from stdin, extracts a 40- or
    64-hex commit OID from the PAX global header `comment=` record, prints
    `<oid>\n` and exits 0 (or exits 1 when absent or not a tar).
  - `rgit init-db`: compatibility alias for native `rgit init` with full flag
    parity; refuses reinitialization of an existing repository.

## Maintenance clients (PWR-856)

- `config --remove-section` removes every matching header and setting from
  the selected file. Section names fold ASCII case. Subsections match exactly.
  Absent sections exit 128.
- `branch -f` creates or resets a branch unless checked out. Safe deletion
  accepts ancestry from HEAD or the configured upstream. This inclusive rule
  can accept a HEAD-only merge when C Git gives priority to an upstream.
- Push ignores dangling `refs/remotes/<remote>/HEAD` aliases when computing
  local tips. Other malformed refs and missing direct targets remain errors.
- The fast-forward preflight supports `rev-parse --revs-only HEAD
  --symbolic-full-name HEAD --`. Fetch accepts newline-separated refspecs
  with `--stdin`. The atomic form is limited to a single explicit remote
  tracking destination with `--refmap= --no-tags --no-write-fetch-head`
  and pruning disabled. A pinned object must be an advertised tip.
  The progress flags on fetch and merge do not enable a progress meter.
- `worktree add --[no-]reflink` overrides checkout configuration for creation.
  `worktree reflink [-n] [--porcelain [-z]]` limits verified replacements to
  this checkout. NUL mode ends fields with NUL and records with an extra NUL.
  Private allocation is reported when APFS supplies it, otherwise unknown.
- SSH signing refuses a bare literal public key or an external SSH signing
  program. Use a private key path or the supported `key::` agent form.

In PwrGit's stale commit-graph recovery fixtures, both single commit-graph
files and split commit-graph chains that still name a pruned unreachable parent
reachable from an unexpired unreachable commit cause `rgit gc` (when pruning is
active and `core.commitGraph` is not disabled) to fail with exit 128 and
`fatal: unable to read <oid>`, matching C Git so callers enter their
`commit-graph verify` + `commit-graph write --reachable` repair path cleanly.

### Maintenance parity (`commit-graph write` & `repack`, PWR-993)

- **`rgit commit-graph write`** supports `--reachable`, `--stdin-packs`,
  `--stdin-commits`, default all-packs mode (when none of the three input
  selectors is given), and `--append`, in combination with `--split[=merge|no-merge|replace]`,
  `--changed-paths`, `--size-multiple`, and `--max-commits` across SHA-1 and
  SHA-256. Mutually exclusive selectors fail with Git's `use at most one of
  --reachable, --stdin-commits, or --stdin-packs` diagnostic.
- **`rgit repack`** supports `-f` / `--no-reuse-delta`, `--max-pack-size=<n>`
  (with optional `k`/`m`/`g` suffix, `pack.packSizeLimit` fallback, 1 MiB
  minimum clamp with warning, and oversized single-object packs), repeatable
  `--keep-pack=<pack-name>` (`.pack` or `.idx`), and `--[no-]pack-kept-objects`.
  Permanently pinned packs are preserved without repacking their objects (`.keep`
  packs include their objects when `--pack-kept-objects` is given or implicitly
  for single-pack `-b` bitmaps without `--write-midx`). Split repacks use the
  hierarchical planner with depth-0 base promotion across pack boundaries so
  every split pack is self-contained with zero cross-pack `OFS_DELTA`
  references; split repacks disable single-pack `-b` bitmaps without
  `--write-midx` and support multi-pack bitmaps with `-m -b`.
  Configuration keys `pack.threads` (`0`/unset = `min(8, available_parallelism)`),
  `repack.plannerMemoryLimit` (default `2 GiB`, `k`/`m`/`g` suffixes, `0` =
  unlimited), `pack.windowMemory` (`0`/unset = unlimited),
  `rgit.repackPlanner` (`auto` | `hierarchical` | `legacy`, default `auto`,
  case-insensitive), and `rgit.repackAutoBloatMinBytes` (default `16 MiB`,
  `k`/`m`/`g` suffixes, `0` = ratio-only check with no size floor) honor CLI
  `-c` overrides and fail closed before any write on invalid values; output
  `.pack`, `.idx`, and `.rev` bytes are deterministic across thread counts
  ([ADR-0012](decisions/0012-packfile-v2-hierarchical-delta.md)). Under
  `rgit.repackPlanner=auto`, ordinary full repacks (`repack -a -d` /
  `gc --no-detach`) run a zero-inflation header-only `O(packs)` bloat pre-check
  over eligible packs (excluding `.keep`, `--keep-pack`, `--keep-largest-pack`,
  and cruft `.mtimes` packs) before pack retention and auto-promote bloated
  packs (`>= 64 MiB` bloated bytes or `>= 10%` of eligible pack bytes when
  eligible bytes `>= 16 MiB`, scaling `4×` with `rgit.repackAutoBloatMinBytes`)
  to deterministic hierarchical recomputation while keeping healthy,
  incompressible-media, and repeated post-repack runs on the fast retention /
  verified-reuse path.

### Local fork synchronization (PWR-884)

`fetch --multiple` reports each remote on stdout unless quiet or porcelain
output was requested. Batch update details go to stderr. `push --progress`
accepts an explicit lease and sends successful ref reports to stderr.
Neither operation produces a percentage meter.

For a single target, `merge --ff-only --progress` prints the updating range,
fast-forward message and diffstat with summary. `--no-stat` and
`merge.stat=false` suppress the statistics. The default large diff rename
search pairs exact moves, then checks unambiguous basenames when the remaining
source and destination product exceeds one million. For local full-ID
fast-forwards the CLI can prepare statistics while the merge runs. It
uses them only after success and only for the resulting HEAD.

Default Myers statistics count common lines with a bounded bidirectional
search. Frequent lines surrounded by unmatched records can be discarded.
The patch renderer uses a separate alignment. A comparison over 32 MiB
or beyond the search budget falls back to that alignment. Large or
ambiguous edits can still produce counts that differ from C Git.

Run `python3 scripts/bench_sync_fork.py /path/to/t3code target/release/rgit`
under the benchmark CPU reservation on a POSIX host. Use a clean self-contained
checkout with both pinned commits and the fork's remote tracking refs. The
script seeds private copies of the object database, maps the tracking branches
back to bare remote heads and pins the two main branches. Both remotes already
have the incoming objects. This measures local synchronization with warm
object stores, including a no-op fetch. It excludes network transfer.

Each process reports wall and CPU milliseconds and peak resident MiB from
`wait4`. Totals sum command times and take the largest peak. Fixture setup,
worktree hashing and strict C Git fsck are outside the timed commands. The
comparison checks raw stdout, worktree contents and modes, logical stage
entries (excluding checkout-specific inode and timestamp data), and direct
and symbolic refs. Any mismatch fails the replay.

## Native `scalar`, `help`, and `url-parse` (PWR-996)

- **`rgit scalar`** implements `clone`, `list`, `register`, `unregister`,
  `reconfigure`, `diagnose`, `delete`, `run`, `version`, and `help` with
  leading `-C <dir>` and `-c <key>=<value>` overrides.
  - `scalar clone` creates `<enlistment>/src` by default (or `<enlistment>`
    with `--no-src`), initializes cone sparse-checkout unless `--full-clone`,
    applies recommended monorepo settings (`core.fsmonitor = false` per
    ADR-0006/ADR-0007 so native transport/prefetch stays admitted without an
    external fsmonitor daemon, `core.untrackedCache = true`,
    `feature.manyFiles = true`, `index.threads = true`, `index.version = 4`,
    `index.skipHash = true`, `pack.useBitmaps = false`, etc.) in one locked
    repository config update, and registers the canonicalized worktree path in
    global `scalar.repo` via lock-then-rename CAS.
  - `--maintenance=enabled|disabled` and `reconfigure --maintenance=enable|disable|keep`
    update global `maintenance.repo` only; rgit never installs or invokes OS
    background schedulers (`cron`, `launchd`, `systemd`, `schtasks`) per ADR-0007.
  - `scalar delete <enlistment>` fails closed if the target is a symlink
    (including trailing-slash symlink spellings), missing, not an enlistment,
    or contains the current working directory. It never auto-ascends to a
    parent directory when deleting a standalone repository named `src`, and
    removes the enlistment exclusively through handle-anchored `fsx::Anchor`
    operations without descending through symlinks.
  - `scalar register`, `reconfigure`, `diagnose`, and `run` enforce repository
    ownership and `safe.directory` / `safe.bareRepository` admission before
    reading or modifying repository state.
  - `scalar clone --no-tags` omits local tag refs and persists
    `remote.origin.tagOpt = --no-tags` for subsequent fetches.
  - `scalar run <task>` executes native `rgit-core` maintenance tasks
    (`config`, `commit-graph`, `loose-objects`, `incremental-repack`/`pack-files`,
    `pack-refs`, `prefetch`/`fetch`, `all`).
  - Crash-cut failpoints (`--features failpoints`): `scalar.clone-before-config`,
    `scalar.clone-before-register`, `scalar.register-before-publish`,
    `scalar.unregister-before-publish`, `scalar.reconfigure-before-write`,
    `scalar.delete-before-unregister`, `scalar.delete-before-remove`.
- **`rgit help`** provides native top-level usage, categorized `-a`/`--all`
  command listings aligned with `list-cmds` (including `--[no-]verbose` and
  `--[no-]aliases`), `-g`/`--guides` plus built-in concept guides (`attributes`,
  `glossary`, `ignore`, `pathspec`, `revisions`, `rgit-compatibility`,
  `workflows`), `-c`/`--config` sorted configuration keys,
  `--user-interfaces`, `--developer-interfaces`, and per-command help for every
  built-in command. External viewers (`-m`/`--man`, `-w`/`--web`, `-i`/`--info`)
  are explicitly refused per ADR-0007.
- **`rgit url-parse`** validates explicit `scheme://` and SCP-like
  `[user@]host:path` URLs and extracts normalized `scheme`, `user`, `password`,
  `host`, `port`, and `path` components via `-c`/`--component` (cleared by
  `--no-component`), matching black-box C Git 2.56.0 exit codes, stdout, and
  error classifications byte-for-byte.

## Large-repository scale limits and DoS threat model

To support real-world large repositories and mirrors (such as `qwen-code`,
`openclaw`, and `winget-pkgs`) without weakening denial-of-service defenses on
parsed metadata or incurring full-object RAM spikes:

- **Kind-aware object size limits (SHA-1 and SHA-256)**:
  - Structured metadata objects (`Commit`, `Tree`, `Tag`) and delta instruction
    streams remain strictly capped at **64 MiB** (`OBJECT_LIMIT`, 65 MiB
    compressed) across loose reads, pack header parsing, pack delta
    reconstruction, pack ingestion, and `fsck`. A malicious oversized commit,
    tree, tag, or delta instruction stream is rejected at header parse time
    before payload allocation.
  - `Blob` objects are supported up to **256 MiB** (`BLOB_OBJECT_LIMIT`,
    257 MiB compressed), accommodating GitHub's 100 MiB blob cap and larger
    historical blobs while keeping `MAX_PACK_OBJECTS × BLOB_OBJECT_LIMIT`
    well within `u64`.
- **O(1)-buffer streaming verification and raw-copy for oversized blobs**:
  - During `repack` (both hierarchical planning and verified dense reuse),
    pack verification, and pack ingestion (`index_received`), non-delta blobs
    above `16 MiB` (and verified blobs `>= 1 MiB` during pack verification)
    stream through bounded **64 KiB** inflate + SHA-1 (`sha1dc`) / SHA-256
    OID + CRC32 + exact length + zero-trailing verification
    (`verify_object_id_streaming`) and stream raw compressed payloads directly
    into the output pack without buffering the full compressed or inflated
    object in RAM.
  - Any 1-bit flip, forged CRC with mismatched OID, size header mismatch,
    truncated zlib stream, trailing garbage byte, or `> 256 MiB` blob fails
    closed before pack publication, preserving `pack.threads=1 == pack.threads=N`
    byte-identical determinism.
- **Aligned tree-entry limits across `clone`, `switch`, and `reset`**:
  - `clone`, `switch`/`checkout`, and `reset` all share a single
    `TREE_ENTRY_LIMIT` of **4,000,000** entries (and `INDEX_LIMIT` of
    **512 MiB** of cumulative path bytes, max tree depth **128**), failing
    closed at `limit + 1` on both flat and nested trees so any repository
    accepted by `rgit clone` can also be switched and reset.
- **Large-mirror reference and transport control limits**:
  - Local reference enumeration and `packed-refs` parsing support up to
    **1,000,000** references (`REF_COUNT_LIMIT`) and **128 MiB**
    (`PACKED_REFS_LIMIT`), with bounded upfront row hints and linear `O(n)`
    parsing.
  - Wire protocol advertisements and control sections (`wire::MAX_REFS =
    1,000,000`, `wire::MAX_CONTROL_BYTES = 128 MiB`) fail closed at
    `limit + 1` before allocating additional lines.
- **Large-monorepo pack count and positional pack/MIDX limits (Chromium scale)**:
  - Repositories with hundreds to thousands of packfiles (such as blobless
    partial clones accumulating promisor packs before repack) are supported up
    to **4,096** packs (`PACK_LIMIT = 4_096`) across ODB discovery, MIDX
    parsing, bitmap/local-clone/repack helpers, and `cat-file` streaming.
    Concurrently open `.pack` and `PointIndex` file descriptors remain bounded
    at `OPEN_PACK_LIMIT = 96` (clamped by `RLIMIT_NOFILE / 8`) via per-catalog
    LRU eviction so large pack counts cannot exhaust process descriptors.
  - Positional pack indexes (`PointIndex`), positional multi-pack indexes
    (`PointMidx`, used for multi-pack or incremental MIDX layers `>= 1 MiB`),
    streaming ID scans, and `count-objects` support up to **2^29**
    (`536,870,912`, `MAX_POSITIONAL_PACK_OBJECTS`) objects per index and up to
    **32 GiB** (`MAX_POSITIONAL_INDEX_BYTES`) of cumulative index files using
    bounded 64 KiB page caches and `O(log n)` interpolation/binary search with
    full 64-bit large-offset (`LOFF`) support.
  - Full in-memory table parsers (`Index::parse`, `Midx::parse`, bitmaps, and
    quarantine/repack full-inventory loaders) keep the **16,777,216**
    (`MAX_PACK_OBJECTS`) cap so unbounded heap tables are never allocated on
    malformed or massive inputs.
  - When a MIDX is present, `Catalog` searches uncovered pack slots only
    (`probe_order = midx_covered_slots..slots.len()`), avoiding redundant
    per-pack `.idx` probes on misses; when no MIDX is present and more than 4
    uncovered packs exist, `open_points` orders `probe_order` by descending
    `.idx` size so large base packs hit on the first probe ahead of small
    promisor packs.

## Wave 22 performance and interoperability notes (PWR-1303..PWR-1308)

- **History, path-log, combined diff, topo, merge-base, and describe (`PWR-1303`, `PWR-1304`)**:
  - Commit-graph lookups use parallel suffix promotion, OIDL interpolation
    search, and a bounded CDAT cache without changing commit-graph checksum or
    generation validation rules.
  - `describe --tags` defers lightweight graph tag loading until needed and
    uses adaptive BitSet reachability lookups while preserving exact Git tag
    selection and tie-breaking.
  - Combined diffs share tree caches across work-stealing batches and batch
    mixed revision ranges; `merge-tree`, `rev-list`, and path-filtered `log`
    tighten unchanged-subtree checks while keeping bit-identical output across
    SHA-1 and SHA-256.
- **Worktree status, cached diff, `write-tree`, `sparse-checkout`, and `blame` (`PWR-1305`, `PWR-1306`)**:
  - `status --no-ahead-behind` skips commit-graph divergence walks; default
    `status` overlaps branch ahead/behind computation with worktree stat scans.
  - `diff --cached` repairs partial cache-tree metadata in memory, reuses
    cached diff objects, and targets attribute lookups to affected paths.
  - `write-tree` binds cache-tree entries on a stack without redundant cold
    checks and overlaps blob verification with tree construction.
  - `sparse-checkout set` uses non-racy index stat verification on non-macOS
    when no conversion, filter, or attributes rules apply, while retaining full
    content and APFS generation verification on macOS and whenever conversion,
    dirty, or racy files exist. Sparse-index collapse uses pack-aware parallel
    tree lookups.
  - `blame` prefetches blobs in parallel, bypasses zero-overlap hunks cleanly,
    and uses lazy Bloom-filtered tree probes without altering line attribution.
- **`fast-import`, `fast-export`, `repack`, MIDX bitmaps, `cat-file --batch-check`, and `count-objects` (`PWR-1307`)**:
  - `fast-import` streams newly created objects directly into a single
    quarantined packfile and publishes atomically via lock-then-rename (zero
    loose objects; malformed or truncated streams leave refs and
    `objects/pack` untouched).
  - `fast-export --all` emits canonical deterministic mark and ref ordering
    that re-imports to 100% bit-identical OIDs and refs across SHA-1 and
    SHA-256.
  - Verified single-pack and MIDX bitmap `pack-objects --stdout` bypass
    double-buffering in `Spool` only after `records_end` and pack checksum
    verification (`REQ-PERF-965`).
  - `cat-file --batch-check` caches shared delta bases via a bounded LRU and
    skips hex scanning when no promisor remotes are configured.
  - `count-objects -v` single-reads `.idx` OID tables `<= 4 MiB` (when
    `>= 32` loose objects exist) and parallelizes loose fanout scans (up to 4
    threads on Unix).
- **Files ref contention, `for-each-ref --count`, reftable, and clone RSS (`PWR-1308`)**:
  - `files`-backend `update-ref` and `refs update` scope `.git/HEAD.lock` to
    transactions touching `HEAD`, its symbolic target, an alias chain through
    `HEAD`, or an `expected_head` guard (matching Git 2.56.1 and eliminating
    spurious `HEAD.lock` contention while preserving ADR-0003 lock-then-rename
    CAS and `core.filesRefLockTimeout`/`core.packedRefsTimeout`).
  - `for-each-ref --count` short-circuits sorted `packed-refs` and loose ref
    walks in exact byte order without duplicate `packed-refs` scans.
  - `rev-list --all` without `--exclude` streams and deduplicates tip OIDs
    without per-ref name allocation, and reftable streaming decode avoids
    redundant copies.
  - Fresh clone checkout bounds verified blob buffers to 4 MiB (streaming
    blobs `> 4 MiB`), `SelfContainedValidator` uses compact hash-specialized
    256-entry slabs, and plain `http://` skips initializing `rustls`/`ring`.

## Tree-expansion and write-size bomb guard

`rgit` enables a 3-layer defense by default against pathological Git tree-DAG
bombs (such as exponentially expanding shared-subtree repositories) and
decompression/write-size bombs (such as zlib bombs whose projected checkout
exceeds disk space or safe write limits). Every refusal returns a typed
`Error::BombGuard` (CLI exit 128) naming the limit hit, the observed or
estimated value, and the explicit override:

1. **Logical tree-entry cap** (`rgit.bombGuardMaxEntries`, default
   `4000000`; CLI `--bomb-guard-max-entries=<n>`):
   Protects recursive tree walkers (`ls-tree -r`, `status`, `checkout`,
   `switch`, `clone`, `reset`, `restore`, `read-tree`, `archive`, `diff`,
   `diff-tree`, `grep <tree-ish>`, `merge-tree`, `sparse-checkout`, and
   history-filter walks). Normal non-DAG repositories incur zero extra tree
   reads; on repeated tree OIDs (DAG sharing), an iterative post-order
   memoized `O(unique_trees)` saturating count refuses runaway expansion before
   allocating or walking the expanded tree. Cheap commit/object inspection
   (`clone --no-checkout`, `log`, `rev-list HEAD`, `cat-file -p HEAD`) remains
   unaffected.
2. **Projected write-byte cap & destination free-space preflight**
   (`rgit.bombGuardMaxWriteBytes`, default `32G`; CLI
   `--bomb-guard-max-write-bytes=<size>`; `rgit.bombGuardCheckFreeSpace`,
   default `true`):
   Before creating the first file on `clone`, `checkout`, `switch`, `reset`,
   `restore`, `read-tree -u`, `checkout-index`, `worktree add`, `merge`,
   `stash apply/pop`, or `archive`, deduplicated header-only ODB lookups
   estimate total uncompressed write bytes (zero blob inflation) and refuse
   when the projected write exceeds available destination free disk space (via
   `fstatvfs` on Unix / `GetDiskFreeSpaceExW` on Windows, retaining a small
   headroom reserve) or exceeds `rgit.bombGuardMaxWriteBytes`.
3. **In-process backstop** (`rgit.bombGuardMemoryLimit`, optional; default
   auto-derived from Linux cgroup/RAM at 85% `RLIMIT_AS` in the `rgit` CLI
   binary, plus live atomic streaming byte/entry counters and `try_reserve`
   checks in walkers and file writers):
   Ensures that even a bad estimate or unsafe override terminates cleanly
   in-process rather than triggering the OS OOM killer.

### Overrides (UNSAFE on untrusted repositories)

- **Ordinary numeric override**: raise `rgit.bombGuardMaxEntries` or
  `rgit.bombGuardMaxWriteBytes` via `-c` / `git config` or global CLI flags
  `--bomb-guard-max-entries=<n>` and `--bomb-guard-max-write-bytes=<size>`.
  Setting either numeric cap to `0` removes that cap (UNSAFE).
- **Explicit unsafe bypass**: `--unsafe-disable-bomb-guard` or
  `-c rgit.bombGuard=false` disables Layers 1 and 2 (logical-entry, write-byte,
  and free-space checks) while keeping Layer 3's process memory backstop active
  unless `rgit.bombGuardMemoryLimit=0` is also set.
  `-c rgit.bombGuardCheckFreeSpace=false` disables only the destination
  free-space preflight (UNSAFE).

## Wave 23 LKML parity and performance notes (PWR-1309..PWR-1317)

- **`describe --debug` and `describe --contains` (`PWR-1313`)**:
  - `describe --debug` emits a Git-compatible stderr search trace (`searching to
    describe ...`, candidate rankings, and traversal counts).
  - `describe --contains` is accelerated via the commit-graph while preserving
    exact tag distance and tie-breaking rules.
- **`rev-list --bisect` / `--bisect-all` with pathspecs (`PWR-1309`)**:
  - Bisect weights are computed over parent-rewritten simplified history edges
    when pathspecs filter the commit graph, matching C Git's bisect selection
    and `--bisect-all` ordering.
- **`merge-base --octopus` (`PWR-1310`)**:
  - Uses generation- and level-pruned `WalkGraph` traversal with bounded ODB
    frontier fallback across SHA-1 and SHA-256.
- **Streaming graph-only `log --format` (`PWR-1317`)**:
  - Format strings that reference only commit-graph fields (`%H`, `%h`, `%T`,
    `%t`, `%P`, `%p`, `%ct`, `%m`) stream directly from `WalkGraph` without
    inflating interior commit objects (matching C Git), while verifying entry
    tips/exclusions against commit objects, checking generation recurrence and
    parent bounds, and requiring physical ODB presence (`covered`) for every
    emitted commit, boundary, and printed parent OID (see [ADR 0002](decisions/0002-compute-ancestry-from-decoded-parent-edges.md)).
- **`patch-id` whitespace parity (`PWR-1311`)**:
  - Strips only Git's four ASCII whitespace bytes (`0x09`, `0x0A`, `0x0D`,
    `0x20`) in `--stable` and `--unstable` modes, preserving vertical tab
    (`0x0B`) and form feed (`0x0C`) byte-for-byte with C Git.
- **Non-linear `format-patch` (`PWR-1312`)**:
  - Supports non-linear ranges (`rev-list --no-merges --reverse`), width-padded
    patch numbering (`[PATCH 01/47]`), empty commits, binary patches, and
    `--base` / prerequisite patch IDs across SHA-1 and SHA-256.
- **`request-pull` and `merge-tree -X` (`PWR-1314`)**:
  - `request-pull` emits the `tags/<name>` prefix and annotated tag body block
    with PGP/SSH signatures stripped.
  - `merge-tree --write-tree` accepts `-X` / `--strategy-option` (`ours`,
    `theirs`, `patience`, `histogram`, `diff-algorithm=*`, whitespace options,
    `renormalize`/`no-renormalize`, `no-renames`, `find-renames[=<n>]`,
    `rename-threshold=<n>`).
- **Rename detection, `diff --dirstat`, and `blame` (`PWR-1315`, `PWR-1316`)**:
  - Rename detection (`diff`/`log`/`show`) uses an exact CSR WAND 4-slot
    matcher with parallel ODB signature loading, preserving exact 4-slot
    tie-breaking and `R050` parity above 1,024 sources.
  - `diff` tree-to-tree walks and `--dirstat` aggregation run in parallel with
    zero-alloc directory accounting, and `blame` uses zero-interning parallel
    copy detection with a persistent tree batch pool.
- **`shortlog`, `cherry`, `for-each-ref`, and ref/pack floor (`PWR-1316`)**:
  - `shortlog` uses pack-ordered parallel commit reads, fast commit parsing,
    and cached mailmap resolution.
  - `cherry` uses a single symmetric-diff walk with commit-graph Bloom
    pre-filtering and parallel patch-id workers.
  - `for-each-ref` and ref/pack lookups use head/tail/window `packed-refs`
    caching, zero-ODB tag peeling, bounded `refname:short` disambiguation,
    windowed `mark_present`, gap-bounded clustered `.idx` reads, single-open
    pack directories, and lazy cold loose scans.

## Wave 24 megarepo cliffs, storage, and blame notes (PWR-1328..PWR-1331)

- **Unindexed path-limited `log` and combined diff (`PWR-1328`)**:
  - Unindexed `log -n N -- <pathspec>` streams via lazy priority-queue
    history simplification with shallow TREESAME checks, sorted-`.idx` path
    prefetch, single-read `CDAT` commit-graph walks, and parallel
    delta-cached tree scans while preserving exact Git revision ordering,
    full-hex raw formatting, and ADR-0003/ADR-0004/ADR-0005/Bomb Guard
    invariants.
  - Combined diffs (`-c` / `--cc`) batch tree levels in sorted `.idx` order
    and reuse walk context across commits with byte-identical output across
    SHA-1 and SHA-256.
- **Parallel `status` `lstat`, Linux `DirCache`, and distant `checkout` (`PWR-1329`)**:
  - Cold-I/O `status` and worktree `diff` run parallel chunked `lstat` and
    walk refreshes with a bounded Linux LRU `DirCache` and empty-directory
    pruning while preserving anchored `fsx` traversal (ADR-0004), APFS
    generation/unmap safety (ADR-0010, PWR-174), and Bomb Guard checks.
  - Distant `checkout` hoists worker sessions, opens ODB readers lazily, and
    retains post-confirm exact-metadata guards without weakening ADR-0003
    lock-then-rename durability or journal crash recovery.
- **Unindexed `rev-list`, bounded `.idx`/MIDX windowing, and graph walks (`PWR-1330`)**:
  - Positional pack and MIDX point lookups (`PointIndex`/`PointMidx`) use an
    adaptive bounded cache and 256 KiB pack windows, and unindexed
    `rev-list --count` uses sequential packed-commit scanning while
    preserving Chromium 18.87M-object / 604 MiB MIDX memory and FD bounds
    and failing closed on corrupt pack/index records.
  - `merge-base` and `merge-tree` eliminate redundant startup, seed-lookup,
    and `GDA2` generation-data reads without relaxing commit-graph
    validation.
- **`blame --ignore-revs-file` parity and unindexed acceleration (`PWR-1331`)**:
  - Preserves `git 2.56.1`'s explicit ignore-revs default (does not
    auto-load `.git-blame-ignore-revs` when `blame.ignoreRevsFile` is
    unset), while documenting black-box verified `git 2.98.0` auto-load
    behavior (worktree root + bare `HEAD` tree, disabled via
    `blame.ignoreRevsFile=`, `--no-ignore-revs-file`, or
    `--ignore-revs-file=""`).
  - Matches Git's two-pass fuzzy `--ignore-revs-file` hunk remapping across
    SHA-1 and SHA-256 (verified 100% byte-identical on `NixOS/nixpkgs`
    `all-packages.nix`) and accelerates unindexed `blame` history walks.
