import json
import os
import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

from scripts import bench_upstream_perf_matrix as matrix

# Stands in for a tool that ignores its private index: it appends to the
# file named by its first argument, then exits with the second.
MUTATOR = (
    "import sys\n"
    "with open(sys.argv[1], 'ab') as fh:\n"
    "    fh.write(b'changed by ' + sys.argv[3].encode())\n"
    "sys.exit(int(sys.argv[2]))\n"
)


def _git(git_bin, repo, *args, stdin=None):
    done = subprocess.run(
        [git_bin, "-C", str(repo), *args],
        input=stdin,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        env=matrix.isolated_env(),
        check=True,
    )
    return done.stdout


def _one_file_repository(git_bin, root):
    """A committed one-file repository and a patch that edits the file."""
    repo = root / "wt"
    repo.mkdir()
    _git(git_bin, repo, "init", "-q")
    (repo / "f.txt").write_bytes(b"one\ntwo\nthree\n")
    _git(git_bin, repo, "add", "f.txt")
    _git(git_bin, repo, "commit", "-q", "-m", "base")
    (repo / "f.txt").write_bytes(b"one\n2\nthree\n")
    patch = _git(git_bin, repo, "diff")
    _git(git_bin, repo, "checkout", "-q", "--", "f.txt")
    return repo, patch


def _object_files(repo):
    objects = repo / ".git" / "objects"
    return sorted(
        str(path.relative_to(objects)) for path in objects.rglob("*") if path.is_file()
    )


