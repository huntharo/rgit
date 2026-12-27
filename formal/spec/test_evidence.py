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
    def test_requirement_numbers_continue_after_999_without_aliases(self):
        for number in ("001", "999", "1000", "9999"):
            self.assertIsNotNone(spec.REQUIREMENT.fullmatch(f"REQ-PARITY-{number}"))
        for number in ("1", "01", "0001", "0999", "01000"):
            self.assertIsNone(spec.REQUIREMENT.fullmatch(f"REQ-PARITY-{number}"))

    def test_tested_revision_is_exact_and_one_way(self):
        old = {"statement": "old", "status": "tested", "tier": "os_oracle",
               "rust_symbol": "tests.rs::old_name", "test_callers": ["caller"]}
        new = dict(old, statement="new", rust_symbol="tests.rs::new_name")

        def revision(row):
            return {"revision_sha256": spec.transition_digest("id", old, row),
                    "reason": "change default behavior"}

        change = revision(new)
        spec.check_transitions({"id": old}, {"id": new}, {"id": change})
        for before, after, record in [
            (old, new, {}), (old, new, dict(change, reason=" ")),
            (new, old, change), (old, dict(new, statement="other"), change),
            (old, dict(new, rust_symbol="tests.rs::other"), change),
            (new, dict(new, rust_symbol="tests.rs::other"), change),
            (old, new, dict(change, revision_sha256=spec.transition_digest("other", old, new))),
        ]:
            with self.assertRaises(ValueError):
                spec.check_transitions({"id": before}, {"id": after}, {"id": record})
        # Even a fresh digest cannot waive these evidence checks.
        for row in [{}, dict(new, status="specified"), dict(new, test_callers=[]),
                    dict(new, rust_symbol="other.rs::new_name")]:
            with self.assertRaises(ValueError):
                spec.check_transitions({"id": old}, {"id": row}, {"id": revision(row)})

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

    def test_anneal_capture_needs_nested_modules_without_proof_roots(self):
        compilation = json.loads(spec.REQUEST.read_text())["compilation"]
        spec.check_kernel_sources(compilation)
        compilation["source_files"].remove("src/dag/divergence.rs")
        with self.assertRaisesRegex(ValueError, "missing .*src/dag/divergence"):
            spec.check_kernel_sources(compilation)

    def test_unknown_and_unbound_roots(self):
        entries = spec.read_ledger((spec.REPO / spec.LEDGER).read_text())
        with patch.object(spec, "selected_roots", return_value=spec.selected_roots() | {"new::root"}):
            with self.assertRaisesRegex(ValueError, "unbound"):
                spec.validate_entries(entries)
        entries["REQ-ANNEAL-976"]["anneal_roots"] = ["pack::typo"]
        with self.assertRaisesRegex(ValueError, "sorted roots"):
            spec.validate_entries(entries)

    def test_missing_site_even_on_scoped_live_run(self):
        with patch.object(mutations, "MUTATIONS", tuple(row for row in mutations.MUTATIONS if row[3] != "bundle-delimiter-mutant.json")), patch.object(
            sys, "argv", ["check_mutations.py", "--only-sources", "src/pack.rs"]
        ):
            with self.assertRaisesRegex(SystemExit, "mutation site"):
                mutations.main()

    def test_nested_pack_roots_resolve_to_nested_source(self):
        entries = spec.read_ledger((spec.REPO / spec.LEDGER).read_text())
        row = entries["REQ-PACK-DELTA-101"]
        row["rust_symbol"] = "crates/rgit-kernel/src/pack/delta.rs::checked_copy_span"
        spec.validate_entries(entries)
        row["rust_symbol"] = "crates/rgit-kernel/src/pack.rs::checked_copy_span"
        with self.assertRaisesRegex(ValueError, "does not match"):
            spec.validate_entries(entries)
        without_copy = tuple(row for row in mutations.MUTATIONS
                             if not (row[3] or "").startswith("copy-"))
        with patch.object(mutations, "MUTATIONS", without_copy), patch.object(
            sys, "argv", ["check_mutations.py", "--dry-run"]
        ):
            with self.assertRaisesRegex(SystemExit, "mutation sites.*pack::delta::checked_copy_span"):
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
