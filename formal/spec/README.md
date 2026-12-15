# Git requirements in Lean

Run these commands from the repository root with elan on PATH.

```sh
(cd formal/spec && lake build)
python3 formal/spec/check_spec.py
```

The package uses the Lean version in [lean-toolchain](lean-toolchain) and has no
external Lake dependencies. The checker validates the [v1 ledger](requirements.json),
requires ledger theorem names to resolve to theorem declarations in the model,
and checks the transitive dependencies of every model declaration against Lean's
three standard axioms. It also rejects proof placeholders and explicit axiom
declarations in Lean source. CI supplies a base revision to protect both tested and proven
contracts. A reviewed change from a model theorem to an executable test
requires an exact entry in [evidence_changes.json](evidence_changes.json).
That exception cannot waive a later loss of the test.

For an intentional change to a tested contract, review the statement and
oracle diff against the base revision. Record a per-ID `reason` and
`revision_sha256` in the same file. The checker hashes the ordered JSON
array `[id, previous_row, current_row]` with sorted keys and compact separators
using `transition_digest`. Only the statement and an optional test rename
within the same Rust file may change. The record cannot authorize a reversal,
a subsequent edit, or a change to fixture callers.

Each ledger row records the requirement, evidence tier and status. A `proven`
row refers to a Lean theorem over the model. A `tested` row names an
existing Rust oracle. The checker verifies its source symbol. The repository's
Rust CI runs the oracle on the applicable platform. A `specified` row records
the evidence still needed.

The [bridge](Bridge.lean) evaluates the definitions used by the proofs.
After changing a model, regenerate and review its expected outputs with
`(cd formal/spec && lake env lean --run Bridge.lean > model-vectors.txt)`.
The checker rejects stale output. The [Rust tests](../../crates/rgit-kernel/tests/model_bridge.rs)
compare actual kernel results to those vectors. These comparisons are bounded
by the enumerations in the bridge.

## Model boundaries

- **Object** models canonical uncompressed framing and closure of decoded
  dependency edges. Object IDs have the width of the selected hash format.
  Hash collision resistance and loose compression are outside the model.
- **DAG** uses a finite graph and a complete child-before-parent order as the
  certificate provided by a successful Kahn traversal. The best-base selector
  enumerates potential dominators to give an executable reference for faster
  implementations.
- **Path safety** checks byte components, including Windows and HFS+ metadata
  aliases, and rejects every raw trailing dot or space. Its descent proof assumes that every directory observation is made
  relative to a held root. The model covers the repository metadata and
  traversal rules. Full platform filename validity is a separate concern.
- **Index** models v2/v3 entries after decoding. A conflict-stage insertion may
  replace stage 0. The experimental `add` command currently refuses conflicted
  inputs as described in the compatibility contract.
- **Write lifecycle** covers one ref or index publication at a time. Snapshot
  roots correspond to object IDs named by the serialized file. The model assumes
  the previously published objects are durable, an object sync makes the new
  reachable closure durable, and guarded rename/unlink act on the identity
  checked at the effect. It allows replacement of lock identities between steps
  and a crash after acquiring only `HEAD.lock`. Reflogs are separate from the
  atomic file publication. Physical durability of third-party objects,
  partial reflog appends, and atomic identity enforcement by actual syscalls
  remain OS-boundary obligations.
- **Reftable** models prefix-coded key streams including restarts, sorted unique
  ref keys and compaction using newest-first stack order. It retains tombstones
  to preserve lookup when compacting part of a stack. Block framing, binary
  offsets, reflog retention and stack replacement I/O are outside this model.
  A superseded ref value is represented by its newer update.

The requirements follow the [compatibility contract](../../docs/compatibility.md),
[ADR 0001](../../docs/decisions/0001-read-only-gitoxide-foundation.md),
[ADR 0002](../../docs/decisions/0002-parent-edge-ancestry.md),
[ADR 0003](../../docs/decisions/0003-local-write-lifecycle.md) and
[ADR 0004](../../docs/decisions/0004-anchored-filesystem-access.md).
Public format references include [Git Objects](https://git-scm.com/book/en/v2/Git-Internals-Git-Objects),
[git-merge-base](https://git-scm.com/docs/git-merge-base),
[gitformat-index](https://git-scm.com/docs/gitformat-index),
[Git filesystem protection options](https://git-scm.com/docs/git-config#Documentation/git-config.txt-coreprotectHFS),
[HFS Plus Volume Format](https://developer.apple.com/library/archive/technotes/tn/tn1150.html)
and the [reftable format](https://git-scm.com/docs/reftable).
