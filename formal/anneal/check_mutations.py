#!/usr/bin/env python3
"""Require Anneal to reject changes to checked kernel predicates with clean v3 proof failures."""

import argparse
from concurrent.futures import ThreadPoolExecutor
import json
import re
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile


# Each arithmetic root has concrete witnesses independent of the symbolic model.
# Bind the arity and specification as well as the exact expected rfl diagnostic.
WORD_CERTIFICATES = {
    "commit_graph::checked_chunk_span": ("returnsFourWords", "chunkSpan", "checkChunkBoundary"),
    "commit_graph::checked_corrected_date": ("returnsWords", "correctedDate", "checkDateBoundary"),
    "commit_graph::checked_layer_end": ("returnsWords", "layerEnd", "checkLayerEndBoundary"),
    "commit_graph::clamp_level": ("returnsWords", "clampLevel", "checkClampLevelBoundary"),
    "commit_graph::select_offset": ("returnsWords", "selectOffset", "checkSelectOffsetBoundary"),
    "index::checked_entry_span": ("returnsWords", "entrySpan", "checkEntryBoundary"),
    "oid::checked_decimal_step": ("returnsWords", "decimalStep", "checkDecimalBoundary"),
    "pack::checked_delta_base": ("returnsWords", "deltaBase", "checkDeltaBoundary"),
    "pack::checked_offset_digit": ("returnsWords", "offsetDigit", "checkOffsetBoundary"),
    "pack::checked_size_digit": ("returnsWords", "sizeDigit", "checkSizeBoundary"),
    "pack::delta::checked_copy_span": ("returnsWords", "copySpan", "checkCopySpanBoundary"),
    "pack::plan::checked_commit_savings": ("returnsWords", "commitSavings", "checkCommitSavingsBoundary"),
    "pack::plan::checked_cross_path_slack": ("returnsWords", "crossPathSlack", "checkCrossPathSlackBoundary"),
    "pack::plan::checked_window_bound": ("returnsWords", "clampLevel", "checkWindowBoundBoundary"),
    "pktline::checked_length": ("returnsFourWords", "packetLength", "checkPacketBoundary"),
    "reftable::checked_continuation": ("returnsWords", "continuationValue", "checkContinuationBoundary"),
    "reftable::checked_restart_bytes": ("returnsWords", "restartBytes", "checkRestartBoundary"),
    "tree::checked_entry_len": ("returnsWords", "treeEntryLen", "checkTreeEntryBoundary"),
}

