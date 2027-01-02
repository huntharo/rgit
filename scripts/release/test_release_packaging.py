#!/usr/bin/env python3
"""Unit and anti-vacuity tests for release packaging, signing contracts, and manifest generation."""

from __future__ import annotations

import importlib.util
import json
from pathlib import Path
import re
import shutil
import subprocess
import tarfile
import tempfile
import unittest


ROOT = Path(__file__).resolve().parents[2]
SCRIPTS_DIR = ROOT / "scripts/release"


def load_module(name: str, path: Path):
    spec = importlib.util.spec_from_file_location(name, path)
    if spec is None or spec.loader is None:
        raise RuntimeError(f"Could not load module {name} from {path}")
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


contract = load_module("check_release_contract", SCRIPTS_DIR / "check-release-contract.py")
pkg_linux = load_module("package_linux", SCRIPTS_DIR / "package-linux.py")
manifests = load_module("generate_package_manifests", SCRIPTS_DIR / "generate-package-manifests.py")


class ReleaseContractTests(unittest.TestCase):
    def test_workspace_release_contract_passes(self) -> None:
        contract.check_workspace(ROOT)

    def test_contract_rejects_secret_leak_in_build_job(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            fake_root = Path(tmp)
            for rel in (
                "Cargo.toml",
                "LICENSE-MIT",
                "LICENSE-APACHE",
                "packaging/release-config.json",
                ".github/workflows/release.yml",
                ".github/workflows/windows-signing.yml",
                "scripts/release/sign-and-notarize-macos.sh",
                "scripts/release/upload-csc-link-from-1password.sh",
                "scripts/release/prepare-trusted-signing.ps1",
                "scripts/release/verify-trusted-signing-tools.ps1",
                "scripts/release/sign-windows-binaries.ps1",
            ):
                dest = fake_root / rel
                dest.parent.mkdir(parents=True, exist_ok=True)
                shutil.copy2(ROOT / rel, dest)

            # Mutate build-macos to touch secrets -> must fail.
            wf_path = fake_root / ".github/workflows/release.yml"
            wf_text = wf_path.read_text(encoding="utf-8")
            mutated = wf_text.replace(
                "  build-macos:\n",
                "  build-macos:\n    # leaked: ${{ secrets.CSC_LINK }}\n",
                1,
            )
            wf_path.write_text(mutated, encoding="utf-8")
            with self.assertRaisesRegex(ValueError, "must not access environments or secrets"):
                contract.check_workspace(fake_root)

            # Restore and mutate notarization check -> must fail.
            wf_path.write_text(wf_text, encoding="utf-8")
            sign_path = fake_root / "scripts/release/sign-and-notarize-macos.sh"
            sign_path.write_text(
                sign_path.read_text(encoding="utf-8").replace("xcrun notarytool submit", "echo skipped"),
                encoding="utf-8",
            )
            with self.assertRaisesRegex(ValueError, "xcrun notarytool submit"):
                contract.check_workspace(fake_root)


class LinuxPackagingTests(unittest.TestCase):
    def setUp(self) -> None:
        self.config = pkg_linux.load_config(ROOT / "packaging/release-config.json")

    def test_nfpm_config_and_filenames_stable_and_prerelease(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            fake_bin = Path(tmp) / "rgit"
            fake_bin.write_bytes(b"#!/bin/sh\necho rgit\n")

            for target, deb_arch, rpm_arch, arch_arch in (
                ("x86_64-unknown-linux-gnu", "amd64", "x86_64", "x86_64"),
                ("aarch64-unknown-linux-gnu", "arm64", "aarch64", "aarch64"),
            ):
                yaml_stable = pkg_linux.render_nfpm_config(
                    self.config,
                    version="0.2.0",
                    target=target,
                    binary_path=fake_bin,
                    repo_root=ROOT,
                )
                self.assertIn('version: "0.2.0"', yaml_stable)
                self.assertNotIn("prerelease:", yaml_stable)
                self.assertIn('dst: "/usr/bin/rgit"', yaml_stable)
                self.assertIn('dst: "/usr/share/licenses/rgit/LICENSE-MIT"', yaml_stable)
                self.assertIn('dst: "/usr/share/licenses/rgit/LICENSE-APACHE"', yaml_stable)

                names_stable = pkg_linux.expected_native_filenames("rgit", "0.2.0", target)
                self.assertEqual(names_stable["deb"], f"rgit_0.2.0-1_{deb_arch}.deb")
                self.assertEqual(names_stable["rpm"], f"rgit-0.2.0-1.{rpm_arch}.rpm")
                self.assertEqual(names_stable["archlinux"], f"rgit-0.2.0-1-{arch_arch}.pkg.tar.zst")

                yaml_pre = pkg_linux.render_nfpm_config(
                    self.config,
                    version="0.2.0-dev.42",
                    target=target,
                    binary_path=fake_bin,
                    repo_root=ROOT,
                )
                self.assertIn('version: "0.2.0"', yaml_pre)
                self.assertIn('prerelease: "dev.42"', yaml_pre)
                names_pre = pkg_linux.expected_native_filenames("rgit", "0.2.0-dev.42", target)
                self.assertEqual(names_pre["deb"], f"rgit_0.2.0~dev.42-1_{deb_arch}.deb")
                self.assertEqual(names_pre["rpm"], f"rgit-0.2.0~dev.42-1.{rpm_arch}.rpm")
                self.assertEqual(names_pre["archlinux"], f"rgit-0.2.0dev.42-1-{arch_arch}.pkg.tar.zst")

    def test_rejects_invalid_version_or_target(self) -> None:
        with self.assertRaises(ValueError):
            pkg_linux.split_semver("v0.1.0")
        with self.assertRaises(ValueError):
            pkg_linux.split_semver("not-a-version")
        with self.assertRaises(ValueError):
            pkg_linux.render_nfpm_config(
                self.config,
                version="0.1.0",
                target="x86_64-apple-darwin",
                binary_path=Path("/bin/true"),
                repo_root=ROOT,
            )

    def test_tarball_is_deterministic_and_root_owned(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            fake_bin = tmp_path / "rgit"
            fake_bin.write_bytes(b"ELF-dummy-binary")
            out_a = tmp_path / "a"
            out_b = tmp_path / "b"
            out_a.mkdir()
            out_b.mkdir()

            tar_a = pkg_linux.build_tarball(
                self.config,
                version="0.1.0",
                target="x86_64-unknown-linux-gnu",
                binary_path=fake_bin,
                repo_root=ROOT,
                out_dir=out_a,
            )
            tar_b = pkg_linux.build_tarball(
                self.config,
                version="0.1.0",
                target="x86_64-unknown-linux-gnu",
                binary_path=fake_bin,
                repo_root=ROOT,
                out_dir=out_b,
            )

            with tarfile.open(tar_a, "r:gz") as archive:
                members = {m.name: m for m in archive.getmembers()}
                self.assertEqual(
                    sorted(members),
                    [
                        "rgit-0.1.0-x86_64-unknown-linux-gnu",
                        "rgit-0.1.0-x86_64-unknown-linux-gnu/LICENSE-APACHE",
                        "rgit-0.1.0-x86_64-unknown-linux-gnu/LICENSE-MIT",
                        "rgit-0.1.0-x86_64-unknown-linux-gnu/README.md",
                        "rgit-0.1.0-x86_64-unknown-linux-gnu/THIRD_PARTY_LICENSES",
                        "rgit-0.1.0-x86_64-unknown-linux-gnu/rgit",
                    ],
                )
                for member in members.values():
                    self.assertEqual(member.uid, 0)
                    self.assertEqual(member.gid, 0)
                    self.assertEqual(member.uname, "root")
                    self.assertEqual(member.gname, "root")
                self.assertEqual(members["rgit-0.1.0-x86_64-unknown-linux-gnu/rgit"].mode, 0o755)
                self.assertEqual(members["rgit-0.1.0-x86_64-unknown-linux-gnu/LICENSE-MIT"].mode, 0o644)

            # Content extracted from both archives matches byte-for-byte.
            with tarfile.open(tar_a, "r:gz") as a, tarfile.open(tar_b, "r:gz") as b:
                self.assertEqual([m.name for m in a.getmembers()], [m.name for m in b.getmembers()])


class ManifestGenerationTests(unittest.TestCase):
    def setUp(self) -> None:
        self.config = manifests.load_config(ROOT / "packaging/release-config.json")

    def _sample_checksums(self, pkg: str, version: str, include_win_arm64: bool = False) -> dict[str, str]:
        data = {
            f"{pkg}-{version}-x86_64-unknown-linux-gnu.tar.gz": "1" * 64,
            f"{pkg}-{version}-aarch64-unknown-linux-gnu.tar.gz": "2" * 64,
            f"{pkg}-{version}-aarch64-apple-darwin.tar.gz": "3" * 64,
            f"{pkg}-{version}-x86_64-apple-darwin.tar.gz": "4" * 64,
            f"{pkg}-{version}-x86_64-pc-windows-msvc.zip": "a" * 64,
        }
        if include_win_arm64:
            data[f"{pkg}-{version}-aarch64-pc-windows-msvc.zip"] = "b" * 64
        return data

    def test_generates_omarchy_aur_homebrew_and_winget_manifests(self) -> None:
        checksums = self._sample_checksums("rgit", "0.3.0", include_win_arm64=True)
        with tempfile.TemporaryDirectory() as tmp:
            out_dir = Path(tmp)
            manifests.generate_all(
                self.config,
                version="0.3.0",
                tag="v0.3.0",
                repo="huntharo/rgit",
                checksums=checksums,
                out_dir=out_dir,
            )

            # Omarchy recipe
            omarchy_pkgbuild = (out_dir / "omarchy/pkgbuilds/rgit/PKGBUILD").read_text(encoding="utf-8")
            self.assertIn("pkgname=rgit", omarchy_pkgbuild)
            self.assertIn("pkgver=0.3.0", omarchy_pkgbuild)
            self.assertIn("bsdtar --no-same-owner", omarchy_pkgbuild)
            self.assertIn("sha256sums_x86_64=('" + "1" * 64 + "')", omarchy_pkgbuild)
            self.assertIn("sha256sums_aarch64=('" + "2" * 64 + "')", omarchy_pkgbuild)

            omarchy_json = json.loads(
                (out_dir / "omarchy/pkgbuilds/rgit/.omarchy/package.json").read_text(encoding="utf-8")
            )
            self.assertEqual(omarchy_json["source"], "local")
            self.assertEqual(omarchy_json["upstream"]["watch"]["github"], "huntharo/rgit")
            watch_re = re.compile("^" + omarchy_json["upstream"]["watch"]["pattern"] + "$")
            self.assertEqual(watch_re.match("v0.3.0").group("version"), "0.3.0")
            self.assertIsNone(watch_re.match("0.3.0"))

            # AUR recipe
            aur_pkgbuild = (out_dir / "aur/rgit-bin/PKGBUILD").read_text(encoding="utf-8")
            aur_srcinfo = (out_dir / "aur/rgit-bin/.SRCINFO").read_text(encoding="utf-8")
            self.assertIn("pkgname=rgit-bin", aur_pkgbuild)
            self.assertIn("provides=('rgit')", aur_pkgbuild)
            self.assertIn("pkgbase = rgit-bin", aur_srcinfo)
            self.assertIn("\tsha256sums_x86_64 = " + "1" * 64, aur_srcinfo)
            self.assertIn("\tsha256sums_aarch64 = " + "2" * 64, aur_srcinfo)

            # Homebrew formula
            formula = (out_dir / "homebrew/Formula/rgit.rb").read_text(encoding="utf-8")
            self.assertIn("class Rgit < Formula", formula)
            self.assertIn('sha256 "' + "3" * 64 + '"', formula)
            self.assertIn('sha256 "' + "4" * 64 + '"', formula)
            self.assertIn('sha256 "' + "1" * 64 + '"', formula)
            self.assertIn('sha256 "' + "2" * 64 + '"', formula)

            # WinGet portable zip manifests
            wg_base = out_dir / "winget/manifests/p/PwrDrvr/rgit/0.3.0"
            ver_yaml = (wg_base / "PwrDrvr.rgit.yaml").read_text(encoding="utf-8")
            inst_yaml = (wg_base / "PwrDrvr.rgit.installer.yaml").read_text(encoding="utf-8")
            loc_yaml = (wg_base / "PwrDrvr.rgit.locale.en-US.yaml").read_text(encoding="utf-8")
            self.assertIn("PackageIdentifier: PwrDrvr.rgit", ver_yaml)
            self.assertIn("InstallerType: zip", inst_yaml)
            self.assertIn("NestedInstallerType: portable", inst_yaml)
            self.assertIn("RelativeFilePath: rgit.exe", inst_yaml)
            self.assertIn("InstallerSha256: " + "A" * 64, inst_yaml)
            self.assertIn("InstallerSha256: " + "B" * 64, inst_yaml)
            self.assertIn("License: MIT OR Apache-2.0", loc_yaml)

    def test_single_config_rename_propagates_to_all_manifests(self) -> None:
        renamed = json.loads(json.dumps(self.config))
        renamed["package_name"] = "hgit"
        renamed["binary_name"] = "hgit"
        renamed["display_name"] = "hgit"
        renamed["repository"] = "pwrdrvr/hgit"
        renamed["homepage"] = "https://github.com/pwrdrvr/hgit"
        renamed["windows"]["winget_package_identifier"] = "PwrDrvr.hgit"
        renamed["windows"]["winget_moniker"] = "hgit"
        renamed["homebrew"]["formula_class"] = "Hgit"

        checksums = self._sample_checksums("hgit", "1.0.0")
        with tempfile.TemporaryDirectory() as tmp:
            out_dir = Path(tmp)
            written = manifests.generate_all(
                renamed,
                version="1.0.0",
                tag="v1.0.0",
                repo="pwrdrvr/hgit",
                checksums=checksums,
                out_dir=out_dir,
            )
            self.assertGreaterEqual(len(written), 8)
            for path in written:
                text = path.read_text(encoding="utf-8")
                self.assertNotIn("rgit", text, f"Leftover old package name in {path}")

    def test_prerelease_version_sanitizes_arch_pkgver(self) -> None:
        self.assertEqual(manifests.arch_pkgver("0.1.0-dev.7"), "0.1.0_dev.7")
        checksums = self._sample_checksums("rgit", "0.1.0-dev.7")
        with tempfile.TemporaryDirectory() as tmp:
            out_dir = Path(tmp)
            manifests.generate_all(
                self.config,
                version="0.1.0-dev.7",
                tag="v0.1.0-dev.7",
                repo="huntharo/rgit",
                checksums=checksums,
                out_dir=out_dir,
                only={"omarchy", "aur"},
            )
            pkgbuild = (out_dir / "omarchy/pkgbuilds/rgit/PKGBUILD").read_text(encoding="utf-8")
            self.assertIn("pkgver=0.1.0_dev.7", pkgbuild)
            self.assertIn("_upstream_ver=0.1.0-dev.7", pkgbuild)


class ShellScriptTests(unittest.TestCase):
    def test_bash_syntax_and_help(self) -> None:
        for script_name in (
            "upload-csc-link-from-1password.sh",
            "sign-and-notarize-macos.sh",
        ):
            script_path = SCRIPTS_DIR / script_name
            subprocess.run(["bash", "-n", str(script_path)], check=True)

        result = subprocess.run(
            ["bash", str(SCRIPTS_DIR / "upload-csc-link-from-1password.sh"), "--help"],
            capture_output=True,
            text=True,
            check=True,
        )
        self.assertIn("OP_ACCOUNT=", result.stderr)
        self.assertIn("GITHUB_REPOSITORY=huntharo/rgit", result.stderr)
        self.assertIn("GITHUB_ENVIRONMENT=apple-signing", result.stderr)


if __name__ == "__main__":
    unittest.main()
