---
name: rgit-crash-fuzz-audit
description: Run seeded SIGKILL and byte-corruption differential campaigns against release rgit and black-box C Git. Use for explicit crash-recovery, disk-artifact, or strict-fsck parity audits and replay requests, not routine CI or failpoint-only tests.
---

# Crash and corruption audit

Use the existing [harness](../../../scripts/crash_fuzz_harness.py) and its
[runbook](../../../docs/crash-fuzzing.md). It covers disk-writing command
variants with fresh synthetic repositories, adaptive kill delays, repeated
kills, cross-tool strict fsck, recovery checks, and seeded byte damage. The
full campaign is a deliberate local audit; CI runs pinned Rust regressions,
not the sweep.

## Run a campaign

1. Work only in this thread's assigned rgit worktree. Use C Git solely as a
   black-box CLI on disposable fixtures; never read its source or tests.
   Record the commit, both binary versions, seed, and selected axes.
2. Follow [local CPU checkout](../../../docs/local-cpu-checkout.md): reserve
   the heavy-build count (8 on this 18-core host) for the locked release build
   and 4 or 8 for the campaign. Cap Cargo and Rust/Rayon/Tokio workers to the
   granted count, and release every grant on success or failure. Build with
   `cargo build --release -p rgit-cli --bin rgit --locked`.
3. Run from the worktree with an ignored report directory. For example:

   ```sh
   python3 scripts/crash_fuzz_harness.py \
     --seed 852 --ops all --rounds 1 --storm-kills 3 \
     --hash-formats sha1,sha256 --ref-formats files,reftable \
     --include-byte-fuzz --rgit-bin "$PWD/target/release/rgit" \
     --report-dir "$PWD/.local/crash-fuzz-852"
   ```

   Adjust seed, rounds, storm length, operation list, and binaries to the
   request. Run `python3 -m unittest scripts/test_crash_fuzz_harness.py`
   after changing the harness.

## Interpret and replay

- Read `scorecard.json`, `byte-scorecard.json`, and `scorecard.md`. Count
  `killed_mid_flight` separately from early exits and `missed_window` cases;
  a campaign with zero landed kills for an operation/engine has a coverage
  gap. Enlarge only that fixture or run a focused offset/round supplement,
  then report both campaigns.
- Compare post-kill locks, temporary files, and quarantine directories for
  each engine. Check **both** `git fsck --full --strict` and
  `rgit fsck --full --strict` after each kill and after recovery, plus baseline
  history and untouched worktree content. Inspect every failure, panic, hang,
  retry failure, harness error, and fsck disagreement. An rgit-only rejection
  needs classification; it is not proof of corruption by itself.
- Preserve failure bundles and replay one with
  `python3 scripts/crash_fuzz_harness.py --replay-case <case.json> --rgit-bin <release-rgit> --report-dir <new-report-dir>`.
  Keep the original bundle unmodified. For a real rgit defect, add an
  independent deterministic Rust regression that fails before the fix, repair
  the root cause, and rerun the exact seed against a rebuilt release binary.
  Update formal requirements and the relevant policy/spec gates when behavior
  changes. Use [ADR-0003](../../../docs/decisions/0003-local-write-lifecycle.md)
  for write-lifecycle fixes.
- Report the exact sampled counts and limits. A zero-miss byte scorecard means
  no missed detection **in that corpus**; it does not establish complete
  corruption parity. Distinguish the full sweep from later targeted replays
  and from the regressions that CI runs.
