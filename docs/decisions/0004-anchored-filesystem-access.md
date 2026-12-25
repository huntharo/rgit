# 0004: Anchored filesystem access for write operations (PWR-194 contract)

Status: accepted for the PWR-194 hardening batch. Unix builds use the anchored
backend; Windows uses the legacy path backend (see Platform selection).
Applies to the experimental write slice (`init`, `add`, `commit`, reference
publication) only; read-only status/diff/inspection keep their documented
preflight model (PWR-196).

## Threat model

In scope: another process running as the same user modifies the worktree or
Git directory concurrently with an rgit write, by swapping an ancestor
directory for a symlink (or junction), swapping a leaf for a symlink, FIFO or
other file, replacing `.git/info/{exclude,attributes}`, or removing and
recreating a lock file. rgit must not read from, write to, publish into or
delete anything outside the policy root it intended, must not block
indefinitely, and must not publish or unlink another writer's lock.

Out of scope, and documented as such: the policy root path itself being
replaced before rgit opens it (the root is resolved once, following symlinks
as C Git does); hostile ownership or permissions; kernel/filesystem bugs;
power loss; read-only commands. No claim of a general hostile-filesystem
sandbox is made beyond what the tests below demonstrate.

## Platform selection

Backend selection is a compile-time platform choice, exposed as
`fsx::HARDENING`. Unix builds use the anchored backend (`Anchored`). Windows
and any other platform use the legacy path-based backend (`LegacyPath`),
which keeps the write behaviour shipped before this decision and claims no
anchoring. There is no runtime fallback: an anchored operation that cannot be
performed safely returns an error. Windows anchoring needs a safe
handle-relative rename/link primitive (`SetFileInformationByHandle` /
`NtSetInformationFile` rename and link classes with a root directory handle),
which no dependency in the tree provides. Two separate decisions follow:

1. Scope (this ADR, PWR-194): Unix hardening proceeds; shipped Windows
   `init`/`add`/`commit`/reference updates keep their pre-hardening
   behaviour through the deliberately selected legacy backend. Windows
   support is not withdrawn.
2. Windows anchoring (PWR-197): a safe handle-relative rename/link wrapper is
   proposed and reviewed on its own; until then Windows claims no anchored
   guarantee. A missing wrapper in today's dependency tree is a blocker, not
   evidence that one cannot be built.

## Policy roots

`crate::fsx::Anchor` holds an open directory handle for one of three roots:
`Root::Worktree` (`Repository::work_dir`), `Root::GitDir` (per-worktree Git
directory: `HEAD`, `index`, per-worktree refs and logs) and `Root::CommonDir`
(objects, shared refs, `packed-refs`, shared logs, `info/`). In a linked
worktree `GitDir` and `CommonDir` differ and are anchored separately. Relative
paths are `/`-separated native bytes; empty, `.` and `..` components are
refused; every component is resolved without following symlinks.

Where the kernel can refuse symlinks in every component itself, a multi-part
path takes one call: `openat2` on Linux, and `O_NOFOLLOW_ANY` for directories
and `AT_SYMLINK_NOFOLLOW_ANY` for `lstat` on Darwin. A symlink in the last
position is still reported by `lstat` as itself. Kernels without support walk
the components one by one with the same result.

## Frozen API (`crates/rgit-core/src/fsx/mod.rs`)

`Anchor::{open, sub, lstat, open_read, read_link, read_dir, create_new, mkdir,
rename_noreplace, rename_replace, hard_link, unlink, open_append, rmdir,
symlink, sync, id, display_path}`,
`fsx::file_id(&File) -> FileId`, types `Root`, `Kind`, `Meta`, `FileId`
(`(dev, ino)` on Unix, `(volume serial, file index)` on Windows; never size or
timestamps), `LockFile::acquire_at(&Anchor, rel)`, `LockFile::held_id()` and
`write::filesystem_hardening()`. A backend that cannot
provide an operation's guarantee returns `UnsupportedCapability`; there is no
weaker fallback. Signature changes go through the integration owner.

## Ownership

