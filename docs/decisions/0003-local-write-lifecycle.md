# 0003: First recoverable local write lifecycle (G1 contract)

Status: accepted for the G1 init/add/commit slice (Linear PWR-178, PWR-175,
PWR-174). Write support is experimental and unreleased.

## Scope

`init`, `add`, `commit` and compare-and-swap reference publication for
SHA-1 and SHA-256 repositories that use standard files refs and a version 2
or 3 index without split/sparse extensions. Every other repository shape is refused
with a typed error before the first mutation: reftable, split or sparse
indexes, `extensions.compatobjectformat`, in-progress merge/rebase/cherry-pick
state, submodule (gitlink) staging, and any path whose attributes or config
would need a clean/smudge/process filter, `ident`, `working-tree-encoding` or
end-of-line conversion. Hooks are never run. No runtime path invokes C Git,
a shell or a helper.

Reftable remains required before any write-enabled release. Branch/switch,
reset variants and linked-worktree add/remove are later G1 issues.

## Invariants

Process-crash ordering, compare-and-swap locking, and handle-anchored
filesystem isolation (invariants 1–5 below) are always enforced regardless of
`core.fsync`. Power-loss durability (`fsync` / `F_FULLFSYNC` calls) is governed
by Git-compatible `core.fsync`, `core.fsyncMethod`, and deprecated
`core.fsyncObjectFiles` (see PWR-987 below).

1. **Objects before names.** Every object rgit writes is written, published
   to its object path, and (when `loose-object` or `pack` syncing is enabled by
   `core.fsync`) synced before an index entry or reference names it.
   Before publishing, `commit` also syncs its parent commit and every tree of
   the new commit when `loose-object` syncing is enabled, and `update_ref`
   syncs the loose object it publishes when `loose-object` syncing is enabled.
   Blobs named by the index are power-loss durable only if their writer synced
   them; packed objects are synced by default (`pack` is enabled in
   `committed,-loose-object`). No published reference points at an unavailable
   object; `update_ref` verifies existence (and commit type for
   `refs/heads/*`) before locking.
2. **Lock then rename.** Index, `HEAD`, loose refs and `packed-refs` change only
   through an exclusively created `<file>.lock`, fully written (and synced when
   the target component is enabled in `core.fsync`), then renamed over the
   target. Nothing is rewritten in place. A held lock refuses
   the operation with `Error::Locked` and leaves state unchanged. A crash can
   leave a stale lock, as with C Git; it is never silently broken.
3. **Compare-and-swap.** A commit reads the HEAD target before writing objects
   and publishes only if the ref still holds that value (or is still absent on
   an unborn branch), otherwise `Error::RefConflict`.
4. **Worktree boundaries.** In a linked worktree, HEAD and the index are
   per-worktree; branch refs, objects and `packed-refs` are in the common
   directory. An operation never modifies another worktree's HEAD or index.
5. **Recovery.** After an interruption at any point, a fresh process observes
   either the complete previous state or the complete new state for each
   published file; unreferenced objects may remain and are harmless. Locks the
   interrupted process held may remain and refuse later writers until removed
   (see the table below). An interrupted `init` leaves no `.git`, only its
   private `.git.rgit-init-*` (or `.<name>.rgit-init-*` for bare) directory,
   which a later `init` neither consumes nor deletes. rgit cannot prove a lock
   or temporary directory stale and never removes one it did not create in the
   same process; removal is a manual step after confirming no writer is
   running. Handled errors (no crash) remove their own locks and temporaries.

Durability: on Unix, file content and directory entries are synced for every
component enabled in `core.fsync` using the configured `core.fsyncMethod`
(default `core.fsync=committed,-loose-object`, `core.fsyncMethod=fsync`; set
`core.fsync=all` for full power-loss durability across every write). On Windows,
std offers no directory sync; guarantees there are visibility/atomic-rename only.

## Reference and reflog ordering

A reference update is not a transaction across the reference and its reflogs;
rgit follows C Git's order so that concurrent writers (rgit or C Git) append
in publication order. Before any lock: validate the name, require and sync the
new object, and preflight the reference and reflog paths. Then, for any update
of a non-`HEAD` reference that logs (and always for a commit on a branch),
take `HEAD.lock` first and decide under it whether this worktree's `HEAD`
names the reference; take `<ref>.lock`; read and compare the current value
(loose, else `packed-refs`); write the new value into the lock; confirm the
lock is still ours; append one synced line to the reference's log and, when
`HEAD` names it, to `HEAD`'s log; rename the lock over the reference; sync the
directory; release `HEAD.lock` without changing `HEAD`. A held `HEAD.lock`
refuses the update (`Locked`), as it does for C Git.

Observable by a fresh process, for a branch that `HEAD` names:

| Interruption or failure | Reference | Reflogs | Left after a crash | Reported |
| --- | --- | --- | --- | --- |
| Refusal, CAS conflict, held lock, or before `ref.locked`/`commit.ref-locked` | old | unchanged | the locks already taken | typed error; possible new unreferenced objects |
| Reflog append fails | old | unchanged, or the branch log only (`partially_logged`) | none (handled) | `ReflogAppendError`: the reference was not updated |
| After the append, before the rename (`ref.logged`, `lock.before-rename`) | old | new line in each log | `HEAD.lock` and `<ref>.lock` | `RefLoggedNotPublishedError`: not updated, but the reflog records the update |
| After the rename (`lock.after-rename`), directory sync fails | new | new line in each log | `HEAD.lock` | `RefPublishedUnsyncedError`: updated, durability unknown |
| Success | new | new line in each log | none | Ok |

A reflog line whose new value never became the reference is C Git's
behaviour after the same interruption; the object exists, so `git fsck
--strict` accepts it. For a detached `HEAD` the reference lock is `HEAD.lock`
and only `logs/HEAD` changes; a crash after the rename leaves no lock, because
`HEAD.lock` itself was renamed over `HEAD`. A caller (or test oracle) must never treat an
error from a write operation as proof that the repository is unchanged.

## Ownership and frozen API

