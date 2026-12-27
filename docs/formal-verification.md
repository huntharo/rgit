# Formal verification procedures

Use these procedures for the [zero-gix architecture](decisions/0005-zero-gix-verified-architecture.md).
Apply every tier affected by a requirement change. The three tiers address
different claims about the same behavior.

| Tier | Evidence | Execution |
| --- | --- | --- |
| 1. Git requirements and recovery model | Lean kernel checks on standalone models in `formal/spec/`, plus `formal/spec/requirements.json` traceability | Pinned Lean 4 toolchain locally and in CI |
| 2. Rust kernel refinement | Anneal Profile v2 proofs over captured `rgit-kernel` MIR in `formal/anneal/`, inspected v3 receipts, and negative mutation results | Pinned Google Anneal `0.2.0-alpha.16` on `x86_64-unknown-linux-gnu` |
| 3. Filesystem and interoperability | Native crash, concurrency, APFS mmap, and black-box C Git oracles for `fsx`, core and CLI | Native Linux, macOS/APFS, and Windows/NTFS CI |

## Tier 1. Model the requirements in Lean 4

1. Start from public specifications and the repository contracts in
   [ADR-0003](decisions/0003-local-write-lifecycle.md) and
   [ADR-0004](decisions/0004-anchored-filesystem-access.md). Write standalone
   definitions and model obligations in `formal/spec/` that can be built
   independently of the Rust code and Anneal. Record external assumptions
   such as synced object durability, lock identity and atomic rename in the
   modeled interface.
2. Give each subsystem a module and prove what callers rely on.

   | Module | Required properties |
   | --- | --- |
   | `RgitSpec.Object` | Object kind, length framing, SHA-1/SHA-256 identity, reachability, and objects before names. |
   | `RgitSpec.Dag` | Acyclic finite ancestry, sound topological ordering, and completeness and maximality of best common ancestors. |
   | `RgitSpec.PathSafety` | Native relative path validation, including empty, dot and parent components, NUL, separator policy, and platform-specific `.git` aliases. Model confinement under a no-follow anchored resolver. |
   | `RgitSpec.Index` | Strict `(path bytes, stage)` ordering, stage-zero exclusivity, and permitted modes after decoding. Rust tests cover binary framing. |
   | `RgitSpec.WriteLifecycle` | Preflight before writes, object sync before locking, identity and CAS while locked, reflog append, rename, and directory sync. At every crash cut, published files are wholly old or new, published names refer to available durable objects under the model assumptions, and no foreign lock is published or removed. Partial log writes and syscall atomicity require native testing. |
   | `RgitSpec.Reftable` | Key prefix round trips with explicit restart markers and newest-record retention through compaction. Stack ordering is a premise. Publication recovery requires native tests. |

3. Run `(cd formal/spec && lake build)` with the checked-in Lean toolchain.
   Audit the transitive axiom dependencies of every ledger theorem, using
   Lean's `#print axioms` or the equivalent CI audit. Allow only `propext`,
   `Classical.choice`, and `Quot.sound`. Fail on any `sorry`, `admit`, custom
   axiom, or dependency on `sorryAx`, including in helper declarations.
4. Update `formal/spec/requirements.json` in the same change. Use stable IDs such
   as `REQ-OBJ-001`, `REQ-DAG-001`, `REQ-PATH-001`, `REQ-IDX-001`,
   `REQ-WRITE-001`, `REQ-REFTABLE-001` and `REQ-APFS-001`.
   Each entry identifies its tier (`lean_spec`, `anneal_mir`, or `os_oracle`),
   the exact `lean_theorem` and/or `rust_symbol` for the evidence at that tier,
   and a `status` of `specified`, `proven`, or `tested`. Use qualified
   declaration, function, or test names. CI validates the schema and unique
   IDs, resolves the named evidence, audits theorem axioms, and rejects loss
   of previously proven or tested coverage. Keep unverified obligations
   recorded as `specified`.

The ledger counts evidence by kind. A proven row is a statement about a
model. A tested row must resolve to a Rust test or registered case.
For a shared fixture, list its top-level tests in sorted `test_callers`.
Each must call the fixture directly as its first statement. CI protects the
list against silent changes along with the fixture symbol. Symbol
resolution cannot establish test quality, platform availability or execution.
For each `anneal_mir` row, list sorted `anneal_roots` from the request.
The union must equal the selection. These rows remain specified until the
separate Linux job supplies evidence for the exact revision.