| Owner | Files |
| --- | --- |
| Integration | `fsx/mod.rs`, `fsx/portable.rs` (baseline, path-based, not anchored), `lib.rs`, `write/mod.rs`, Cargo manifests/lockfile, CLI, docs, CI |
| WP1 Unix anchoring | `fsx/unix.rs` (rustix `openat`/`statat`/`mkdirat`/`renameat_with`/`linkat`/`unlinkat`/`readlinkat`/`Dir`, `O_NOFOLLOW|O_DIRECTORY|O_CLOEXEC|O_NONBLOCK`); call-site adoption in `write/index.rs`, `write/init.rs`, `write/object.rs`, `write/refs.rs`, `write/commit.rs`; `.git/info/{exclude,attributes}` captured through anchored reads into memory-backed Gitoxide sources; tests `crates/rgit-core/tests/fsx_unix*.rs` |
| WP2 Windows | `write/lock.rs` (`acquire_at` on Unix through anchored operations); a separately reviewed, behaviour-preserving Windows file-identity change; and a written safe-wrapper proposal for handle-relative rename/link on Windows |
| WP3 oracle | `crates/rgit-cli/tests/fs_hardening*.rs`, `crates/rgit-cli/tests/fs_hardening_support/**` (tests only) |

New failpoints are proposed by their owner and recorded here by the
integration owner:

| Name | Point |
| --- | --- |
| `add.before-descend` | worktree anchor open, before descending into a path's ancestors |
| `object.before-fanout` | before `objects/xx` is opened or created |
| `refs.before-dir` | before a ref or reflog parent directory is opened or created |
| `object.before-read` | a loose object was `lstat`ed through the anchor as a regular file, not yet opened |
| `lock.renamed-unverified` | Windows locks: `MoveFileExW` or the handle rename returned success, the target's identity not yet observed. Unix anchored locks: renamed inside the held directory (the lock is released), the target's identity and the directory's reachability not yet observed |

`display_path()` is for diagnostics only; hardened call sites never join it
back into a path for I/O. `.git/info/{exclude,attributes}` are read from the
common directory only, as C Git does. Own crates keep `unsafe_code = "forbid"`; dependencies may
use unsafe internally. Dependencies stay pinned (`--locked`); a new direct
dependency needs integration approval. MSRV remains the workspace `rust-version`.

## Acceptance

Deterministic pause-point tests (WP3, plus each worker's own) demonstrate,
per platform where the mechanism exists:

1. An ancestor directory of a staged path swapped for a symlink to an outside
   directory after the anchor was opened: the operation refuses or completes
   on the original tree; no byte outside the root is read or written.
2. Same for the Git directory: object, index, ref and reflog writes cannot be
   redirected by swapping `objects/xx`, `refs/heads/...` or `logs/...`.
3. `.git/info/exclude` and `.git/info/attributes` swapped for a FIFO or symlink
   at a pause point: bounded refusal or consistent completion, never a hang.
4. Lock identity: a lock removed and recreated (Unix) is never published or
   unlinked. This includes `HEAD.lock` taken only as a guard: its identity is
   checked through the held anchor before the reflog append and before the
   rename. A mismatch before the append refuses (`Locked`, nothing logged or
   published). A mismatch after the append reports the existing
   logged-not-published state. A foreign lock's bytes and inode are preserved,
   and nothing another writer produced is rolled back. On Windows, deletion
   of a held lock is refused and the close-before-rename window is either
   closed or explicitly bounded with a concrete blocker.
5. Existing APFS live/final-unmap, lifecycle, failpoint and recovery suites
   stay green unchanged; meaningful guards are mutation-checked.
6. Backend selection is asserted, not assumed. Unix acceptance requires
   `rgit_core::write::filesystem_hardening() == Anchored` and runs every swap
   case above with no anchoring-gated skip. Skips that print baseline-failure
   evidence are only acceptable before integration. Windows asserts
   `LegacyPath`, prints explicit non-anchored notes, and keeps every positive
   write scenario.

Races are exercised at deterministic pause points derived from the source.
The tests show behaviour at those boundaries; they do not prove that no other
interleaving between system calls exists.
