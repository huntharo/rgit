"""Offline tests for the dependency checks' install, cache and command boundaries."""

import os
from pathlib import Path
import subprocess
import tempfile
import unittest
from unittest.mock import patch

from scripts import license_tools as tools


class LicenseTools(unittest.TestCase):
    def setUp(self):
        self.root = Path(self.enterContext(tempfile.TemporaryDirectory()))
        self.enterContext(patch.object(tools, "TOOLS", self.root / "tools"))
        self.run_command = self.enterContext(patch.object(subprocess, "run"))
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
        binary.write_bytes(b"pinned tool")
        binary.chmod(0o755)
        source = self.source or f"git+{url}?rev={rev}#{rev}"
        (root / ".crates.toml").write_text(f'[v1]\n"{name} {version} ({source})" = ["{binary.name}"]\n')

    def test_successful_install_without_cli_is_rejected(self):
        with self.assertRaisesRegex(SystemExit, "did not produce cargo-about"):
            tools.tool("cargo-about", {})

    def test_same_version_from_registry_is_rejected(self):
        self.source = "registry+https://github.com/rust-lang/crates.io-index"
        self.run_command.side_effect = self.install
        with self.assertRaisesRegex(SystemExit, "expected cargo-deny"):
            tools.tool("cargo-deny", {})
        self.assertEqual(list(tools.TOOLS.iterdir()), [])

    def test_reuse_requires_both_the_source_and_original_binary(self):
        self.run_command.side_effect = self.install
        binary = tools.tool("cargo-about", {})
        self.assertEqual(tools.tool("cargo-about", {}), binary)
        self.assertEqual(self.run_command.call_count, 1)
        binary.write_bytes(b"other build")
        self.assertEqual(tools.tool("cargo-about", {}).read_bytes(), b"pinned tool")
        stamp = tools.TOOLS / "cargo-about.receipt"
        stamp.write_bytes(stamp.read_bytes().replace(b"huntharo", b"other"))
        tools.tool("cargo-about", {})
        self.assertEqual(self.run_command.call_count, 3)

    def test_ci_bounds_install_and_scan_parallelism(self):
        with patch.dict(os.environ, {"CI": "true"}, clear=True), patch.object(os, "cpu_count", return_value=16):
            env = tools.tool_env()
        self.assertEqual(env["CARGO_BUILD_JOBS"], "4")
        self.assertEqual(env["RAYON_NUM_THREADS"], "4")

    def test_full_locked_checks_use_local_paths_and_budget(self):
        with patch.dict(os.environ, {"PWRAGENT_CPU_BUDGET": "2", "RAYON_NUM_THREADS": "1"}, clear=True):
            for name, args in [
                ("deny", ["--locked", "check"]),
                ("about", ["generate", "--locked", "--fail", "licenses/about.hbs"]),
            ]:
                binary = tools.TOOLS / f"cargo-{name}"
                with patch.object(tools, "tool", return_value=binary) as lookup:
                    tools.main([name])
                env = lookup.call_args.args[1]
                self.assertEqual(env["RAYON_NUM_THREADS"], "1")
                for key in ["CARGO_BUILD_JOBS", "RUST_TEST_THREADS", "TOKIO_WORKER_THREADS"]:
                    self.assertEqual(env[key], "2")
                self.run_command.assert_called_with([binary, *args], cwd=tools.ROOT, env=env, check=True)

    def test_failed_generation_preserves_the_notice(self):
        notice = self.root / "THIRD_PARTY_LICENSES"
        notice.write_bytes(b"original")
        tools.TOOLS.mkdir()

        def fail(command, **kwargs):
            kwargs["stdout"].write(b"partial")
            raise subprocess.CalledProcessError(1, command)

        self.run_command.side_effect = fail
        with (
            patch.object(tools, "ROOT", self.root),
            patch.object(tools, "tool_env", return_value={}),
            patch.object(tools, "tool"),
            self.assertRaises(subprocess.CalledProcessError),
        ):
            tools.main(["update-notices"])
        self.assertEqual(notice.read_bytes(), b"original")