CI passes `--base-ref` to protect statements and existing evidence on tested
and proven rows. When replacing a weak model claim with a test, preserve its
ID and statement and record the old theorem, new test and rationale under
`from`, `to` and `reason` in `formal/spec/evidence_changes.json`. Review
these entries as evidence reductions. They apply only to that exact
proven-to-tested transition. No exemption permits dropping a tested row.
For a deliberate revision of a tested contract, record the [exact one-way
transition](../formal/spec/README.md) and its rationale. Review the statement
and any in-file test rename together. All other evidence must stay unchanged.
Use [the model bridge](../formal/spec/README.md) to compare bounded examples
of path validation, DAG best bases, stage insertion and reftable behavior.

## Tier 2. Verify the Rust kernel with Anneal

The [selected unit](../formal/anneal/README.md) contains 78 roots, with 60 byte functions
checked on all 256 inputs and eighteen arithmetic routines over unrestricted
u64 words. The two-word routines cover the pack delta base, biased offset
digit, size digit placement, index entry alignment, reftable varint
continuation, reftable restart trailer size, corrected commit date
(REQ-ANNEAL-731), decimal object size accumulation (REQ-ANNEAL-740)
and tree entry length (REQ-ANNEAL-741). REQ-ANNEAL-742 through 744
cover the arithmetic and Rust callers. The four-word routines check decoded pkt-line digits
and commit-graph chunk spans (REQ-ANNEAL-730). REQ-ANNEAL-732 through
734 cover chunk decoding and date evaluation in Rust. The obligations
include exact return and unchanged caller memory. Typed adapters, decoder
loops, publication planning and I/O remain outside this unit. The eight
mutation shards cover 121 changes, including at least three algorithmic
mutations for each arithmetic routine. A dry run
checks coverage and sites. Only Linux verification establishes acceptance or
rejection for captured MIR.

### Kernel coding rules

- Use `#![no_std]`, `extern crate alloc` and `#![forbid(unsafe_code)]`.
  Keep zero external crate dependencies. Give the kernel input bytes and
  explicit state. Return typed values, errors or effect plans. Keep files,
  sockets, process execution, clocks and environment behind the core boundary.
- Use the admitted forms of integers, booleans, chars, arrays, slices,
  `&str`, owned structs, payload enums, `Option`, `Result`, `Vec`, and
  `Box`, including supported recursive types. Admission depends on the
  generated MIR, layout and exact `core` or `alloc` operation. Prefer
  checked arithmetic, bounded index loops with stated invariants, and sorted
  vectors or flat tables for lookup.
- Avoid maps, floats, trait objects, custom `Drop`, live formatting, and
  closures or iterator forms that lower to unsupported MIR. Keep raw
  pointers out of kernel code. Use typed error returns for malformed input
  and resource limits. Deny `clippy::unwrap_used` and `clippy::expect_used`
  and prove that panic paths are unreachable in the claimed input domain.

### Verify and inspect

1. Run the verifier on native x86-64 Linux or an equivalent Linux runner.
   Use the pinned `0.2.0-alpha.16` toolchain installed as in the Anneal workflow. Record the exact
   Anneal revision and capture, rustc, sysroot and Lean toolchain identities.
   Use the pinned CI configuration for all baseline and mutation runs.
2. For each unit under `formal/anneal/`, write `Specs.lean`, `Proof.lean`,
   and `request.json`. Specs use `Trusted.*`, admitted Lean modules and
   declared specification helpers to express Tier 1 predicates. Proofs
   may use bundled, audited `Anneal.*` libraries such as `Anneal.MirWp`,
   `Anneal.LoopInv`, and `Anneal.BitVec`. Declare the exact Rust roots,
   source files, imported spec closure, compilation target, features,
   cfgs, panic strategy and overflow settings. Prove functional refinement
   over stated inputs and error cases. For a panic-free claim, require an
   explicit no-abort effect property when using `panic=abort`. State
   termination separately where required.
