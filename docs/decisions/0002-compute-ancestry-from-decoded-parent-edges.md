# Amendment to [ADR 0002](0002-parent-edge-ancestry.md) for graph-backed history

## Query reads (PWR-1114, PWR-1115, PWR-1116)

Ordinary merge-base, merge-tree base selection, rev-list, log and describe
queries may use a single commit-graph or split chain. Match Git's distinction
between using the cache and verifying it. Open each layer through the objects
anchor. Check the header, object format, chunk spans and sizes, monotone fanout
and total, BASE links and split-layer trailer identities before the walk.
Keep the file handle across publication by rename. Read immutable private
pages on demand. A record contained in a page borrows its bytes directly.
Copy a record spanning pages. After repeated misses in a group, read the
remaining pages together and keep the first copy of each cached page.
Truncating an unread page produces a read error without a live file mapping.

Look up IDs in their fanout buckets. Decode parent positions and octopus
edges on demand. Validate the topological level and, for an all-v2 chain,
the corrected date against the immediate parents before using a generation
as a queue priority or cutoff. This includes overflow references. A walk
using parent edges without a priority checks the same recurrence on
expansion. A Bloom probe checks both offsets against its layer's payload.
A changed file also marks its enclosing directory. For each requested path
try its full name and then its immediate directory on a possible hit. Skip
the first-parent comparison only if every path has a negative result. For plain
literal files, resolve one component at a time, memoize by directory ID
and component, and stop at equal subtrees. Directory matches, wildcard and
attribute matching retain the general tree walk.

A faulty callback invalidates the speculative answer, including any partial
output. Rev-list can report a typed graph warning and repeat the query on
objects. Merge-base can fall back to object parents and the ancestor CLI can
warn on inconsistent generation data. Propagate physical read errors.
Keep the existing entry checks, pack and loose presence checks and expanded
merge-base parent comparisons. Single symmetric ranges and independent tips
can use graph positions directly without inflating covered commits.

For the general rev-list walk (PWR-638), compare each covered tip and each
crossing from uncovered history with the object's ordered parents, tree
and time. Use the same commit and link budgets in either representation.
Keep the object walk for shallow boundaries, active replacements, missing
coverage and disagreement at an entry point. Report malformed headers and
missing layers in a listed chain through the listing warning (PWR-723).
Keep indexed point reads' pack framing, trailer, record CRC and reconstructed
object ID checks. Physical verification, compressed reuse, clone and
transfer validation, MIDX-only packs and the public one-shot read retain
full verification.

For describe with fully peeled packed tags, no replacements and no name
filters, find candidates by peeled ID. Read tags sharing a target to break
ties, and read the winner to check its target and recover its embedded
name. Retain ordinary peeling for mixed or unpeeled sets.

This trusts the contents of an otherwise plausible cache. It cannot detect
all interior edits, missing bits in Bloom filters or changes to unvisited
rows. A single-file trailer mismatch alone no longer invalidates a query.
Use commit-graph verify or fsck for exhaustive row and checksum validation.
Maintenance and the separate verified-snapshot consumers retain their
checks. Explicit core.commitGraph=false bypasses the cache. Apply date
bounds to timestamps, never to corrected generation ranks.

### Regression coverage

- maintenance and scaling_and_fanout_budgets expect a malformed header
  diagnostic for broken headers, including the rev-list fallback warning.
- perf_rev_list_commit_graph distinguishes a trailer-only edit from a broken
  split link or truncation in log. The count test still injects a wrong
  interior edge with and without a matching checksum.
- wave6_linux_hunt corrupts the visited tip's generation for ancestry and
  line history, and checks the isolated trailer fault with verify.
- Both wave7_dag_perf_log suites permit a trailer-only edit on date pages.
  The CLI test also permits it for describe and retains pack damage, blame
  and name-rev checks.
- hotpath_graph_blame_fsck_perf checks independence across a trailer-only
  edit and rejects a damaged header.
- wave11_lazy_graph_lca_topo_bloom checks work bounds, skewed and octopus
  histories, both hash widths, corrupted visited rows, and exhaustive
  detection of unrelated damage.

## Explicit rev-list queries (PWR-660)

Only the read-only listing command opts into grafts. Read `info/grafts`
through the shared repository anchor before walking and bound the number
of entries and parent links by the graph limits. For a grafted commit,
substitute the listed parents when decoding its node. An empty parent
list creates a root. A shallow boundary always cuts the walk.

The on-disk commit graph and reachability bitmaps describe the original
edges. Bypass both when a graft changes the graph. Reject malformed
records before displaying results. Other callers retain the refusal in
ADR 0002.