class UpstreamPerfMatrixTests(unittest.TestCase):
    def test_noop_delete_cannot_claim_exact_parity(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)

            def prepare(trial):
                (trial / "target").touch()
                (trial / "survivor").touch()
                return trial

            case = matrix.BenchCase(
                case_id="delete", upstream="p1400", subsystem="refs", description="delete",
                build_args=lambda b, d: [sys.executable, "-c",
                    "import os; os.remove('target')" if b == "git" else "pass"],
                mutating=True, prepare_trial=prepare,
                verify_trial=lambda d: sorted(p.name for p in d.iterdir()) == ["survivor"],
            )
            row = matrix.run_bench_case(
                case, fixture_name="refs", fixture_dir=root, git_bin="git",
                rgit_bin="rgit", samples=1, warmup=0, timeout=60, scratch_root=root,
            )
            self.assertEqual("rgit_error", row["status"], row)
            self.assertEqual("failed", row["parity"])
            self.assertIsNone(row["wall_ratio"])


    def test_protected_files_restore_changed_created_and_removed_files(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            kept = root / "kept"
            removed = root / "removed"
            absent = root / "absent"
            kept.write_bytes(b"kept bytes")
            removed.write_bytes(b"removed bytes")
            guard = matrix.ProtectedFiles((kept, removed, absent), root)
            try:
                self.assertEqual([], guard.check_and_restore())

                kept.write_bytes(b"KEPT BYTES")  # same size, other content
                removed.unlink()
                absent.write_bytes(b"created")
                self.assertEqual(
                    sorted(map(str, (kept, removed, absent))),
                    sorted(guard.check_and_restore()),
                )
                self.assertEqual(b"kept bytes", kept.read_bytes())
                self.assertEqual(b"removed bytes", removed.read_bytes())
                self.assertFalse(absent.exists())
                # The restore is complete: a second check finds nothing.
                self.assertEqual([], guard.check_and_restore())
            finally:
                guard.close()
            self.assertEqual(
                ["kept", "removed"], sorted(path.name for path in root.iterdir())
            )

    def test_trial_that_changes_a_protected_file_fails_and_is_undone(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            shared = root / "shared-index"
            shared.write_bytes(b"original index bytes")
            script = root / "mutator.py"
            script.write_text(MUTATOR, encoding="utf-8")
            seen = []

            def prepare(ephemeral):
                # Every trial must start from the original shared bytes.
                seen.append(shared.read_bytes())
                return root

            def case_for(culprit):
                def build(binary, _dir):
                    target = shared if binary == culprit else root / f"private-{binary}"
                    return [sys.executable, str(script), str(target), "0", binary]

                return matrix.BenchCase(
                    case_id=f"guard_{culprit}",
                    upstream="p0007",
                    subsystem="index_worktree",
                    description="guarded",
                    build_args=build,
                    mutating=True,
                    prepare_trial=prepare,
                    protected_paths=(shared,),
                )

            for culprit, status, parity in (
                ("rgit", "rgit_error", "failed"),
                ("git", "git_error", "skipped"),
            ):
                seen.clear()
                row = matrix.run_bench_case(
                    case_for(culprit),
                    fixture_name="guard",
                    fixture_dir=root,
                    git_bin="git",
                    rgit_bin="rgit",
                    samples=3,
                    warmup=1,
                    timeout=60.0,
                    scratch_root=root,
                )
                other = "git" if culprit == "rgit" else "rgit"
                self.assertEqual(status, row["status"], msg=row)
                self.assertEqual(parity, row["parity"], msg=row)
                self.assertIsNone(row["wall_ratio"])
                self.assertEqual([str(shared)], row[culprit]["isolation_violations"])
                self.assertEqual([], row[other]["isolation_violations"])
                self.assertIn("isolation violation", row[culprit]["stderr_excerpt"])
                # The culprit's exit status was 0: only the guard failed it,
                # and its remaining trials were not run.
                self.assertEqual(0, row[culprit]["rc"])
                self.assertEqual(1, len(row[culprit]["samples_wall_ms"]))
                self.assertEqual(3, len(row[other]["samples_wall_ms"]))
                self.assertEqual(4, len(seen))
                self.assertEqual({b"original index bytes"}, set(seen))
                self.assertEqual(b"original index bytes", shared.read_bytes())
            self.assertEqual([], [p.name for p in root.glob("pm-*")])

    def test_private_git_dir_isolates_index_mutation_across_trials(self):
        git_bin = shutil.which("git")
        self.assertIsNotNone(git_bin, "git must be installed")
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            repo, patch = _one_file_repository(git_bin, root)
            scratch = root / "scratch"
            scratch.mkdir()
            shared_index = repo / ".git" / "index"
            index_before = shared_index.read_bytes()
            objects_before = _object_files(repo)
            head_tree = _git(git_bin, repo, "rev-parse", "HEAD^{tree}")
            staged = []

            def prepare(ephemeral):
                private = matrix.make_private_git_dir(repo, ephemeral)
                env = {"GIT_DIR": str(private), "GIT_WORK_TREE": str(repo)}
                # Each trial sees the index the worktree started with, not
                # one that an earlier trial patched.
                done = subprocess.run(
                    [git_bin, "-C", str(repo), "write-tree"],
                    stdout=subprocess.PIPE,
                    env=matrix.isolated_env(env),
                    check=True,
                )
                staged.append(done.stdout)
                return repo, env

            case = matrix.BenchCase(
                case_id="apply_cached",
                upstream="p0007",
                subsystem="index_worktree",
                description="apply --cached",
                build_args=lambda b, _d: [b, "-C", str(repo), "apply", "--cached"],
                stdin_bytes=patch,
                mutating=True,
                prepare_trial=prepare,
                protected_paths=(shared_index,),
            )
            row = matrix.run_bench_case(
                case,
                fixture_name="isolation",
                fixture_dir=repo,
                git_bin=git_bin,
                rgit_bin=git_bin,
                samples=3,
                warmup=1,
                timeout=60.0,
                scratch_root=scratch,
            )
            self.assertEqual("ok", row["status"], msg=row)
            for label in ("git", "rgit"):
                # A patch applies once. Three passing trials therefore mean
                # three unpatched indexes.
                self.assertEqual(0, row[label]["rc"], msg=row)
                self.assertEqual(3, len(row[label]["samples_wall_ms"]))
                self.assertEqual([], row[label]["isolation_violations"])
            self.assertEqual([head_tree] * 6, staged)
            self.assertEqual(index_before, shared_index.read_bytes())
            self.assertEqual(objects_before, _object_files(repo))
            self.assertEqual(head_tree, _git(git_bin, repo, "write-tree"))
            self.assertEqual(b"", _git(git_bin, repo, "status", "--porcelain"))
            self.assertEqual([], list(scratch.iterdir()))

    def test_private_git_dir_keeps_new_objects_out_of_the_shared_store(self):
        git_bin = shutil.which("git")
        self.assertIsNotNone(git_bin, "git must be installed")
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            repo, patch = _one_file_repository(git_bin, root)
            objects_before = _object_files(repo)
            ephemeral = root / "trial"
            ephemeral.mkdir()
            private = matrix.make_private_git_dir(repo, ephemeral)
            env = matrix.isolated_env(
                {"GIT_DIR": str(private), "GIT_WORK_TREE": str(repo)}
            )
            subprocess.run(
                [git_bin, "-C", str(repo), "apply", "--cached"],
                input=patch,
                env=env,
                check=True,
            )
            tree = subprocess.run(
                [git_bin, "-C", str(repo), "write-tree"],
                stdout=subprocess.PIPE,
                env=env,
                check=True,
            ).stdout
            self.assertNotEqual(_git(git_bin, repo, "rev-parse", "HEAD^{tree}"), tree)
            self.assertEqual(objects_before, _object_files(repo))
            private_objects = [
                path
                for path in (private / "objects").rglob("*")
                if path.is_file() and path.name != "alternates"
            ]
            # The patched blob and the new root tree.
            self.assertEqual(2, len(private_objects))
            # HEAD and the branch came along, so history still resolves.
            head = subprocess.run(
                [git_bin, "-C", str(repo), "rev-parse", "HEAD"],
                stdout=subprocess.PIPE,
                env=env,
                check=True,
            ).stdout
            self.assertEqual(_git(git_bin, repo, "rev-parse", "HEAD"), head)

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
            by_id = {row["case_id"]: row for row in mega_card["rows"]}
            for case_id in (
                "mega_p0007_apply_cached_index",
                "mega_p0090_write_tree_after_apply",
            ):
                row = by_id[case_id]
                self.assertEqual("ok", row["status"], msg=row)
                for label in ("git", "rgit"):
                    self.assertEqual([], row[label]["isolation_violations"], msg=row)
            self.assertEqual("exact", by_id["mega_p0090_write_tree_after_apply"]["parity"])

    def test_wave18_bounded_sample_and_isolated_bundle(self):
        from unittest.mock import patch

        git = shutil.which("git")
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            repo = root / "source.git"
            matrix._fast_import_dag(git, repo, num_commits=150, num_files=8, bare=True)
            with patch.object(matrix, "_sample_mixed_objects", side_effect=AssertionError):
                info = matrix.discover_mega_repo(git, repo, root, {"w18-p3"})
            self.assertEqual(3, len(matrix._sample_mixed_objects(git, repo, 3).splitlines()))
            _git(git, repo, "branch", "wrong", "HEAD~1")
            for i, (revision, expected) in enumerate([
                    ("HEAD~100..HEAD", True), ("HEAD~1..HEAD", False),
                    ("HEAD~100..wrong", False)]):
                trial = root / str(i)
                trial.mkdir()
                _git(git, repo, "bundle", "create", str(trial / "range.bundle"), revision)
                self.assertEqual(expected, matrix._verify_range_bundle(git, info, trial))

    def test_wave18_full_command_matrix(self):
        git = shutil.which("git")
        self.assertEqual(40000, matrix.SCALE_PROFILES["wave18"]["worktree_files"])
        self.assertEqual(20000, matrix.SCALE_PROFILES["wave18"]["refs_count"])
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            repo = root / "history.git"
            matrix._fast_import_dag(git, repo, num_commits=150, num_files=8, bare=True)
            out = root / "out"
            before = _git(git, repo, "show-ref")
            self.assertEqual(0, matrix.main([
                "--synthetic-suite", "--scale", "smoke", "--quick",
                "--linux-repo", str(repo), "--only", "W18",
                "--git", git, "--rgit", git, "--allow-any-git", "--out-dir", str(out),
            ]))
            report = json.loads((out / "perf-matrix-scorecard.json").read_text())
            rows = report["wave18"]
            self.assertEqual(report["rows"], rows)
            self.assertEqual(sorted(row["wave_tag"] for row in rows),
                             [f"W18-P{i}" for i in (1, 2, 3, 4, 5, 6, 7, 7, 8, 8)])
            for row in rows:
                self.assertEqual(row["status"], "ok", row)
                self.assertEqual(row["parity"], "exact", row)
            self.assertEqual(before, _git(git, repo, "show-ref"))

    def test_wave17_matrix_and_postconditions(self):
        git = shutil.which("git")
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            repo = root / "linux.git"
            matrix._fast_import_dag(git, repo, num_commits=100, num_files=8, bare=True)
            out = root / "out"
            self.assertEqual(0, matrix.main([
                "--synthetic-suite", "--scale", "smoke", "--quick",
                "--linux-repo", str(repo), "--only", "W17",
                "--git", git, "--rgit", git, "--allow-any-git", "--out-dir", str(out),
            ]))
            summary = json.loads((out / "perf-matrix-scorecard.json").read_text())
            rows = summary["wave17"]
            self.assertEqual(summary["rows"], rows)
            self.assertEqual({r["case_id"]: r["wave_tag"] for r in rows}, {
                "mega_p5300_count_objects_verbose": "W17-P1",
                "syn_p5300_count_objects_verbose": "W17-P1",
                "syn_p0005_status_ignored_dirs": "W17-P2",
                "syn_p0006_vscode_attributes_checkout": "W17-P3",
                "syn_p7810_grep_bre_alternation": "W17-F1",
                "syn_p4200_log_bre_alternation": "W17-F1",
            })
            for row in rows:
                self.assertEqual(row["status"], "ok", row)
                self.assertEqual(row["parity"], "exact", row)

    def test_wave16_head_to_head_postconditions(self):
        git = shutil.which("git")
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            repo = root / "history.git"
            matrix._fast_import_dag(git, repo, num_commits=350, num_files=8,
                                    merge_every=400, bare=True)
            _git(git, repo, "commit-graph", "write", "--reachable")
            before = _git(git, repo, "show-ref")
            out = root / "out"
            rc = matrix.main([
                "--synthetic-suite", "--scale", "smoke", "--quick",
                "--linux-repo", str(repo), "--only", "W16",
                "--git", git, "--rgit", git, "--allow-any-git", "--out-dir", str(out),
            ])
            self.assertEqual(rc, 0)
            summary = json.loads((out / "perf-matrix-scorecard.json").read_text())
            rows = summary["rows"]
            self.assertEqual(summary["wave16"], rows)
            self.assertEqual({row["case_id"] for row in rows}, {
                "syn_p1400_reftable_delete", "syn_p1400_contention_files",
                "syn_p1400_contention_reftable", "syn_p6300_count_files",
                "syn_p6300_count_reftable", "mega_p0001_alternates_walk",
                "mega_p5601_clone_tree", "mega_p5601_clone_blob_depth",
                "syn_p2000_set_sparse_index", "syn_p2000_set_non_cone",
                "syn_p5413_push_one_file", "syn_p5413_connectivity_push",
                "mega_p0006_checkout_distant", "mega_p4200_pickaxe_literal",
            })
            for row in rows:
                self.assertEqual(row["status"], "ok", row)
                self.assertNotEqual(row["parity"], "stdout_mismatch", row)
            self.assertEqual(before, _git(git, repo, "show-ref"))
            self.assertEqual(30000, 3 * matrix.SCALE_PROFILES["mega"]["sparse_cones"]
                             * matrix.SCALE_PROFILES["mega"]["sparse_files_per_cone"])
            self.assertEqual(50000, matrix.SCALE_PROFILES["mega"]["refs_count"])

    def test_wave15_commit_targets_and_private_merged_refs(self):
        git = shutil.which("git")
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            repo, _ = _one_file_repository(git, root)
            _git(git, repo, "tag", "light")
            _git(git, repo, "tag", "-am", "good", "good")
            _git(git, repo, "tag", "-am", "tree", "v2.6.11", "HEAD^{tree}")
            _git(git, repo, "tag", "blob", "HEAD:f.txt")
            info = matrix.discover_mega_repo(git, repo, root)
            cases = {c.case_id: c for c in matrix.build_mega_repo_cases(info, git_bin=git)}
            for suffix in ("all_tags", "merge_base_independent"):
                case = cases["mega_p6011_" + suffix]
                argv = case.build_args(git, repo)
                self.assertIn(_git(git, repo, "rev-parse", "good").decode().strip(), argv)
                matrix.run_setup(argv)
            self.assertEqual(len(info["all_tags"]), 2)
            self.assertTrue(cases["mega_p6030_cold_bisect"].cold)
            self.assertTrue(matrix._matches_filter(cases["mega_p1450_repo_structure"], {"w15-p6"}))
            before = _git(git, repo, "show-ref")
            merged = cases["mega_p1400_for_each_ref_merged"]
            private = merged.prepare_trial(root)
            for prefix, count in (("", 10000), ("no_", 0)):
                case = cases[f"mega_p1400_for_each_ref_{prefix}merged"]
                self.assertTrue(matrix._matches_filter(case, {"w15-p1"}))
                out = matrix.run_setup(case.build_args(git, private)).stdout
                self.assertEqual(count, out.count(b"refs/heads/bench-"))
            self.assertEqual(before, _git(git, repo, "show-ref"))

    def test_wave15_real_tree_rename_verifies_the_entire_result(self):
        git = shutil.which("git")
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            repo, _ = _one_file_repository(git, root)
            hwmon = repo / "drivers" / "hwmon"
            hwmon.mkdir(parents=True)
            for name in ("Kconfig", "Makefile", "unchanged"):
                (hwmon / name).write_text(name + "\n")
            _git(git, repo, "add", "drivers")
            _git(git, repo, "commit", "-qm", "drivers")
            _git(git, repo, "tag", "v5.4")
            info = matrix.discover_mega_repo(git, repo, root)
            cases = {c.case_id: c for c in matrix.build_mega_repo_cases(info, git_bin=git)}
            case = cases["mega_p3400_mega_renames"]
            self.assertTrue(matrix._matches_filter(case, {"w15-p4"}))
            trial = case.prepare_trial(root)
            self.assertFalse(case.verify_trial(trial))
            matrix.run_setup(case.build_args(git, trial))
            self.assertTrue(case.verify_trial(trial))
            _git(git, trial, "rm", "pilots/hwmon/unchanged")
            _git(git, trial, "commit", "-qm", "drop a file")
            self.assertFalse(case.verify_trial(trial))
            self.assertEqual(b"", _git(git, repo, "status", "--porcelain"))

    def test_wave13_and_wave14_cases_filter_and_run_with_only(self):
        git_bin = shutil.which("git")
        self.assertIsNotNone(git_bin, "git must be installed")
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            # 1. Verify Wave 13 & Wave 14 mega-repo case registration & `--only` matching.
            bare = root / "w13_w14_mega.git"
            matrix._fast_import_dag(git_bin, bare, num_commits=80, num_files=16, bare=True)
            wt = root / "w13_w14_wt"
            matrix.run_setup([git_bin, "clone", "-q", "--shared", str(bare), str(wt)])
            info = matrix.discover_mega_repo(git_bin, bare, root)
            mega_cases = matrix.build_mega_repo_cases(info, worktree_dir=wt, git_bin=git_bin)
            by_id = {c.case_id: c for c in mega_cases}

            expected_w13 = {
                "mega_p4000_diff_files_raw",
                "mega_p4000_diff_index_cached",
                "mega_p6030_rev_list_bisect",
                "mega_p0001_rev_list_objects_100",
                "mega_p0002_ls_tree_gpu",
            }
            for cid in expected_w13:
                self.assertIn(cid, by_id)
                self.assertEqual("W13", by_id[cid].wave_tag)
                self.assertTrue(matrix._matches_filter(by_id[cid], {"w13"}))

            expected_w14_mega = {
                "mega_p1500_topo_tools",
                "mega_p4216_follow_linux",
                "mega_p6100_linux_describe",
                "mega_p6011_all_tags",
                "mega_p1006_cat_sorted",
                "mega_p4205_linux_numstat",
                "mega_p4205_combined",
                "mega_p4205_ignore_missing",
                "mega_p4211_line_full",
                "mega_p8020_zig_last",
                "mega_p1450_repo_structure",
                "mega_p7820_mac_ere",
            }
            for cid in expected_w14_mega:
                self.assertIn(cid, by_id)
                self.assertTrue((by_id[cid].wave_tag or "").startswith("W14"))
                self.assertTrue(matrix._matches_filter(by_id[cid], {"w14"}))

            # Hyphenated short names must select matching cases via `--only`.
            self.assertTrue(matrix._matches_filter(by_id["mega_p1006_cat_sorted"], {"cat-sorted"}))
            self.assertTrue(matrix._matches_filter(by_id["mega_p1500_topo_tools"], {"topo-tools"}))
            self.assertTrue(matrix._matches_filter(by_id["mega_p4216_follow_linux"], {"follow-linux"}))
            self.assertTrue(matrix._matches_filter(by_id["mega_p6100_linux_describe"], {"linux-describe"}))
            self.assertTrue(matrix._matches_filter(by_id["mega_p6011_all_tags"], {"all-tags"}))
            self.assertTrue(matrix._matches_filter(by_id["mega_p4205_linux_numstat"], {"linux-numstat"}))
            self.assertTrue(matrix._matches_filter(by_id["mega_p4211_line_full"], {"line-full"}))
            self.assertTrue(matrix._matches_filter(by_id["mega_p7820_mac_ere"], {"mac-ere"}))

            # 2. Run Wave 13 + Wave 14 portable mega cases end-to-end (git vs git).
            mega_out = root / "w13_w14_mega_out"
            rc_mega = matrix.main(
                [
                    "--linux-repo",
                    str(bare),
                    "--materialize-worktree",
                    "--quick",
                    "--only",
                    "W13,cat-sorted,topo-tools,follow-linux,linux-describe,all-tags,linux-numstat,combined,ignore-missing,line-full,mac-ere",
                    "--git",
                    git_bin,
                    "--rgit",
                    os.path.relpath(git_bin) if os.name == "posix" else git_bin,
                    "--allow-any-git",
                    "--out-dir",
                    str(mega_out),
                ]
            )
            self.assertEqual(0, rc_mega)
            mega_card = json.loads(
                (mega_out / "perf-matrix-scorecard.json").read_text(encoding="utf-8")
            )
            self.assertGreaterEqual(len(mega_card["wave13"]), 5)
            self.assertGreaterEqual(len(mega_card["wave14"]), 10)
            self.assertIn("mega_p4211_line_full", {r["case_id"] for r in mega_card["wave15"]})
            self.assertEqual(0, mega_card["errors_or_mismatches"], msg=mega_card["rows"])
            md = (mega_out / "perf-matrix-scorecard.md").read_text(encoding="utf-8")
            self.assertIn("Wave 13 Tracker", md)
            self.assertIn("Wave 14 Tracker", md)

            # 3. Run Wave 14 synthetic cliffs (`cat-sorted`, `packed-delete`,
            #    `alternate-batch`, `mega-renames`, `go-two`, `mac-ere`).
            syn_out = root / "w14_syn_out"
            rc_syn = matrix.main(
                [
                    "--synthetic-suite",
                    "--scale",
                    "smoke",
                    "--quick",
                    "--only",
                    "cat-sorted,packed-delete,alternate-batch,mega-renames,go-two,mac-ere,reflog-raw,status-flat",
                    "--git",
                    git_bin,
                    "--rgit",
                    git_bin,
                    "--allow-any-git",
                    "--out-dir",
                    str(syn_out),
                ]
            )
            self.assertEqual(0, rc_syn)
            syn_card = json.loads(
                (syn_out / "perf-matrix-scorecard.json").read_text(encoding="utf-8")
            )
            syn_ids = {r["case_id"] for r in syn_card["rows"]}
            for required in (
                "syn_p1006_cat_sorted",
                "syn_p1400_packed_delete",
                "syn_p1006_alternate_batch",
                "syn_p3400_mega_renames",
                "syn_p7820_mac_ere",
                "syn_p1400_reflog_raw",
                "syn_p0002_status_flat_10k",
            ):
                self.assertIn(required, syn_ids, msg=syn_ids)
            self.assertTrue(any(cid.startswith("syn_p8020_go_two_") for cid in syn_ids))
            self.assertEqual(0, syn_card["errors_or_mismatches"], msg=syn_card["rows"])


    def test_wave19_clone_shootout_cases_run_with_exact_parity(self):
        git_bin = shutil.which("git")
        self.assertIsNotNone(git_bin, "git must be installed")
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            out = root / "w19_out"
            rc = matrix.main(
                [
                    "--synthetic-suite",
                    "--scale",
                    "smoke",
                    "--quick",
                    "--only",
                    "W19",
                    "--git",
                    git_bin,
                    "--rgit",
                    git_bin,
                    "--allow-any-git",
                    "--out-dir",
                    str(out),
                ]
            )
            self.assertEqual(0, rc)
            card = json.loads((out / "perf-matrix-scorecard.json").read_text(encoding="utf-8"))
            ids = {r["case_id"] for r in card["rows"]}
            for required in (
                "syn_p5601_clone_reference",
                "syn_p5600_clone_filter_tree0",
                "syn_p5600_clone_http_no_checkout",
                "syn_p5600_clone_http_checkout",
            ):
                self.assertIn(required, ids, msg=ids)
            self.assertGreaterEqual(len(card["wave19"]), 4)
            self.assertEqual(0, card["errors_or_mismatches"], msg=card["rows"])
            md = (out / "perf-matrix-scorecard.md").read_text(encoding="utf-8")
            self.assertIn("Wave 19 Tracker", md)


if __name__ == "__main__":
    unittest.main()