# (kernel source, original, replacement, receipt file name). The DAG mutant
# writes to --receipt-out itself (receipt None); every other receipt sits beside it.
MUTATIONS = (
    ("src/pack/plan.rs", "window < limit", "window > limit", "window-order-mutant.json"),
    ("src/pack/plan.rs", "{ window } else", "{ 0 } else", "window-low-mutant.json"),
    ("src/pack/plan.rs", "else { limit }", "else { 0 }", "window-high-mutant.json"),
    ("src/pack/plan.rs", "3 // Blob", "4 // Blob", "emit-slot-mutant.json"),
    ("src/pack/plan.rs", "delta < full", "delta > full", "savings-order-mutant.json"),
    ("src/pack/plan.rs", "full - delta", "full + delta", "savings-sub-mutant.json"),
    ("src/pack/plan.rs", "{ full - delta }", "{ 0 }", "savings-value-mutant.json"),
    ("src/pack/delta.rs", "size <= available", "size < available", "copy-fit-mutant.json"),
    ("src/pack/delta.rs", "if size <= available", "if size >= available", "copy-order-mutant.json"),
    ("src/pack/delta.rs", "{ size } else { 0 }", "{ 0 } else { 0 }", "copy-value-mutant.json"),
    ("src/pack/delta.rs", "(cmd >= 1)", "(cmd >= 0)", "insert-zero-mutant.json"),
    ("src/pack/plan.rs", "parent <= 254", "parent < 254", "slack-parent-mutant.json"),
    ("src/pack/plan.rs", "height <= 254 - parent", "height < 254 - parent", "slack-height-mutant.json"),
    ("src/pack/plan.rs", "        parent + height + 1\n", "        parent + height + 0\n", "slack-successor-mutant.json"),
    ("src/pack/plan.rs", "(b == b'+')", "(b == b'/')", "version-char-mutant.json"),
    ("src/bundle.rs", "byte == b'='", "byte == b':'",
     "bundle-delimiter-mutant.json"),
    ("src/bundle.rs", "(byte == b'-')", "(byte == b'_')",
     "bundle-key-mutant.json"),
    ("src/bundle.rs", "(byte > 32)", "(byte >= 32)",
     "bundle-value-mutant.json"),
    ("src/commit_graph.rs", "offset == cursor", "offset >= cursor",
     "chunk-gap-mutant.json"),
    ("src/commit_graph.rs", "offset <= end", "offset < end",
     "chunk-empty-mutant.json"),
    ("src/commit_graph.rs", "offset <= end && ", "",
     "chunk-underflow-mutant.json"),
    ("src/commit_graph.rs", "end <= limit", "end < limit",
     "chunk-last-fit-mutant.json"),
    ("src/commit_graph.rs", "end - offset", "end + offset",
     "chunk-width-mutant.json"),
    ("src/commit_graph.rs", "parent < u64::MAX", "parent <= u64::MAX",
     "date-overflow-mutant.json"),
    ("src/commit_graph.rs", "parent + 1", "parent + 0",
     "date-successor-mutant.json"),
    ("src/commit_graph.rs", "time > next", "time < next",
     "date-floor-mutant.json"),
    ("src/commit_graph.rs", "1_879_048_191", "1_879_048_190",
     "commit-graph-layer-limit-mutant.json"),
    ("src/commit_graph.rs", "rows <= LAST - base", "rows < LAST - base",
     "commit-graph-layer-room-mutant.json"),
    ("src/commit_graph.rs", "base + rows", "base + 0",
     "commit-graph-layer-sum-mutant.json"),
    ("src/commit_graph.rs", "level < ceiling", "level > ceiling",
     "commit-graph-clamp-order-mutant.json"),
    ("src/commit_graph.rs", "{ level } else", "{ 0 } else",
     "commit-graph-clamp-low-mutant.json"),
    ("src/commit_graph.rs", "else { ceiling }", "else { 0 }",
     "commit-graph-clamp-high-mutant.json"),
    ("src/commit_graph.rs", "encoded < 2_147_483_648", "encoded <= 2_147_483_648",
     "commit-graph-inline-bound-mutant.json"),
    ("src/commit_graph.rs", "        encoded\n    } else", "        0\n    } else",
     "commit-graph-inline-value-mutant.json"),
    ("src/commit_graph.rs", "        overflow\n    }", "        0\n    }",
     "commit-graph-wide-value-mutant.json"),
    ("src/commit_graph.rs", "high < 112", "high <= 112",
     "commit-graph-parent-mutant.json"),
    ("src/commit_graph.rs", "marked & 127", "marked & 63",
     "commit-graph-index-mutant.json"),
    ("src/commit_graph.rs", "low & 3", "low & 1",
     "commit-graph-time-high-mutant.json"),
    ("src/commit_graph.rs", "first & 128 != 0", "first & 64 != 0",
     "commit-graph-mutant.json"),
    ("src/config.rs", "(byte <= b'Z')) | ((byte >= b'a')", "(byte <= b'_')) | ((byte >= b'a')",
     "config-key-first-mutant.json"),
    ("src/config.rs", "(byte == b'-')", "(byte == b'_')",
     "config-key-name-mutant.json"),
    ("src/config.rs", "(byte <= b'.')", "(byte <= b'/')",
     "config-section-name-mutant.json"),
    ("src/index.rs", "fixed <= MAX_UNPADDED && ", "",
     "index-span-fixed-overflow-mutant.json"),
    ("src/index.rs", "path_len <= MAX_UNPADDED", "path_len < MAX_UNPADDED",
     "index-span-last-fit-mutant.json"),
    ("src/index.rs", ">> 3u64", ">> 2u64",
     "index-span-alignment-mutant.json"),
    ("src/index.rs", "* 8 + 8", "* 8",
     "index-span-terminator-mutant.json"),
    ("src/index.rs", "first <= b'Z'", "first < b'Z'",
     "index-optional-extension-mutant.json"),
    ("src/index.rs", "byte & ASSUME_VALID != 0", "byte & EXTENDED != 0",
     "index-assume-valid-mutant.json"),
    ("src/index.rs", "byte & EXTENDED != 0", "byte & 0x20 != 0",
     "index-extended-mutant.json"),
    ("src/index.rs", "(byte >> 4) & 3", "(byte >> 4) & 1",
     "index-stage-mutant.json"),
    ("src/object.rs", "(byte <= b'9')", "(byte <= b':')",
     "object-size-digit-mutant.json"),
    ("src/object.rs", "(byte == b'>')", "(byte == b'=')",
     "identity-forbidden-mutant.json"),
    ("src/object.rs", "(byte != b'\\t')", "(byte != 11)",
     "reflog-message-mutant.json"),
    ("src/oid.rs", "digit <= 9", "digit <= 10",
     "decimal-nondigit-mutant.json"),
    ("src/oid.rs", "prefix < LAST_PREFIX", "prefix <= LAST_PREFIX",
     "decimal-overflow-mutant.json"),
    ("src/oid.rs", "digit <= 5", "digit < 5",
     "decimal-last-fit-mutant.json"),
    ("src/oid.rs", "prefix * 10", "prefix * 9",
     "decimal-radix-mutant.json"),
    ("src/oid.rs", "byte - b'a' + 10", "byte - b'a' + 9",
     "oid-hex-digit-mutant.json"),
    ("src/oid.rs", "39 * (low >= 10)", "40 * (low >= 10)",
     "oid-hex-byte-mutant.json"),
    ("src/pack.rs", "distance < MAX_PREFIX", "distance <= MAX_PREFIX",
     "pack-offset-overflow-mutant.json"),
    ("src/pack.rs", "(distance + 1)", "(distance + 2)",
     "pack-offset-bias-mutant.json"),
    ("src/pack.rs", "* 128 + (raw & 127)", "* 64 + (raw & 127)",
     "pack-offset-radix-mutant.json"),
    ("src/pack.rs", "shift < 64 && digit", "shift <= 64 && digit",
     "pack-size-width-mutant.json"),
    ("src/pack.rs", "digit <= u64::MAX >> shift", "digit < u64::MAX >> shift",
     "pack-size-overflow-mutant.json"),
    ("src/pack.rs", "digit << shift", "digit >> shift",
     "pack-size-direction-mutant.json"),
    ("src/pack.rs", "if base >= HEADER_LEN", "if base > HEADER_LEN",
     "pack-delta-base-mutant.json"),
    ("src/pack.rs", "distance > 0 && ", "",
     "pack-delta-self-mutant.json"),
    ("src/pack.rs", " && distance <= offset", "",
     "pack-delta-wrap-mutant.json"),
    ("src/pack.rs", "shift < 64\n}", "shift < 63\n}",
     "pack-valid-size-shift-mutant.json"),
    ("src/pack.rs", "(byte >> 4) & 7", "(byte >> 4) & 3",
     "pack-type-mutant.json"),
    ("src/pack.rs", "byte & 15", "byte & 7",
     "pack-size-mutant.json"),
    ("src/pack.rs", "byte & 128 != 0", "byte & 64 != 0",
     "pack-continuation-mutant.json"),
    ("src/pack.rs", "byte & 127", "byte & 63",
     "pack-offset-digit-mutant.json"),
    ("src/path.rs", "byte == b':'", "byte == b';'",
     "path-forbidden-component-byte-mutant.json"),
    ("src/path.rs", "byte <= b'Z'", "byte < b'Z'",
     "path-fold-ascii-mutant.json"),
    ("src/dag.rs", "mark & COVERED != 0", "mark & COVERED == 0",
     "dag-covered-mutant.json"),
    ("src/dag.rs", "mark & 3 == 3", "mark & 3 == 2",
     None),
    ("src/refname.rs", "byte == b'.'", "byte == b'-'",
     "refname-leading-dot-mutant.json"),
    ("src/refname.rs", "(byte == b'~')", "(byte == b'`')",
     "refname-forbidden-byte-mutant.json"),
    ("src/reftable.rs", "digit <= 127", "digit <= 128",
     "reftable-continuation-digit-mutant.json"),
    ("src/reftable.rs", "value <= MAX_UNBIASED", "value < MAX_UNBIASED",
     "reftable-continuation-last-fit-mutant.json"),
    ("src/reftable.rs", "digit + value + 1", "digit + value",
     "reftable-continuation-bias-mutant.json"),
    ("src/reftable.rs", "value + 1) * 128", "value + 1) * 64",
     "reftable-continuation-radix-mutant.json"),
    ("src/reftable.rs", "count > 0 && ", "",
     "restart-empty-mutant.json"),
    ("src/reftable.rs", "count <= 65_535", "count < 65_535",
     "restart-max-count-mutant.json"),
    ("src/reftable.rs", "count * 3 + 2", "count * 4 + 2",
     "restart-offset-width-mutant.json"),
    ("src/reftable.rs", "trailer < available", "trailer <= available",
     "restart-no-record-mutant.json"),
    ("src/reftable.rs", "byte >= 128", "byte > 128",
     "reftable-varint-continues-mutant.json"),
    ("src/reftable.rs", "low & 7", "low & 3",
     "reftable-value-tag-mutant.json"),
    ("src/reftable.rs", "byte & 0x7f", "byte & 0x3f",
     "reftable-mutant.json"),
    ("src/resolve_undo.rs", "byte == 0", "byte == 1",
     "resolve-undo-field-terminator-mutant.json"),
    ("src/resolve_undo.rs", "byte & 0xf8 == b'0'", "byte & 0xf0 == b'0'",
     "resolve-undo-mode-digit-mutant.json"),
    ("src/pktline.rs", "a | b | c | d", "a | b | c",
     "pktline-last-digit-mutant.json"),
    ("src/pktline.rs", "b * 256", "b * 16",
     "pktline-place-mutant.json"),
    ("src/pktline.rs", "length > LIMIT", "length >= LIMIT",
     "pktline-max-mutant.json"),
    ("src/pktline.rs", "(byte & 31) + 9", "(byte & 31) + 8",
     "pktline-mutant.json"),
    ("src/sshsig.rs", "byte & 15 == 0", "byte & 7 == 0",
     "sshsig-double-padding-bits-mutant.json"),
    ("src/sshsig.rs", "byte == 1", "byte == 2",
     "sshsig-version-mutant.json"),
    ("src/sshsig.rs", "byte & 3 == 0", "byte & 1 == 0",
     "sshsig-padding-mutant.json"),
    ("src/transport.rs", "tag == SSH", "tag != SSH",
     "transport-push-scheme-mutant.json"),
    ("src/transport.rs", "(byte == b'_')", "(byte == b'@')",
     "capability-key-mutant.json"),
    ("src/transport.rs", "(byte != 10)", "(byte != 13)",
     "server-option-mutant.json"),
    ("src/transport.rs", "(byte > 32) & (byte != 127)", "(byte >= 32) & (byte != 127)",
     "shallow-revision-mutant.json"),
    ("src/transport.rs", "(byte != 92)", "(byte != 93)",
     "url-byte-mutant.json"),
    ("src/ssh_argv.rs", "(byte == b'_')", "(byte == b'@')",
     "ssh-name-byte-mutant.json"),
    ("src/ssh_argv.rs", "byte != 45", "byte != 46",
     "ssh-first-byte-allowed-mutant.json"),
    ("src/ssh_argv.rs", "(byte != 127)", "(byte != 126)",
     "ssh-path-byte-mutant.json"),
    ("src/ssh_argv.rs", "byte == 39", "byte == 34",
     "ssh-quote-byte-mutant.json"),
    ("src/merge.rs", "byte <= b'\\r'", "byte < b'\\r'",
     "merge-space-byte-mutant.json"),
    ("src/merge.rs", "relations & 2 != 0", "relations & 2 == 0",
     "merge-choice-mutant.json"),
    ("src/merge.rs", "byte == 0", "byte == 1",
     "merge-binary-mutant.json"),
    ("src/tree.rs", "fixed <= MAX_FIELDS && ", "",
     "tree-fixed-overflow-mutant.json"),
    ("src/tree.rs", "name_len <= MAX_FIELDS", "name_len < MAX_FIELDS",
     "tree-last-fit-mutant.json"),
    ("src/tree.rs", "MAX_FIELDS - fixed", "MAX_FIELDS - 0",
     "tree-name-overflow-mutant.json"),
    ("src/tree.rs", "fixed + name_len + 2", "fixed + name_len + 1",
     "tree-delimiter-mutant.json"),
    ("src/tree.rs", "owner & 1 != 0", "owner & 2 != 0",
     "tree-owner-execute-mutant.json"),
    ("src/tree.rs", "mode == DIRECTORY", "mode != DIRECTORY",
     "tree-sort-suffix-mutant.json"),
    ("src/tree.rs", "byte == b' '", "byte == b'\\t'",
     "tree-mode-separator-mutant.json"),
    ("src/tree.rs", "byte == 0", "byte == 1",
     "tree-name-terminator-mutant.json"),
    ("src/write_plan.rs", "flags & 0b10 != 0", "flags & 0b01 != 0",
     "write-plan-requires-head-match-mutant.json"),
    ("src/write_plan.rs", "flags & 0b11 != 0", "flags & 0b01 != 0",
     "write-plan-head-lock-mutant.json"),
)


