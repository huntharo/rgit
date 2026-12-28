import json
import shutil
import tempfile
import unittest
from pathlib import Path

from scripts import bench_upstream_perf_matrix as matrix


class UpstreamPerfMatrixTests(unittest.TestCase):
    def test_scaling_ladder_flags_superlinear_cliff(self):
        rows = [
            {
                "fixture": "f",
                "case_id": "c1",
                "upstream": "p6010",
                "scale_group": "g_cliff",
                "scale_n": 1000,
                "status": "ok",
                "wall_ratio": 1.0,
                "rgit": {"wall_ms": 10.0},
                "git": {"wall_ms": 10.0},
            },
            {
                "fixture": "f",
                "case_id": "c2",
                "upstream": "p6010",
                "scale_group": "g_cliff",
                "scale_n": 2000,
                "status": "ok",
                "wall_ratio": 2.8,
                "rgit": {"wall_ms": 28.0},
                "git": {"wall_ms": 10.0},
            },
            {
                "fixture": "f",
                "case_id": "c3",
                "upstream": "p6010",
                "scale_group": "g_cliff",
                "scale_n": 4000,
                "status": "ok",
                "wall_ratio": 8.4,
                "rgit": {"wall_ms": 84.0},
                "git": {"wall_ms": 10.0},
            },
        ]
        ladders = matrix.compute_scaling_ladders(rows)
        self.assertEqual(1, len(ladders))
        self.assertEqual(2.8, ladders[0]["rgit_2n_over_n"])
        self.assertEqual(3.0, ladders[0]["rgit_4n_over_2n"])
        self.assertTrue(ladders[0]["cliff_flagged"])

    def test_aggregate_deduplicates_shards_and_writes_scorecard(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            row_old = {
                "ts": "2026-01-01T00:00:00Z",
                "fixture": "mega:linux.git",
                "case_id": "mega_p6010_merge_base",
                "upstream": "p6010",
                "subsystem": "dag",
                "wave_tag": "W11-P1",
                "description": "merge-base P1 P2",
                "scale_group": None,
                "scale_n": None,
                "status": "ok",
                "parity": "exact",
                "git": {"rc": 0, "wall_ms": 20.0, "cpu_ms": 19.0, "peak_rss_mib": 40.0, "stderr_excerpt": ""},
                "rgit": {"rc": 0, "wall_ms": 300.0, "cpu_ms": 290.0, "peak_rss_mib": 150.0, "stderr_excerpt": ""},
                "wall_ratio": 15.0,
                "cpu_ratio": 15.26,
                "rss_ratio": 3.75,
            }
            row_new = dict(row_old, ts="2026-01-01T01:00:00Z", wall_ratio=0.75)
            row_new["rgit"] = {"rc": 0, "wall_ms": 15.0, "cpu_ms": 14.0, "peak_rss_mib": 32.0, "stderr_excerpt": ""}

            (root / "perf_shard_0.jsonl").write_text(
                json.dumps(row_old) + "\n" + json.dumps(row_new) + "\n",
                encoding="utf-8",
            )
            (root / "perf_shard_0_meta.json").write_text(
                json.dumps({"shard": 0, "num_shards": 1}),
                encoding="utf-8",
            )

            summary = matrix.aggregate_results(root)
            self.assertEqual(1, summary["total_cases"])
            self.assertEqual(1, summary["rgit_faster_or_equal"])
            self.assertEqual(0.75, summary["geomean_wall_ratio_rgit_over_git"])
            md = (root / "perf-matrix-scorecard.md").read_text(encoding="utf-8")
            self.assertIn("Wave 11 Tracker", md)
            self.assertIn("mega_p6010_merge_base", md)
            self.assertIn("0.75×", md)

    def test_synthetic_smoke_and_mega_repo_end_to_end_self_parity(self):
        git_bin = shutil.which("git")
        self.assertIsNotNone(git_bin, "git must be installed")
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            out_dir = root / "out"
            rc = matrix.main(
                [
                    "--synthetic-suite",
                    "--scale",
                    "smoke",
                    "--quick",
                    "--only",
                    "p6010,p2000,p1400,p5310,p0007",
                    "--git",
                    git_bin,
                    "--rgit",
                    git_bin,
                    "--allow-any-git",
                    "--out-dir",
                    str(out_dir),
                ]
            )
            self.assertEqual(0, rc)
            scorecard = json.loads(
                (out_dir / "perf-matrix-scorecard.json").read_text(encoding="utf-8")
            )
            self.assertGreaterEqual(scorecard["ok_cases"], 5)
            self.assertEqual(0, scorecard["errors_or_mismatches"])
            for row in scorecard["rows"]:
                self.assertEqual("ok", row["status"], msg=row)
                self.assertIn(row["parity"], ("exact", "n/a"), msg=row)

            # Verify --linux-repo + --materialize-worktree against a clean-room bare DAG.
            bare = root / "sample_mega.git"
            matrix._fast_import_dag(git_bin, bare, num_commits=80, num_files=16, bare=True)
            mega_out = root / "mega_out"
            rc2 = matrix.main(
                [
                    "--linux-repo",
                    str(bare),
                    "--materialize-worktree",
                    "--quick",
                    "--only",
                    "W11-P1,W11-P2,W11-P3,W11-P4,p0002",
                    "--git",
                    git_bin,
                    "--rgit",
                    git_bin,
                    "--allow-any-git",
                    "--out-dir",
                    str(mega_out),
                ]
            )
            self.assertEqual(0, rc2)
            mega_card = json.loads(
                (mega_out / "perf-matrix-scorecard.json").read_text(encoding="utf-8")
            )
            self.assertGreaterEqual(mega_card["ok_cases"], 6)
            self.assertEqual(0, mega_card["errors_or_mismatches"])


if __name__ == "__main__":
    unittest.main()
