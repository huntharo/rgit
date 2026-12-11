# 0008. Opt-in stat-cache trust for status

Status: experimental. [PWR-471](https://linear.app/pwrdrvr/issue/PWR-471).

## Context

By default `rgit status` hashes every tracked file. A writable shared
mapping can change a file's bytes without changing any field that `lstat`
reports, and the native APFS live and final-unmap gates rely on content
verification to see that write. On an 824,191-file worktree (the
`winget-pkgs` [murder test case](../mega-repo-testing.md)) full content
verification costs minutes. Before this change, status refused that
worktree at a fixed walk limit of 1,000,000 entries.

C Git trusts the index stat cache, its filesystem monitor and its untracked
cache. A large checkout is fast with C Git only when those features are
enabled.

## Decision

The default stays strict. Status reads tracked content unless the
repository-local setting `rgit.trustStatCache` is true. The native APFS
gates run against the default.

[ADR-0010](0010-apfs-mmap-detection.md) records the Darwin write-generation
probe and the evidence a default APFS shortcut would require.

With `rgit.trustStatCache=true`, status may skip work in three ways.
Each shortcut proves its result from recorded data or declines, and status
then falls back to reading.

1. **Stat data.** A stage-zero row is unchanged without opening the file
   when its recorded stat data matches the file and the row is not racily
   clean. A row is racily clean when its modification time is not older, in
   whole seconds, than the index. Status compares size, modification time
   and change time in seconds and nanoseconds, inode and device on Unix,
   and file type with the executable bit. On Windows the change time is the
   NTFS creation time, as Git for Windows records it, so an in-place
   rewrite does not change it. `core.trustctime=false` ignores the change
   time. `core.filemode=false` ignores the executable bit.
   `core.checkStat=minimal` compares only size and whole-second
   modification time. Intent-to-add, assume-unchanged, skip-worktree and
   conflicted rows always take the ordinary path.
2. **Filesystem monitor.** Status queries the builtin daemon or a v1/v2
   hook, as it already does for the dirty-path refresh. It accepts the
   reply only when it is precise and the index `FSMN` bitmap decodes for
   every row. A precise reply is not a full-scan `/` and is not malformed,
   late or untrusted. The bitmap marks rows that the last writer did not
   consider monitor-valid. A monitor-valid row whose path, and every
   directory above it, are absent from the reply is unchanged without a
   `stat`.
3. **Untracked cache.** In normal mode without `--ignored`, status reuses
   the `UNTR` extension when all of these hold:
   - Its identity matches this worktree's canonical path and operating
     system.
   - Its flags are those of normal mode.
   - It consulted no global excludes file. rgit reads none.
   - `info/exclude` matches.
   - Its listed directories are exactly the directories that hold index
     rows.

   Status rescans a directory again if any of these holds:
   - The monitor reported the directory or a path below it.
   - Without a monitor, the directory's recorded stat data no longer
     matches.
   - The directory was never marked valid.

   A changed `.gitignore` falls back to the full walk. Without a monitor,
   status checks every `.gitignore` that the cache recorded. With a
   monitor, it checks only those in rescanned directories.

C Git records an up-to-date tracked ignore file by its blob ID. It hashes
an untracked ignore file, and `info/exclude`, with one newline appended.
Black-box tests showed this. The comparison accepts either spelling of
the current bytes, because a trailing newline never changes the parsed
rules.

Status never writes the index. It refreshes no stat data, advances no
monitor token and updates no cache. A later C Git or rgit writer maintains
them. Monitor and cache data that cannot be proven current never hide a
change. They only skip work that the recorded data shows is unnecessary.

The following changes apply regardless of `rgit.trustStatCache` because
they are exact.

- **Cache-tree.** HEAD-to-index comparison skips each directory whose
  `TREE` node names HEAD's tree at that directory and covers exactly the
  plain stage-zero rows below it. Without a usable `TREE` extension, status
  hashes the index's trees in memory, as `write-tree` would, and reads
  HEAD's trees only where the IDs differ. Replaced trees are always read.
- **`-uno`.** Status lists no directories when untracked files are hidden.
- **Walk limit.** The untracked walk limit is 33,554,432 entries.

## Consequences

The opt-in accepts C Git's trade-off. Stat data cannot reveal a write
through a shared mapping, or another edit that leaves size, times and
inode unchanged. A monitor that misses an event hides that change. Both
cases match C Git's answer for the same index. The default remains strict,
and the APFS gates pass unchanged.

The racy check compares whole seconds, so an edit in the same second as
the index write is always read. Black-box tests showed that C Git does not
smudge such rows when it writes the index. A modification time at or after
the index time therefore never proves a row clean.

Stat checks compare nanoseconds wherever the index records them. C Git
builds that compare only seconds can trust a row that rgit reads. That
read is extra work, never a different answer about content.

The builtin daemon writes its reply and then closes the connection.
macOS refuses socket options on a connection whose peer has shut down. The
monitor client therefore tolerates `EINVAL` when it re-arms its read
deadline. A shut-down peer cannot block a read.

## Verification

- `crates/rgit-cli/tests/status_trust.rs` compares each shortcut with C Git
  run with `GIT_OPTIONAL_LOCKS=0`, so the caches grow stale exactly as
  they would between C Git refreshes. Failpoints show that a trusted row
  is never opened (`inspect.before-leaf-open`), that `-uno` and a current
  untracked cache never descend (`inspect.before-untracked-descend`), and
  that a daemon reply followed by an immediate close is used.
- Mutating the `EINVAL` tolerance, or treating stale cached directories as
  current, fails those tests.
- Unit tests cover strict `TREE` and `UNTR` parsing, including
  truncation, trailing data and malformed framing. A differential test
  checks the linear sorted index-path validation against the general
  validator.
