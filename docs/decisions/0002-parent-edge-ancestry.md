# 0002: Compute ancestry from decoded parent edges

Status: accepted for the first graph-query slice.

Add merge-base (plain, all and is-ancestor) and single-tip rev-list count as
read-only library operations. Reuse Gitoxide's repository/object access and
fallible commit/tag decoding. Build a bounded in-memory graph with interned
object IDs and parent indices.

Kahn's algorithm visits children before parents and detects cycles without
recursion. Propagate a two-bit reachability mask for merge-base inputs. A common
ancestor is a best base exactly when no common descendant has already covered
it. Sort the resulting IDs; plain merge-base selects the first valid base.
Dates and acceleration metadata do not determine traversal order or ancestry.

This prioritizes a simple correctness contract over the optimized paint walks
in C Git or existing Gitoxide merge-base paths. Graph building and traversal are
O(V + E); sorting B resulting bases adds O(B log B). There is no early exit.
Limits bound retained nodes/links,
not underlying object decoding memory. Optimizations require preserving the
independent oracle and measurement before adoption.

Capture shallow boundaries explicitly and fail on invalid IDs or I/O errors.
Do not silently ignore history-rewriting features: replacement refs and nonempty
graft files are explicitly unsupported for these queries. Refusal is preferable
to answering against different ancestry from the user's repository.

The integration oracle computes brute-force ancestor sets from generated parent
lists, then removes common ancestors dominated by another common ancestor.
Fixtures include the tied-date three-commit regression, criss-cross merges,
disconnected roots and 64 seeded DAGs. Compare both hash formats with loose,
packed, and freshly written generation-v1/v2 commit graphs; verify which graph
format was written. Selected queries also compare CLI output/status with C Git.

Separate tests cover a 20,001-commit chain, graph limits/cycles, shallow history,
malformed/missing/noncommit parents, trusted runtime independence and unchanged
index/ref state. No worktree/index/ref mutations or executable helpers are added.

## Amendment: generation-pruned ancestor checks (PWR-498)

`is_ancestor` may consult a valid commit-graph before building the full graph.
It walks back from the descendant, reading parents from the commit objects,
and skips commits whose graph generation (corrected commit date when GDA2 is
present, else the topological level) is below the ancestor's. Generations are
a lower bound for reachability, so pruning cannot change the answer. It falls
back to the full walk when the graph is missing, unreadable or invalid, when
a visited row's parents differ from the object, for shallow history and with
replacement refs. Merge-base selection and rev-list ordering still use the
date-free algorithm above. A constant-work test compares the pruned answer
with the full walk on several chain lengths, single and split graphs.

## Amendment for Linux-scale histories (PWR-888)

Use the format's position space for the default walk budget and retain
explicit caller budgets. Walks search each layer's OID fanout bucket and
read parent positions directly from a validated private snapshot. A live
file mapping could change under a Rust slice or fault on truncation. Use
anonymous mapped storage on Linux and macOS and owned bytes elsewhere.
Loading still performs a linear checksum and generation validation pass.

Merge-base may paint graphed tips in descending generation order. A commit
inherits both reachability bits and a covered bit from children. Strict
ordering ensures a popped row has received every contribution. A common
row without a covered bit is a best base. Its parents receive the covered
bit, which propagates until the queue contains no live candidates. Store
these flags in lazily allocated 1024-position slabs. Check expanded parent
lists against object storage before relying on the result for a merge.

Use corrected dates only when every layer has them. Saturated v1 levels
permit equality along an edge, so ancestor cutoffs remain strict and
painting falls back to the iterative object walk for saturated v1 tips.
Also retain that walk for overrides, inconsistent parent
lists and equal-date bases requiring discovery order.

## Amendment: tips newer than the graph file (PWR-918)

New commits are not in the graph file until it is written again, so merge
used to walk all history for them. The file is closed under parents. An
indexed commit therefore never leads back to an unindexed one. Merge-base
reads the unindexed commits from their objects, paints them children first,
and hands the colors of their indexed parents to the generation-ordered walk.
Any base found among them is final. Both phases count commits and parent
links against the same caller limits. More than 65,536 unindexed commits, and
every case that already declined the graph, still take the full walk.
`merge_base_unindexed` compares random histories with C Git.

## Amendment for lazy history queries (PWR-1114 through PWR-1116)

The [query read contract](0002-compute-ancestry-from-decoded-parent-edges.md)
supersedes the whole-file loading and checksum rules above for these queries.
The object walk remains the fallback for unavailable coverage and history
overrides. Preserve caller limits and the merge-base parent comparisons.

For two covered tips, plain `merge-base` returns the first best base in
descending generation order, breaking ties by committer date and then
insertion order. With skewed clocks this can differ from the first line
of `--all`, which retains date order for presentation and virtual-base
folding. Both modes check the expanded edges before returning.

A covered symmetric range uses two queues over the same position flags.
The generation queue settles contributions before the date queue displays
a candidate. A common row and its ancestors are stale. Once no live row
remains, the common tail cannot contribute to either side. The same ordered
records serve listings and counts.

Bounded topological, committer-date and author-date listings share the log
walker's incremental child counts. Before releasing a parent, settle the
frontier only above that parent's generation. On a single topological lane,
count releases when the children are shown and defer testing the parent
until its stack entry wins. A later release can overtake an earlier entry
on the stack. Emit the parent once, after every reachable child, preserving
parent order and date tie breaks. The full walk still handles unsupported
combinations and histories without usable ranks.
