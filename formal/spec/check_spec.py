#!/usr/bin/env python3
"""Validate requirement evidence and ask Lean to audit every named theorem."""

import argparse
import hashlib
import json
import os
from pathlib import Path
import re
import subprocess
import sys

SPEC = Path(__file__).resolve().parent
REPO = SPEC.parent.parent
REQUEST = REPO / "formal/anneal/request.json"
CHANGES = SPEC / "evidence_changes.json"
LEDGER = "formal/spec/requirements.json"
FAMILIES = {
    "OBJ", "DAG", "PATH", "IDX", "WRITE", "REFTABLE", "FS", "APFS", "TRANSPORT", "MERGE",
    "ANNEAL", "AUDIT", "PARITY", "PERF", "PACK-PLAN", "PACK-DELTA",
}
# Keep the original zero-padded IDs and continue at 1000 without
# introducing aliases such as 0001 for 001.
REQUIREMENT = re.compile(r"REQ-([A-Z]+(?:-[A-Z]+)?)-(?:[0-9]{3}|[1-9][0-9]{3})")
THEOREM = re.compile(r"RgitSpec\.(?:[A-Za-z_][A-Za-z0-9_]*\.)+[A-Za-z_][A-Za-z0-9_]*")
RUST_SYMBOL = re.compile(r"(crates/(?:[\w-]+/)+[\w-]+\.rs)::([A-Za-z_][A-Za-z0-9_]*)")
FORBIDDEN = re.compile(r"\b(?:sorry|admit|axiom|sorryAx|native_decide)\b")
STATUS_BY_TIER = {
    "lean_spec": {"specified", "proven"},
    "anneal_mir": {"specified"},
    "os_oracle": {"specified", "tested"},
}


def unique_fields(pairs):
    fields = {}
    for key, value in pairs:
        if key in fields:
            raise ValueError(f"duplicate ledger key {key}")
        fields[key] = value
    return fields


def read_ledger(data):
    ledger = json.loads(data, object_pairs_hook=unique_fields)
    if not isinstance(ledger, dict) or set(ledger) != {"version", "requirements"}:
        raise ValueError("expected version and requirements in ledger")
    if type(ledger["version"]) is not int or ledger["version"] != 1:
        raise ValueError("expected ledger schema version 1")
    entries = ledger["requirements"]
    if not isinstance(entries, dict):
        raise ValueError("requirements must map IDs to evidence")
    return entries


def verify_source():
    for directory, subdirs, files in os.walk(SPEC):
        subdirs[:] = sorted(name for name in subdirs if name not in {".lake", ".local"})
        for name in sorted(files):
            if not name.endswith(".lean"):
                continue
            path = Path(directory) / name
            for line_number, line in enumerate(path.read_text(encoding="utf-8").splitlines(), 1):
                if match := FORBIDDEN.search(line):
                    raise ValueError(f"{path.relative_to(REPO)}:{line_number}: forbidden {match[0]}")


def verify_rust_symbol(symbol, *, oracle, callers=()):
    match = RUST_SYMBOL.fullmatch(symbol)
    if match is None:
        raise ValueError(f"expected repository-relative Rust file::function, got {symbol}")
    filename, function = match.groups()
    source = (REPO / filename).read_text(encoding="utf-8")
    declaration = rf"^\s*(?:pub(?:\([^\n]*\))?\s+)?(?:(?:async|const)\s+)?fn\s+{function}\s*(?:\(|<)"
    if not re.search(declaration, source, re.MULTILINE):
        raise ValueError(f"missing Rust function {symbol}")

    # A shared fixture can be the ledger symbol only when every listed
    # top-level test calls it directly as its first statement.
    if callers:
        for caller in callers:
            test = (rf"^#\[test\]\s*fn\s+{caller}\s*\(\s*\)[^{{;\n]*"
                    rf"\{{\s*{function}\s*\(")
            if not re.search(test, source, re.MULTILINE):
                raise ValueError(f"expected test {caller} to call {symbol}")
        return

    if oracle and not re.search(
        rf"(?m)^\s*#\[test\]\s*(?:#\[.*?\]\s*)*{declaration}", source
    ):
        # Lifecycle tests register per-driver cases through their shared harness.
        if not (Path(filename).name in {"lifecycle_write_gates.rs", "lifecycle_failpoints.rs", "fs_hardening.rs"}
                and re.search(rf"rgit_only!\([^)]*\b{function}\b", source)):
            raise ValueError(f"expected a Rust test or registered lifecycle case: {symbol}")


