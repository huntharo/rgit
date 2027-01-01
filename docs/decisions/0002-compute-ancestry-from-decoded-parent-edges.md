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
Keep the existing entry checks. The presence checks and merge-base parent
comparisons of rows that a walk only passes are replaced below. Single
symmetric ranges and independent tips can use graph positions directly
without inflating covered commits.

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

## Entry and answer checks (PWR-1123, PWR-1124, PWR-1126)

A walk passes far more rows than it reports. Probing each passed row for
its object, or comparing it with that object, costs one object lookup per
row. On a history of 1.5 million commits this left merge-base 8 to 13
times slower than Git, which reads none of these objects.

Compare a row with its commit object where a walk enters the file: at each
covered tip and at each crossing from uncovered history. Validate the
generation recurrence of every row used, as above. Read each commit that
the answer names: a merge base, a listed or shown commit and both ends of
a range. Require it to be a commit, and compare the row of a merge base or
of a shown log commit with it. Pass every other row as stored, without
reading or probing its object.

On disagreement discard the speculative answer. Merge-base and log repeat
the query on objects. Rev-list reports the typed warning and does the same.

This matches Git on a file that is well formed but untrue in a row between
the tips and the answer: both give the answer the file implies, where rgit
gave the object answer before. A commit that is missing or damaged between
the tips and the answer is no longer noticed while the file covers it.
commit-graph verify and fsck compare every row with its commit and report
both. Explicit core.commitGraph=false still answers from objects alone.

Ranges paint rows in rank order from the wanted and excluded tips. Settle
the highest rank first and stop when no waiting row is wanted only. A
rank that does not exceed its parents' invalidates the paint. Rev-list
ranges and the general log walk load the selected rows and the excluded
parents next to them, never the excluded history. A left-right count of a
symmetric range comes from positions without listing a commit. The general
log walk takes parents, tree and date from rows, keeps at most 64 MiB of
commit text read outside the file, and reads a commit when it shows or
matches it. For graph-only `log --format` templates (`%H`, `%h`, `%T`, `%t`,
`%P`, `%p`, `%ct`, `%m`, `PWR-1317`) with no pathspecs, decorations, notes, or
body filters, the streaming fast path matches C Git by verifying every covered
tip and exclusion against its commit object, checking generation recurrence and
parent bounds, and verifying physical ODB coverage of every emitted commit,
boundary, and printed parent OID before streaming `CDAT` metadata without
inflating interior commit objects (`commit-graph verify`, `fsck`, full-body
`log`, and `core.commitGraph=false` retain per-commit object validation). Line
history and merge rewriting load the whole history as before, because they look
past excluded commits. The commit and link budgets apply to rows as they do to
objects.

### Regression coverage

- patch_merge_scaling expects Git's answer for an untrue interior row, a
  failing commit-graph verify on that file, and the object answer for the
  same untruth in a tip row.
- perf_rev_list_commit_graph expects the object answer when the untrue row
  is a reported merge base.
- wave12_dag_history compares merge bases of seeded tangled histories with
  Git for both hash widths, both generation formats and full, partial and
  absent files. It holds commit reads constant as branches and excluded
  history grow.
- wave12_dag_revparse compares ranged, cherry, boundary and decoration
  queries with Git on each of those files.
- wave12_hardening_dst edits each field of a commit-graph, of a file
  larger than one read group and of a split chain. A checked field or a
  tip row ends in the object answer or a refusal for merge-base, the
  listings, the counts and log. An interior row may give Git's reading.
  The sweep found the symmetric listing and the plain `rev-list --count`
  taking their tips as stored. Both now compare each tip row with its
  commit, and the count still reads no commit that it only counts.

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