def parse_shard(value):
    if re.fullmatch(r"[1-9][0-9]*/[1-9][0-9]*", value) is None:
        raise argparse.ArgumentTypeError("expected a 1-based shard index and total (for example 1/4)")
    index, total = map(int, value.split("/"))
    if index > total:
        raise argparse.ArgumentTypeError("shard index must not exceed the total")
    return index, total


def select_shard(selected, index, total):
    return selected[index - 1::total]


def check_shard_partition(total):
    shards = [select_shard(MUTATIONS, index, total) for index in range(1, total + 1)]
    assigned = [mutation for shard in shards for mutation in shard]
    if len(assigned) != len(set(assigned)) or set(assigned) != set(MUTATIONS):
        raise SystemExit(f"Anneal shards 1/{total} through {total}/{total} must cover every mutant exactly once")
    sizes = [len(shard) for shard in shards]
    if max(sizes) - min(sizes) > 1:
        raise SystemExit("Anneal shard sizes must differ by at most one mutant")
    print(f"Shards 1/{total} through {total}/{total} partition all {len(assigned)} kernel mutants exactly once.")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--receipt-out", type=Path)
    parser.add_argument("--dry-run", action="store_true", help="check roots and mutation sites without running Anneal")
    parser.add_argument("--jobs", type=int, default=1, help="maximum simultaneous mutation proofs")
    parser.add_argument("--shard", type=parse_shard, default="1/1", metavar="INDEX/TOTAL",
                        help="run one 1-based shard after filtering sources (default: 1/1)")
    parser.add_argument(
        "--only-sources",
        default="",
        help="comma-separated kernel sources (for example src/merge.rs); "
        "run only their mutants. Empty runs every mutant.",
    )
    args = parser.parse_args()
    if args.jobs < 1:
        parser.error("--jobs must be positive")
    here = Path(__file__).resolve().parent
    request = json.loads((here / "request.json").read_text())
    diagnostics = check_structure(here, request)
    obligations = check_mutation_coverage(here, request, diagnostics)
    try:
        selected = select_mutations(request, args.only_sources)
    except ValueError as error:
        parser.error(str(error))
    index, total = args.shard
    shard = select_shard(selected, index, total)
    check_shard_partition(total)
    if not shard:
        print(f"No kernel mutants assigned to shard {index}/{total}.")
        return
    if not args.dry_run and args.receipt_out is None:
        parser.error("--receipt-out is required for a verification run")
    dag_receipt = (args.receipt_out or Path("dag-mutant.json")).resolve()
    mutations = [
        (source, original, replacement, dag_receipt.with_name(name) if name else dag_receipt)
        for source, original, replacement, name in shard
    ]
    # Check against every mutant, not just the selection, so a scoped run
    # accepts exactly the --receipt-out values that a full run accepts.
    if any(dag_receipt.name == name for _, _, _, name in MUTATIONS):
        parser.error("--receipt-out collides with another mutation receipt")
    for source, original, _, _ in mutations:
        path = here / request["compilation"]["source_root"] / source
        if path.read_text().count(original) != 1:
            raise SystemExit(f"Expected one mutation site for {source}: {original}")
    scope = "all sources" if len(selected) == len(MUTATIONS) else ", ".join(
        sorted({source for source, _, _, _ in selected}))
    print(f"Selected {len(mutations)} of {len(MUTATIONS)} kernel mutants ({scope}, shard {index}/{total}):")
    for source, _, _, receipt in mutations:
        print(f"  {source}: {receipt.name}")
    if args.dry_run:
        print("Anneal root order, proof structure and mutation sites checked.")
        return

    failed = False
    with ThreadPoolExecutor(max_workers=min(args.jobs, len(mutations))) as pool:
        futures = [pool.submit(check_mutation, *mutation, obligations[mutation[:2]]) for mutation in mutations]
        for (_, _, _, receipt), future in zip(mutations, futures):
            try:
                print(future.result())
            except (OSError, ValueError, RuntimeError) as error:
                failed = True
                print(f"{receipt.name}: {error}", file=sys.stderr)
    if failed:
        raise SystemExit(1)


