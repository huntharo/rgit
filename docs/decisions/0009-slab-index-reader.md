# 0009. Slab index reader with concurrent verification

Status: experimental. [PWR-497](https://linear.app/pwrdrvr/issue/PWR-497).

## Context

The owned index reader (`inspection::decode_index`) builds an `IndexEntry`
with its own path allocation for every row. It also copies the `TREE`,
`UNTR` and `FSMN` payloads. On the 824,191-file `winget-pkgs`
[murder test case](../mega-repo-testing.md) the decoded index is several
times larger than its 124 MB file. With a filesystem monitor and the
untracked cache, `status` took 0.96 s and peaked at 624 MiB. C Git took
0.18 s and peaked at 353 MiB. Three serial steps dominated wall time.

- hashing the index;
- opening the pack to resolve `HEAD`;
- preparing the untracked cache.

## Decision

Read-only commands read the index through `store::index::IndexView`:

- **Layout.** The view keeps the file bytes as one `Vec<u8>` and one 12-byte
  row per entry: record offset, path offset and path length. A version 4
  index keeps its expanded paths in a second contiguous slab. Stat data,
  mode, ID and flags are decoded on demand from the record. `TREE`, `UNTR`
  and `FSMN` are borrowed slices of the file. The cache-tree, the parsed
  untracked cache and the tracked-directory set borrow from the view.
- **Same acceptance.** The view accepts exactly what the owned reader
  accepts. This covers header, count bounds, extended flags in version 2,
  version 4 prefix bounds, padding, extension signatures, split and sparse
  markers, (path, stage) order, modes, path rules, file/directory conflicts
  and `REUC` paths. Generated and mutated indexes of versions 2, 3 and 4
  are compared with the owned reader row for row. Path components already
  checked for the previous row's directory are not checked again. Sparse
  indexes use the owned reader, and split indexes
  (PWR-489) are combined with their verified `sharedindex.<oid>` there.
- **Concurrent verification.** For an index of 4 MiB or more, a helper
  thread decodes the index and publishes the view to a slot owned by the
  caller. A second helper hashes the published bytes. Meanwhile:
  - the first helper runs a pure analysis of the view: the cache-tree, and
    the untracked cache checked against the index's directories;
  - the calling thread resolves `HEAD` and opens the pack. That work never
    reads the index.

  Nothing derived from the index is returned unless its checksum matches. A
  checksum mismatch is reported before any structural error. Filesystem
  effects, configuration, the monitor and failpoints stay on the calling
  thread. If a helper cannot be spawned, the same work runs inline.
- **Diff.** Index-to-worktree diff borrows each row's path and builds owned
  rows for changes, conflicts and explicit copy searches. Tree-to-index diff
  merges sorted tree paths with borrowed index rows. Large unrestricted
  worktree diffs prefetch no-follow stats in windows of at most 8,192 rows
  using up to four workers. Stat and monitor matches are subject to
  [APFS generation checks](0010-apfs-mmap-detection.md). Remaining files
  undergo anchored content verification. Failpoints run in path order.
  With a sparse index, index-to-worktree diff without harder copy search
  can omit absent stage-zero skip-worktree directories. Status also
  reconstructs the staged root using the directory IDs and requires a
  match with HEAD. If a directory reappears, absence is uncertain or the
  required match fails, the owned reader expands the sparse entries.
- **Integrity unchanged.** The index and the pack keep their full
  collision-detecting checksums. The faster non-collision-detecting SHA-1
  in the dependency graph (ring) was slower than `sha1dc` on Apple silicon,
  so it is not used.

## Consequences

On `winget-pkgs` in the monitor configuration, `status` takes 0.29 s (from 0.97 s) and
peaks at 244 MiB (from 624 MiB), with output identical to C Git. See
[benchmarks](../benchmarks.md#slab-index-reader-pwr-497). The longest step
is now the pack checksum on the calling thread, which overlaps the index
checksum. Making either cheaper would change ODB integrity policy and needs
its own decision.

A view holds the index file in memory for the life of the command, as the
owned reader did. Analysis on a helper thread is wasted when the checksum
fails, which is rare. Writers still decode through the owned reader and
[ADR-0003](0003-local-write-lifecycle.md) is unchanged.