| Owner | Files | API |
| --- | --- | --- |
| Integration | `lib.rs` errors, `write/mod.rs`, `write/lock.rs`, `write/failpoint.rs`, CLI, docs, Cargo manifests, `tests/common` | `Error::{Locked, AlreadyExists, RefConflict, MissingObject, InvalidRefName, UnmergedIndex, NothingToCommit, Other, Injected}`; `LockFile`, `sync_parent`, `failpoint(name)` |
| WP1 init/add | `write/init.rs`, `write/object.rs`, `write/index.rs`, `crates/rgit-core/tests/init_add*.rs` | `write::init(&Path, &InitOptions) -> Repository`; `Repository::write_blob(&[u8])`; `Repository::add(&[&BStr]) -> AddOutcome` |
| WP2 commit/refs | `write/commit.rs`, `write/refs.rs`, optional `write/branch.rs`, `crates/rgit-core/tests/commit_refs*.rs` | `Repository::write_tree_from_index()`; `Repository::commit(&CommitRequest) -> CommitOutcome`; `Repository::update_ref(&RefUpdate)` |
| WP3 oracle | `crates/rgit-cli/tests/lifecycle*.rs`, `crates/rgit-cli/tests/lifecycle_support/**` | none (tests only) |

Changing a frozen signature or adding an `Error` variant goes through the
integration owner.

## Failpoints (test-only, feature `failpoints`)

`RGIT_FAILPOINT=<name>[:error|:pause]`; default action aborts the process.
Pause uses `RGIT_FAILPOINT_READY` / `RGIT_FAILPOINT_RELEASE` file paths.

| Name | Point |
| --- | --- |
| `lock.acquired` | lock file created, nothing written |
| `lock.before-rename` | lock content synced, not yet renamed |
| `lock.after-rename` | renamed, directory not yet synced |
| `init.before-publish` | private Git directory complete, not yet renamed |
| `init.before-head` | existing empty bare target populated in place except `HEAD`; `HEAD` not yet published |
| `add.before-leaf-open` | worktree leaf `lstat`ed, not yet opened |
| `object.before-publish` | loose object written to its temporary file, not yet linked into place |
| `add.objects-written` | blobs synced, index lock not yet taken |
| `add.index-locked` | `index.lock` held and written, before commit |
| `read-tree.before-lock` | complete index and optional checkout planned, index lock not yet taken |
| `read-tree.before-worktree` | index lock content synced, before any worktree changes or index rename |
| `read-tree.after-worktree` | worktree checkout completed, old index still visible |
| `update-index.before-lock` | named blobs installed, index lock not yet taken |
| `update-index.before-publish` | complete index lock content synced, before index rename |
| `split-index.before-shared` | a new `sharedindex.<oid>` is complete and synced in its lock; the index and its lock are untouched |
| `split-index.shared-published` | the new shared index is renamed into place and its directory synced; no index or index lock names it yet |
| `integration.autosquash-before-resolved-ref` | resolved tree and replacement commit synced, journal ready to publish the resolved fold |
| `integration.no-commit-before-advance` | `cherry-pick`/`revert -n --continue`: resolved tree synced, `index.lock` held, journal still names the stopped step |
| `commit.objects-written` | tree/commit synced, ref not yet locked |
| `commit.ref-locked` | commit: `HEAD.lock` and ref lock held, expected value verified, nothing logged |
| `ref.locked` | `update_ref`: locks held, expected value verified, nothing logged |
| `ref.logged` | reflog lines appended under the locks, reference not yet renamed |
| `stash.before-save` | stash objects synced; stash ref, log and index locks hold the new content, nothing renamed |
| `stash.after-save` | stash ref and log published, worktree and index not yet cleaned |
| `stash.after-worktree` | worktree cleaned (to HEAD, or to the index with `--keep-index`), index lock not yet renamed |
| `stash.before-apply` | apply planned and index lock held, worktree and index unchanged |
| `stash.after-apply` | worktree changes written, index lock not yet renamed, entry still listed |
| `stash.before-drop` | stash ref/log locks (or the reftable list lock) hold the edited stack, nothing renamed |
| `stash.branch-before-apply` | `stash branch`: new branch published and checked out at the stash base, entry unapplied and still listed, no locks held |
| `stash.branch-before-drop` | `stash branch`: entry applied with its index, entry still listed, no locks held |

`stash branch` refuses before its first write when the branch exists, the
entry is missing, or any path the entry records differs from HEAD in the
index or worktree. It then runs the journaled branch checkout, applies the
entry with `--index` (which re-confirms the stash stack under the index
lock), and drops the entry last under the stash ref/log compare-and-swap.
An interruption never loses the entry: before application a fresh process
finishes with `stash pop --index`; after it, with `stash drop`.

## CLI contract (integration owner)

| Invocation | Contract |
| --- | --- |
| `rgit [-C dir] init [-q] [--bare] [-b/--initial-branch <name>] [--object-format sha1\|sha256] [<directory>]` | Prints `Initialized empty Git repository in <abs git dir>/` unless `-q`. Existing repository: exit 128, unchanged. |
| `rgit [-C dir] add [--] <path>...` | Literal paths relative to the `-C` directory; `.` allowed; no glob magic. Silent on success. |
| `rgit [-C dir] commit [-q] -m <msg>... [--allow-empty]` | Multiple `-m` join with a blank line, trailing newline added. Identity from `GIT_{AUTHOR,COMMITTER}_{NAME,EMAIL,DATE}`, else repository-local `user.name`/`user.email`; missing identity fails before any write. |

Errors exit 128 with `fatal:` diagnostics; argument errors exit 2.

## Submodule writes

A submodule has a worktree and a separate Git directory under the
superproject's held `modules/` directory. The clone and checkout use
private directories. Publish the Git directory before the worktree gitfile.
A retry can use an absorbed repository left by an interrupted publication
when its configured origin and object format agree.

Add holds the superproject index and `.gitmodules` locks, verifies both
preimages, and writes the `.gitmodules` blob before publishing the index.
One index replacement stages both the metadata blob and gitlink. The
worktree copy can become visible before the index. Repository configuration
is a subsequent atomic write. Retrying the same add can finish those steps.

Update fetches the recorded commit into the absorbed module before any
module ref, index or worktree change. Checkout projects the target tree under
the module's index lock and moves HEAD under the HEAD lock or reftable
transaction. Merge and rebase use the module's integration engine and its
journal, reopened from the held module roots. A recursive clone publishes the
superproject first; each module then follows the update sequence, so an
interruption is resumed by `submodule update --init --recursive`.