3. Run baseline verification and offline inspection with a fresh artifact
   directory. The directory containing both outputs must exist.

   ```sh
   mkdir -p target/anneal-receipts
   cargo anneal verify --request formal/anneal/request.json \
     --receipt-out target/anneal-receipts/kernel.json --artifacts target/anneal-artifacts
   cargo anneal inspect target/anneal-receipts/kernel.json \
     --verify-artifacts target/anneal-artifacts --require-exact-artifacts \
     --unknown-fields deny --require-untainted --require-containment \
     --require-kernel-replay 1 --allowed-axioms Quot.sound,propext
   python3 formal/anneal/check_receipt.py target/anneal-receipts/kernel.json
   ```

4. Require Receipt Schema v3, `mir-profile-v2`, the expected x86-64 Linux
   target and compilation inputs, and successful inspection. Match
   `selected_unit_verified` or `crate_verified` to the declared scope.
   Check covered roots, theorem and specification closure, source and
   artifact digests, toolchain provenance, exclusions, assumptions, and
   deferred obligations against the ledger and PR. Require empty taints
   and no unexpected exclusions, axiom or feature admissions. Inspection requires
   containment and at least one replay kernel. Only `Quot.sound` and
   `propext` are permitted in the MIR audit. A separate check compares selected
   body IDs, capture settings and Rust file digests to the checkout. CI must refuse
   `--allow-sorry-in-proof`, unpinned Lean, unsandboxed elaboration, assumed
   stubs and other verification relaxations. Keep baseline receipts and
   retained artifacts with the CI run for seven days. Review assurance changes against the
   previous receipt when replacing evidence. CI verifies every `main` push
   and every pull request that changes an Anneal input under the
   [CI path gates](ci.md#ordering-and-path-gates).

The [pinned Anneal alpha guide](https://github.com/google/anneal/blob/7661de86150356a69dab18e3c8be57418b61fc76/docs/alpha.md)
describes capture and receipt verification. Its
[Profile Card](https://github.com/google/anneal/blob/7661de86150356a69dab18e3c8be57418b61fc76/docs/semantics/PROFILE_CARD.md)
documents the experimental correspondence, modeled allocator and aliasing
limits. Report the actual checked scope and assumptions. OS oracles and
platform tests remain required for integration.

### Mandatory anti-vacuity gate

Run a negative Rust mutation for every new or strengthened proof. Choose a
small, compiling, Profile v2-admitted change that violates the advertised
property on an input allowed by the specification. For example, change an
index ordering comparison, accept a forbidden parent component in a path
validator, or omit the durable-object precondition in a publication planner.

1. Verify the clean baseline and inspect its receipt.
2. In an isolated copy of the verification inputs, change only the Rust
   implementation. Replay the same specification, proof, root selection,
   toolchain and flags. Use fresh receipt and artifact paths.
3. Require `cargo anneal verify` to exit 1 and confirm the failure is at the
   expected Proof.lean line with the root-specific reduction diagnostic. A build error, unsupported-MIR rejection,
   operational failure or timeout leaves the gate unsatisfied.
4. Record the requirement ID, mutation diff or deterministic recipe, command,
   failing obligation and exit code in the PR and retain the log. Restore
   the baseline, rerun verification and inspection, and publish only clean
   evidence for the shipped source.

### Human review surface

In every proof or specification PR, list the exact requirements, theorem
statements, preconditions and effects, and the transitive helpers that give
those statements meaning. Include the spec surface golden files when used,
the `request.json` roots, compile flags, toolchain pins, and any change to
the verifier, audit rules or CI gating. The reviewer checks this surface
against the compatibility contract, inspects the matching receipts, and
confirms the negative mutation exercised the claimed property. Generated
artifacts and passing CI alone leave this review incomplete.

## Tier 3. Exercise the OS boundary and C Git interoperability

On native Linux, macOS/APFS, and Windows/NTFS, build the normal entry points.
Run the repository format, Clippy, and workspace test commands. Record the OS,
filesystem, selected backend, Git version, and any skipped capability in the
PR. A required native gate needs a passing native run.

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked
cargo test --release -p rgit-core --features failpoints --lib --locked \
  release_build_ignores_failpoint_environment
```

- **Lifecycle and failpoints.** Exercise supported workflows from an
  independent process. Abort, inject errors or pause at documented points,
  with failpoints enabled for test builds. Reopen the repository from a
  fresh process and compare observable state with the Tier 1 transition
  table. Check object availability and ordering, old-or-new publication,
  held and foreign lock preservation, CAS, reflog outcomes and retry
  behavior. Exercise reftable stack publication and compaction under the
  same model. Verify release-mode failpoint inertness. Process interruption
  exercises recovery visibility. A power-loss durability claim needs
  separately scoped evidence.
- **Concurrent swaps.** After the native backends land, assert
  `filesystem_hardening() == Anchored` on each platform. Pause at the
  relevant boundary, then race parent and leaf substitution, symlinks or
  NTFS junctions, unsupported leaf types such as FIFOs where available,
  and lock replacement or contested publication. Verify the effect stays
  under its held root or refuses, the operation completes in bounded time,
  and outside sentinels and foreign locks retain their contents and
  identity. Exercise worktree, per-worktree GitDir, and shared CommonDir
  roots. Include positive read and write cases.
- **APFS writable-mmap gates.** Run both PWR-174 cases on native APFS.
  Modify a tracked file through a writable `MAP_SHARED` mapping after
  closing the file descriptor and exercise the operation with the
  mapping live. Exercise again from a fresh process after the final
  unmap. Assert the relevant content, index and publication outcomes,
  including same-size changes despite misleading stat metadata. Preserve
  both cases for each new write workflow. Record CoW isolation checks for
  eligible cloned worktrees.
- **Black-box C Git.** Use an installed Git CLI on independently created
  fixtures. Compare command-visible behavior, object and tree IDs, and
  cross-tool reads and writes. Run `git fsck --strict` on the resulting
  repositories. Cover SHA-1 and SHA-256, loose and packed data, files refs
  and reftable as those capabilities ship. Apply the
  [clean-room rules](decisions/0005-zero-gix-verified-architecture.md#clean-room-policy)
  and document intentional differences in [compatibility.md](compatibility.md).

## Parallel build order

Tracks within a wave run in parallel under disjoint path ownership. Start
each dependent wave after the preceding wave merges. Use the Linear issues
for exact ownership and integration handoffs. [Project P-PWR-11](https://linear.app/pwrdrvr/project/rgit-36a81e321166)
and its [build-order document](https://linear.app/pwrdrvr/document/formal-verification-procedures-and-build-order-lean-4-anneal-c6dc96fd687b)
define the schedule.

| Wave | Track | Scope |
| --- | --- | --- |
| 1. Foundations | [W1-A · PWR-314](https://linear.app/pwrdrvr/issue/PWR-314) | ADR, verification SOP, clean-room policy and LOC tooling. |
| 1 | [W1-B · PWR-315](https://linear.app/pwrdrvr/issue/PWR-315) | Standalone Lean models, requirements ledger and spec CI. |
| 1 | [W1-C · PWR-316](https://linear.app/pwrdrvr/issue/PWR-316) | No-dependency kernel, first Profile v2 proofs and x86-64 Linux receipt CI. |
| 1 | [W1-D · PWR-317](https://linear.app/pwrdrvr/issue/PWR-317) | Native anchored Linux, APFS and NTFS backends and platform acceptance. |
| 2. Storage and cutover | [W2-A · PWR-318](https://linear.app/pwrdrvr/issue/PWR-318) | Discovery, config, ignore/attributes and loose/pack/MIDX reads with SHA-1 and SHA-256. |
| 2 | [W2-B · PWR-319](https://linear.app/pwrdrvr/issue/PWR-319) | Verified reftable codec, anchored stack and compaction, and interop and recovery oracles. |
| 2 | [W2-C · PWR-320](https://linear.app/pwrdrvr/issue/PWR-320) | Integrate core with the kernel and anchor status and diff ([PWR-196](https://linear.app/pwrdrvr/issue/PWR-196)). |
| 3. G1 local workflows | [W3-A · PWR-321](https://linear.app/pwrdrvr/issue/PWR-321) | Branch, switch, reset and linked worktree add/remove, with APFS `clonefile` and Linux `FICLONE` and native lifecycle oracles. |
| 3 | [W3-B · PWR-322](https://linear.app/pwrdrvr/issue/PWR-322) | Remove `gix`, enforce zero-gix and zero-C-Git runtime CI gates, and package native releases. |
| 4. G2 connected workflows | [W4-A · PWR-323](https://linear.app/pwrdrvr/issue/PWR-323) | Pure-Rust Smart HTTP/HTTPS and SSH clone, fetch and push under a fail-closed execution policy ([PWR-176](https://linear.app/pwrdrvr/issue/PWR-176)). |
