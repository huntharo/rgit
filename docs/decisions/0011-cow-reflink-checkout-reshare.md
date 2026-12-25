# 0011. Verified copy-on-write checkout and worktree reshare

Status: experimental. [PWR-579](https://linear.app/pwrdrvr/issue/PWR-579).

## Context

Linked worktrees and local clones often hold the same file bytes several
times. APFS (`fclonefileat`) and Linux copy-on-write filesystems such as
Btrfs and XFS (`FICLONE`) can give a new file the extents of an existing
one. `worktree add` already tried a clone from the current worktree. A clone
copies whatever the source holds when the call runs, though. A donor can be
dirty, converted with other attributes, or edited while it is being cloned.
A clone that skips proof can therefore publish bytes that differ from the
blob, which is silent corruption.

This design uses only the public `clonefile(2)`, `ioctl_ficlone(2)`,
`rename(2)`/`renameatx_np(2)` and `xattr` man pages, through the safe
`rustix` wrappers. rgit reads no C Git source, and C Git has no equivalent
feature.

## Decision

### Donors and proof

Checkout, `switch`, `reset --hard`, `read-tree -u`, `worktree add` and the
checkout of a local `clone` materialize each regular file through
`write::cow::Donors` before they fall back to an ordinary write. Donors are
the other worktrees of the repository, plus the worktrees of the repository
named by `remote.origin.url` when that URL is an absolute local path or a
`file://` URL with no escapes. A local clone records exactly that URL. Each
donor is read through its per-worktree Git directory, so linked reftable
worktrees take part too. A donor path is tried only when all of these hold:

1. The donor's stage-0 index entry has the target's blob ID and mode. The
   path has no conflict stages and no assume-valid, skip-worktree or
   intent-to-add flag.
2. The donor is a regular file of the current user, on the target's
   volume, with the same executable bit, the materialized output length,
   and no BSD file flags.

PWR-668 removes the comparison of donor conversion settings and attribute
sources. Different `config.worktree` files, local origin settings and edited
`.gitattributes` can produce identical bytes. Conversely, two checkouts
with identical settings can hold a hydrated LFS payload and a pointer.
The recipient resolves its own attributes and runs the entire checkout
pipeline, including required filters and delayed process-v2 retrieval via
`list_available_blobs`. A required filter failure stops checkout before
publication, even when a matching donor exists.

These checks only choose a candidate. The proof is the clone itself. rgit
clones into a private temporary entry beside the target. On macOS that is
`fclonefileat(CLONE_NOFOLLOW | CLONE_NOOWNERCOPY)`. On Linux, `FICLONE`
fills a fresh `O_EXCL` file. rgit then reads the clone back and compares it
byte for byte with the exact bytes ordinary materialization would write.
Those are the bytes after EOL, `ident`, `working-tree-encoding` and smudge or
LFS conversion. This includes pointer bytes with `GIT_LFS_SKIP_SMUDGE=1`.
Verification uses a bounded buffer and checks EOF. Even a same-length
payload in place of a pointer fails the comparison. The private entry is
removed before trying the next donor. If none verifies, rgit writes the
ordinary bytes. After the comparison passes, the clone is an
independent copy, so later donor edits cannot reach it.

On macOS the clone inherits its donor's metadata. rgit removes inherited
extended attributes. It keeps the kernel-managed `com.apple.provenance`
attribute when present. PWR-669 lists names on the private clone only,
using one small buffer first and a bounded size query on overflow. It
rechecks after removals. Even names beginning with `com.apple.provenance.`
must go. A single descriptor `fsetattrlist` sets creation, modification
and access times to now and applies the mode an ordinary `0o666`/`0o777`
creation would get, derived from one private probe per session. A failed
repair discards the private clone before fallback. Linux
`FICLONE` shares data only, so the file keeps the mode from its own creation.
Publication does not change: the temporary entry goes through the existing
lock-then-rename checkout lifecycle (decision 0003).

### Bounded selection (PWR-667)

Try the main worktree and the local origin's main worktree before listing
linked registrations. On a miss, visit linked registrations by administrative
ID within each repository. Skip the live destination, duplicate roots and
other volumes before admitting at most four roots total. An attempted index
counts even when corrupt. Open each registration and index on demand, and
reuse its view across files and checkout batches. A failed clone never
contributes a ledger entry.

The shared 256 MiB donor index budget covers file buffers, row tables and
expanded version 4 path capacity in the [slab reader](0009-slab-index-reader.md).
Check each allocation before growing it. Split and sparse indexes requiring
owned expansion, unreadable indexes and over-budget donors are skipped.
This bounds retained index storage, not all memory used by checkout.

`worktree add --reflink-source=<path-or-id>` pins the source and writes
`reflink-source` in the staged administrative directory. The marker contains
`.` for main or `worktrees/<id>` for a linked checkout, so it follows moves.
The CLI wins over `checkout.reflinkSource`, which wins over the recipient's
marker. A pin selects just one donor. If that donor is off-volume or cannot
supply verified bytes, checkout writes the file normally.

### `rgit.cowCheckout`

- `auto` (default; also `true`): clone verified donors when possible and
  fall back silently.
- `always`: as `auto`, but refuse with `UnsupportedCapability` before the
  first write when a private probe in the destination directory cannot be
  cloned. Unsupported platforms are refused the same way.
- `never` (also `false`): no donor lookup and no probe.

Any other value is refused before any write. When this key is unset,
`checkout.reflink=true|auto` selects automatic mode and `false` disables it.

### Sampled repair after branch checkout (PWR-669)

An up-to-date file normally survives branch projection untouched. It may
still be a private copy from an older checkout. After successful `switch`
or branch `checkout`, including an already detached HEAD, use the same
bounded donor search to decide whether verified repair is worthwhile.
The opt-outs above bypass this work. Path checkout, receive-side updates
and other users of the projection engine do not initiate a scan.

For an index of size N, inspect K = min(N, 50) slots. Skip the probe if
K < 5 or no donor is available. Slot i uses floor(i × (N − 1) / (K − 1)),
including both endpoints. Ineligible entries consume their slot. Compare
regular files with same-path donors matching the blob, mode, volume and
byte count. A shared block or two fresh records with the same lineage end
the probe immediately, even if the target stat cache is cold. Darwin uses
`F_LOG2PHYS_EXT` and Linux uses `FIEMAP`, bounded to eight extents per
file per comparison. Both descriptor probes live in the existing audited
`rgit-fs-macos` crate. An incomplete comparison cannot establish privacy.

A distinct file counts once when its size, inode, device, mtime and ctime
match the index. Continue looking for sharing through the last slot even
after five matches. Five or more votes and no shared sample trigger the
full pass. This is a heuristic. A single shared sample can leave other
private files alone, and a stat match can hide an active mapped writer.

The pass takes a new destination index lock, reloads that index, and
holds the lock without publishing any index bytes. A concurrent `add`
that finished before the lock remains authoritative. Only this checkout
is eligible for replacement. The existing donor limits and pin still
apply to every path, including paths outside the sample. The pass holds
the common ledger lock, probes clone and exchange support, and uses the
same target verification and atomic exchange as explicit reshare below.
Each private donor clone has to hash to the verified target image. A
failure, including a busy lock, cannot fail the completed checkout.
Explicit reshare remains responsible for interrupted-entry recovery.

### `worktree reshare [--dry-run] [--verbose]`

Reshare scans every present, non-bare worktree of the repository. Each
candidate is a stage-0 regular tracked file that is not empty, has no
conflict, and is clean. Candidates are grouped by volume, blob ID, mode
and length. Only groups with at least two members are read. Each member is
re-checked for unchanged identity, size and timestamps, then hashed.

Reshare runs no external filters, including Git LFS. The raw bytes must
hash to the indexed blob, or the same read must prove a supported
conversion. Built-in conversions use the worktree's attributes. For
`filter=lfs`, rgit constructs the canonical three-line v1 pointer from the
payload's SHA-256 and byte count, then hashes that pointer as a Git blob
in the repository's object format. Its ID must match the index. This works
even with a cold stat cache. A pointer already on disk passes the raw
check. Other external conversions and extended LFS pointers whose
hydrated bytes cannot be verified this way are skipped. Grouping uses the
raw content digest, so two forms of one blob stay separate.

Reshare skips hard links, files owned by another user, and files with BSD
flags or non-system extended attributes. In each byte-identical group,
one canonical member is kept and every other member becomes a candidate.
`--dry-run` reports the candidates and bytes and writes nothing. It takes no
lock.

A live run holds the ledger advisory guard in the common directory for its
whole duration. Before the first replacement, it probes every affected
volume for clone and atomic-exchange support, and refuses if either is
missing. It then replaces each target as follows:

1. Clone the canonical file into `.rgit-reshare-<suffix>-<digest>` beside
   the target. Give the clone the target's permission bits and modification
   time, strip inherited attributes, read it back against the digest, and
   sync it.
2. Check again that the target has the observed identity, size, timestamps
   and digest.
3. Swap the names atomically with `RENAME_EXCHANGE` (Linux) or
   `RENAME_SWAP` (macOS). Neither entry is unlinked by the swap.
4. If the displaced entry is the observed file with the observed bytes,
   unlink it. Otherwise swap back and unlink only the entry proven to be
   rgit's clone. If an entry cannot be proven, it is kept and reported.
5. Keep the old file open across the unlink. If its size or modification
   time changed during that window (an in-place writer), copy its bytes to
   `.rgit-reshare-recovered-<suffix>` and report that file.

Before exchange, reshare renames the private clone without replacement to
`.rgit-reshare-v2-<original inode>-<clone inode>-<digest>`. Either inode
can occupy the private name after an interruption. Recovery skips tracked
names and checks both identities against the private entry and its tracked
peer in the same directory. Both must still hold the expected bytes.
An earlier version accepted any name with a matching digest suffix and
could remove a user file. Older entries and crashes before the binding
rename now require manual review. A crash releases the ledger guard.
A subsequent run can lock the existing inode without removing it.

A writer can modify the published clone while a second writer changes the
displaced file. Rollback restores the displaced file and retains the clone
under its private name if the clone no longer matches the verified bytes.

### Sharing ledger

`rgit-cow-ledger` records `(volume, inode)` with the size and timestamps
observed after publication, plus a lineage, which is the inode of the
original donor. A record is fresh while the file still matches it. Content
writes change `ctime`. Fresh records with the same lineage share extents, so
reshare skips them and a repeated dry run reports nothing. Checkout merges
its clone records best-effort under the ledger lock, without a drive flush
of its own. Reshare rewrites the
ledger with the records it proved. The ledger never justifies a write. It
only lets reshare skip work: a lost, stale or damaged ledger means verified
work is repeated, and nothing else.

## Consequences

- Clones are byte-identical to ordinary checkout output, or they are not
  used. Each cloned file costs one read-back of its bytes, and conversions
  and filters still run.
- Reshare replaces an inode. Index stat data for that worktree stops
  matching, so the next status re-hashes the file and finds it clean.
- Clone metadata: macOS ACLs are not visible through the extended-attribute
  list, so a donor ACL is inherited. Donors must belong to the current user.
- Reshare skips files with extended attributes (other than Linux
  `security.*` labels and macOS `com.apple.provenance`), hard links and BSD
  flags, because replacing them would drop or change that metadata.
- Since PWR-608, `worktree reshare` also runs directly from a linked
  reftable checkout. The scan still uses each checkout's own index and
  verifies the bytes of each candidate before replacement.
- Windows and other platforms have no reflink path. `always` and `reshare`
  are refused there.

## Verification

`crates/rgit-cli/tests/cow_reflink_worktree.rs` (REQ-FS-980..989) checks
extent sharing independently of rgit, through `fcntl(F_LOG2PHYS_EXT)` on
macOS and `filefrag` on Linux, after an `fsync`. It covers `worktree add`,
`switch`, `checkout`, `reset --hard`, local `clone` and `reshare`, across
SHA-1/SHA-256 × files/reftable. C Git provides the oracle bytes for
conversions and cleanliness. The tests cover:

- isolation in both directions;
- the never mode, a simulated non-reflink volume (`cow.before-clone:error`)
  and the `always` refusal before any write;
- an attribute mismatch, a dirty donor, and a donor edited during a paused
  clone (`cow.before-clone:pause`);
- reshare in dry-run and live modes, with dirty, untracked and hard-linked
  files protected and permissions and mtime preserved;
- crashes at `worktree.reshare.before-clone`, `before-exchange`,
  `after-exchange` and `before-ledger`, with recovery and retention of
  unproven entries.

The fixtures rewrite their starting files, because a Git build may already
reflink identical blobs. Volumes that cannot clone skip only the sharing
assertions, and say so.

`cow_multivolume_donors.rs` (REQ-APFS-700..705) checks scan and index counts,
the byte budget, retry after an in-place race, pin precedence, and isolation
from corrupt indexes and symlink parents. Set `RGIT_TEST_SECOND_VOLUME` to
a writable directory on another filesystem to run the two-volume case.
Otherwise debug builds simulate the first volume's device ID.

`cow_lfs_filter_sharing.rs` (PWR-668, REQ-APFS-710..717) uses local
single-shot and delayed process filters and, when installed, Git LFS.
The tests check launch logs, content and extent sharing independently.
The APFS helper also pins the mapped, edited LFS file as a checkout donor
and verifies rejection in both mapping phases.

`cow_sampled_repair.rs` and the core sampling property test
(REQ-APFS-720..727) cover the threshold, last-slot veto, one-probe return,
opt-outs, exact index preservation, retry after failure, clone metadata
and both native mapping phases. The automatic mapping test also requires
an unsampled clean file to be replaced during the same switch.

### Native APFS mapping gates (PWR-174)

`native_apfs_live_and_final_unmap_reshare_gates` (REQ-FS-981) runs
`tests/support/reshare_mmap.py` on SHA-1/files and SHA-256/reftable. Like
the status gate, it maps a clean duplicate in a linked worktree with libc
`mmap(PROT_READ|PROT_WRITE, MAP_SHARED)`, closes the mapper file descriptor
(checked with `EBADF`), and never calls `msync` or `fsync`.

1. A baseline dry run must offer the mapped file as a candidate.
2. The helper edits the file through the mapping without changing its size.
   An independent reader must see the new bytes.
3. In the live phase, the mapping stays open. The observed `mtime` and
   `ctime` did not change, so `lstat` cannot reveal the edit. In the
   final-unmap phase, the helper unmaps before any rgit process runs.
4. A dry run and a live reshare must both report the file as
   `skipped …: modified` and must not offer or replace it. The same live run
   must still reshare an unmapped duplicate in that worktree.
5. Afterwards, the file must keep its inode at its path and still hold the
   edited bytes. In the live phase, a further write through the mapping must
   be visible to an independent reader, which proves that the mapping still
   backs the path.

The Rust test then checks the final bytes after every process has exited,
the ` M big.bin` reported by C Git, the clean donor and the extent sharing.
An anti-vacuity mutation shows the gate is effective: grouping by index blob
instead of content digest, with the dirty check removed, fails both phases
because the dry run offers the edit. The gate depends on content hashing,
not on metadata.

The PWR-616 tests pause around the exchange, change both names, and
compare both byte images after rollback and a fresh run. They also abort
at the clone, exchange and ledger cuts and check protected files, lock
ownership and physical sharing on retry.