Recursive superproject operations (PWR-666) compose the existing repository
transactions. A gitlink belongs in the parent index. Its commit and files
belong to the child. Checkout plans the populated descendants before
publication, holds the parent index lock, then projects children deepest
first. The parent checkout journal records the index transition without
serializing a child directory as a file. After interruption, recover any
interrupted child checkout and repeat the parent command. A child may
already be at its requested pin. Recursive branch creation preflights
the names and commits before creating any branch, then publishes children
before the parent. If interrupted, inspect and reconcile already created
branches before retrying. Recursive on-demand push publishes required
child branches before sending the parent updates. Completed child writes
are independent and survive failure of a later repository transaction.

Set-url and set-branch edit the worktree copy of `.gitmodules` through
the configuration writer's lock and byte preimage checks. The index stays
unchanged. A URL edit precedes the parent and child config transactions.
Retry sync after interruption to finish propagating a published URL.

Absorption preflights selected standalone Git directories. It prepares a
relative gitfile under the sibling `.git.lock`, snapshots the child config
and refuses an existing `config.lock`. The exclusive directory rename runs
with no child handles open so Windows can move the directory. After verifying
the moved directory's identity, the writer compares the config with the
pre-move bytes and rechecks it under the destination config lock. It publishes
`core.worktree` before the gitfile. A failure before config publication can
roll back to an unoccupied original name after closing the destination handles.
After a crash between the move and gitfile publication, preserve the
directory under `modules/<name>`. Verify its identity and config before
restoring the relative gitfile. Never overwrite another writer's marker.
An already published module is skipped on retry.

Deinit checks indexed and on-disk content before removing a checkout unless
forced. It moves the checkout aside before clearing its local configuration.
The stored Git directory remains available across interruption. Retry after
clearing only locks owned by the interrupted process.

| Failpoint | Observable boundary |
| --- | --- |
| `submodule.absorb-before-move` | Embedded repository in place, gitfile lock held and config bytes captured |
| `submodule.absorb-after-move` | Moved repository identity verified, destination config lock pending |
| `submodule.absorb-published` | Config and relative gitfile published |
| `submodule.before-gitdir` | Clone and checkout prepared, both destination directories still private |
| `submodule.before-worktree` | Module Git directory published, worktree still private |
| `submodule.add-before-publication` | Module checkout published, superproject index and metadata preimages visible |
| `submodule.add-before-index` | Worktree metadata published, both staged entries still absent from the index |
| `submodule.deinit-before-config` | Worktree cleared, local configuration still visible |
| `submodule.update-before-integrate` | Module objects fetched; module HEAD, index and worktree unchanged |


## Partial packs and bundle seeds

Filtered fetch verifies every advertised tip, checks each present object's
link types, and permits absent reachable objects according to the negotiated
filter. Lazy fetch verifies every explicitly requested object ID before
materializing verified loose objects. A partial transfer publishes its promisor config under a compare-and-swap lock before
installing the first partial pack. Under the pack index lock, a synced marker
is published by no-replace rename before the pack is linked and its index is
renamed. A crash can leave an orphan marker or a marked, unindexed pack. An
independent reader can still see the previous indexed ODB and refs.

Bundle bytes are downloaded into a private anchored directory and passed
through the bundle verifier and pack quarantine. Advertised bundle tips feed
negotiation after verification. Remote tracking refs follow the ordinary
fetch transaction. The clone checkout and all seed packs stay in the private
clone directory until its final rename.

| Failpoint | Observable boundary |
| --- | --- |
| `transport.promisor-before-pack` | Config and marker are durable. The new pack and index are still private. |
| `transport.pack-before-index` | The complete pack is durable. Any required marker is already visible, and the index remains private. |
| `bundle-uri.before-quarantine` | Downloaded bytes remain private. The verifier has installed no pack from this download. |
| `bundle.before-pack-install` | The bundle passed verification. Its pack and index remain in quarantine. |

## Bitmap and rerere publication

A reachability bitmap is computed from a closed object set and synced in
its own lockfile. The pack and its index are visible before the bitmap.
For ordinary and geometric repack, the synced MIDX becomes visible before
its optional bitmap. A reader in this interval can use the MIDX without
acceleration. Repack holds or reacquires the MIDX lock and validates the
published manifest before cleanup. Loose duplicates go first, followed by
obsolete packs from the original snapshot. Standalone MIDX writing and
cruft repack can publish the sidecar first, leaving an unreferenced bitmap
on interruption. Bitmap lookup requires a matching source checksum.

Rerere syncs preimages and postimages under the shared Git directory and
publishes each image before changing the worktree's `MERGE_RR`. Rerere
rechecks the preimage under each publication lock. The tracking lock
serializes updates to one worktree. In-flight cache writes may leave an
image that a retry can read.

`rerere forget` reverses that order. It first publishes the `MERGE_RR` row
that identifies the reusable variant, then removes its postimage and, when
the conflict context changed, replaces its preimage. A crash before tracking
publication leaves the reusable pair intact. A crash after tracking
publication can be retried from the recorded variant without guessing which
cache entry was being forgotten.

With `rerere.autoUpdate` or `--rerere-autoupdate`, staging is a separate
index publication. It runs after the replayed worktree files, cache images
and `MERGE_RR` are published and the rerere locks are released. It uses the
ordinary `add` lifecycle, so a crash before staging leaves every conflict
stage in the index and the replayed file in the worktree. Rerunning
`rerere --rerere-autoupdate` after recreating the conflict stages it.

