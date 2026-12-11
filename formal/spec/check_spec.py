#!/usr/bin/env python3
"""Validate requirement evidence and ask Lean to audit every named theorem."""

import argparse
import json
import os
from pathlib import Path
import re
import subprocess
import sys

SPEC = Path(__file__).resolve().parent
REPO = SPEC.parent.parent
LEDGER = "formal/spec/requirements.json"
FAMILIES = {
    "OBJ", "DAG", "PATH", "IDX", "WRITE", "REFTABLE", "FS", "APFS", "TRANSPORT", "MERGE",
    "ANNEAL", "AUDIT", "PARITY", "PERF",
}
REQUIREMENT = re.compile(r"REQ-([A-Z]+)-[0-9]{3}")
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


def verify_rust_symbol(symbol):
    match = RUST_SYMBOL.fullmatch(symbol)
    if match is None:
        raise ValueError(f"expected repository-relative Rust file::function, got {symbol}")
    filename, function = match.groups()
    source = (REPO / filename).read_text(encoding="utf-8")
    declaration = rf"^\s*(?:pub(?:\([^\n]*\))?\s+)?(?:(?:async|const)\s+)?fn\s+{function}\s*(?:\(|<)"
    if not re.search(declaration, source, re.MULTILINE):
        raise ValueError(f"missing Rust function {symbol}")


def validate_entries(entries):
    theorems = set()
    oracles = set()
    families = set()
    allowed = {"statement", "tier", "status", "lean_theorem", "rust_symbol", "notes"}
    for req_id, entry in entries.items():
        match = REQUIREMENT.fullmatch(req_id)
        if match is None or match[1] not in FAMILIES or req_id.endswith("-000"):
            raise ValueError(f"invalid requirement ID {req_id}")
        families.add(match[1])
        if not isinstance(entry, dict) or set(entry) - allowed:
            raise ValueError(f"{req_id} has invalid fields")
        if any(not isinstance(value, str) or not value.strip() for value in entry.values()):
            raise ValueError(f"{req_id} fields must be nonempty strings")
        if not {"statement", "tier", "status"} <= entry.keys():
            raise ValueError(f"{req_id} requires a statement, tier and status")
        tier, status = entry["tier"], entry["status"]
        if status not in STATUS_BY_TIER.get(tier, ()):
            raise ValueError(f"{req_id} has invalid tier/status {tier}/{status}")
        if status == "specified" and "notes" not in entry:
            raise ValueError(f"{req_id} must identify the outstanding evidence")
        if status == "proven" and "lean_theorem" not in entry:
            raise ValueError(f"{req_id} is missing its Lean theorem")
        if status == "tested" and "rust_symbol" not in entry:
            raise ValueError(f"{req_id} is missing its Rust oracle")
        if theorem := entry.get("lean_theorem"):
            if THEOREM.fullmatch(theorem) is None:
                raise ValueError(f"{req_id} has invalid theorem name {theorem}")
            theorems.add(theorem)
        if oracle := entry.get("rust_symbol"):
            verify_rust_symbol(oracle)
            oracles.add(oracle)
    if missing := FAMILIES - families:
        raise ValueError(f"missing required families: {', '.join(sorted(missing))}")
    return theorems, oracles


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
    for req_id, previous in read_ledger(data).items():
        if previous["status"] == "proven" and entries.get(req_id, {}).get("status") != "proven":
            raise ValueError(f"{req_id} lost its proven status relative to {commit}")


def audit(theorems):
    subprocess.run(["lake", "build", "RgitSpec.Audit"], cwd=SPEC, check=True)
    commands = ["import RgitSpec.Audit", ""]
    commands += [f"#audit_theorem {name}" for name in sorted(theorems)]
    subprocess.run(
        ["lake", "env", "lean", "-DwarningAsError=true", "--stdin"],
        cwd=SPEC, input="\n".join(commands) + "\n", text=True, check=True,
    )


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--base-ref", help="Git revision whose proven requirements must be retained")
    args = parser.parse_args()
    try:
        verify_source()
        entries = read_ledger((REPO / LEDGER).read_text(encoding="utf-8"))
        theorems, oracles = validate_entries(entries)
        verify_baseline(entries, args.base_ref)
        audit(theorems)
    except (OSError, ValueError, subprocess.CalledProcessError) as error:
        print(f"spec audit failed: {error}", file=sys.stderr)
        return 1
    print(f"Verified {len(entries)} requirements, {len(theorems)} Lean theorems and "
          f"{len(oracles)} Rust oracle symbols. All model declarations passed the axiom audit.")
    return 0


if __name__ == "__main__":
    sys.exit(main())
