"""Offline differential tests. Build target/release/rgit first."""

import hashlib
import json
import os
import time
import random
import shutil
import statistics
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parent))
import replay_lifecycle_bench as bench
from replay_lifecycle_bench import git, rev


class Replay(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        self.repo = self.root / "source"
        self.repo.mkdir()
        git(self.repo, "init", "-b", "main")
        (self.repo / "private.secret").write_text("the confidential value\n")
        self.commit("root")
        self.base = rev(self.repo)

    def commit(self, message):
        git(self.repo, "add", "-A")
        git(self.repo, "commit", "-m", message)

    def fixture(self):
        p = self.repo
        (p / "private.secret").rename(p / "renamed")
        (p / "renamed").chmod(0o755)
        (p / "link").symlink_to("renamed")
        self.commit("rename")
        for branch in ("first", "second", "third"):
            git(p, "checkout", "-b", branch, "main")
            (p / branch).write_text("the " + branch + "\n")
            self.commit(branch)
        git(p, "checkout", "main")
        git(p, "merge", "--no-ff", "-m", "clean", "first")
        git(p, "merge", "--no-ff", "-m", "octopus", "second", "third")
        git(p, "checkout", "-b", "side")
        (p / "renamed").write_text("the side\n")
        self.commit("side")
        git(p, "checkout", "main")
        (p / "renamed").write_text("the main\n")
        self.commit("main")
        with self.assertRaises(subprocess.CalledProcessError) as err:
            git(p, "merge", "side")
        self.assertEqual(err.exception.returncode, 1)
        (p / "renamed").write_text("the resolution\n")
        self.commit("resolve")

    def invoke(self, *args, fail=False):
        out = self.root / "results"
        proc = subprocess.run(
            [sys.executable, bench.__file__, *args, "--out", out], capture_output=True, timeout=60
        )
        self.assertTrue(out.with_suffix(".md").exists(), proc.stderr)
        data = json.loads(out.with_suffix(".json").read_text())
        bad = [
            (r["op_family"], r["parity"], r["git"]["stderr"], r["rgit"]["stderr"])
            for r in data["operations"]
            if r["parity"]["status"] != "ok"
        ]
        self.assertEqual(proc.returncode, int(fail), (proc.stdout, proc.stderr, bad))
        return data

    def test_setup_timeout_report(self):
        result = self.invoke("replay", "--local-repo", self.repo, "--rgit", "git",
                             "--total-timeout", "0.000001", fail=True)
        self.assertTrue(result["timed_out"])
        self.assertEqual(result["scope"], "total")
        self.assertIn("timed_out: true", (self.root / "results.md").read_text())

    @unittest.skipUnless(os.name == "posix", "POSIX process groups")
    def test_command_timeout_cleanup(self):
        marker = self.root / "survivor"
        # Leave a descendant ignoring TERM, even when its parent exits.
        script = self.root / "slow"
        script.write_text(
            f"#!{sys.executable}\n"
            "import os, signal, time\n"
            "if not os.fork():\n"
            "    signal.signal(signal.SIGTERM, signal.SIG_IGN)\n"
            "    time.sleep(1.5)\n"
            f"    open({str(marker)!r}, 'w').close()\n"
            "time.sleep(20)\n"
        )
        script.chmod(0o755)
        start = time.monotonic()
        result = self.invoke("replay", "--local-repo", self.repo,
                             "--rgit", script, "--command-timeout", "0.5", fail=True)
        self.assertLess(time.monotonic() - start, 8)
        self.assertTrue(result["timed_out"])
        self.assertEqual(result["command"][0], str(script))
        self.assertEqual(result["timeout_seconds"], 0.5)
        time.sleep(1.1)
        self.assertFalse(marker.exists())

    def test_measured_timeout(self):
        with self.assertRaises(bench.commands.Timeout):
            from unittest.mock import patch
            with patch.object(bench.commands, "command_timeout", 0.1):
                bench.measure(self.repo, [sys.executable, "-c", "import time; time.sleep(10)"],
                              bench.ENV, False)

    def test_ratio_budgets(self):
        for metric in (("wall", "cpu") if hasattr(os, "wait4") else ("wall",)):
            result = self.invoke("replay", "--local-repo", self.repo, "--rgit", "git",
                                 f"--max-{metric}-ratio", "0.000001", fail=True)
            self.assertIn("exceeds budget", result["error"])
            self.assertEqual(len(result["operations"]), 1)
            self.assertEqual(result["summary"]["failed"], 0)

    def test_other_suite_timeout(self):
        report = self.root / "bench.json"
        proc = subprocess.run([
            sys.executable, Path(bench.__file__).with_name("bench_rgit_vs_git.py"),
            "--existing-repo", self.repo, "--rgit", "git", "--json", report,
            "--total-timeout", "0.000001",
        ], capture_output=True, timeout=10)
        self.assertEqual(proc.returncode, 1, proc.stderr)
        self.assertTrue(json.loads(report.read_text())["timed_out"])
        self.assertIn("timed_out: true", report.with_suffix(".md").read_text())

    @unittest.skipUnless(shutil.which("git") and hasattr(os, "wait4"), "needs Git and wait4")
    def test_release_ratios(self):
        """Paired medians on identical fresh copies, with startup and scheduler slack."""
        binary = Path(os.environ.get("RGIT_RATIO_BINARY", bench.ROOT / "target/release/rgit"))
        if not binary.is_file():
            self.skipTest("build release rgit first")
        # A large, poorly compressible record makes per-path pack scans expensive.
        (self.repo / "padding").write_bytes(random.Random(42).randbytes(1024 * 1024))
        for i in range(128):
            d = self.repo / f"dir{i}"
            d.mkdir()
            (d / "file").write_text(f"needle {i}\n")
        self.commit("packed")
        # Hold durable publication work constant. The geometric Rust fixture
        # separately checks the case where every path must be projected.
        packed = rev(self.repo)
        git(self.repo, "repack", "-ad")
        samples = {}
        for i in range(3):
            for exe in (("git", binary) if i % 2 == 0 else (binary, "git")):
                with tempfile.TemporaryDirectory(dir=self.root) as tmp:
                    work = Path(tmp) / "work"
                    shutil.copytree(self.repo, work)
                    remote = Path(tmp) / "upstream"
                    git(work, "init", "--bare", "-b", "main", remote)

                    def sample(*args):
                        row = bench.measure(work, [exe, *args], bench.ENV, False)
                        self.assertEqual(row["exit_code"], 0, row["stderr"])
                        samples.setdefault(args[0], {}).setdefault(exe, []).append(row)

                    sample("grep", "-F", "needle")
                    (work / "dir0/file").write_text("change\n")
                    sample("add", "-A", "-f")
                    sample("commit", "-m", "changed")
                    sample("push", remote, "main")
                    sample("fetch", remote, "main")
                    sample("commit-graph", "write", "--reachable", "--changed-paths")
                    sample("repack", "-ad", "--write-midx", "--write-bitmap-index")
                    git(work, "checkout", "-q", "-b", "reader", packed)
                    sample("checkout", "main")
                    git(work, "checkout", "-q", "reader")
                    sample("merge", "--ff-only", "main")
                    git(work, "reset", "--hard", packed)
                    sample("pull", "--ff-only", remote, "main")
        for family, pair in samples.items():
            for metric, slack in (("total_cpu_ms", 15), ("wall_ms", 40)):
                with self.subTest(family=family, metric=metric):
                    base, current = (statistics.median(r[metric] for r in pair[exe])
                                     for exe in ("git", binary))
                    self.assertLessEqual(current, 6 * base + slack, (base, current))

    def test_full(self):
        self.fixture()
        result = self.invoke("replay", "--local-repo", self.repo, "--checkpoint-every", "4")
        self.assertEqual(len(result["checkpoints"]), 3)
        self.assertEqual(result["summary"]["fsck"], "passed")
        self.assertEqual(
            [r["classification"] for r in result["operations"] if r["op_family"] == "merge"],
            ["clean-merge", "clean-merge", "manual-resolution"],
        )
        self.assertEqual(set(bench.OPS) - set(result["summary"]["families"]), set())
        self.assertEqual(len(result["mapping"]), 10)
        for oid, pair in result["mapping"].items():
            self.assertEqual((pair["git"], pair["rgit"]), (oid, oid))

    def test_packed_fetch(self):
        upstream = self.root / "upstream"
        git(self.root, "clone", "--bare", self.repo, upstream)
        git(upstream, "branch", "upstream-only")
        git(self.repo, "branch", "feature/a")
        git(self.repo, "branch", "feature/b")
        result = self.invoke("fetch-all", "--local-repo", self.repo, "--upstream-repo", upstream)
        self.assertEqual(
            [result["metadata"]["branches"][n]["count"] for n in ("origin", "upstream")], [3, 2]
        )
        for tool in bench.TOOLS:
            self.assertEqual(
                [r[tool]["fetch_head_entries"] for r in result["operations"]], [1, 3, 5]
            )
        self.assertEqual(
            [r["argv_summary"] for r in result["operations"]],
            [
                ["fetch", "--prune", "origin", "refs/heads/main"],
                ["fetch", "--prune", "origin"],
                ["fetch", "--prune", "--multiple", "origin", "upstream"],
            ],
        )

    def snapshot(self):
        return {
            str(path.relative_to(self.repo)): (
                path.lstat().st_mtime_ns,
                os.readlink(path) if path.is_symlink() else
                hashlib.sha256(path.read_bytes()).digest() if path.is_file() else None,
            )
            for path in self.repo.rglob("*")
        }

    @unittest.skipUnless(os.name == "posix", "POSIX staging")
    def test_private_mirror(self):
        self.check_private_mirror()

    def check_private_mirror(self):
        git(self.repo, "repack", "-ad")
        (self.repo / "new").write_text("new")
        self.commit("loose")
        before = self.snapshot()
        first = self.root / "first"
        first.mkdir()
        self.assertEqual(bench.local_mirror(self.repo, first, True), "local")
        self.assertEqual(git(first, "show-ref"), git(self.repo, "show-ref"))
        for obj in (first / ".git/objects").rglob("*"):
            if obj.is_file():
                self.assertFalse(obj.samefile(self.repo / obj.relative_to(first)))
        git(first, "repack", "-ad")
        git(first, "gc", "--prune=now")
        self.assertEqual(before, self.snapshot())

    def test_mirror_fallback(self):
        before = self.snapshot()
        first = self.root / "first"
        first.mkdir()

        def fail_local(path, *args):
            if "--local" in args:
                Path(args[-1]).mkdir()
                raise OSError("cross-device link")
            return git(path, *args)

        with mock.patch.object(bench, "git", side_effect=fail_local):
            self.assertEqual(bench.local_mirror(self.repo, first, True), "transport")
        self.assertEqual(rev(first), self.base)
        self.assertEqual(before, self.snapshot())

    @unittest.skipUnless(os.name == "posix", "POSIX staging")
    def test_private_copy_failure(self):
        git(self.repo, "repack", "-ad")
        before = self.snapshot()
        first = self.root / "first"
        first.mkdir()
        check_output = bench.commands.check_output

        def fail_copy(argv, **kwargs):
            if argv[0] == "cp":
                Path(argv[-1]).mkdir()
                raise subprocess.CalledProcessError(1, argv)
            return check_output(argv, **kwargs)

        with mock.patch.object(bench.sys, "platform", "darwin"), mock.patch.object(
            bench.commands, "check_output", side_effect=fail_copy
        ):
            self.assertEqual(bench.local_mirror(self.repo, first, True), "transport")
        self.assertEqual(set(self.root.iterdir()), {first, self.repo})
        git(first, "gc")
        self.assertEqual(before, self.snapshot())

    @unittest.skipUnless(os.name == "posix", "POSIX staging")
    def test_posix_byte_copy(self):
        with mock.patch.object(bench.sys, "platform", "linux"):
            self.check_private_mirror()

    def test_fast_window(self):
        self.fixture()
        git(self.repo, "repack", "-ad")
        before = self.snapshot()
        result = self.invoke(
            "replay", "--local-repo", self.repo, "--fast-local-mirror",
            "--base", self.base, "--ops", "status,repack,fsck", "--checkpoint-every", "2",
            "--native-fsck",
        )
        checks = [row for row in result["operations"] if row["op_family"] == "fsck"]
        self.assertTrue(checks)
        for row in checks:
            self.assertEqual(row["git_oracle"]["exit_code"], 0)
        if os.name == "posix":
            self.assertEqual(result["seed"]["mirror"], "local")
            # Both tools must start from an equally cold copy on APFS.
            self.assertEqual(
                result["seed"]["copies"], "clone" if sys.platform == "darwin" else "bytes"
            )
        self.assertEqual(before, self.snapshot())

    def test_window(self):
        self.fixture()
        before = git(self.repo, "show-ref")
        result = self.invoke(
            "replay", "--local-repo", self.repo, "--base", self.base, "--ops", "status,fsck"
        )
        self.assertEqual(before, git(self.repo, "show-ref"))
        self.assertEqual(result["seed"]["base"], self.base)
        self.assertGreaterEqual(result["seed"]["refs"], 5)
        self.assertGreater(result["seed"]["packs"], 0)
        self.assertNotIn(self.base, result["mapping"])
        tip = rev(self.repo)
        self.assertEqual(result["mapping"][tip]["rgit"], tip)

    def test_missing(self):
        result = self.invoke(
            "replay", "--local-repo", self.repo, "--checkpoint", "1" * 40, fail=True
        )
        self.assertEqual(result["metadata"]["history"], "HISTORY_REWRITTEN")
        self.assertFalse(result["operations"])

    def test_unreachable(self):
        git(self.repo, "commit", "--allow-empty", "-m", "child")
        result = self.invoke(
            "verify-corpus",
            "--local-repo",
            self.repo,
            "--ref",
            self.base,
            "--strict-ref",
            fail=True,
        )
        self.assertEqual(result["metadata"]["history"], "HISTORY_REWRITTEN")

    def test_raw_message_and_extra_header(self):
        raw = git(self.repo, "cat-file", "commit", self.base)
        headers = raw.split(b"\n\n")[0]
        altered = headers + b"\nx-test extra\n\nsubject  \n\n# raw body\n"
        oid = (
            git(self.repo, "hash-object", "-w", "-t", "commit", "--stdin", data=altered)
            .decode()
            .strip()
        )
        git(self.repo, "reset", "--hard", oid)
        git(self.repo, "commit", "--allow-empty", "-m", "child")
        result = self.invoke("replay", "--local-repo", self.repo, "--ops", "fsck")
        self.assertTrue(result["mapping"][oid]["extra_headers"])
        self.assertNotEqual(result["mapping"][oid]["git"], oid)
        self.assertNotEqual(result["mapping"][rev(self.repo)]["git"], rev(self.repo))

    def test_shape(self):
        path = self.root / "shape.json"
        subprocess.check_call(
            [sys.executable, bench.__file__, "extract-shape", "--repo", self.repo, "--out", path]
        )
        for word in ("private", "secret", "confidential", self.base):
            self.assertNotIn(word, path.read_text())
        result = self.invoke("synth", "--shape", path, "--seed", "42", "--scale", "0.05")
        self.assertEqual(result["summary"]["fsck"], "passed")
        self.assertEqual(result["summary"]["families"]["merge"]["count"], 1)

    def test_math(self):
        def times(w, rss):
            return dict(wall_ms=w, user_ms=2, sys_ms=1, total_cpu_ms=3, peak_rss_mib=rss)

        rows = [
            dict(
                op_family="add",
                op_index=i,
                git=times(a, 1),
                rgit=times(b, i),
                parity=dict(status="ok"),
            )
            for i, (a, b) in enumerate([(1, 5), (20, 40), (3, 3)], 1)
        ]
        s = bench.summary(rows, 1)
        self.assertEqual(s["totals"]["rgit"]["wall_ms"], 48)
        self.assertEqual(s["totals"]["git"]["total_cpu_ms"], 9)
        self.assertEqual(s["families"]["add"]["rgit"]["p95"], 40)
        self.assertEqual([x[0]["index"] for x in s["outliers"].values()], [1, 2, 3])
