"""Offline history torture fixtures. No Rust build or network needed."""

import hashlib
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parent))
import history_torture_audit as audit
from history_torture_audit import git, oid


WRAPPER = """#!/usr/bin/env python3
import os, pathlib, subprocess, sys
args = sys.argv[1:]
assert os.environ['GIT_CONFIG_GLOBAL'] == os.devnull
for k in ['GIT_CONFIG_NOSYSTEM','GIT_NO_LAZY_FETCH','GIT_NO_REPLACE_OBJECTS']:
    assert os.environ[k] == '1'
assert os.environ['GIT_EDITOR'] == 'false'
assert os.environ['GIT_MERGE_AUTOEDIT'] == 'no'
assert 'GIT_DIR' not in os.environ
root = pathlib.Path(__file__).parent
fault = root / args[0]
if fault.exists():
    kind, remaining = fault.read_text().split()
    if int(remaining) > 1:
        fault.write_text(kind + ' ' + str(int(remaining)-1))
    else:
        fault.unlink()
        if kind == 'marker':
            code = subprocess.call(['git', *args])
            pathlib.Path('a').write_text('other markers')
            sys.exit(code)
        if kind == 'stage':
            code = subprocess.call(['git', *args])
            subprocess.check_call(['git', 'add', 'a'])
            sys.exit(code)
        if kind == 'corrupt':
            pathlib.Path('.git/index.lock').write_bytes(b'')
            pathlib.Path('.git/refs/heads/broken').write_text('1'*40+'\\n')
        if kind == 'bytes':
            print('different')
            sys.exit()
        print('injected' + '!'*3000, file=sys.stderr)
        sys.exit(42)
os.execvp('git', ['git', *args])
"""


def inventory(repo):
    return {
        str(p.relative_to(repo)): (p.stat().st_mtime_ns, hashlib.sha256(p.read_bytes()).hexdigest())
        for p in repo.rglob("*")
        if p.is_file()
    }


