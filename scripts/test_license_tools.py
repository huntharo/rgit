"""Offline tests for the dependency checks' install, cache and command boundaries."""

import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch

from scripts import license_tools as tools

OTHER_REV = "a" * 40


class LicenseTools(unittest.TestCase):
    def setUp(self):
        self.root = Path(self.enterContext(tempfile.TemporaryDirectory()))
        self.enterContext(patch.object(tools, "TOOLS", self.root / "tools"))
        self.source = None

    def install(self, command, **kwargs):
        name = command[-1]
        version, rev, _ = tools.PINS[name]
        url = f"https://github.com/huntharo/{name}.git"
        self.assertEqual(command[:3], ["cargo", "install", "--locked"])
        self.assertEqual(command[command.index("--git") + 1], url)
        self.assertEqual(command[command.index("--rev") + 1], rev)
        self.assertEqual(command[command.index("--bin") + 1], name)
        self.assertTrue(kwargs["check"])
        if name == "cargo-about":
            self.assertEqual(command[command.index("--features") + 1], "cli")
        root = command[command.index("--root") + 1]
        self.assertEqual(root.parent, tools.TOOLS)
        binary = root / "bin" / (name + (".exe" if os.name == "nt" else ""))
        binary.parent.mkdir()
        binary.write_bytes(rev.encode())
        binary.chmod(0o755)
        source = self.source or f"git+{url}?rev={rev}#{rev}"
        (root / ".crates.toml").write_text(f'[v1]\n"{name} {version} ({source})" = ["{binary.name}"]\n')

    def test_successful_install_without_cli_is_rejected(self):
        with patch.object(subprocess, "run"), self.assertRaisesRegex(SystemExit, "did not produce cargo-about"):
            tools.tool("cargo-about", {})

    def test_same_version_from_wrong_source_or_resolved_commit_is_rejected(self):
        _, rev, _ = tools.PINS["cargo-deny"]
        for source in (
            "registry+https://github.com/rust-lang/crates.io-index",
            f"git+https://github.com/huntharo/cargo-deny.git?rev={rev}#{OTHER_REV}",
        ):
            with self.subTest(source=source), patch.object(subprocess, "run", side_effect=self.install):
                self.source = source
                with self.assertRaisesRegex(SystemExit, "expected cargo-deny"):
                    tools.tool("cargo-deny", {})
                self.assertEqual(list(tools.TOOLS.iterdir()), [])

    def test_reuse_requires_both_the_source_and_original_binary(self):
        name = "cargo-about"
        _, rev, _ = tools.PINS[name]
        with patch.object(subprocess, "run", side_effect=self.install) as run:
            binary = tools.tool(name, {})
            self.assertEqual(tools.tool(name, {}), binary)
            self.assertEqual(run.call_count, 1)
            binary.write_bytes(b"other build")
            self.assertEqual(tools.tool(name, {}).read_bytes(), rev.encode())
            stamp = binary.with_name(f"{name}.receipt")
            for before, after in [(b"huntharo", b"other"), (rev.encode(), OTHER_REV.encode())]:
                original = stamp.read_bytes()
                stamp.write_bytes(original.replace(before, after))
                tools.tool(name, {})
                self.assertEqual(stamp.read_bytes(), original)
            self.assertEqual(run.call_count, 4)

    def test_late_install_of_old_pin_cannot_replace_pending_launch(self):
        name = "cargo-deny"
        version, rev, features = tools.PINS[name]
        with patch.object(subprocess, "run", side_effect=self.install) as run:
            pending = tools.tool(name, {})
            # An older invocation publishes after verification, before launch.
            with patch.dict(tools.PINS, {name: (version, OTHER_REV, features)}):
                older = tools.tool(name, {})
            self.assertEqual(pending.read_bytes(), rev.encode())
            self.assertEqual(older.read_bytes(), OTHER_REV.encode())
            self.assertEqual(tools.tool(name, {}), pending)
            self.assertEqual(run.call_count, 2)

    def test_locked_install_and_scan_receive_the_cpu_budget(self):
        def run_command(command, **kwargs):
            if command[0] == "cargo":
                self.install(command, **kwargs)

        local = {"PWRAGENT_CPU_BUDGET": "2", "RAYON_NUM_THREADS": "1"}
        for cores, env, jobs, rayon, name, args in [
            (16, {"CI": "true"}, "4", "4", "deny", ["--locked", "check"]),
            (2, {"CI": "true"}, "2", "2", "deny", ["--locked", "check"]),
            (8, local, "2", "1", "about", ["generate", "--locked", "--fail", "licenses/about.hbs"]),
        ]:
            with (
                self.subTest(cores=cores),
                patch.object(tools, "TOOLS", self.root / str(cores)),
                patch.dict(os.environ, env, clear=True),
                patch.object(os, "cpu_count", return_value=cores),
                patch.object(subprocess, "run", side_effect=run_command) as run,
            ):
                tools.main([name])
                install, scan = run.call_args_list
                self.assertEqual(install.args[0][0], "cargo")
                for call in (install, scan):
                    actual = call.kwargs["env"]
                    self.assertEqual(actual["RAYON_NUM_THREADS"], rayon)
                    for key in ["CARGO_BUILD_JOBS", "RUST_TEST_THREADS", "TOKIO_WORKER_THREADS"]:
                        self.assertEqual(actual[key], jobs)
                _, rev, _ = tools.PINS[f"cargo-{name}"]
                binary = tools.TOOLS / rev / (f"cargo-{name}" + (".exe" if os.name == "nt" else ""))
                run.assert_called_with([binary, *args], cwd=tools.ROOT, env=install.kwargs["env"], check=True)

    def test_notice_update_only_publishes_successful_output(self):
        notice = self.root / "THIRD_PARTY_LICENSES"
        notice.write_bytes(b"original")
        tools.TOOLS.mkdir()
        # Stand in for cargo-about with Python running a local "generate" script.
        generator = self.root / "generate"
        with (
            patch.object(tools, "ROOT", self.root),
            patch.object(tools, "tool_env", return_value=os.environ.copy()),
            patch.object(tools, "tool", return_value=sys.executable),
        ):
            generator.write_text("import sys\nsys.stdout.buffer.write(b'partial')\nsys.exit(17)\n")
            with self.assertRaises(subprocess.CalledProcessError) as failed:
                tools.main(["update-notices"])
            self.assertEqual(failed.exception.returncode, 17)
            self.assertEqual(notice.read_bytes(), b"original")
            generator.write_text("import sys\nsys.stdout.buffer.write(b'complete\\n')\n")
            tools.main(["update-notices"])
            self.assertEqual(notice.read_bytes(), b"complete\n")
