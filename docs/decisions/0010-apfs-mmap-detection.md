# 0010. APFS write generations and worktree inspection

Accepted. [PWR-578](https://linear.app/pwrdrvr/issue/PWR-578) established the
native observations. [PWR-588](https://linear.app/pwrdrvr/issue/PWR-588) uses
them for default worktree inspection.

## Decision

Status, worktree diff and add use Git stat data for non-racy entries.
Status and worktree diff also use precise filesystem monitor replies.
On macOS APFS, accepting either match for a regular file requires a
positive live `ATTR_CMN_GEN_COUNT`, even with a fresh C Git index and
no sidecar. This permits a clean first scan without opening every leaf.
A zero or unavailable generation forces content verification. This
includes a shared `PROT_READ` mapping from an `O_RDWR` descriptor.

After final unmap the generation is positive again. The observed ctime
advance invalidates an ordinary stat match with default Git settings.
A verified baseline also catches a changed generation when ctime is
ignored. Without a baseline, a positive generation alone cannot detect
past writes if the configured stat checks or monitor miss the edit.

Status and worktree diff can record a baseline when a stat mismatch
leads to a content read that confirms the indexed bytes. A stat or
monitor match alone never creates a baseline.

For an eligible stage-zero regular file, rgit samples a positive generation
on the same held descriptor it uses to read the file. It hashes the exact
bytes and checks the Git mode and blob ID against the index row. It then
samples the generation again and checks descriptor identity, size, mode,
mtime and ctime against the metadata from opening the descriptor. Only
matching positive generations and unchanged metadata can seed a baseline.

Subsequent commands check the baseline's object ID and mode against the
index. They observe directory entries in chunks through an independent
read descriptor opened relative to the held worktree directory. Each
`getattrlistbulk` call returns names, object types and metadata, including
`ATTR_CMN_GEN_COUNT`. The decoder checks framing, bounds and returned
attribute masks. Reusing a baseline requires an exact byte name, a regular file,
matching device, file ID, size and nanosecond timestamps, an executable
bit consistent with current `core.filemode`, and the same positive
generation. Each visited parent is batched at most
once per inspection. An unavailable or ambiguous observation falls back
to descriptor-based content verification.

The sidecar is `rgit-apfs-gen` in the per-worktree Git directory. Its
versioned format has a SHA-256 checksum for accidental corruption and
preserves native path bytes. The cache is optional derived data. Invalid data,
a held lock, racy timestamps, conflicts, filters and
conversion rules all decline generation reuse. A non-APFS observation
also declines reuse. Set the repository-local `rgit.apfsGenCache=never`
or `false` to disable baseline reads and writes. The live check remains
active. The default is `auto`.

Publication follows [ADR-0003](0003-local-write-lifecycle.md). The writer
takes the exclusive generation cache advisory guard, compares the previous image
under the guard, writes and syncs a unique temporary file, then publishes
by rename and syncs the parent. Inspection succeeds when publication
cannot proceed, including in an unwritable Git directory. Readers probe for a live
writer without creating a file. The kernel releases the guard on exit. The cache transaction has no
index or ref writes. The existing publication model covers CAS before
publish and whole-image crash safety in `RgitSpec.WriteLifecycle`.
The APFS ledger records the native evidence for this sidecar.

Darwin documents equality of nonzero write generations for the same
filesystem object as evidence of identical data. `st_gen` is a distinct
inode field. A live process scan cannot supply historical evidence. The
mapper can close its descriptor, change protections, exit or unmap before
inspection. A descriptor or bulk attribute query is independent of mapper
enumeration and process permissions.
[Darwin getattrlist(2)](https://man.freebsd.org/cgi/man.cgi?manpath=macOS+27.0&query=getattrlist&sektion=2)
[Darwin getattrlistbulk(2)](https://github.com/apple-oss-distributions/xnu/blob/main/bsd/man/man2/getattrlistbulk.2)

## Native observations

The clean-room probe used public Darwin SDK headers and the local
`getattrlist(2)`, `stat(2)`, `mmap(2)`, `munmap(2)` and `msync(2)`
manual pages, then exercised APFS on macOS 27.2.1 (26B131), arm64. The
volume reported support for `VOL_CAP_FMT_WRITE_GENERATION_COUNT`. A writer
changed bytes without changing file size and closed the mapping descriptor
before the write. A separate descriptor verified the visible bytes.

| Observation | APFS write generation | Other metadata |
| --- | --- | --- |
| Unmapped file | Valid | Baseline |
| `MAP_SHARED / PROT_READ` from an `O_RDONLY` descriptor | Same as baseline | Unchanged |
| Writable shared mapping after closing its descriptor | Zero before and after the edit | Size, mtime, ctime and birth time unchanged |
| Writable mapping unmapped while a read-only mapping remains | Zero | Edited bytes visible with the same stat fields |
| Final unmap | A different nonzero generation | ctime advanced. mtime, `ATTR_CMN_MODTIME`, birth time and size stayed the same. |
| Read-only mapping from an `O_RDWR` descriptor, then protection upgraded or downgraded | Zero for all three protections | ctime advanced after final unmap |
| `msync(MS_SYNC)` followed by another mapped write | Zero while still mapped | `msync` advanced mtime and ctime. The subsequent write left those times alone until final unmap. |

A same-UID region query found both live maps. The read-only map from an
`O_RDWR` descriptor reported current protection `PROT_READ` and writable
maximum protection. Current read-only protection alone cannot rule out a
write. The final-unmap attributes were also sampled three seconds later
with the same result. Autonomous pageout was not forced. The descriptor
probe returned no APFS generation on a mounted HFS+ disk image.

On Linux 7.0.14 (arm64 LinuxKit), a second same-size write to an already
dirty mapped page changed the bytes on both overlayfs and tmpfs. Size,
mtime and ctime stayed equal to the baseline taken after the first write,
through the second write and final unmap. Windows mmap metadata was
outside the environments measured here.

## PWR-578 probe measurements

The macOS APFS fixture held 8,000 tracked 4 KiB files in one directory,
with a C Git index and old file mtimes. A single file was mapped for each
mapped case, with the mapper descriptor closed. The writable case changed
one byte and both commands reported exactly that file. The measurements
are medians in milliseconds on a shared Apple M5 Max host, after two warmup
runs and with 11 samples per binary and case. Binary order alternated.
Both release binaries used Rust 1.94.1 and default configuration.

| Mapping | Baseline status | Candidate status | Baseline diff | Candidate diff | Probe only |
| --- | ---: | ---: | ---: | ---: | ---: |
| Unmapped | 119.6 | 118.8 | 170.4 | 175.3 | 97.9 |
| Read-only | 203.6 | 211.2 | 129.5 | 118.4 | 144.6 |
| One writable edit | 122.3 | 125.9 | 160.0 | 137.4 | 87.7 |

The baseline was `ed980aa`. The commands were
`status --porcelain=v1 -uno -z` and `diff --name-only -z`.
The probe-only column is a separate C harness that opens each leaf
relative to a held directory and calls the same two Darwin APIs as the
Rust probe. It reported zero unavailable generations with no mapping
or a read-only mapping and exactly one with a writable mapping. This
table measures the cost of the generation pass on its own. The command
measurements include full content verification in both builds and vary
with shared-host load.

## PWR-588 release measurements

These historical builds verified all files on a cold scan. The before
build was `bbdce3f`. Both builds used Rust 1.94.1 and default
configuration on a shared Apple M5 Max running macOS 27.2.1 (26B131).
The fixture used a C Git index and 8,000 tracked 4 KiB files with old mtimes
in a single APFS directory. Each cell gives median elapsed milliseconds
over 11 fresh processes after two warmups. Build order alternated within
each pair. A cold sample starts without the sidecar and includes
publication. The OS file cache was warm in all four cases.

| Worktree | Status before | Status after | Diff before | Diff after |
| --- | ---: | ---: | ---: | ---: |
| Unmapped, sidecar cold | 304.3 | 395.8 | 320.0 | 376.8 |
| Unmapped, sidecar warm | 310.3 | 38.5 | 309.3 | 56.0 |
| One read-only shared mapping, sidecar warm | 403.2 | 68.5 | 322.7 | 68.7 |
| One writable shared mapping with an edit, sidecar warm | 314.0 | 63.9 | 320.6 | 54.0 |

The commands were `status --porcelain=v1 -uno -z` and
`diff --name-only -z`. Both builds reported exactly the edited path in
the writable case, and the index byte image matched throughout. The
cold run pays for descriptor checks and cache publication. The warm
unmapped median was 8.1× faster for status and 5.5× faster for diff.

## Verification

- The native descriptor oracle in `apfs_mmap_detection` measures generations
  before, during and after shared mappings while independent processes check
  bytes and porcelain output.
- `apfs_generation_cache` compares bulk attributes with an independent
  descriptor and uses `inspect.before-leaf-open` to prove zero tracked
  leaf opens on clean C Git indexes and after baseline reuse. It covers both object formats,
  linked worktree isolation, read-only mappings, potential write mappings
  and live edits with closed descriptors, including after final unmap.
- Cache recovery is tested with malformed, truncated and stale images, a
  foreign lock, an unwritable Git directory, and crash cuts before the lock,
  after acquisition, after writing, and before and after rename. A
  competing writer publishes between observation and lock acquisition to
  test the CAS. A paused content read proves that matching bytes alone cannot
  seed a baseline when the generation changes during the read.
