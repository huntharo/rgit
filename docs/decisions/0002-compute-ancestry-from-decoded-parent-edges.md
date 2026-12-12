# Amendment to [ADR 0002](0002-parent-edge-ancestry.md) for graph-backed rev-list (PWR-638)

By default, rev-list may read parents, trees and committer times from a
single commit-graph or split chain. Require ordinary missing-object errors,
no shallow boundaries or active replacements, no path or merge simplification,
no patch comparison, no author-date order and no author, committer or message
predicate. Date bounds are eligible. Nonempty graft files remain an error.
`core.commitGraph=false` selects the object walk.

Validate checksums, chain links, ordering, bounds, edges and generations once.
Compare each covered tip (including exclusions) and each entry from uncovered
history with its object, including ordered parents, tree and time. Traverse
covered parents by global position under the same node and edge limits.
Check visited IDs against physical pack indexes and loose storage. Missing,
unreadable or invalid graphs, unconfirmed presence and row disagreements
discard the acceleration and use the object walk before returning output.
Uncovered commits use the ODB and may lead back into the graph.

This trusts internally valid interior metadata after entry checks. It does
not authenticate every interior commit against its contents. Use
`commit-graph verify` for exhaustive comparison. Indexed point reads check
pack framing and trailer, record CRCs and reconstructed object IDs. Full
verification remains required for physical verification, compressed reuse,
clone and transfer validation, MIDX-only packs and the public one-shot read.
