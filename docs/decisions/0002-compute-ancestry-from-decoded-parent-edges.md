# Amendment to [ADR 0002](0002-parent-edge-ancestry.md) for graph-backed rev-list (PWR-638)

By default, rev-list may read parents, trees and committer times from a
single commit-graph or split chain. Require ordinary missing-object errors,
no shallow boundaries or active replacements, no path or merge simplification,
no patch comparison, no author-date order and no author, committer or message
predicate. Date bounds are eligible. A nonempty graft map disables graph acceleration.
`core.commitGraph=false` selects the object walk.

Validate checksums, chain links, ordering, bounds, edges and generations once.
Compare each covered tip (including exclusions) and each entry from uncovered
history with its object, including ordered parents, tree and time. Traverse
covered parents by global position under the same node and edge limits.
Check visited IDs against physical pack indexes and loose storage. An absent
graph, unconfirmed presence or row disagreement selects the object walk.

PWR-723 retains the object walk for malformed and checksum-invalid graph
files, including missing layers of a listed chain (REQ-DAG-933). Return the
typed error with the result and print a warning for the listing command.
Propagate filesystem errors and failures checking physical pack coverage.
If stored topological levels or corrected dates disagree with the values
computed from graph edges, `merge-base --is-ancestor` warns and walks the
same two tips through object parents. Checksum, layout and I/O errors
still fail the command. The default library ancestor query, path Bloom
lookups and three-dot diff ordering propagate graph errors directly.
Explicit `core.commitGraph=false` bypasses these reads.
Uncovered commits use the ODB and may lead back into the graph.

This trusts internally valid interior metadata after entry checks. It does
not authenticate every interior commit against its contents. Use
`commit-graph verify` for exhaustive comparison. Indexed point reads check
pack framing and trailer, record CRCs and reconstructed object IDs. Full
verification remains required for physical verification, compressed reuse,
clone and transfer validation, MIDX-only packs and the public one-shot read.

## Amendment for explicit rev-list queries (PWR-660)

Only the read-only listing command opts into grafts. Read `info/grafts`
through the shared repository anchor before walking and bound the number
of entries and parent links by the graph limits. For a grafted commit,
substitute the listed parents when decoding its node. An empty parent
list creates a root. A shallow boundary always cuts the walk.

The on-disk commit graph and reachability bitmaps describe the original
edges. Bypass both when a graft changes the graph. Reject malformed
records before displaying results. Other callers retain the refusal in
ADR 0002.