@unittest.skipUnless(os.name == "posix", "uses executable fault wrapper and native symlinks")
class HistoryTests(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name).resolve()
        self.source = self.root / "source"
        self.source.mkdir()
        self.wrapper = self.root / "candidate"
        self.wrapper.write_text(WRAPPER)
        self.wrapper.chmod(0o755)
        git(self.source, "init", "-q", "-b", "main")
        (self.source / "a").write_bytes(b"first\n")
        self.first = self.commit("first")
        self.state = self.root / "state"

    def commit(self, msg):
        git(self.source, "add", "-A", "-f")
        git(self.source, "commit", "-q", "-m", msg)
        return oid(self.source, "rev-parse", "HEAD")

    def link(self):
        git(self.source, "update-index", "--add", "--cacheinfo", f"160000,{self.first},module")
        git(self.source, "commit", "-qm", "gitlink")
        return oid(self.source, "rev-parse", "HEAD")

    def merges(self):
        s = self.source
        result = []
        for n in range(3):
            branch = f"branch{n}"
            git(s, "checkout", "-qb", branch)
            (s / ("a" if n == 1 else branch)).write_text("side\n")
            self.commit("side " + branch)
            git(s, "checkout", "-q", "main")
            (s / "a").write_text(f"main {n}\n")
            self.commit("main " + branch)
            if n == 1:
                with self.assertRaises(subprocess.CalledProcessError):
                    git(s, "merge", "--no-ff", "--no-edit", branch)
                (s / "a").write_text("resolved\n")
                self.commit("resolve")
            else:
                git(s, "merge", "--no-ff", "--no-edit", branch)
            result.append(oid(s, "rev-parse", "HEAD"))
        return result

    def fail(self, op, n=1, kind="exit"):
        (self.root / op).write_text(f"{kind} {n}")

    def invoke(self, name, *extra, wrapper=True):
        before = inventory(self.source)
        args = [
            name,
            "--repo",
            self.source,
            "--state-dir",
            self.state,
            "--rgit",
            self.wrapper if wrapper else "git",
            *extra,
        ]
        with (
            patch.dict(os.environ, GIT_DIR=str(self.source / ".git"), GIT_CONFIG_GLOBAL="invalid"),
            patch("builtins.print"),
        ):
            audit.main(list(map(str, args)))
        self.assertEqual(before, inventory(self.source))
        return [json.loads(line) for line in (self.state / "events.jsonl").read_text().splitlines()]

    def check_final(self, tip):
        checkpoint = json.loads((self.state / "checkpoint.json").read_text())
        self.assertEqual(checkpoint["current_oid"], tip)
        self.assertEqual(checkpoint["mapping"][tip], tip)
        self.assertEqual(checkpoint["next_index"], len(checkpoint["mapping"]) + 1)
        self.assertEqual(audit.snapshot(self.state / "git"), audit.snapshot(self.state / "rgit"))
        for side in audit.SIDES:
            p = self.state / side
            self.assertEqual(oid(p, "rev-parse", "HEAD"), tip)
            self.assertEqual(git(p, "status", "--porcelain"), b"")
            self.assertFalse((p / ".git/index.lock").exists())
            git(p, "fsck", "--no-dangling", "--strict")
        return checkpoint

    def test_merge_clean_conflict_marker_stage_and_resume(self):
        commits = self.merges()
        rows = sorted(
            self.invoke("merge-sweep", "--workers", 2, wrapper=False), key=lambda x: x["step_index"]
        )
        self.assertEqual([r["commit_oid"] for r in rows], commits)
        self.assertEqual([r["rgit_exit"] for r in rows], [0, 1, 0])
        self.assertEqual([r["git_historical_match"] for r in rows], [True, False, True])
        self.assertTrue(all(r["status"] == "pass" and r["rgit_merge_head"] for r in rows))
        for fault, signature in [
            ("marker", "stage_match_marker_diff"),
            ("stage", "stage_mismatch"),
            ("exit", "exit_mismatch"),
        ]:
            with self.subTest(fault=fault):
                self.state = self.root / ("state-" + fault)
                self.fail("merge", 2, fault)
                rows = self.invoke("merge-sweep", "--workers", 1)
                self.assertEqual(rows[1]["failure_signature"], "merge:" + signature)
                self.assertTrue(rows[1]["rgit_fsck_ok"])
                self.assertEqual(rows[-1]["status"], "pass")
                self.assertEqual(self.invoke("merge-sweep", "--resume"), rows)

    def test_diff_roundtrips_modes_links_and_resume(self):
        s = self.source
        (s / "a").rename(s / "renamed")
        self.commit("rename")
        (s / "renamed").chmod(0o755)
        (s / "link").symlink_to("renamed")
        (s / "bin").write_bytes(bytes(range(256)) * 10)
        self.commit("mode symlink binary")
        (s / "renamed").write_text("edited\n")
        self.commit("edit")
        tip = self.link()
        args = ["diff-apply-sweep", "--workers", 2, "--include-3way"]
        rows = self.invoke(*args, "--limit", 2, wrapper=False)
        self.assertEqual(len(rows), 14)
        self.assertTrue(all(r["status"] == "pass" for r in rows))
        with (self.state / "events.jsonl").open("ab") as stream:
            stream.write(b'{"incomplete"')
        rows = self.invoke(*args, "--resume", wrapper=False)
        self.assertEqual(len(rows), 29)
        self.assertEqual(
            [r["commit_oid"] for r in rows if r.get("failure_signature") == "skip:gitlink"], [tip]
        )
        self.assertFalse([r for r in rows if r["status"] == "fail"])
        self.assertEqual(rows, self.invoke(*args, "--resume", wrapper=False))
        self.assertEqual({r["base_oid"] for r in rows if r["commit_oid"] == self.first}, {audit.EMPTY})

    def test_diff_and_apply_failures_continue(self):
        (self.source / "a").write_text("two\n")
        second = self.commit("second")
        (self.source / "a").write_text("three\n")
        third = self.commit("third")
        self.fail("diff", 3, "bytes")
        self.fail("apply", 2)
        rows = self.invoke("diff-apply-sweep", "--workers", 1, "--diff-modes", "default")
        bad = [r for r in rows if r["status"] == "fail"]
        self.assertEqual(
            [r["failure_signature"] for r in bad],
            ["diff_parity:output_mismatch", "git_diff_to_rgit_apply:apply_failed"],
        )
        for row in bad:
            self.assertEqual((row["base_oid"], row["commit_oid"]), (self.first, second))
            self.assertTrue(row["rgit_fsck_ok"])
        self.assertEqual(bad[1]["tree_diff_paths"], ["a"])
        self.assertEqual(len(bad[1]["rgit_stderr"]), 2048)
        self.assertEqual(rows[-1]["commit_oid"], third)
        self.assertEqual(rows[-1]["status"], "pass")

    def test_partial_diff_keeps_modes_and_cross_apply_receipts(self):
        args = ["diff-apply-sweep", "--workers", 1, "--include-3way"]
        rows = self.invoke(*args)
        path = self.state / "events.jsonl"
        prefix = b"".join(path.read_bytes().splitlines(keepends=True)[:5])
        path.write_bytes(prefix + b'{"op":')
        self.fail("diff")
        resumed = self.invoke(*args, "--resume")
        self.assertEqual(resumed[:5], rows[:5])
        self.assertTrue(path.read_bytes().startswith(prefix))
        self.assertEqual([(r["op"], r["mode"]) for r in resumed], [(r["op"], r["mode"]) for r in rows])
        self.assertTrue((self.root / "diff").exists())
        self.assertTrue(all(r["status"] == "pass" for r in resumed))
        self.assertEqual(resumed, self.invoke(*args, "--resume"))

    def test_resume_rejects_changed_binary_patch_before_cross_apply(self):
        args = ["diff-apply-sweep", "--workers", 1, "--diff-modes", "renames-binary"]
        self.fail("diff", kind="bytes")
        original = self.invoke(*args)
        self.assertEqual(original[1]["failure_signature"], "rgit_diff_to_git_apply:apply_failed")
        path = self.state / "events.jsonl"
        path.write_bytes(path.read_bytes().splitlines(keepends=True)[0])
        measured, rejected, reverse = self.invoke(*args, "--resume")
        self.assertEqual(measured, original[0])
        self.assertEqual(rejected["failure_signature"], "rgit_diff_to_git_apply:patch_mismatch")
        self.assertIsNone(rejected["git_exit"])
        self.assertEqual(rejected["expected_patch_sha256"], measured["rgit"]["stdout_sha256"])
        self.assertEqual(rejected["actual_patch_sha256"], measured["git"]["stdout_sha256"])
        self.assertEqual(reverse["status"], "pass")
        self.assertEqual(self.invoke(*args, "--resume"), [measured, rejected, reverse])

    def test_merge_clusters_keep_all_parents_and_separate_diagnostics(self):
        merges = self.merges()
        self.fail("merge")
        args = ["merge-sweep", "--workers", 1, "--skip-failure-fsck"]
        first = self.invoke(*args, "--limit", 1)
        self.assertTrue(first[0]["rgit_fsck_skipped"])
        rows = self.invoke(*args, "--resume")
        self.assertEqual([r["commit_oid"] for r in rows], merges)
        self.assertEqual(rows[0], first[0])
        self.assertTrue(all(r["status"] == "pass" for r in rows[1:]))
        path = self.state / "events.jsonl"
        cases = [rows[0], dict(rows[0], rgit_exit=43), dict(rows[0], rgit_stderr="different")]
        cases.append(
            dict(
                rows[0],
                failure_signature="diff_parity:output_mismatch",
                op="diff_parity",
                git_exit=0,
                rgit_exit=0,
            )
        )
        path.write_text("".join(json.dumps(c) + "\n" for c in cases))
        clusters = audit.summarize([path])["clusters"]
        self.assertEqual(len(clusters), 4)
        self.assertEqual(clusters[0]["failure_signature"], "diff_parity:output_mismatch")
        expected = oid(self.source, "show", "-s", "--format=%P", merges[0]).split()
        for cluster in clusters:
            example = cluster["reproducers"][0]
            self.assertEqual(example["source_parent_oids"], expected)
            self.assertEqual((example["base_oid"], example["commit_oid"]), (expected[0], merges[0]))

    def test_failed_patch_producer_window_and_resume_contract(self):
        (self.source / "a").write_text("two\n")
        second = self.commit("second")
        (self.source / "a").write_text("three\n")
        self.commit("third")
        self.fail("diff")
        args = ["diff-apply-sweep", "--start-index", 1, "--diff-modes", "renames-binary", "--workers", 1]
        rows = self.invoke(*args)
        self.assertEqual(
            [r.get("failure_signature") for r in rows[:3]],
            ["diff_parity:exit_mismatch", "rgit_diff_to_git_apply:diff_failed", None],
        )
        self.assertEqual((rows[1]["base_oid"], rows[1]["commit_oid"]), (self.first, second))
        self.assertEqual(rows[1]["step_index"], 2)
        self.assertTrue(rows[1]["rgit_fsck_ok"])
        self.assertTrue(all(r["status"] == "pass" for r in rows[3:]))
        path = self.state / "events.jsonl"
        path.write_bytes(path.read_bytes().splitlines(keepends=True)[0])
        continued = self.invoke(*args, "--resume")
        self.assertEqual(continued[0], rows[0])
        self.assertEqual(continued[1]["failure_signature"], "rgit_diff_to_git_apply:diff_failed")
        self.assertEqual(continued[1]["rgit_exit"], 42)
        self.assertEqual(len(continued), len(rows))
        with self.assertRaisesRegex(ValueError, "sweep settings"):
            self.invoke(*args, "--resume", "--include-3way")
        self.assertEqual(continued, self.invoke(*args, "--resume"))

    def test_walk_resync_before_continuing(self):
        self.merges()
        tip = self.link()
        self.fail("merge", 2)
        self.fail("add", 3, "corrupt")
        self.fail("commit", 5)
        self.fail("checkout")
        rows = self.invoke("walk", "--checkpoint-every", 4, "--repack-every", 4)
        self.assertTrue(rows[-1]["gitlink_assisted"])
        bad = {r["op"]: r for r in rows if r["status"] == "fail"}
        self.assertEqual(set(bad), {"merge", "add", "commit", "checkout"})
        self.assertFalse(bad["add"]["rgit_fsck_ok"])
        self.assertTrue(bad["merge"]["rgit_fsck_ok"])
        self.assertEqual(bad["merge"]["failure_signature"], "merge:exit_mismatch")
        self.assertEqual(bad["commit"]["resync_mode"], "object_and_repo_sync")
        self.assertTrue(
            all(r["git_commit_oid"] == r["source_commit_oid"] for r in rows if r["op"] == "commit")
        )
        state = self.check_final(tip)
        self.assertEqual((state["repack_count"], state["resync_count"]), (2, 4))

    def test_walk_patch_resume_after_uncheckpointed_commit(self):
        commits = self.merges()
        args = ["walk", "--edit-source", "patch", "--checkpoint-every", 3, "--repack-every", 3]
        control = self.invoke(*args, wrapper=False)
        expected = self.check_final(commits[-1])
        self.state = self.root / "resumed"
        self.invoke(*args, "--max-commits", 4, wrapper=False)
        original = audit.Walk.step

        def interrupt(walk):
            original(walk)
            raise KeyboardInterrupt

        with patch.object(audit.Walk, "step", interrupt), self.assertRaises(KeyboardInterrupt):
            self.invoke(*args, "--resume", wrapper=False)
        (self.state / "git/.git/index.lock").touch()
        resumed = self.invoke(*args, "--resume", wrapper=False)
        actual = self.check_final(commits[-1])
        self.assertEqual(actual["mapping"], expected["mapping"])

        def stable(rows):
            return [(r["commit_oid"], r["op"], r["status"]) for r in rows]

        self.assertEqual(stable(resumed), stable(control))
        self.assertFalse([r for r in resumed if r["status"] != "pass"])

    def test_walk_apply_and_periodic_faults(self):
        (self.source / "a").write_text("two\n")
        tip = self.commit("second")
        for op in ("apply", "repack", "commit-graph", "fsck", "status"):
            self.fail(op)
        rows = self.invoke("walk", "--edit-source", "patch", "--checkpoint-every", 1, "--repack-every", 1)
        self.assertEqual(
            [r["op"] for r in rows if r["status"] == "fail"],
            ["apply", "status", "repack", "commit-graph", "fsck"],
        )
        self.assertEqual(
            next(r["resync_mode"] for r in rows if r["op"] == "status"), "worktree_index_reset"
        )
        self.assertEqual(self.check_final(tip)["resync_count"], 5)

    def test_walk_resume_between_maintenance_operations(self):
        (self.source / "a").write_text("two\n")
        tip = self.commit("second")
        args = ["walk", "--checkpoint-every", 3, "--repack-every", 2]
        original = audit.Journal.write

        def interrupt(log, row):
            original(log, row)
            if row["op"] == "repack":
                raise KeyboardInterrupt

        self.fail("add", 2, "corrupt")
        with patch.object(audit.Journal, "write", interrupt), self.assertRaises(KeyboardInterrupt):
            self.invoke(*args)
        path = self.state / "events.jsonl"
        prefix = path.read_bytes()
        for op in ("add", "commit", "repack"):
            self.fail(op)
        rows = self.invoke(*args, "--resume")
        self.assertTrue(path.read_bytes().startswith(prefix))
        self.assertEqual([r["op"] for r in rows[-2:]], ["repack", "commit-graph"])
        self.assertEqual([r["op"] for r in rows if r["status"] == "fail"], ["add"])
        self.assertTrue(all((self.root / op).exists() for op in ("add", "commit", "repack")))
        self.assertEqual(self.check_final(tip)["resync_count"], 1)
        self.assertEqual(self.invoke(*args, "--resume"), rows)

    def test_walk_fallback_when_porcelain_cannot_supply_ground_truth(self):
        (self.source / "a").write_text("two\n")
        tip = self.commit("second")
        original = audit.run
        faults = {"add", "commit"}

        def fail_once(repo, binary, args, **kwargs):
            if repo.name == "git" and args[0] in faults:
                faults.remove(args[0])
                return original(repo, "git", ["unknown-command"], **kwargs)
            return original(repo, binary, args, **kwargs)

        with patch.object(audit, "run", fail_once):
            rows = self.invoke("walk", wrapper=False)
        self.assertEqual([r["op"] for r in rows if r["status"] == "fail"], ["add", "commit"])
        self.assertEqual(self.check_final(tip)["resync_count"], 2)

    def test_walk_resume_after_transient_git_failure(self):
        (self.source / "a").write_text("two\n")
        self.commit("second")
        (self.source / "a").write_text("three\n")
        tip = self.commit("third")
        args = ["walk", "--edit-source", "patch"]
        run, step = audit.run, audit.Walk.step

        def interrupt(walk):
            step(walk)
            raise KeyboardInterrupt

        for fault in ("diff", "apply", "add", "commit"):
            with self.subTest(fault=fault):
                self.state = self.root / ("resume-" + fault)
                self.invoke(*args, "--max-commits", 1, wrapper=False)
                attempts = []

                def transient(repo, binary, argv, **kwargs):
                    if repo.name in ("git", "mirror") and argv[0] == fault:
                        attempts.append(argv)
                        if len(attempts) == 1:
                            return run(repo, "git", ["unknown-command"], **kwargs)
                    return run(repo, binary, argv, **kwargs)

                with patch.object(audit, "run", transient):
                    with patch.object(audit.Walk, "step", interrupt), self.assertRaises(KeyboardInterrupt):
                        self.invoke(*args, "--resume", wrapper=False)
                    path = self.state / "events.jsonl"
                    prefix = path.read_bytes()
                    rows = self.invoke(*args, "--resume", "--max-commits", 2, wrapper=False)
                self.assertEqual(len(attempts), 1)
                self.assertEqual(path.read_bytes(), prefix)
                ops = [r["op"] for r in rows if r["step_index"] == 2]
                self.assertEqual(ops, ["add", "commit"] if fault == "diff" else ["apply", "add", "commit"])
                failures = [r["op"] for r in rows if r["status"] == "fail"]
                self.assertEqual(failures, [] if fault == "diff" else [fault])
                extended = self.invoke(*args, "--resume", wrapper=False)
                self.assertTrue(all(r["status"] == "pass" for r in extended[len(rows):]))
                self.assertEqual(self.check_final(tip)["resync_count"], len(failures))

    def test_reject_source_as_state(self):
        self.state = self.source / "state"
        with self.assertRaises(ValueError):
            self.invoke("walk")
        self.assertFalse(self.state.exists())


