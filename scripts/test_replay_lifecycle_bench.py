"""Offline differential tests. Build target/release/rgit first."""

import json
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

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
            [sys.executable, bench.__file__, *args, "--out", out], capture_output=True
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
