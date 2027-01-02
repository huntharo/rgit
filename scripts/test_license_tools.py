"""Offline tests for the dependency checks' install, cache and command boundaries."""

import hashlib
import os
from pathlib import Path
import platform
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
        host = tools.host_platform()
        url = f"https://github.com/huntharo/{name}.git"
        self.assertEqual(command[:3], ["cargo", "install", "--locked"])
        self.assertEqual(command[command.index("--git") + 1], url)
        self.assertEqual(command[command.index("--rev") + 1], rev)
        self.assertEqual(command[command.index("--bin") + 1], name)
        self.assertEqual(
            command[command.index("--target-dir") + 1],
            tools.ROOT / ".local/license-build" / host / "target",
        )
        self.assertTrue(kwargs["check"])
        if name == "cargo-about":
            self.assertEqual(command[command.index("--features") + 1], "cli")
        root = command[command.index("--root") + 1]
        self.assertEqual(root.parent, tools.TOOLS)
        binary = root / "bin" / (name + (".exe" if os.name == "nt" else ""))
        binary.parent.mkdir()
        binary.write_bytes(f"{host}:{rev}".encode())
        binary.chmod(0o755)
        source = self.source or f"git+{url}?rev={rev}#{rev}"
        (root / ".crates.toml").write_text(f'[v1]\n"{name} {version} ({source})" = ["{binary.name}"]\n')

    def test_host_platform_normalizes_os_and_arch(self):
        cases = [
            ("Darwin", "arm64", "darwin", "macos-arm64"),
            ("Darwin", "x86_64", "darwin", "macos-x64"),
            ("Linux", "x86_64", "linux", "linux-x64"),
            ("Linux", "aarch64", "linux", "linux-arm64"),
            ("Windows", "AMD64", "win32", "windows-x64"),
            ("Windows", "ARM64", "win32", "windows-arm64"),
            ("Windows", "x86", "win32", "windows-x86"),
            ("Linux", "i686", "linux", "linux-x86"),
            ("Linux", "riscv64", "linux", "linux-riscv64"),
            ("FreeBSD", "amd64", "freebsd14", "freebsd-x64"),
            ("", "", "linux", "linux-unknown-arch"),
            ("", "", "win32", "windows-unknown-arch"),
            ("../weird/os", "../../arch", "linux", "weird-os-arch"),
            ("..", "..", "", "unknown-os-unknown-arch"),
        ]
        for system, machine, sys_platform, expected in cases:
            with (
                self.subTest(system=system, machine=machine, sys_platform=sys_platform),
                patch.object(platform, "system", return_value=system),
                patch.object(platform, "machine", return_value=machine),
                patch.object(sys, "platform", sys_platform),
            ):
                actual = tools.host_platform()
                self.assertEqual(actual, expected)
                self.assertNotIn("/", actual)
                self.assertNotIn("\\", actual)
                self.assertNotIn("..", actual)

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
        host = tools.host_platform()
        expected_bytes = f"{host}:{rev}".encode()
        with patch.object(subprocess, "run", side_effect=self.install) as run:
            binary = tools.tool(name, {})
            self.assertEqual(tools.tool(name, {}), binary)
            self.assertEqual(run.call_count, 1)
            binary.write_bytes(b"other build")
            self.assertEqual(tools.tool(name, {}).read_bytes(), expected_bytes)
            stamp = binary.with_name(f"{name}.receipt")
            for before, after in [
                (b"huntharo", b"other"),
                (rev.encode(), OTHER_REV.encode()),
                (host.encode(), b"other-host"),
            ]:
                original = stamp.read_bytes()
                stamp.write_bytes(original.replace(before, after))
                tools.tool(name, {})
                self.assertEqual(stamp.read_bytes(), original)
            self.assertEqual(run.call_count, 5)

    def test_host_platform_separates_cache_and_switches_hosts_at_fixed_pin(self):
        name = "cargo-deny"
        _, rev, _ = tools.PINS[name]
        exe = name + (".exe" if os.name == "nt" else "")
        with patch.object(subprocess, "run", side_effect=self.install) as run:
            with (
                patch.object(platform, "system", return_value="Darwin"),
                patch.object(platform, "machine", return_value="arm64"),
            ):
                macos_arm64 = tools.tool(name, {})
                self.assertEqual(macos_arm64, tools.TOOLS / "macos-arm64" / rev / exe)
                self.assertEqual(tools.tool(name, {}), macos_arm64)
                self.assertEqual(run.call_count, 1)

            with (
                patch.object(platform, "system", return_value="Linux"),
                patch.object(platform, "machine", return_value="aarch64"),
            ):
                linux_arm64 = tools.tool(name, {})
                self.assertEqual(linux_arm64, tools.TOOLS / "linux-arm64" / rev / exe)
                self.assertNotEqual(linux_arm64, macos_arm64)
                self.assertEqual(tools.tool(name, {}), linux_arm64)
                self.assertEqual(run.call_count, 2)

            with (
                patch.object(platform, "system", return_value="Linux"),
                patch.object(platform, "machine", return_value="x86_64"),
            ):
                linux_x64 = tools.tool(name, {})
                self.assertEqual(linux_x64, tools.TOOLS / "linux-x64" / rev / exe)
                self.assertNotIn(linux_x64, {macos_arm64, linux_arm64})
                self.assertEqual(run.call_count, 3)

            with (
                patch.object(platform, "system", return_value="Darwin"),
                patch.object(platform, "machine", return_value="arm64"),
            ):
                self.assertEqual(tools.tool(name, {}), macos_arm64)
                self.assertEqual(run.call_count, 3)

            self.assertEqual(macos_arm64.read_bytes(), f"macos-arm64:{rev}".encode())
            self.assertEqual(linux_arm64.read_bytes(), f"linux-arm64:{rev}".encode())
            self.assertEqual(linux_x64.read_bytes(), f"linux-x64:{rev}".encode())

    def test_legacy_unscoped_cache_is_not_reused(self):
        name = "cargo-deny"
        version, rev, _ = tools.PINS[name]
        url = f"https://github.com/huntharo/{name}.git"
        package = f"{name} {version} (git+{url}?rev={rev}#{rev})"
        legacy_dir = tools.TOOLS / rev
        legacy_dir.mkdir(parents=True)
        legacy_bin = legacy_dir / (name + (".exe" if os.name == "nt" else ""))
        legacy_bin.write_bytes(b"mach-o-from-old-layout")
        legacy_bin.chmod(0o755)
        digest = hashlib.sha256(b"mach-o-from-old-layout").hexdigest()
        (legacy_dir / f"{name}.receipt").write_bytes(f"{package}\n{digest}\n".encode())

        with patch.object(subprocess, "run", side_effect=self.install) as run:
            binary = tools.tool(name, {})
            self.assertEqual(run.call_count, 1)
            self.assertEqual(binary, tools.TOOLS / tools.host_platform() / rev / legacy_bin.name)
            self.assertEqual(binary.read_bytes(), f"{tools.host_platform()}:{rev}".encode())
            self.assertEqual(legacy_bin.read_bytes(), b"mach-o-from-old-layout")

    def test_copied_other_host_binary_and_receipt_are_rejected(self):
        name = "cargo-deny"
        _, rev, _ = tools.PINS[name]
        with patch.object(subprocess, "run", side_effect=self.install) as run:
            with (
                patch.object(platform, "system", return_value="Darwin"),
                patch.object(platform, "machine", return_value="arm64"),
            ):
                macos_bin = tools.tool(name, {})
                macos_stamp = macos_bin.with_name(f"{name}.receipt")

            with (
                patch.object(platform, "system", return_value="Linux"),
                patch.object(platform, "machine", return_value="aarch64"),
            ):
                linux_dir = tools.TOOLS / "linux-arm64" / rev
                linux_dir.mkdir(parents=True)
                copied_bin = linux_dir / macos_bin.name
                copied_bin.write_bytes(macos_bin.read_bytes())
                copied_bin.chmod(0o755)
                (linux_dir / macos_stamp.name).write_bytes(macos_stamp.read_bytes())

                rebuilt = tools.tool(name, {})
                self.assertEqual(run.call_count, 2)
                self.assertEqual(rebuilt, copied_bin)
                self.assertEqual(rebuilt.read_bytes(), f"linux-arm64:{rev}".encode())

    def test_late_install_of_old_pin_cannot_replace_pending_launch(self):
        name = "cargo-deny"
        version, rev, features = tools.PINS[name]
        host = tools.host_platform()
        with patch.object(subprocess, "run", side_effect=self.install) as run:
            pending = tools.tool(name, {})
            # An older invocation publishes after verification, before launch.
            with patch.dict(tools.PINS, {name: (version, OTHER_REV, features)}):
                older = tools.tool(name, {})
            self.assertEqual(pending.read_bytes(), f"{host}:{rev}".encode())
            self.assertEqual(older.read_bytes(), f"{host}:{OTHER_REV}".encode())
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
                binary = (
                    tools.TOOLS
                    / tools.host_platform()
                    / rev
                    / (f"cargo-{name}" + (".exe" if os.name == "nt" else ""))
                )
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