class ReportTests(unittest.TestCase):
    def test_duplicate_merge_prefers_walk_replay_parents_in_either_order(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            sweep = dict(
                command="merge-sweep",
                op="merge",
                step_index=2,
                base_oid="first",
                commit_oid="merge",
                source_parent_oids=["first", "second"],
                status="fail",
                failure_signature="merge:stage_mismatch",
            )
            walk = dict(sweep, command="walk", step_index=8, replay_parent_oids=["mapped1", "mapped2"])
            paths = [root / "sweep", root / "walk"]
            for path, row in zip(paths, (sweep, walk)):
                path.write_text(json.dumps(row) + "\n")
            audit.main(["report", *map(str, paths), "--out", str(root / "report")])
            self.assertIn("replay parents `mapped1 mapped2`", (root / "report.md").read_text())
            report = json.loads((root / "report.json").read_text())
            self.assertEqual(report, audit.summarize(paths[::-1]))
            (cluster,) = report["clusters"]
            self.assertEqual(cluster["count"], 2)
            (example,) = cluster["reproducers"]
            self.assertEqual(example["source_parent_oids"], sweep["source_parent_oids"])
            self.assertEqual(example["replay_parent_oids"], walk["replay_parent_oids"])
            self.assertEqual((example["command"], example["step_index"]), ("walk", 8))

    def test_cluster_sort_top_five_and_depth(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            rows = []
            for i in [1, 2, 3, 4, 5, 6, 100, 101, 20001]:
                m = dict(wall_ms=i, total_cpu_ms=i, peak_rss_mib=4)
                rows.append(
                    dict(
                        step_index=i,
                        op="merge" if i < 100 else "add",
                        commit_oid=str(i),
                        base_oid=str(i - 1),
                        status="fail",
                        failure_signature="shared:exit_mismatch",
                        git=m,
                        rgit=dict(m, wall_ms=i * 2, peak_rss_mib=12),
                        rgit_fsck_ok=i != 100,
                        resync_mode="object_and_repo_sync",
                    )
                )
            inputs = [root / "one", root / "two"]
            for path, subset in zip(inputs, [rows[:3], rows[3:]]):
                path.write_text("".join(json.dumps(r) + "\n" for r in subset))
            audit.main(["report", *map(str, inputs), "--out", str(root / "report")])
            report = json.loads((root / "report.json").read_text())
            self.assertEqual(report, audit.summarize(inputs[::-1]))
            self.assertEqual(report["scorecard"]["rgit_fsck_failures"], 1)
            self.assertEqual(report["scorecard"]["resync_count"], 9)
            self.assertEqual([c["count"] for c in report["clusters"]], [6, 3])
            self.assertEqual(
                [e["commit_oid"] for e in report["clusters"][0]["reproducers"]], list("12345")
            )
            self.assertEqual(report["operations"]["merge"]["git"]["p95_wall_ms"], 6)
            self.assertEqual(report["depth"]["1-100"]["git"]["count"], 7)
            self.assertEqual(report["depth"]["101-500"]["ratios"]["total_wall_ms"], 2)
            self.assertEqual(report["depth"]["20001+"]["ratios"]["peak_rss_mib"], 3)
            self.assertIn("shared:exit_mismatch", (root / "report.md").read_text())


if __name__ == "__main__":
    unittest.main()
