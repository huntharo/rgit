# 0010. APFS write generations and worktree inspection

Status: native probe tested. Default acceleration requires a verified
generation baseline. [PWR-578](https://linear.app/pwrdrvr/issue/PWR-578).

## Decision

Default status and diff continue to verify tracked content. Ordinary Git
index rows carry timestamps, identity fields, size, mode and a blob ID.
They carry no APFS write generation from the moment the bytes were
verified. A current nonzero generation alone gives no information about
whether a final-unmapped write postdates the index.

`rgit-fs-macos` exposes the APFS write generation of a held descriptor.
It checks the filesystem type with `fstatfs` and reads
`ATTR_CMN_GEN_COUNT` using `fgetattrlist` with
`FSOPT_ATTR_CMN_EXTENDED` and `ATTR_CMN_RETURNED_ATTRS`. The probe
accepts only a complete result with a nonzero generation. A missing
attribute, malformed result, zero, or a non-APFS volume provides no
generation. System call errors retain their OS cause. The probe reads no
file content and uses two system calls per APFS descriptor, independent
of process count. In this change it is linked only into tests.

`getattrlist(2)` documents equality of nonzero write generations for the
same filesystem object as evidence of identical data. `munmap(2)`
describes file-backed writeback as implementation-dependent. It gives no
guarantee that an index timestamp changes by the time a fresh process can
read bytes dirtied through a mapping. `st_gen`, the stat inode generation,
is a different field. Repeated observations of change time advancing on
final unmap do not establish the timestamp guarantee needed by the
default policy.

A live process scan cannot supply historical evidence. A mapper can close
the only descriptor, change protections, exit, or unmap before inspection.
There is also a permission boundary. On the test host, an unprivileged
`PROC_PIDREGIONPATHINFO` query against PID 1 returned `EPERM`.
Process enumeration is unnecessary for the descriptor probe and would
add process-dependent work to every inspection.

The [stat-cache opt-in](0008-opt-in-status-stat-trust.md) keeps its
existing semantics. Linux and Windows retain their existing defaults.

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

## Worktree measurements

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

## Verification

- `apfs_mmap_detection::default_status_and_diff_see_native_shared_mapping_edits`
  uses a non-racy index built by C Git. Fresh processes check the APFS
  generation, status and diff during the live mapping, after the writable
  unmap with a read-only mapping still present, and after final unmap.
  The test verifies the bytes independently and checks the index byte
  image before and after.
- Existing closed-descriptor live and final-unmap APFS gates remain
  unchanged. The decoder rejects absent, zero, truncated and inconsistent
  generation records.
- Before enabling an APFS fast path, a writer must bind the verified blob
  ID to the filesystem object and a stable generation captured around the
  content read. Readers must validate that binding and fall back to content
  for ordinary Git indexes, missing or incompatible baselines, and
  ambiguous observations. Any persisted baseline would need transaction
  and recovery coverage under [ADR-0003](0003-local-write-lifecycle.md).