def select_mutations(request, only_sources):
    """Return the MUTATIONS rows for a comma-separated source list (empty: all).

    Every mutation source and every requested source must be a verified kernel
    source listed in request.json.
    """
    verified = request["compilation"]["source_files"]
    for source, _, _, _ in MUTATIONS:
        if source not in verified:
            raise ValueError(f"mutation source {source} is not in request.json source_files")
    wanted = [entry.strip() for entry in only_sources.split(",") if entry.strip()]
    if not wanted:
        return list(MUTATIONS)
    unknown = sorted(set(wanted) - set(verified))
    if unknown:
        raise ValueError(f"--only-sources names unverified kernel sources: {', '.join(unknown)}")
    selected = [row for row in MUTATIONS if row[0] in wanted]
    if not selected:
        raise ValueError(f"--only-sources selects no mutants: {', '.join(wanted)}")
    return selected


def check_mutation_coverage(here, request, diagnostics):
    """Check each rustfmt-formatted top-level root has its own mutation site."""
    kernel = here / request["compilation"]["source_root"]
    obligations = {}
    for root in request["scope"]["roots"]:
        module, function = root.rsplit("::", 1)
        module = module.replace("::", "/")
        source = f"src/{module}.rs"
        rust = (kernel / source).read_text()
        body = re.search(rf"^(?:pub )?(?:const )?fn {function}\(.*?^}}", rust, re.M | re.S)
        if not body:
            raise SystemExit(f"Cannot find kernel root {root}")
        sites = [(path, site) for path, site, _, _ in MUTATIONS if path == source and site in body[0]]
        if not sites or any(rust.count(site) != 1 for _, site in sites):
            raise SystemExit(f"Expected unambiguous mutation sites for {root}")
        if root in WORD_CERTIFICATES and len(sites) < 3:
            raise SystemExit(f"Expected at least three arithmetic mutations for {root}")
        for site in sites:
            if site in obligations:
                raise SystemExit(f"Ambiguous root for {site}")
            obligations[site] = diagnostics[root]
    if len({name for _, _, _, name in MUTATIONS}) != len(MUTATIONS):
        raise SystemExit("Mutation receipt names must be unique")
    if len(obligations) != len(MUTATIONS):
        raise SystemExit("Every mutation must have a unique site within a selected root")
    return obligations


