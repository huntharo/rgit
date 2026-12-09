# 0005. Zero-gix verified architecture

**Status** Accepted for the v1 target architecture, 2026-12-08

**Scope** [PWR-314](https://linear.app/pwrdrvr/issue/PWR-314), [rgit project P-PWR-11](https://linear.app/pwrdrvr/project/rgit-36a81e321166)

## Context

[ADR-0001](0001-read-only-gitoxide-foundation.md) adopted Gitoxide to establish
read-only compatibility quickly. At the v1 baseline, `rgit` uses `gix` 0.90.0.
Its workspace lockfile contains 162 package entries, including 51 entries
named `gix-*`, the top-level `gix` package, and the local workspace crates.
These are lockfile counts across platforms and features. The Gitoxide
baseline provides zero formal verification evidence for rgit's requirements,
offers neither rgit's anchored file-descriptor contract nor its APFS
writable-mmap contract, and ships no production `gix-reftable` backend at the
measured revision.

The [2026-12-08 loccount 2.29 and Git velocity snapshot](../loc-benchmarks.md)
records product SLOC separately from tests, docs, build and translation
work, and extras. The measured revisions put rgit's product at 7,795 SLOC
with 13,267 SLOC of tests and oracles, Gitoxide's product at roughly 273,000
SLOC, and C Git's product at roughly 312,000 SLOC. In the 30 days ending at
each checkout's own tip, Gitoxide had 440 non-merge commits and roughly
54,000 net product lines. C Git had 188 non-merge commits and about 1,200
net product lines. These figures describe the code surfaces and churn at
the pinned revisions. The migration is sized and accepted by compatibility
slice and proof coverage.

## Decision

Phase out Gitoxide in v1. Build a clean-room, pure-Rust Git engine whose
Sans-I/O kernel consumes bytes and typed state and returns values or explicit
effect plans. Repository orchestration applies effects only through the
capability that owns them. Hold to the native path and error contracts in
[compatibility.md](../compatibility.md).

| Layer | Contract |
| --- | --- |
| `crates/rgit-kernel/` | Zero external dependencies, `#![no_std]` with `alloc`, and `#![forbid(unsafe_code)]`. Owns codecs, input validation, graph algorithms, and pure write planning. Implement within Google Anneal MIR Profile v2 and prove the in-scope functions against named requirements. |
| `crates/rgit-core/src/fsx/` | Handle-anchored filesystem boundary for Worktree, GitDir and CommonDir. Linux uses `openat2` for confined descent and `renameat2` for exclusive publication. macOS uses descriptor-relative `openat` and `O_NOFOLLOW`, APFS exclusive rename with `RENAME_EXCL`, and `clonefile` for eligible CoW worktrees. Windows uses NTFS `RootDirectory` handle-relative opens, renames and links through reviewed safe wrappers. |
| `crates/rgit-core/` | Owns discovery, orchestration, capability preflight and OS effect sequencing. Passes facts into the kernel, checks assumptions about held resources, and translates effect results into typed outcomes. |
| `crates/rgit-cli/` | Owns argument parsing, output and exit codes. Calls `rgit-core` for repository operations. |
| `formal/spec/` and `formal/spec/requirements.json` | Standalone Lean 4 requirements, Git invariants and crash-recovery state machine. The ledger binds stable requirement IDs to Lean declarations and Rust functions or native oracles. |
| `formal/anneal/` | Profile v2 specs, proofs, and verification requests that bind checked Rust MIR to the requirements. CI retains and inspects Receipt Schema v3 evidence and exercises anti-vacuity Rust mutations. |

The CLI depends on core. Core calls the kernel and the `fsx` boundary.
The kernel has no dependency on core, operating systems or the verification
toolchain. The [verification SOP](../formal-verification.md) defines the
scope, evidence and acceptance criteria of each tier.

Apply [ADR-0003](0003-local-write-lifecycle.md) for object durability before
publication, lock ownership, compare-and-swap under the lock, and recovery.
Extend [ADR-0004](0004-anchored-filesystem-access.md) to reads and native
anchoring on all three target platforms. Missing safe primitives or repository
capabilities must produce typed refusal. Clone operations must preserve the
anchored namespace and the APFS live and final-unmap content contract.
Use separate verification for files refs and native reftable stack publication
and compaction. Keep SHA-1 and SHA-256 in scope.

## Clean-room policy

Use published interface and format specifications, black-box C Git behavior
on independent fixtures, and approved benchmark metadata. Contributors and
agents must never read C Git source files or copy or translate GPL-2.0
implementation code. Access to `~/github/git` is restricted to `git ls-files`,
`git log --numstat`, `git rev-parse`, and
`/Users/huntharo/.local/bin/loccount` for metadata. Run black-box C Git against
test fixtures outside that checkout. Gitoxide's MIT OR Apache-2.0 metadata
and architectural concepts may inform independently written designs. Copying
or translating its code is prohibited. Keep requirement and fixture provenance
reviewable. Runtime code cannot invoke C Git, shells, hooks or helpers.

## Migration and consequences

1. Land the Lean requirements, zero-dependency kernel, and native filesystem
   contracts in parallel.
2. Replace `gix` read paths with the clean-room read layer, integrate the
   verified primitives, extend anchored access to status and diff, and land
   native reftable with its stack and lifecycle oracles.
3. Finish G1 local workflows and remove `gix` from the workspace dependency
   graph. Gate releases on zero `gix` and zero C Git runtime
   invocations, and on native Linux, macOS and Windows conformance.
4. Add connected workflows after G1 and the dependency cutover, with an
   explicit fail-closed execution policy.

Continuing with `gix` during the cutover preserves the existing experimental
read surface while replacements gain differential coverage. The new kernel
and the three filesystem backends add implementation and maintenance work.
Proof receipts cover the declared MIR configuration and properties. Native
oracles supply the evidence for syscall behavior, file-system behavior and
interoperability. The current platform guarantees remain recorded in
[ADR-0004](0004-anchored-filesystem-access.md) until their replacements pass
the native gates.
