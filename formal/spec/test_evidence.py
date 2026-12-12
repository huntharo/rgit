"""Regression checks for evidence that must never count as a passing gate."""

import json
import sys
import unittest
from unittest.mock import patch

import check_spec as spec

sys.path.insert(0, str(spec.REQUEST.parent))
import check_mutations as mutations
import check_receipt


class EvidenceTests(unittest.TestCase):
    def test_one_way_demotion(self):
        old = {"statement": "contract", "status": "proven", "lean_theorem": "P"}
        new = {"statement": "contract", "status": "tested", "rust_symbol": "test"}
        change = {"from": "P", "to": "test", "reason": "model assumed outcome"}
        spec.check_transitions({"id": old}, {"id": new}, {"id": change})
        for replacement in [{}, dict(change, reason=" "), dict(change, to="other")]:
            with self.assertRaises(ValueError):
                spec.check_transitions({"id": old}, {"id": new}, {"id": replacement})
        for current in [{}, dict(new, rust_symbol="other"), dict(new, statement="weaker"),
                        dict(new, status="specified")]:
            with self.assertRaises(ValueError):
                spec.check_transitions({"id": new}, {"id": current}, {"id": change})

    def test_shared_fixture_requires_registered_callers(self):
        row = spec.read_ledger((spec.REPO / spec.LEDGER).read_text())["REQ-FS-910"]
        symbol = row["rust_symbol"]
        spec.verify_rust_symbol(symbol, oracle=True, callers=row["test_callers"])
        with self.assertRaisesRegex(ValueError, "expected a Rust test"):
            spec.verify_rust_symbol(symbol, oracle=True)
        with self.assertRaisesRegex(ValueError, "expected test"):
            spec.verify_rust_symbol(symbol, oracle=True, callers=["wildmatch_boundaries"])
        reduced = dict(row, test_callers=row["test_callers"][1:])
        with self.assertRaisesRegex(ValueError, "lost or replaced"):
            spec.check_transitions({"id": row}, {"id": reduced}, {})

    def test_unknown_and_unbound_roots(self):
        entries = spec.read_ledger((spec.REPO / spec.LEDGER).read_text())
        with patch.object(spec, "selected_roots", return_value=spec.selected_roots() | {"new::root"}):
            with self.assertRaisesRegex(ValueError, "unbound"):
                spec.validate_entries(entries)
        entries["REQ-ANNEAL-976"]["anneal_roots"] = ["pack::typo"]
        with self.assertRaisesRegex(ValueError, "sorted roots"):
            spec.validate_entries(entries)

    def test_missing_site_even_on_scoped_live_run(self):
        with patch.object(mutations, "MUTATIONS", mutations.MUTATIONS[1:]), patch.object(
            sys, "argv", ["check_mutations.py", "--only-sources", "src/pack.rs"]
        ):
            with self.assertRaisesRegex(SystemExit, "mutation site"):
                mutations.main()

    def test_expected_error_only(self):
        certificate = "checkDeltaBoundary Captured.body_22"
        error = {"severity": "error", "fileName": "/dir/Proof.lean", "pos": {"line": 17},
                 "data": "Tactic `rfl` failed: The left-hand side\n  " + certificate + "\nis not equal"}
        receipt = {"schema_version": 3, "phase": "audit", "status": "proof_failed",
                   "taint_reasons": [], "detail": json.dumps(error)}
        mutations.validate_failure(receipt, (certificate, 17))
        for change in [{"taint_reasons": ["relaxation"]}, {"phase": "capture"},
                       {"detail": "timeout"}, {"reason": "memory"},
                       {"detail": json.dumps(dict(error, pos={"line": 18}))},
                       {"detail": json.dumps(dict(error, fileName="/dir/Other.lean"))},
                       {"detail": receipt["detail"].replace("body_22", "body_220")}]:
            with self.assertRaises(RuntimeError):
                mutations.validate_failure(receipt | change, (certificate, 17))

    def test_receipt_binding(self):
        request = json.loads(spec.REQUEST.read_text())
        receipt = {
            "schema_version": 3, "status": "selected_unit_verified", "taint_reasons": [],
            "scope": request["scope"], "sources": [],
            "configuration": {"target": request["compilation"]["target"], "pointer_bits": 64,
                              "panic": "unwind", "overflow_checks": False},
            "selected": [{"body_index": i, "path": path}
                         for i, path in enumerate(request["scope"]["roots"])],
            "audit": {"canonicalRoot": "Trusted.MirSemantics.UnitTheoremV2", "exactType": True},
        }
        with self.assertRaisesRegex(ValueError, "digests"):
            check_receipt.check(request, receipt)
        receipt["selected"].pop()
        with self.assertRaisesRegex(ValueError, "selected bodies"):
            check_receipt.check(request, receipt)


if __name__ == "__main__":
    unittest.main()