def check_structure(here, request):
    roots = request["scope"]["roots"]
    if roots != sorted(roots):
        raise SystemExit("Anneal assigns body IDs in sorted Rust-path order")
    root_sources = {f"src/{root.rsplit('::', 1)[0].replace('::', '/')}.rs" for root in roots}
    mutation_sources = {source for source, _, _, _ in MUTATIONS}
    if missing := sorted(root_sources - mutation_sources):
        raise SystemExit(f"Anneal root modules without a mutant: {', '.join(missing)}")
    spec = (here / "Specs.lean").read_text()
    identities = re.findall(
        r'(returnsByteFunction|returnsWords|returnsFourWords) p "rust-path-v1::([^"]+)" (\w+)', spec)
    if [identity for _, identity, _ in identities] != roots:
        raise SystemExit("Anneal request and specification root orders differ")
    proof = (here / "Proof.lean").read_text()
    diagnostics = {}
    for index, (kind, root, value) in enumerate(identities):
        if kind != "returnsByteFunction" or root in WORD_CERTIFICATES:
            certificate = WORD_CERTIFICATES.get(root)
            if not certificate or certificate[:2] != (kind, value):
                raise SystemExit(f"Unexpected arithmetic root or specification: {root} {value}")
            diagnostic = f"{certificate[2]} Captured.body_{index}"
            pattern = rf"{re.escape(diagnostic)} rfl = true := by rfl"
        else:
            diagnostic = f"checkBytes Specs.{value}"
            pattern = (rf"Captured\.body_{index} q\) :(?:(?!private theorem).)+?"
                       rf"Captured\.program {index}\) q \(Specs\.{value} n\) :="
                       rf"\s*byteFunction [^\n]+\(by rfl\)")
        match = re.search(pattern, proof, re.S)
        if not match:
            raise SystemExit(f"Missing certificate for body {index}: {root}")
        diagnostics[root] = (diagnostic, proof.count("\n", 0, match.end()) + 1)
    if f"| _ + {len(roots)}, hFound" not in proof:
        raise SystemExit("Anneal proof dispatch has the wrong number of bodies")
    # Inserting a root shifts both the program indices and captured body names.
    witnesses = re.findall(r"⟨(\d+), Captured\.body_(\d+), rfl, rfl,", proof)
    if witnesses != [(str(i), str(i)) for i in range(len(roots))]:
        raise SystemExit("Anneal specification witnesses must pair each index with its captured body")
    return diagnostics


