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


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--receipt-out", type=Path)
    parser.add_argument("--dry-run", action="store_true", help="check roots and mutation sites without running Anneal")
    parser.add_argument("--jobs", type=int, default=1, help="maximum simultaneous mutation proofs")
    args = parser.parse_args()
    if args.jobs < 1:
        parser.error("--jobs must be positive")
    if not args.dry_run and args.receipt_out is None:
        parser.error("--receipt-out is required for a verification run")
    dag_receipt = (args.receipt_out or Path("dag-mutant.json")).resolve()
    here = Path(__file__).resolve().parent
    request = json.loads((here / "request.json").read_text())
    if args.dry_run:
        check_structure(here, request)
    mutations = [
        ("src/bundle.rs", "byte == b'='", "byte == b':'",
         dag_receipt.with_name("bundle-delimiter-mutant.json")),
        ("src/bundle.rs", "(byte == b'-')", "(byte == b'_')",
         dag_receipt.with_name("bundle-key-mutant.json")),
        ("src/bundle.rs", "(byte > 32)", "(byte >= 32)",
         dag_receipt.with_name("bundle-value-mutant.json")),
        ("src/commit_graph.rs", "first & 128 != 0", "first & 64 != 0",
         dag_receipt.with_name("commit-graph-mutant.json")),
        ("src/config.rs", "(byte <= b'Z')) | ((byte >= b'a')", "(byte <= b'_')) | ((byte >= b'a')",
         dag_receipt.with_name("config-key-first-mutant.json")),
        ("src/config.rs", "(byte == b'-')", "(byte == b'_')",
         dag_receipt.with_name("config-key-name-mutant.json")),
        ("src/config.rs", "(byte <= b'.')", "(byte <= b'/')",
         dag_receipt.with_name("config-section-name-mutant.json")),
        ("src/object.rs", "(byte <= b'9')", "(byte <= b':')",
         dag_receipt.with_name("object-size-digit-mutant.json")),
        ("src/object.rs", "(byte == b'>')", "(byte == b'=')",
         dag_receipt.with_name("identity-forbidden-mutant.json")),
        ("src/object.rs", "(byte != b'\\t')", "(byte != 11)",
         dag_receipt.with_name("reflog-message-mutant.json")),
        ("src/pack.rs", "(byte >> 4) & 7", "(byte >> 4) & 3",
         dag_receipt.with_name("pack-type-mutant.json")),
        ("src/pack.rs", "byte & 15", "byte & 7",
         dag_receipt.with_name("pack-size-mutant.json")),
        ("src/pack.rs", "byte & 128 != 0", "byte & 64 != 0",
         dag_receipt.with_name("pack-continuation-mutant.json")),
        ("src/pack.rs", "byte & 127", "byte & 63",
         dag_receipt.with_name("pack-offset-digit-mutant.json")),
        ("src/dag.rs", "mark & 3 == 3", "mark & 3 == 2", dag_receipt),
        ("src/reftable.rs", "byte & 0x7f", "byte & 0x3f",
         dag_receipt.with_name("reftable-mutant.json")),
        ("src/pktline.rs", "(byte & 31) + 9", "(byte & 31) + 8",
         dag_receipt.with_name("pktline-mutant.json")),
        ("src/sshsig.rs", "byte == 1", "byte == 2",
         dag_receipt.with_name("sshsig-version-mutant.json")),
        ("src/sshsig.rs", "byte & 3 == 0", "byte & 1 == 0",
         dag_receipt.with_name("sshsig-padding-mutant.json")),
        ("src/transport.rs", "(byte == b'_')", "(byte == b'@')",
         dag_receipt.with_name("capability-key-mutant.json")),
        ("src/transport.rs", "(byte != 10)", "(byte != 13)",
         dag_receipt.with_name("server-option-mutant.json")),
        ("src/transport.rs", "(byte > 32) & (byte != 127)", "(byte >= 32) & (byte != 127)",
         dag_receipt.with_name("shallow-revision-mutant.json")),
        ("src/transport.rs", "(byte != 92)", "(byte != 93)",
         dag_receipt.with_name("url-byte-mutant.json")),
        ("src/ssh_argv.rs", "(byte == b'_')", "(byte == b'@')",
         dag_receipt.with_name("ssh-name-byte-mutant.json")),
        ("src/ssh_argv.rs", "byte != 45", "byte != 46",
         dag_receipt.with_name("ssh-first-byte-allowed-mutant.json")),
        ("src/ssh_argv.rs", "(byte != 127)", "(byte != 126)",
         dag_receipt.with_name("ssh-path-byte-mutant.json")),
        ("src/ssh_argv.rs", "byte == 39", "byte == 34",
         dag_receipt.with_name("ssh-quote-byte-mutant.json")),
        ("src/merge.rs", "relations & 2 != 0", "relations & 2 == 0",
         dag_receipt.with_name("merge-choice-mutant.json")),
        ("src/merge.rs", "byte == 0", "byte == 1",
         dag_receipt.with_name("merge-binary-mutant.json")),
    ]
    receipts = [receipt for _, _, _, receipt in mutations]
    if len(set(receipts)) != len(receipts):
        parser.error("--receipt-out collides with another mutation receipt")
    if args.dry_run:
        for source, original, _, _ in mutations:
            path = here / request["compilation"]["source_root"] / source
            if source not in request["compilation"]["source_files"] or path.read_text().count(original) != 1:
                raise SystemExit(f"Expected one mutation site for {source}: {original}")
        print("Anneal root order, proof structure and mutation sites checked.")
        return

    failed = False
    with ThreadPoolExecutor(max_workers=min(args.jobs, len(mutations))) as pool:
        futures = [pool.submit(check_mutation, *mutation) for mutation in mutations]
        for (_, _, _, receipt), future in zip(mutations, futures):
            try:
                print(future.result())
            except (OSError, ValueError, RuntimeError) as error:
                failed = True
                print(f"{receipt.name}: {error}", file=sys.stderr)
    if failed:
        raise SystemExit(1)


def check_structure(here, request):
    roots = request["scope"]["roots"]
    if roots != sorted(roots):
        raise SystemExit("Anneal assigns body IDs in sorted Rust-path order")
    spec = (here / "Specs.lean").read_text()
    identities = re.findall(r'returnsByteFunction p "rust-path-v1::([^"]+)" (\w+)', spec)
    if [identity for identity, _ in identities] != roots:
        raise SystemExit("Anneal request and specification root orders differ")
    proof = (here / "Proof.lean").read_text()
    for index, (_, value) in enumerate(identities):
        pattern = rf"Captured\.body_{index} q\).*?Captured\.program {index}\) q \(Specs\.{value} n\)"
        if not re.search(pattern, proof, re.S):
            raise SystemExit(f"Missing proof for body {index}: {value}")
    if f"| _ + {len(roots)}, hFound" not in proof:
        raise SystemExit("Anneal proof dispatch has the wrong number of bodies")


def check_mutation(filename, original, replacement, receipt_path):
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
        if (not isinstance(receipt, dict)
                or receipt.get("schema_version") != 3
                or receipt.get("status") != "proof_failed"
                or receipt.get("reason")
                or receipt.get("taint_reasons")):
            raise RuntimeError(f"Mutation did not yield a clean proof rejection: {receipt}")
    return f"Anneal rejected {receipt_path.name} with an untainted Receipt v3 proof failure."


if __name__ == "__main__":
    main()
