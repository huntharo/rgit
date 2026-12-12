"""Bind an inspected receipt to this checkout and the selected roots."""

import hashlib
import json
from pathlib import Path
import sys

HERE = Path(__file__).resolve().parent


def check(request, receipt):
    scope = request["scope"]
    compilation = request["compilation"]
    config = receipt["configuration"]
    audit = receipt["audit"]
    if (receipt["schema_version"] != 3 or receipt["status"] != "selected_unit_verified"
            or receipt["taint_reasons"] != [] or not audit["exactType"]
            or audit["canonicalRoot"] != "Trusted.MirSemantics.UnitTheoremV2"):
        raise ValueError("expected untainted v3 Profile v2 verification")
    selected = [(item["body_index"], item["path"]) for item in receipt["selected"]]
    if receipt["scope"] != scope or sorted(selected) != list(enumerate(scope["roots"])):
        raise ValueError("receipt scope or selected bodies differ from request")
    if (config["target"] != compilation["target"] or config["panic"] != "unwind"
            or config["overflow_checks"] is not False or config["pointer_bits"] != 64):
        raise ValueError("unexpected capture configuration")
    root = HERE / compilation["source_root"]
    expected = {name: hashlib.sha256((root / name).read_bytes()).hexdigest()
                for name in compilation["source_files"]}
    actual = {item["relative_path"]: item["sha256"] for item in receipt["sources"]}
    if expected != actual or len(actual) != len(receipt["sources"]):
        raise ValueError("receipt source digests differ from checkout")


if __name__ == "__main__":
    check(json.loads((HERE / "request.json").read_text()), json.loads(Path(sys.argv[1]).read_text()))