def validate_failure(receipt, obligation):
    diagnostic, line = obligation
    if (not isinstance(receipt, dict) or receipt.get("schema_version") != 3
            or receipt.get("phase") != "audit" or receipt.get("status") != "proof_failed"
            or receipt.get("reason") or receipt.get("taint_reasons") != []):
        raise RuntimeError("Mutation did not yield an untainted v3 audit failure")
    for raw in receipt.get("detail", "").splitlines():
        if not raw.startswith("{"):
            continue
        error = json.loads(raw)
        if (error.get("severity") == "error" and error.get("fileName", "").endswith("/Proof.lean")
                and error.get("pos", {}).get("line") == line
                and re.match(r"Tactic `rfl` failed: The left-hand side\s+" +
                             re.escape(diagnostic) + r"\b", error.get("data", ""))):
            return
    raise RuntimeError(f"Expected a failed {diagnostic} certificate at Proof.lean:{line}")


def check_mutation(filename, original, replacement, receipt_path, obligation):
    here = Path(__file__).resolve().parent
    request = json.loads((here / "request.json").read_text())
    source = (here / request["compilation"]["source_root"]).resolve()
    proof_source = (here / request["proof"]["source_root"]).resolve()

    with tempfile.TemporaryDirectory(prefix="rgit-anneal-mutant-") as temporary:
        root = Path(temporary)
        mutant = root / "kernel"
        for name in request["compilation"]["source_files"]:
            destination = mutant / name
            destination.parent.mkdir(parents=True, exist_ok=True)
            shutil.copyfile(source / name, destination)

        proof = root / "proof"
        for module in request["proof"]["sources"]:
            relative = module["path"]
            destination = proof / relative
            destination.parent.mkdir(parents=True, exist_ok=True)
            shutil.copyfile(proof_source / relative, destination)

        path = mutant / filename
        rust = path.read_text()
        if rust.count(original) != 1:
            raise RuntimeError(f"Expected one mutation site for {filename}")
        path.write_text(rust.replace(original, replacement))
        receipt_path.unlink(missing_ok=True)

        request["compilation"]["source_root"] = str(mutant)
        request["proof"]["source_root"] = str(proof)
        mutated_request = root / "request.json"
        mutated_request.write_text(json.dumps(request))
        result = subprocess.run(
            [
                "cargo", "anneal", "verify",
                "--request", str(mutated_request),
                "--receipt-out", str(receipt_path),
            ],
            check=False,
            cwd=root,
            capture_output=True,
            text=True,
            errors="replace",
        )
        if result.returncode != 1:
            raise RuntimeError(
                f"Expected verification rejection (exit 1), got {result.returncode}\n"
                f"{result.stdout}{result.stderr}"
            )
        try:
            receipt = json.loads(receipt_path.read_text())
        except (OSError, ValueError) as error:
            raise RuntimeError(f"Cannot read mutation receipt: {error}\n{result.stdout}{result.stderr}") from error
        validate_failure(receipt, obligation)
    return f"Anneal rejected {receipt_path.name} with an untainted Receipt v3 proof failure."


if __name__ == "__main__":
    main()