def check_kernel_sources(compilation):
    # Anneal stages only the listed files before rustc loads the crate.
    # Even modules without selected proof roots must be present at capture.
    kernel = REPO / "crates/rgit-kernel"
    if (REQUEST.parent / compilation["source_root"]).resolve() != kernel:
        raise ValueError("Anneal source root must point to rgit-kernel")
    expected = {path.relative_to(kernel).as_posix() for path in (kernel / "src").rglob("*.rs")}
    listed = compilation["source_files"]
    actual = set(listed)
    if expected != actual or len(listed) != len(actual):
        raise ValueError(f"Anneal kernel source list mismatch: missing {sorted(expected - actual)}, "
                         f"unexpected {sorted(actual - expected)}, duplicates {len(listed) - len(actual)}")


def selected_roots():
    request = json.loads(REQUEST.read_text(), object_pairs_hook=unique_fields)
    check_kernel_sources(request["compilation"])
    roots = request["scope"]["roots"]
    if not roots or roots != sorted(set(roots)):
        raise ValueError("expected unique sorted Anneal roots")
    return set(roots)


def validate_entries(entries):
    roots = selected_roots()
    bound = set()
    theorems = set()
    oracles = set()
    families = set()
    allowed = {"statement", "tier", "status", "lean_theorem", "rust_symbol", "notes", "anneal_roots", "test_callers"}
    for req_id, entry in entries.items():
        match = REQUIREMENT.fullmatch(req_id)
        if match is None or match[1] not in FAMILIES or req_id.endswith("-000"):
            raise ValueError(f"invalid requirement ID {req_id}")
        families.add(match[1])
        if not isinstance(entry, dict) or set(entry) - allowed:
            raise ValueError(f"{req_id} has invalid fields")
        if any(not isinstance(value, str) or not value.strip()
               for key, value in entry.items() if key not in {"anneal_roots", "test_callers"}):
            raise ValueError(f"{req_id} fields must be nonempty strings")
        if not {"statement", "tier", "status"} <= entry.keys():
            raise ValueError(f"{req_id} requires a statement, tier and status")
        tier, status = entry["tier"], entry["status"]
        if status not in STATUS_BY_TIER.get(tier, ()):
            raise ValueError(f"{req_id} has invalid tier/status {tier}/{status}")
        if tier == "anneal_mir":
            targets = entry.get("anneal_roots")
            if (not isinstance(targets, list) or not targets
                    or not all(isinstance(root, str) and root in roots for root in targets)
                    or targets != sorted(set(targets))):
                raise ValueError(f"{req_id} requires unique sorted roots in {REQUEST.name}")
            symbols = [
                "crates/rgit-kernel/src/" + root.rsplit("::", 1)[0].replace("::", "/")
                + ".rs::" + root.rsplit("::", 1)[1] for root in targets
            ]
            if "rust_symbol" in entry and entry["rust_symbol"] not in symbols:
                raise ValueError(f"{req_id} Rust symbol does not match its Anneal roots")
            for symbol in symbols:
                verify_rust_symbol(symbol, oracle=False)
            bound.update(targets)
        elif "anneal_roots" in entry:
            raise ValueError(f"{req_id} only anneal_mir rows can bind roots")
        if status == "specified" and "notes" not in entry:
            raise ValueError(f"{req_id} must identify the outstanding evidence")
        if status == "proven" and "lean_theorem" not in entry:
            raise ValueError(f"{req_id} is missing its Lean theorem")
        if status == "tested" and "rust_symbol" not in entry:
            raise ValueError(f"{req_id} is missing its Rust oracle")
        if "test_callers" in entry:
            callers = entry["test_callers"]
            if (status != "tested" or not isinstance(callers, list) or not callers
                    or not all(isinstance(c, str) and re.fullmatch(r"[A-Za-z_]\w*", c)
                               for c in callers)
                    or callers != sorted(set(callers))):
                raise ValueError(f"{req_id} requires unique sorted test callers on a tested row")
        if theorem := entry.get("lean_theorem"):
            if THEOREM.fullmatch(theorem) is None:
                raise ValueError(f"{req_id} has invalid theorem name {theorem}")
            theorems.add(theorem)
        if tier != "anneal_mir" and (oracle := entry.get("rust_symbol")):
            verify_rust_symbol(oracle, oracle=True, callers=entry.get("test_callers", ()))
            oracles.add(oracle)
    if missing := FAMILIES - families:
        raise ValueError(f"missing required families: {', '.join(sorted(missing))}")
    if roots != bound:
        raise ValueError(f"unbound Anneal roots: {sorted(roots - bound)}")
    return theorems, oracles, bound