| Failpoint | Observable boundary |
| --- | --- |
| `maintenance.before-loose-validation` | Loose names have been enumerated and no maintenance files have been written. The scan can refresh a replaced inventory. |
| `maintenance.before-midx` | Ordinary repack has published the pack and index. The previous MIDX and loose inventory remain visible. |
| `maintenance.before-bitmap` | The pack and index are durable and the bitmap lock contains the complete sidecar. Ordinary repack has published any requested MIDX. Loose copies remain. |
| `maintenance.loose-pruned` | One more loose object has been unlinked. Its fanout sync may still be pending. In ordinary repack, superseded packs remain. Cruft repack has already retired them, and every retained packed object is in a published main or cruft pack or a kept pack. With an expiration, cruft gc also unlinks expired unreachable objects here. |
| `maintenance.before-retire` | Ordinary repack has finished loose cleanup and still holds the manifest guard before retiring superseded packs. |
| `rerere.before-image` | Complete image in the lockfile. The old cache contents and tracking record are visible. |
| `rerere.before-worktree` | The cached resolution was found and the original conflict file is visible. |
| `rerere.before-tracking` | For recording, updated cache images are durable and the old tracking record is visible. For `forget`, the reusable cache pair is intact and the old tracking record is visible. |

## Reflog expiry and in-place trailer edits

Reflog expiry computes the retention policy before publishing. Files refs
are compared under the reference lock, and the byte image is compared
under the log lock. Publish the complete log before any requested direct
ref update. A crash before either rename leaves that file's previous image.
If the log was published and the direct ref still has its original value,
a retry with `--updateref` uses the newest retained entry after the
interrupted writer's stale locks have been removed. Reftable expires and
rewrites records under the stack and input locks and publishes the new log
records and direct refs in one list rename. Interrupted writes can leave an
unlisted table for later maintenance.

In-place trailer editing stages the replacement in the file's anchored
parent directory, preserves its permissions, and verifies the original
identity and bytes under its lock before publication. Each file is
published independently when the invocation contains multiple files.


## Binary apply, checkout projection, and octopus merge (PWR-443)

Binary apply validates full blob names and bounds decoded literals and
deltas before publication. The apply journal names physical working-tree
images separately from the canonical blobs in the prepared index. Checkout
uses the same physical-image rule when working-tree encodings or line
endings differ from the blob. A recovery process compares anchored file
bytes against the captured previous and next images, and can finish a
worktree transition even if attribute files have already changed. For filter-governed
paths the physical images stay inside the private journal, where replay
checks their hashes before publication. Only canonical staged blobs are
written to the object store.

PWR-887 separates checkout metadata from physical images. The planner
checks paths and authenticates content before worktree publication. During
publication an anchored temporary file receives each streamed blob and its
hash is checked before rename. Preimage checks use content hashes even on
APFS. A private scratch file holds converted results by offset. The v3
filtered journal stores the length of its v1 metadata, an image count and
the metadata followed by records of object ID, length and bytes. Replay
verifies every record before publication and checks it again on use.
Readers still accept v1 and v2 journals. Recovery needs enough disk space
for these images. Existing object and per-filter limits are unchanged.

