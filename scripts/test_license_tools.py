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
DEFAULT_TARGET = "aarch64-apple-darwin"


def rustc_vv(target):
    return subprocess.CompletedProcess(
        ["rustc", "-vV"],
        0,
        stdout=f"rustc 1.100.1\nbinary: rustc\nhost: {target}\nrelease: 1.100.1\n",
        stderr="",
    )


class LicenseTools(unittest.TestCase):
    def setUp(self):
        self.root = Path(self.enterContext(tempfile.TemporaryDirectory()))
        self.enterContext(patch.object(tools, "TOOLS", self.root / "tools"))
        self.source = None
        self.target = DEFAULT_TARGET
        self.installs = 0

    def run_subprocess(self, command, **kwargs):
        if len(command) == 2 and command[1] == "-vV":
            self.assertEqual(kwargs["cwd"], tools.ROOT)
            self.assertTrue(kwargs["check"])
            return rustc_vv(self.target)
        return self.install(command, **kwargs)

    def install(self, command, **kwargs):
        self.installs += 1
        name = command[-1]
        version, rev, _ = tools.PINS[name]
        target = self.target
        url = f"https://github.com/huntharo/{name}.git"
        self.assertEqual(command[:3], ["cargo", "install", "--locked"])
        self.assertEqual(command[command.index("--git") + 1], url)
        self.assertEqual(command[command.index("--rev") + 1], rev)
        self.assertEqual(command[command.index("--target") + 1], target)
        self.assertEqual(command[command.index("--bin") + 1], name)
        self.assertEqual(
            command[command.index("--target-dir") + 1],
            tools.ROOT / ".local/license-build" / target / "target",
        )
        self.assertTrue(kwargs["check"])
        if name == "cargo-about":
            self.assertEqual(command[command.index("--features") + 1], "cli")
        root = command[command.index("--root") + 1]
        self.assertEqual(root.parent, tools.TOOLS)
        suffix = ".exe" if os.name == "nt" or "-windows-" in target else ""
        binary = root / "bin" / (name + suffix)
        binary.parent.mkdir()
        binary.write_bytes(f"{target}:{rev}".encode())
        binary.chmod(0o755)
        source = self.source or f"git+{url}?rev={rev}#{rev}"
        (root / ".crates.toml").write_text(f'[v1]\n"{name} {version} ({source})" = ["{binary.name}"]\n')

    def test_host_target_parses_rustc_host_triple(self):
        for target in (
            "aarch64-apple-darwin",
            "x86_64-apple-darwin",
            "x86_64-unknown-linux-gnu",
            "aarch64-unknown-linux-gnu",
            "x86_64-unknown-linux-musl",
            "x86_64-pc-windows-msvc",
            "aarch64-pc-windows-msvc",
        ):
            with (
                self.subTest(target=target),
                patch.object(subprocess, "run", return_value=rustc_vv(target)) as run,
            ):
                self.assertEqual(tools.host_target({"RUSTC": "/custom/rustc"}), target)
                run.assert_called_once_with(
                    ["/custom/rustc", "-vV"],
                    cwd=tools.ROOT,
                    env={"RUSTC": "/custom/rustc"},
                    capture_output=True,
                    text=True,
                    check=True,
                )

        for bad_stdout in (
            "rustc 1.100.1\nrelease: 1.100.1\n",
            "host:\n",
            "host: ..\n",
            "host: ../escape\n",
            "host: linux/x64\n",
            "host: bad target\n",
        ):
            with (
                self.subTest(bad_stdout=bad_stdout),
                patch.object(
                    subprocess,
                    "run",
                    return_value=subprocess.CompletedProcess(["rustc", "-vV"], 0, stdout=bad_stdout, stderr=""),
                ),
                self.assertRaisesRegex(SystemExit, "valid host target"),
            ):
                tools.host_target({})

    def test_successful_install_without_cli_is_rejected(self):
        def no_binary(command, **kwargs):
            if len(command) == 2 and command[1] == "-vV":
                return rustc_vv(self.target)
            return subprocess.CompletedProcess(command, 0)

        with (
            patch.object(subprocess, "run", side_effect=no_binary),
            self.assertRaisesRegex(SystemExit, "did not produce cargo-about"),
        ):
            tools.tool("cargo-about", {})

    def test_same_version_from_wrong_source_or_resolved_commit_is_rejected(self):
        _, rev, _ = tools.PINS["cargo-deny"]
        for source in (
            "registry+https://github.com/rust-lang/crates.io-index",
            f"git+https://github.com/huntharo/cargo-deny.git?rev={rev}#{OTHER_REV}",
        ):
            with self.subTest(source=source), patch.object(subprocess, "run", side_effect=self.run_subprocess):
                self.source = source
                with self.assertRaisesRegex(SystemExit, "expected cargo-deny"):
                    tools.tool("cargo-deny", {})
                self.assertEqual(list(tools.TOOLS.iterdir()), [])

    def test_reuse_requires_both_the_source_and_original_binary(self):
        name = "cargo-about"
        _, rev, _ = tools.PINS[name]
        expected_bytes = f"{self.target}:{rev}".encode()
        with patch.object(subprocess, "run", side_effect=self.run_subprocess):
            binary = tools.tool(name, {})
            self.assertEqual(tools.tool(name, {}), binary)
            self.assertEqual(self.installs, 1)
            binary.write_bytes(b"other build")
            self.assertEqual(tools.tool(name, {}).read_bytes(), expected_bytes)
            stamp = binary.with_name(f"{name}.receipt")
            for before, after in [
                (b"huntharo", b"other"),
                (rev.encode(), OTHER_REV.encode()),
                (self.target.encode(), b"other-target"),
            ]:
                original = stamp.read_bytes()
                stamp.write_bytes(original.replace(before, after))
                tools.tool(name, {})
                self.assertEqual(stamp.read_bytes(), original)
            self.assertEqual(self.installs, 5)

    def test_symlinked_receipt_with_valid_contents_is_rejected(self):
        name = "cargo-deny"
        with patch.object(subprocess, "run", side_effect=self.run_subprocess):
            binary = tools.tool(name, {})
            self.assertEqual(self.installs, 1)
            stamp = binary.with_name(f"{name}.receipt")
            original = stamp.read_bytes()
            external = self.root / "external.receipt"
            external.write_bytes(original)
            stamp.unlink()
            try:
                stamp.symlink_to(external)
            except (OSError, NotImplementedError) as error:
                self.skipTest(f"symlink creation unavailable: {error}")

            self.assertEqual(tools.tool(name, {}), binary)
            self.assertEqual(self.installs, 2)
            self.assertFalse(stamp.is_symlink())
            self.assertTrue(stamp.is_file())
            self.assertEqual(stamp.read_bytes(), original)
            self.assertEqual(external.read_bytes(), original)

    def test_interpreter_arch_mismatch_uses_rust_host_target(self):
        name = "cargo-deny"
        _, rev, _ = tools.PINS[name]
        exe = name + (".exe" if os.name == "nt" else "")
        with patch.object(subprocess, "run", side_effect=self.run_subprocess):
            # x86_64 Python under Rosetta with a native ARM64 Rust toolchain.
            self.target = "aarch64-apple-darwin"
            with (
                patch.object(platform, "system", return_value="Darwin"),
                patch.object(platform, "machine", return_value="x86_64"),
            ):
                arm64 = tools.tool(name, {})
                self.assertEqual(arm64, tools.TOOLS / "aarch64-apple-darwin" / rev / exe)
                self.assertEqual(self.installs, 1)

            # An Intel Mac running x86_64 Python and an x86_64 Rust toolchain
            # must not reuse the ARM64 binary from the shared checkout.
            self.target = "x86_64-apple-darwin"
            with (
                patch.object(platform, "system", return_value="Darwin"),
                patch.object(platform, "machine", return_value="x86_64"),
            ):
                intel = tools.tool(name, {})
                self.assertEqual(intel, tools.TOOLS / "x86_64-apple-darwin" / rev / exe)
                self.assertNotEqual(intel, arm64)
                self.assertEqual(self.installs, 2)

            self.assertEqual(arm64.read_bytes(), f"aarch64-apple-darwin:{rev}".encode())
            self.assertEqual(intel.read_bytes(), f"x86_64-apple-darwin:{rev}".encode())

    def test_host_target_separates_cache_and_switches_hosts_at_fixed_pin(self):
        name = "cargo-deny"
        _, rev, _ = tools.PINS[name]
        exe = name + (".exe" if os.name == "nt" else "")
        with patch.object(subprocess, "run", side_effect=self.run_subprocess):
            self.target = "aarch64-apple-darwin"
            macos_arm64 = tools.tool(name, {})
            self.assertEqual(macos_arm64, tools.TOOLS / "aarch64-apple-darwin" / rev / exe)
            self.assertEqual(tools.tool(name, {}), macos_arm64)
            self.assertEqual(self.installs, 1)

            self.target = "aarch64-unknown-linux-gnu"
            linux_arm64 = tools.tool(name, {})
            self.assertEqual(linux_arm64, tools.TOOLS / "aarch64-unknown-linux-gnu" / rev / exe)
            self.assertNotEqual(linux_arm64, macos_arm64)
            self.assertEqual(tools.tool(name, {}), linux_arm64)
            self.assertEqual(self.installs, 2)

            self.target = "x86_64-unknown-linux-gnu"
            linux_x64 = tools.tool(name, {})
            self.assertEqual(linux_x64, tools.TOOLS / "x86_64-unknown-linux-gnu" / rev / exe)
            self.assertNotIn(linux_x64, {macos_arm64, linux_arm64})
            self.assertEqual(self.installs, 3)

            self.target = "aarch64-apple-darwin"
            self.assertEqual(tools.tool(name, {}), macos_arm64)
            self.assertEqual(self.installs, 3)

            self.assertEqual(macos_arm64.read_bytes(), f"aarch64-apple-darwin:{rev}".encode())
            self.assertEqual(linux_arm64.read_bytes(), f"aarch64-unknown-linux-gnu:{rev}".encode())
            self.assertEqual(linux_x64.read_bytes(), f"x86_64-unknown-linux-gnu:{rev}".encode())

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

        with patch.object(subprocess, "run", side_effect=self.run_subprocess):
            binary = tools.tool(name, {})
            self.assertEqual(self.installs, 1)
            self.assertEqual(binary, tools.TOOLS / self.target / rev / legacy_bin.name)
            self.assertEqual(binary.read_bytes(), f"{self.target}:{rev}".encode())
            self.assertEqual(legacy_bin.read_bytes(), b"mach-o-from-old-layout")

    def test_copied_other_host_binary_and_receipt_are_rejected(self):
        name = "cargo-deny"
        _, rev, _ = tools.PINS[name]
        with patch.object(subprocess, "run", side_effect=self.run_subprocess):
            self.target = "aarch64-apple-darwin"
            macos_bin = tools.tool(name, {})
            macos_stamp = macos_bin.with_name(f"{name}.receipt")

            self.target = "aarch64-unknown-linux-gnu"
            linux_dir = tools.TOOLS / self.target / rev
            linux_dir.mkdir(parents=True)
            copied_bin = linux_dir / macos_bin.name
            copied_bin.write_bytes(macos_bin.read_bytes())
            copied_bin.chmod(0o755)
            (linux_dir / macos_stamp.name).write_bytes(macos_stamp.read_bytes())

            rebuilt = tools.tool(name, {})
            self.assertEqual(self.installs, 2)
            self.assertEqual(rebuilt, copied_bin)
            self.assertEqual(rebuilt.read_bytes(), f"{self.target}:{rev}".encode())

    def test_late_install_of_old_pin_cannot_replace_pending_launch(self):
        name = "cargo-deny"
        version, rev, features = tools.PINS[name]
        with patch.object(subprocess, "run", side_effect=self.run_subprocess):
            pending = tools.tool(name, {})
            # An older invocation publishes after verification, before launch.
            with patch.dict(tools.PINS, {name: (version, OTHER_REV, features)}):
                older = tools.tool(name, {})
            self.assertEqual(pending.read_bytes(), f"{self.target}:{rev}".encode())
            self.assertEqual(older.read_bytes(), f"{self.target}:{OTHER_REV}".encode())
            self.assertEqual(tools.tool(name, {}), pending)
            self.assertEqual(self.installs, 2)

    def test_locked_install_and_scan_receive_the_cpu_budget(self):
        def run_command(command, **kwargs):
            if len(command) == 2 and command[1] == "-vV":
                return rustc_vv(self.target)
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
                probe, install, scan = run.call_args_list
                self.assertEqual(probe.args[0], ["rustc", "-vV"])
                self.assertEqual(install.args[0][0], "cargo")
                for call in (probe, install, scan):
                    actual = call.kwargs["env"]
                    self.assertEqual(actual["RAYON_NUM_THREADS"], rayon)
                    for key in ["CARGO_BUILD_JOBS", "RUST_TEST_THREADS", "TOKIO_WORKER_THREADS"]:
                        self.assertEqual(actual[key], jobs)
                _, rev, _ = tools.PINS[f"cargo-{name}"]
                binary = (
                    tools.TOOLS
                    / self.target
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