def verify_baseline(entries, base_ref):
    if not base_ref or base_ref == "0" * 40:
        return
    commit = subprocess.check_output(
        ["git", "rev-parse", "--verify", "--end-of-options", f"{base_ref}^{{commit}}"],
        cwd=REPO, text=True,
    ).strip()
    location = subprocess.check_output(
        ["git", "ls-tree", commit, "--", LEDGER], cwd=REPO, text=True,
    )
    if not location:
        return
    data = subprocess.check_output(["git", "show", f"{commit}:{LEDGER}"], cwd=REPO, text=True)
    changes = json.loads(CHANGES.read_text(), object_pairs_hook=unique_fields)
    check_transitions(read_ledger(data), entries, changes)


def transition_digest(req_id, previous, current):
    """Bind a contract revision to one ID, both complete rows and their order."""
    data = json.dumps([req_id, previous, current], sort_keys=True, separators=(",", ":"))
    return hashlib.sha256(data.encode("utf-8")).hexdigest()


def tested_revision(req_id, previous, current, change):
    # A revised contract may rename its oracle in place. Preserve all other
    # evidence, including shared fixture callers, even with a matching digest.
    if previous["status"] != "tested" or current.get("status") != "tested":
        return False
    old_file = previous["rust_symbol"].partition("::")[0]
    new_file = current["rust_symbol"].partition("::")[0]
    revised = dict(previous, statement=current["statement"], rust_symbol=current["rust_symbol"])
    return (old_file == new_file and current == revised
            and isinstance(change.get("reason"), str) and change["reason"].strip()
            and change.get("revision_sha256") == transition_digest(req_id, previous, current))


def check_transitions(baseline, entries, changes):
    for req_id, previous in baseline.items():
        if previous["status"] not in {"tested", "proven"}:
            continue
        current = entries.get(req_id, {})
        change = changes.get(req_id, {})
        if current.get("statement") != previous["statement"]:
            if tested_revision(req_id, previous, current, change):
                continue
            raise ValueError(f"{req_id} removed or changed its contract")
        if (current.get("status") == previous["status"]
                and all(current.get(field) == previous[field]
                        for field in ("lean_theorem", "rust_symbol", "test_callers") if field in previous)):
            continue
        # Explicit, one-way reviewed demotions only. A historical exception
        # cannot subsequently excuse dropping the test or changing its symbol.
        if (previous["status"] == "proven" and current.get("status") == "tested"
                and change.get("from") == previous["lean_theorem"]
                and change.get("to") == current["rust_symbol"]
                and isinstance(change.get("reason"), str) and change["reason"].strip()):
            continue
        raise ValueError(f"{req_id} lost or replaced {previous['status']} evidence")


def audit(theorems):
    subprocess.run(["lake", "build", "RgitSpec.Audit"], cwd=SPEC, check=True)
    vectors = subprocess.check_output(
        ["lake", "env", "lean", "-DwarningAsError=true", "--run", "Bridge.lean"],
        cwd=SPEC, text=True,
    )
    if vectors != (SPEC / "model-vectors.txt").read_text(encoding="utf-8"):
        raise ValueError("stale model vectors: run lake env lean --run Bridge.lean > model-vectors.txt in formal/spec")
    commands = ["import RgitSpec.Audit", ""]
    commands += [f"#audit_theorem {name}" for name in sorted(theorems)]
    subprocess.run(
        ["lake", "env", "lean", "-DwarningAsError=true", "--stdin"],
        cwd=SPEC, input="\n".join(commands) + "\n", text=True, check=True,
    )


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--base-ref", help="Git revision whose tested and proven requirements must be retained")
    args = parser.parse_args()
    try:
        verify_source()
        entries = read_ledger((REPO / LEDGER).read_text(encoding="utf-8"))
        theorems, oracles, bound = validate_entries(entries)
        verify_baseline(entries, args.base_ref)
        audit(theorems)
    except (OSError, ValueError, subprocess.CalledProcessError) as error:
        print(f"spec audit failed: {error}", file=sys.stderr)
        return 1
    def count(status):
        return sum(entry["status"] == status for entry in entries.values())

    print(f"{len(entries)} requirements: {count('proven')} Lean model proofs, "
          f"{count('tested')} Rust test/oracle rows, {count('specified')} specified. "
          f"{len(bound)} Anneal MIR-bound roots (request only). "
          f"Axiom audit passed for {len(theorems)} named theorems. "
          f"Located {len(oracles)} distinct oracle symbols. Test execution and MIR receipts are separate.")
    return 0


if __name__ == "__main__":
    sys.exit(main())