Index and HEAD or integration markers each have their own rename boundary.
A crash can expose a whole new index with a whole old HEAD. The stat data
of installed files is part of that one index publication (see "One flush per
publication" below).

Octopus merge plans every step against its in-memory result before creating
the integration journal or writing merge objects. Conflict refusal leaves
the original checkout, index and refs in place. A clean sequence uses the
normal merge checkout, index and CAS ref publication. The journal retains
the whole parent list, and advances directly to completion after the
single resulting commit is published.

## Sparse indexes, repository maintenance and fast streams (PWR-451)

Sparse checkout preflights the index and affected worktree leaves, then
holds the sparse operation, config, patterns, and index locks. Any tree
object used by a collapsed index entry is made durable before the index
rename. The journal records the intended rules and sparse-index setting
before projecting the worktree. Patterns and worktree config are published
before the common config enables the worktree extension, and the index
is published last. A fresh `sparse-checkout reapply` can repeat that order
after the interrupted writer's stale locks have been removed. Checkout,
reset, add, merge and rebase use the same guarded projection when they read the
index. The underlying worktree and ref publication rules still apply.

Worktree removal and pruning claim existing private guard inodes before
retiring a registration. A live writer blocks removal. Worktree data stages
may contain tracked `.lock` files, while administrative stages preserve locks.
Mailbox completion claims abandoned private state files under the apply
guard before retiring `rebase-apply`. Unknown files stop cleanup.

Repository maintenance holds an advisory guard in the objects directory.
Only `maintenance run` additionally holds Git's `objects/maintenance.lock`
for the task sequence. GC verifies both guards before repack, publication,
retirement, loose pruning and reflog expiry. Standalone GC and prune respect a pre-existing
maintenance lock. They do not acquire Git's live-process `gc.pid` lease.
Run destructive maintenance with other writers stopped.
Pack and ref children keep their separate publication locks. Packed refs
are synced and published before loose refs are removed. With no loose refs
to prune, pack-refs skips locking an unchanged image and finishes at rename
for a changed image. Pruning still requires a locked comparison of the
published snapshot before removing any loose names. Each loose ref is
checked under its own lock against the packed value and observed file
identity. Every object removed from loose storage has a checked durable
pack copy. Loose object removal syncs each fanout directory once, after
the last unlink there, including when an error stops the command. A crash
before that sync can only bring back a redundant or unreachable name.
Ordinary repack syncs all fanouts before it retires any superseded pack.
Cruft repack works in the other order: once its replacement packs and any
manifest are published, it retires superseded packs and then removes loose
copies. Either way, the published packs hold every object that is kept.
Prefetch uses the same pack quarantine and expected-ref checks
as fetch, with a dedicated ref namespace.

Fast import validates framed input, tree and object kinds, ancestry,
connectivity and proposed ref updates before installing a private pack.
Each checkpoint commits the prefix received so far. Ref CAS is checked
under the destination locks, then a synced pack and index become visible,
then the refs advance. Files-ref updates can be interrupted between ref
renames. Reftable uses one manifest rename. Marks are published separately
through an anchored lock once the refs are visible.

| Failpoint | Observable boundary |
| --- | --- |
| `maintenance.run-locked` | The maintenance lock is held and task effects have yet to begin. |
| `maintenance.refs-before-publish` | The packed-refs lock holds a complete snapshot. Loose refs are still visible. |
| `maintenance.refs-after-publish` | The packed snapshot is durable. Loose refs are still visible. |
| `fast-import.before-publication` | The verified pack and index are private. All named refs retain their prior values. |
| `fast-import.objects-published` | The pack is addressable and destination locks are held. No ref from this batch has advanced. |

### Recovering orphaned transport pins

A `.keep` is a retention marker, distinct from a publication lock.
Only a bounded, canonical, local fetch-pack or receive-pack note on an
ordinary pack can become a candidate. The mtime must precede the configured
cutoff, the OS must report a missing PID, and explicit exclusions win.
The original anchored metadata and bytes remain in the input snapshot.
A change during planning aborts publication or retirement. Run destructive
maintenance with other writers stopped. The CAS uses cooperating locks and
a final anchored comparison. Filesystems do not provide a portable atomic
compare-and-unlink against writers ignoring those locks.

1. Include the candidate's objects in selection or account for them in
   retained local packs. Protect even unreachable transfer objects and
   their dependencies from cruft expiry on this pass. Retained objects
   outside the cruft expiry table remain roots, including intermediate trees
   in independently pinned packs.
2. Publish the pack, index, requested manifest and bitmap with the normal
   component sync policy. Under the maintenance and manifest guards,
   reopen the local inventory, verify its packed objects and compare the
   final indexes. Every candidate object must occur in that final set.
   Loose copies, alternates and packs about to be retired cannot satisfy
   coverage. An identical output identity survives with only the pin removed.
   Bind the manifest and bitmap to their publication-lock identities before
   releasing those locks. Preserve an absent manifest as an expected absence.
   A newly missing physical output index is a conflict even if the MIDX
   permits an in-memory reconstruction.
3. Hold the index and marker locks. Recheck the guards, pack directory,
   replacement generations, source files, local owner death and the
   marker's identity, mtime and full bytes. Check the objects directory from
   the common-directory anchor as well as the pack directory below it.
   Coverage records one surviving pack per object and deduplicates those
   witnesses per source, avoiding repeated scans of unrelated permanent pins.
   A verified replacement pack can release allocated blocks after publication.
   Its physical block count is accounting data. Retirement still compares its
   file identity, kind, logical length, modification and change times and
   ownership. The source and marker checks retain the full original metadata.
   Unlink the marker and sync its directory before retiring the old index,
   pack and sidecars.
   If a new pin appears, leave the pack. A crash can leave redundant copies
   or the interrupted writer's locks. Remove only confirmed stale locks
   before retrying.
4. GC separately rechecks anchored regular temporary files against the
   prune cutoff and their original metadata. An unsynced temporary unlink
   may reappear without affecting object lookup.

| Failpoint | Observable boundary |
| --- | --- |
| `maintenance.before-stale-keep-unlink` | Replacements and optional indexes are published and verified. Both source locks are held before the final CAS. |
| `maintenance.after-stale-keep-unlink` | The marker is gone. Its directory sync and the source index unlink are still pending. |
| `maintenance.before-temp-unlink` | A stale temporary has been observed. Its generation and the GC guards must still match. |

## Split commit-graphs, MIDX bitmaps and lost-found (PWR-498)

A split commit-graph write publishes each new layer file under
`info/commit-graphs/` before the `commit-graph-chain` file names it. The
chain is replaced under its lock after comparing the observed chain identity.
Superseded layers and a converted single `commit-graph` are removed only
after the new chain is durable, while the chain lock is held again. A
non-split write publishes the single file first, then removes the chain and
its layers under the chain lock. An interruption can leave unreferenced layer
files, which a later write expires.

`multi-pack-index write --bitmap` follows the bitmap rule above: the
`multi-pack-index-<checksum>.bitmap` sidecar is published before the MIDX
that names the checksum. `fsck --lost-found` writes each dangling object file
under `lost-found/` through its own lock. Files are independent and a retry
rewrites identical contents.

| Failpoint | Observable boundary |
| --- | --- |
| `maintenance.graph-before-chain` | New layer files are durable but unreferenced. The previous chain or single graph is visible. |
| `maintenance.graph-before-expire` | The new chain or single graph is durable. Superseded files may remain until a later write. |
| `pack-plumbing.before-midx-bitmap` | The bitmap and MIDX locks hold complete files. The previous MIDX and bitmaps are visible. |
| `fsck.lost-found-before-publish` | A complete lost-found file is in its lock. Earlier files of the run are visible. |

## Notes merges and replacement refs

[PWR-452](https://linear.app/pwrdrvr/issue/PWR-452) uses existing files and
reftable ref transactions for notes commits and replacements. A note edit
publishes its blob, tree and commit before comparing the destination ref
under its publication lock. A graft publishes the rewritten commit first
and verifies the downstream replacement chain in the ref transaction.
Aborting before the name is published can leave an unreferenced object.

A manual notes merge publishes the conflict directory and records the
partial two-parent commit and destination. Recovery compares the first
parent with the destination ref. It stages a result marker before the ref
transaction so a retry can recognize a completed publication and clean up
the pending state. If a crash happens before the merge state is usable,
`notes merge --abort` discards it after the previous writer's stale locks
are removed. The conflict files use Git's notes merge worktree layout.

## Reference clones, dissociation and atomic local push (PWR-509)

A reference clone writes its alternates file inside the private clone
directory before fetching. Objects in alternates count as present for
connectivity, exactly like packed objects. `--dissociate` repacks under the
ordinary maintenance lock, publishes the self-contained pack and index, and
only then unlinks the alternates file. The clone directory rename remains the
first public effect. Write workflows validate the whole alternates chain
before their first write and never write into an alternate store.

Complete plain-path clone (PWR-552) stages anchored pack/index pairs and
loose object files inside the same private clone directory. It checks linked
inodes against their opened source identities and verifies object data and
connectivity from the staged store. It syncs the objects and their containing
directories before publishing refs under their locks. The final no-replace
directory rename remains the only public clone publication. A fresh clone
ignores another process's private directory after any interrupted cut.

`push --atomic` to a local path validates the pack in quarantine, then
compares every destination under its lock. Reftable publishes one list
rename. Files refs first republish packed-refs with the logical values of any
loose destinations, remove those loose files under their locks, and then
publish one packed-refs replacement with the whole batch. Each intermediate
state has the old logical values.

| Failpoint | Observable boundary |
| --- | --- |
| `transport.clone-dissociate-before-unlink` | The private clone holds a complete local pack and still lists its alternates. No destination exists. |
| `transport.pack-before-index` (local clone) | Only the private directory contains the current pack. No destination exists. |
| `transport.pack-validated` (local clone) | The private object store is synced and validated. No destination exists. |
| `transport.fetch-before-refs` (local clone) | Private ref locks hold the expected values. No destination exists. |
| `transport.clone-before-publish` | The private clone holds the complete repository. No destination exists. |
| `transport.refs-locked` | All destination locks are held and expectations verified. Refs and objects are unchanged. |
| `transport.atomic-packed-prepared` | Packed-refs holds the old logical values and shadowing loose refs are gone. Every ref still has its old value. |

## Split index publication (PWR-489)

A writer that keeps a split index first encodes the complete next index.
When a new base is needed, the shared image is written to
`sharedindex.<oid>.lock`, synced, renamed without replacement to
`sharedindex.<oid>` and its directory synced. Only then is the main index,
whose `link` names that object ID, written to `index.lock` and published by
the writer's ordinary compare-and-swap rename. A crash before the shared
rename leaves only its lock. A crash after it leaves an unreferenced shared
index. Neither changes the published index, and Git's shared-index expiry
removes the orphan. Readers verify the base checksum and fail closed when it
is missing or corrupt. The untracked cache travels inside the main index and
needs no separate publication.

## Fetch records, fetch reflogs and remote HEAD (PWR-482)

Fetch publishes the verified pack, then the tracking refs, then
`FETCH_HEAD`. Reflog messages are classified before publication from the
validated pack's commit edges and the local object store. Files refs
append each reflog line under the reference lock after the pack index is
visible and before the reference rename, in the order described above.
Reftable records the logs in the table that changes the refs. `FETCH_HEAD`
is per worktree and replaced whole through `FETCH_HEAD.lock`.
`remote set-head` uses the symbolic-ref transaction on either backend and
`remote set-branches` replaces the config through `config.lock`.

| Failpoint | Observable boundary |
| --- | --- |
| `transport.refs-locked` | Ref locks (or `tables.list.lock`) are held and the pack is private. Refs, logs and `FETCH_HEAD` are old. |
| `transport.ref-logged` | Files refs: the pack is visible and this reference's reflog has its new line, but the reference is old and its lock remains. |
| `transport.fetch-head-before-rename` | Refs and reflogs are new. `FETCH_HEAD.lock` holds the complete new records; `FETCH_HEAD` is old. |

## Squash merges (PWR-483)

`merge --squash` uses the integration journal with a `squash` option.
It preflights and plans the checkout like a merge, records `ORIG_HEAD`,
and publishes the worktree and index under the index, `HEAD` and branch
locks without changing any ref. It then publishes `SQUASH_MSG`, and for
a conflict `MERGE_MSG`, through lock-then-rename. The journal is removed
last. An interrupted checkout can only be aborted. After the index is
published, `merge --continue` rewrites the messages and removes the
journal, and `merge --abort` restores the original index and worktree and
removes `SQUASH_MSG`. A plain `commit` refuses while the squash journal
remains. `-X` strategy options and `-s ours` are journal options for the
same lifecycle.

| Failpoint | Observable boundary |
| --- | --- |
| `merge.squash-before-message` | The squashed index and worktree are published. HEAD is unchanged and no `SQUASH_MSG` is written. |
| `merge.squash-before-journal` | `SQUASH_MSG` (and any conflict list) is published. The journal still records the stopped squash. |

## Standalone loose object pruning (PWR-625)

Standalone prune can remove the last copy of an unreachable object. Run
it with other writers stopped. The maintenance lock serializes cooperating
maintenance commands. Ordinary ref and index writers do not take this lock
and can still publish after the final snapshot check.

Dry runs perform the same reachability walk without taking a lock or
removing files. An explicit expiry overrides `gc.pruneExpire`. Without
either, all unreachable loose objects are eligible. Honoring the configured
expiry here is an intentional extension to standalone Git prune. Recent
objects protect their descendants. Prune refuses recent-object hooks and
does not fetch missing objects. With `--exclude-promisor-objects`, only
missing objects named directly by a promisor pack can end the walk.

Prune validates the roots of every worktree, including private refs,
reflogs and indexes. It checks the roots, shallow boundaries and object
inventories again under the maintenance guard before deletion. Each
unlink checks lock ownership and loose file identity under an anchored
fanout directory. Prune leaves packs and temporary files alone. A crash
may leave a prefix of the planned removals. Rerun prune to recompute reachability.

| Failpoint | Observable boundary |
| --- | --- |
| `prune.before-unlink` | The deletion plan is complete. The snapshot still needs revalidation and all original objects remain. |
| `prune.after-unlink` | One more unreachable loose object has been unlinked. Its fanout is synced after the last unlink in that directory. |
| `prune-packed.after-unlink` | One more redundant loose object has been unlinked. The verified pack snapshot still holds it. |

## Large worktree blobs (PWR-652)

For unconverted regular files above `core.bigFileThreshold`, staging
hashes each file in bounded chunks during preflight. Installation streams
the missing blobs into one private pack and checks each content hash again.
An identity change during either read or a digest mismatch prevents
publication. The existing quarantine installer syncs the pack before
publishing its pack index. The working index remains unchanged until the
ordinary index lock and snapshot comparison succeed.

At `transport.pack-before-index` a handled error removes the newly linked
pack. At `add.objects-written` the pack and pack index are durable and
readable by C Git. An interruption can leave unreferenced objects, and a
retry can reuse a verified pack. Neither point changes the working index.

## Recovery cuts exercised by PWR-725

The crash oracle runs each writer in a disposable repository. It checks all
pre-existing lock bytes, removes only locks left by its terminated child and
opens the repository in fresh processes for strict Git fsck and recovery.
The submodule add case also accounts for the child's worktree-side
`.gitmodules.lock`. These are operator recovery steps.

| New failpoint | Durable state and recovery |
| --- | --- |
| `integration.rebase-orig-head` | The journal, head name and original tip are present. Abort can remove the incomplete rebase directory before `onto` is written. |
| `integration.marker-written` | The loose stop marker and message are present before the reftable replay marker or checkout. Abort restores the original checkout. At the later `integration.stopped` cut the conflicted index can be resolved and continued. |
| `am.position-saved` | The next position is durable before cleanup of the previous message. Continue resumes at the next mail. |
| `stash.pop-before-drop` | The checkout and restored index are visible. Inspect the result and drop the retained entry after confirming its identity. |
| `maintenance.temp-pack-synced` | The private pack has its trailer. Retry repack with the original inventory still visible. |

The same audit interrupts apply at `checkout.after-leaf`, mailbox replay at
`apply.worktree-published`, repack at `maintenance.pack-before-index` and
explicit compaction at `reftable.table-written` before the list rename.
`worktree.after-admin` leaves an inspectable registration that can be pruned
before retry. `submodule.before-worktree` leaves an absorbed Git directory
that a matching retry can reuse.

The removal cases stop after the checkout is moved aside
(`worktree.after-unlink`, `submodule.deinit-before-config`) and verify
that registration pruning or repeated deinit and update can finish.
For files refs, `maintenance.run-locked` precedes all task effects and
`maintenance.refs-after-publish` precedes loose ref pruning. A retry packs
the same names. The audit also checks the intact preimages at
`branch.before-delete`, `maintenance.clean-before-remove` and
`pack-plumbing.before-loose` before retrying each command.

## Bulk remote-tracking publication (PWR-781)

Large set-only fetch transactions reuse the atomic files-ref preparation
used by receive-pack. With HEAD, packed-refs and destination locks held,
check every expected value before installing the verified objects. If
loose refs shadow packed values, first publish the existing logical values
in packed-refs. Reacquire the packed lock, compare the whole image, and
check loose identities and lock ownership before unlinking. At
`transport.atomic-packed-prepared` readers still see the original values.

Append logs under the destination locks in batches of up to 32 edits.
Sync each log and the directories of newly created logs before the final
packed-refs rename. A failure at `transport.ref-logged` can leave logs
ahead of the old values. The final rename makes all updated values visible
together. Reftable keeps its existing manifest transaction.

## Private coordination and publication windows (PWR-854)

Private writer exclusion uses nonblocking kernel locks on anchored
`.guard-<domain>` files. An opener checks the file identity after locking,
so an opener racing cleanup cannot enter on an unlinked inode. Cleanup
only unlinks a matching self-created file while still holding the lock.
A crash can leave an empty inode. It carries no ownership and is reusable
without operator intervention. Existing legacy locks still cause refusal.
Do not mix old and new writers concurrently.

Private journals, the CoW ledger and the generation cache publish synced
unique temporary files under these guards. Git-visible names retain their
standard exclusive lock and rename protocol. Repack stages compression
before locking the MIDX and rechecks the catalog under lock. Pack-refs
peels before locking and rechecks the input refs. Single-stack reftable
updates and compaction check the exact manifest after planning. Integration
installs immutable objects before taking the projection locks. Where a
worktree mutation depends on several names, the locks still span the
mutation and its corresponding publication to prevent partial projections
on contention. A process death can still leave those Git locks.

## One flush per publication (PWR-855, PWR-918) and `core.fsync` policy (PWR-987)

Every file and directory durability call in `rgit-core` routes through
`fsx::FsyncPolicy` with an explicit `FsyncComponent` (`loose-object`, `pack`,
`pack-metadata`, `commit-graph`, `index`, `reference`, `worktree`,
`derived-metadata`) resolved across system, global, local, worktree,
`GIT_CONFIG_*` environment, and CLI `-c` configuration:

- **Default (`core.fsync` unset):** matches C Git's `committed,-loose-object`
  (`pack`, `pack-metadata`, `commit-graph`, `derived-metadata`) with
  `core.fsyncMethod=fsync` (plain `fsync(2)` on Unix/macOS, not Darwin
  `F_FULLFSYNC`). Daily writes (`add`, `commit`, `checkout`, `switch`, `merge`,
  `reset`, `stash`, `branch`, `tag`, `update-ref`, `worktree`) issue zero
  `fsync`/`F_FULLFSYNC` syscalls while keeping 100% of process-crash ordering,
  compare-and-swap locking, anchored `fsx`, failpoint, and APFS invariants.
  Pack creation (`repack`, `receive-pack`, quarantine promotion) and
  `commit-graph write` still sync their packs and derived metadata by default.
- **`core.fsync` tokens:** case-insensitive comma-separated list applied
  left-to-right (last-wins) with `-<component>` exclusions, `none` (clear all),
  `default` or empty string `""` (reset to `committed,-loose-object`), `all`
  (sync every component and parent directory on Unix), and aggregate aliases
  `objects`, `derived-metadata`, `committed`, `added`, plus `multi-pack-index`
  and `bitmap` mapped to `pack-metadata`.
- **Deprecated `core.fsyncObjectFiles`:** honored (`true`/`batch`/`false` and
  valueless `true`) when `core.fsync` is unset; `core.fsync` always overrides
  it. `batch` enables `loose-object` and selects `core.fsyncMethod=batch` unless
  `core.fsyncMethod` is explicitly configured.
- **`core.fsyncMethod` strategies:**
  - `fsync` (default): plain `fsync(2)` on Unix/macOS (`File::sync_all()` on
    Windows).
  - `writeout-only`: page-cache writeout (`fdatasync(2)` with `fsync(2)`
    fallback on Linux, `fsync(2)` on macOS, `File::sync_all()` on Windows).
  - `batch`: bulk page-cache writeout (`fsx::write_through`) followed by a
    single drive-cache barrier (`fsx::settle`, `F_FULLFSYNC` on macOS) before
    the next publication rename that depends on those writes. `LockFile` settles
    all outstanding writes of the process before renaming any lock, so
    invariants 1 and 2 never depend on callers; loose objects and worktree files
    settle before replacing a leaf. A failed barrier publishes nothing and stays
    owed.
  - `full`: explicit `File::sync_all()` (`fcntl(F_FULLFSYNC)` on macOS) on
    every synced file and parent directory for operators requesting full
    drive-cache flushes on every barrier.
- **Fail-closed validation:** invalid `core.fsync`, `core.fsyncMethod`, or
  `core.fsyncObjectFiles` values fail closed with a typed configuration error
  (exit 128 on the CLI). `rgit config` temporarily tolerates malformed values so
  operators can inspect or `--unset` them.

The copy-on-write sharing ledger (ADR-0011) is the one exception under
`core.fsyncMethod=batch`. It is handed over and renamed, and the next
publication flushes it. A lost or damaged ledger is treated as absent and only
repeats verified work.

In the tables above "synced" for a lock or reflog line that precedes a
rename means synced according to the active `core.fsync` / `core.fsyncMethod`
policy (handed to the drive under `batch`, no-op when the component is disabled,
and full drive barrier under `core.fsync=all` + `core.fsyncMethod=full`). A
process crash cannot tell the difference. After a power loss at `ref.logged` or
earlier, the new reflog line may be missing. The reference still has its old
value.

Checkout and merge take the index lock once. The journal pins the planned
index. The published image adds the stat data of the files this checkout
installed, read from the inode whose bytes were authenticated as they were
written. Its size and content time must be the same before and after the
rename. Symlinks and converted files are included, as in C Git. Conflict
stages and local merges are not. Checkout recovery accepts an index that
matches the journal except for stat fields (never modes) and has a valid
checksum. An older rgit refuses that state instead of completing it, so
finish an interrupted checkout with the version that started it.

As in C Git, an edit that keeps the size and falls within the same timestamp
tick as the installation cannot be told apart by stat data. Rows carried from
an older index that share its second keep their stat data only if the file
still matches it exactly and is older than the index, or its content matches.
Any other such row has its size cleared to force a comparison. On macOS an
exact match also needs a write generation, because a live mapping can change
bytes without changing stat data (ADR-0010).

Checkout and merge also refresh the rows they carry over, before they take
the index lock. A row whose stat data is missing or out of date gets its
file's if the file has the row's mode and content. The lookup and the content
check see the same inode and timestamps, or the row is left alone. The index
is compared again under the lock, as before.

Restoring paths from the index records their new stat data too. It changes
no ID, mode or stage. The index lock already covered the whole restore, and
an interrupted one leaves the previous index.

The published index also carries Git's `TREE` extension, as after a C Git
checkout. A directory gets an ID only if hashing its index rows gives a tree
that this command read, and synced if loose, from the object store. Trees a
merge is about to write are never named early. A later commit can skip the
objects below such a directory.

`merge --abort` after a crash during the projection restores every file the
merge had planned to replace. Such a file may hold either version, and
content that is neither is refused.

Committing a stopped merge plans its trees, checks blobs, signs, and writes
its objects before it locks the index. It then requires the index to be the
one it planned from. A refused commit can leave unreferenced objects behind.
Trees that the index's `TREE` extension names and the store contains vouch for
their blobs, as for an ordinary commit. `MERGE_MSG`, `MERGE_MODE` and
`MERGE_HEAD` are staged together, flushed once, and renamed in that order.

A merge journal starts at `Applying`, published before `ORIG_HEAD`. A
finished merge removes the journal without recording `Ready`. Until then it
says `Publishing`, and `merge --continue` completes from there.

Staging streams plain files above 256 KiB. It authenticates an existing
packed copy without retaining it, and hashes the file again while writing a
new object. A mismatch publishes nothing.

`RGIT_TEST_CRASH_AT=<n>` (debug builds with `failpoints` only) kills the
process before its nth directory change. `write_crash_cuts` sweeps it over
add, commit, checkout, switch and merge, checks every state with C Git and
recovers it from a fresh process.

## Large patches and merges (PWR-1001)

A patch that changes only the worktree does not touch the index or the
object store, so its journal is the filtered format above for every file. The
journal is published before the first change and removed after the last. If a
patch changes one path, one rename or removal publishes all of it. Such a
patch takes the apply guard and checks its preimage as before, but writes no
journal.

Such a journal has one owner from its publication to its removal. Once it is
published, all preimages are compared again, and each one a last time directly
before its replacement. If the first of these comparisons fails, no path has
changed. The patch is refused and its journal removed. A patch that also
replaces the index compares all preimages before its journal appears as well.
A small plan keeps up to 48 observed directories open. Every use checks that
each name on the way still leads to the open directory.

A missing directory that receives at least 16 files is built under a private
`.rgit-checkout-*` name in its parent and then renamed into place without
replacing anything. Nobody sees a file in it before it is complete. A crash can
leave the private directory behind, as it can leave a private file. Recovery
starts from the journal and does not depend on it. With an active failpoint or
`worktree` in `core.fsync`, each file is still published on its own.

A merge checks the names of its input trees and reads its source and target
blobs on several threads, encodes the next index while it plans the checkout,
and refreshes the index while it looks for the merge base. All of that happens
before the integration journal is published. Problems are reported in path
order, as by one thread. An active failpoint keeps every step on one thread.

A merge takes the directories of the current commit from the index if they hash
to its tree. It still requires each of those trees to exist before it changes
anything, because the result and the index can name any of them.

## Alternate-index apply and stat-settled stash (PWR-1125, PWR-1130)

`apply --cached` on an index file that `GIT_INDEX_FILE` names, other than the
repository's own, changes one file and has no journal. A lock name, a
directory and a missing or damaged file are refused before the first object
write. The new blobs are stored first. The command then takes `<name>.lock`
beside the named file through a handle on its directory, compares the file
with the image the patch was planned on, writes the new index into the lock,
syncs it as `core.fsync` directs for the index, confirms that it still owns
the lock and renames it into place. A
file that changed since planning is refused under the lock and keeps the other
writer's bytes. A crash leaves the whole old or the whole new file. A blob
stored before a refusal or a crash is unreferenced.

| Failpoint | Observable boundary |
| --- | --- |
| `apply.index-file-before-lock` | new blobs stored; the named index is unchanged and has no lock |
| `apply.index-file-locked` | `<name>.lock` holds the complete new index after the comparison under the lock, not yet renamed |
| `apply.index-file-published` | the lock is renamed over the named index |

The lock of a writer that died at `apply.index-file-locked` stays and refuses
every later run until the operator removes it. At each cut the repository's
own index, its locks and the apply journal are untouched.

A stash push takes a tracked regular file from the index when the index stat
data proves it unchanged, and reads the others. Before publication it
compares the unread files with the same stat data again and refuses with the
changed path, having saved nothing. The `stash.before-save`,
`stash.after-save` and `stash.after-worktree` cuts are unchanged.
