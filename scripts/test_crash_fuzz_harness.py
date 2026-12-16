import random
import tempfile
import unittest
from pathlib import Path

from scripts import crash_fuzz_harness as fuzz


class CrashHarnessTests(unittest.TestCase):
    def test_corruptions_are_deterministic_and_change_bytes(self):
        data = bytes(range(64))
        for mode in fuzz.CORRUPTIONS:
            self.assertEqual(fuzz.corrupt_bytes(data, mode, random.Random(17)),
                             fuzz.corrupt_bytes(data, mode, random.Random(17)))
            self.assertNotEqual(data, fuzz.corrupt_bytes(data, mode, random.Random(17)))

    def test_fixtures_and_target_commands(self):
        with tempfile.TemporaryDirectory() as temp:
            for op in ("add", "repack", "repack_geometric", "repack_geometric_bitmap",
                       "repack_cruft_expire", "prune", "fetch", "apply", "am", "rebase",
                       "restore", "tag", "worktree"):
                with self.subTest(op=op):
                    root = Path(temp) / op
                    root.mkdir()
                    repo, command = fuzz.make_fixture(root, "git", "sha1", "files", op)
                    self.assertTrue((repo / ".git").is_dir())
                    if op == "repack_geometric":
                        self.assertGreaterEqual(len(list((repo / ".git/objects/pack").glob("*.pack"))), 3)
                    self.assertEqual(0, fuzz.run(["git", *command], repo)["code"])

    def test_live_kill_tracks_early_exit(self):
        with tempfile.TemporaryDirectory() as temp:
            result = fuzz.kill_in_window(["python3", "-c", "pass"], Path(temp), 0.1)
            self.assertTrue(result["exited_before_kill"])
            self.assertFalse(result["killed_mid_flight"])

    def test_byte_fixture_exposes_loose_ref(self):
        with tempfile.TemporaryDirectory() as temp:
            result = fuzz.byte_case(Path(temp), "git", "git", "sha1", "files",
                                    "loose_ref", "bit_flip", 852)
            self.assertNotEqual("artifact_absent", result["status"])

    def test_lock_cleanup_is_scoped_to_git_directory(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            (root / ".git").mkdir()
            (root / ".git" / "index.lock").write_text("stale")
            (root / "user.lock").write_text("keep")
            self.assertEqual([".git/index.lock"], fuzz.clear_standard_locks(root))
            self.assertTrue((root / "user.lock").exists())


if __name__ == "__main__":
    unittest.main()
