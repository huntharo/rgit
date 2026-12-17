# Crash and corruption differential audit

For an agent-led campaign, use the
[crash-fuzz audit skill](../.agents/skills/rgit-crash-fuzz-audit/SKILL.md).

`scripts/crash_fuzz_harness.py` builds disposable C Git fixtures and runs the
same write command with C Git and `rgit`. Each case starts from a fresh
repository. The fixture includes hundreds of blobs, divergent branches, and
an unreachable blob for pruning commands. The commit-graph fixture adds 320
commits and writes changed-path Bloom data. The geometric repack fixture
builds several small packs; restore rewrites a one-megabyte tracked file;
annotated tag writes a 48 KiB message.
The harness records a calibrated
command duration, kill delay, whether the child was alive, and whether the
post-kill file inventory changed. Only an alive process with a changed
inventory counts as a mid-flight kill. This does not timestamp the exact disk
write at the instant of `SIGKILL`. Early exits and kills with no observed
change remain visible in the JSON scorecard. Cases without a landed
kill are marked `missed_window`. A clean repository whose operation cannot
be retried or aborted is marked `retry_failed`.

Run with a release binary and a report directory outside tracked source:

```sh
python3 scripts/crash_fuzz_harness.py \
  --seed 852 --ops all --rounds 3 --storm-kills 3 \
  --hash-formats sha1,sha256 --ref-formats files,reftable \
  --include-byte-fuzz --rgit-bin "$PWD/target/release/rgit" \
  --report-dir /tmp/rgit-crash-fuzz-852
```

`scorecard.json` contains every process result, both strict fsck results after
each kill and after retry, lock and temporary-file inventories, recovered
history checks, diagnostic classes, and post-kill and final file listings.
`scorecard.md` is a
compact operation summary. A failed case copies the affected repository and
its complete case JSON into `failures/`. `--replay-case` accepts a case JSON
and restricts the next run to its seed, operation, engine, hash, and ref format.
Byte corruption results are in `byte-scorecard.json`. Each present artifact
is tested with a seeded torn suffix, truncation, zeroed header and trailer,
and a single bit flip.
`rgit_extra_detection` means `rgit fsck` rejected a mutated file that C Git's
strict fsck accepted. `failure` means C Git detected corruption that `rgit`
missed. Different nonzero exit codes count as the same detection outcome.
The same label covers a killed clone whose newly created `.git` directory has
no `HEAD` yet. C Git's fsck can accept that transitional directory, while
`rgit fsck` rejects it. The retry removes the incomplete clone directory and
starts a fresh clone.

The PWR-852 regression cases cover four fsck boundary conditions. An
interrupted worktree add can leave an empty administration directory before
its `gitdir` marker is written. Strict fsck skips that unpublished directory
on files and reftable repositories. A malformed `core.filemode` Boolean in
`.git/config` fails strict fsck before the object walk, as it does in C Git.
A C Git MIDX written during repack can also name a verified temporary pack
index of the form `.tmp-<digits>-pack-<hash>.idx`. Strict fsck accepts that
name after checking its pack and index, matching C Git on both hash formats.
An orphan `.tmp-<digits>-pack-<hash>.idx` with no corresponding temporary
pack is ignored during ordinary pack discovery; it cannot shadow the
published pack index. A temporary name referenced by MIDX remains eligible
for verification, including checksum rejection if that physical index is
corrupted.

The harness removes standard locks only after its own child has exited. It
never removes arbitrary temporary files. A killed sequencer command can need
an operation-specific abort before retry. Those cases are recorded as recovery
failures for manual inspection. The byte mode deletes a corrupted derived
artifact before trying a Git rebuild. Corrupt source objects and refs remain
available in failure bundles.
Bundle recovery removes the killed child's `result.bundle.lock` and partial
output inside the disposable fixture. A killed C Git `pack-refs` can leave
`packed-refs.new`; recovery removes that file before retry.
A killed `apply` can leave a partially written `tracked.txt`; recovery restores
that touched file from `HEAD` before retrying the patch.
