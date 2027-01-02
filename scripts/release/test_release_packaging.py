#!/usr/bin/env python3
"""Unit and anti-vacuity tests for release packaging, signing contracts, and manifest generation."""

from __future__ import annotations

import base64
import gzip
import hashlib
import importlib.util
import json
import os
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
                "scripts/release/package-linux.py",
                "scripts/release/sign-and-notarize-macos.sh",
                "scripts/release/upload-csc-link-from-1password.sh",
                "scripts/release/prepare-trusted-signing.ps1",
                "scripts/release/verify-trusted-signing-tools.ps1",
                "scripts/release/sign-windows-binaries.ps1",
            ):
                dest = fake_root / rel
                dest.parent.mkdir(parents=True, exist_ok=True)
                shutil.copy2(ROOT / rel, dest)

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

    def _assert_nfpm_config_for(self, config: dict) -> None:
        pkg = config["package_name"]
        binary = config["binary_name"]
        with tempfile.TemporaryDirectory() as tmp:
            fake_bin = Path(tmp) / binary
            fake_bin.write_bytes(b"#!/bin/sh\necho ok\n")

            for target, deb_arch, rpm_arch, arch_arch in (
                ("x86_64-unknown-linux-gnu", "amd64", "x86_64", "x86_64"),
                ("aarch64-unknown-linux-gnu", "arm64", "aarch64", "aarch64"),
            ):
                yaml_stable = pkg_linux.render_nfpm_config(
                    config,
                    version="0.2.0",
                    target=target,
                    binary_path=fake_bin,
                    repo_root=ROOT,
                )
                self.assertIn(f'name: "{pkg}"', yaml_stable)
                self.assertIn('version: "0.2.0"', yaml_stable)
                self.assertNotIn("prerelease:", yaml_stable)
                self.assertIn(f'dst: "/usr/bin/{binary}"', yaml_stable)
                self.assertIn(f'dst: "/usr/share/licenses/{pkg}/LICENSE-MIT"', yaml_stable)
                self.assertIn(f'dst: "/usr/share/licenses/{pkg}/LICENSE-APACHE"', yaml_stable)
                # RPM summary and group must live in top-level `rpm:`, not under `overrides.rpm`.
                self.assertIn("\nrpm:\n  summary: ", yaml_stable)
                self.assertIn('\n  group: "Development/Tools"\narchlinux:\n', yaml_stable)
                self.assertIn("\narchlinux:\n  packager: ", yaml_stable)
                overrides_section = yaml_stable.split("\noverrides:\n", 1)[1]
                self.assertNotIn("summary:", overrides_section)
                self.assertNotIn("group:", overrides_section)

                names_stable = pkg_linux.expected_native_filenames(pkg, "0.2.0", target)
                self.assertEqual(names_stable["deb"], f"{pkg}_0.2.0-1_{deb_arch}.deb")
                self.assertEqual(names_stable["rpm"], f"{pkg}-0.2.0-1.{rpm_arch}.rpm")
                self.assertEqual(names_stable["archlinux"], f"{pkg}-0.2.0-1-{arch_arch}.pkg.tar.zst")

                yaml_pre = pkg_linux.render_nfpm_config(
                    config,
                    version="0.2.0-dev.42",
                    target=target,
                    binary_path=fake_bin,
                    repo_root=ROOT,
                )
                self.assertIn('version: "0.2.0"', yaml_pre)
                self.assertIn('prerelease: "dev.42"', yaml_pre)
                names_pre = pkg_linux.expected_native_filenames(pkg, "0.2.0-dev.42", target)
                self.assertEqual(names_pre["deb"], f"{pkg}_0.2.0~dev.42-1_{deb_arch}.deb")
                self.assertEqual(names_pre["rpm"], f"{pkg}-0.2.0~dev.42-1.{rpm_arch}.rpm")
                self.assertEqual(names_pre["archlinux"], f"{pkg}-0.2.0dev.42-1-{arch_arch}.pkg.tar.zst")

    def test_nfpm_config_and_filenames_active_and_renamed_config(self) -> None:
        self._assert_nfpm_config_for(self.config)
        renamed = json.loads(json.dumps(self.config))
        renamed["package_name"] = "hgit"
        renamed["binary_name"] = "hgit"
        self._assert_nfpm_config_for(renamed)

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

    def test_tarball_is_deterministic_zero_mtime_and_root_owned(self) -> None:
        pkg = self.config["package_name"]
        binary = self.config["binary_name"]
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            fake_bin = tmp_path / binary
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

            stem = f"{pkg}-0.1.0-x86_64-unknown-linux-gnu"
            with tarfile.open(tar_a, "r:gz") as archive:
                members = {m.name: m for m in archive.getmembers()}
                self.assertEqual(
                    sorted(members),
                    sorted(
                        [
                            stem,
                            f"{stem}/LICENSE-APACHE",
                            f"{stem}/LICENSE-MIT",
                            f"{stem}/README.md",
                            f"{stem}/THIRD_PARTY_LICENSES",
                            f"{stem}/{binary}",
                        ]
                    ),
                )
                for member in members.values():
                    self.assertEqual(member.uid, 0)
                    self.assertEqual(member.gid, 0)
                    self.assertEqual(member.uname, "root")
                    self.assertEqual(member.gname, "root")
                    self.assertEqual(member.mtime, 0)
                self.assertEqual(members[f"{stem}/{binary}"].mode, 0o755)
                self.assertEqual(members[f"{stem}/LICENSE-MIT"].mode, 0o644)

            raw_a = tar_a.read_bytes()
            raw_b = tar_b.read_bytes()
            # Assert gzip magic bytes and explicit zero MTIME (header bytes 4..8).
            self.assertEqual(raw_a[:2], b"\x1f\x8b")
            self.assertEqual(int.from_bytes(raw_a[4:8], "little"), 0)
            self.assertEqual(int.from_bytes(raw_b[4:8], "little"), 0)
            self.assertEqual(raw_a, raw_b)

    def test_pinned_nfpm_cache_recovers_tampered_binary_and_rejects_bad_tarball(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            tarball = tmp_path / "nfpm.tar.gz"
            expected_bin_bytes = b"#!/bin/sh\necho pinned-nfpm\n"
            with tarball.open("wb") as raw_out:
                with gzip.GzipFile(filename="", mode="wb", fileobj=raw_out, mtime=0) as gz:
                    with tarfile.open(fileobj=gz, mode="w") as archive:
                        src = tmp_path / "nfpm_src"
                        src.write_bytes(expected_bin_bytes)
                        info = tarfile.TarInfo(name="nfpm")
                        info.size = len(expected_bin_bytes)
                        info.mode = 0o755
                        with src.open("rb") as fh:
                            archive.addfile(info, fh)
            good_sha = pkg_linux.sha256_file(tarball)

            nfpm_bin = tmp_path / "cache/nfpm"
            resolved = pkg_linux.extract_verified_nfpm_from_tarball(tarball, good_sha, nfpm_bin)
            self.assertEqual(resolved.read_bytes(), expected_bin_bytes)

            # Corrupt/truncate cached binary -> must re-extract verified bytes.
            nfpm_bin.write_bytes(b"corrupted")
            resolved_again = pkg_linux.extract_verified_nfpm_from_tarball(tarball, good_sha, nfpm_bin)
            self.assertEqual(resolved_again.read_bytes(), expected_bin_bytes)

            # Tamper with cached tarball -> must fail closed.
            with self.assertRaisesRegex(RuntimeError, "nFPM SHA-256 mismatch"):
                pkg_linux.extract_verified_nfpm_from_tarball(tarball, "0" * 64, nfpm_bin)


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

    def _assert_manifests_for(self, config: dict, version: str, include_win_arm64: bool = True) -> Path:
        pkg = config["package_name"]
        binary = config["binary_name"]
        repo = config["repository"]
        formula_class = config["homebrew"]["formula_class"]
        winget_id = config["windows"]["winget_package_identifier"]
        pub_id, pkg_seg = winget_id.split(".", 1)
        first = pub_id[0].lower()

        checksums = self._sample_checksums(pkg, version, include_win_arm64=include_win_arm64)
        tmp = Path(tempfile.mkdtemp())
        self.addCleanup(shutil.rmtree, tmp)
        manifests.generate_all(
            config,
            version=version,
            tag=f"v{version}",
            repo=repo,
            checksums=checksums,
            out_dir=tmp,
        )

        # Omarchy recipe
        omarchy_pkgbuild = (tmp / f"omarchy/pkgbuilds/{pkg}/PKGBUILD").read_text(encoding="utf-8")
        self.assertIn(f"pkgname={pkg}", omarchy_pkgbuild)
        self.assertIn(f"pkgver={version}", omarchy_pkgbuild)
        self.assertIn("bsdtar --no-same-owner", omarchy_pkgbuild)
        self.assertIn("sha256sums_x86_64=('" + "1" * 64 + "')", omarchy_pkgbuild)
        self.assertIn("sha256sums_aarch64=('" + "2" * 64 + "')", omarchy_pkgbuild)

        omarchy_json = json.loads(
            (tmp / f"omarchy/pkgbuilds/{pkg}/.omarchy/package.json").read_text(encoding="utf-8")
        )
        self.assertEqual(omarchy_json["source"], "local")
        self.assertEqual(omarchy_json["upstream"]["watch"]["github"], repo)
        watch_re = re.compile("^" + omarchy_json["upstream"]["watch"]["pattern"] + "$")
        self.assertEqual(watch_re.match(f"v{version}").group("version"), version)
        self.assertIsNone(watch_re.match(version))

        # AUR recipe
        aur_pkgbuild = (tmp / f"aur/{pkg}-bin/PKGBUILD").read_text(encoding="utf-8")
        aur_srcinfo = (tmp / f"aur/{pkg}-bin/.SRCINFO").read_text(encoding="utf-8")
        self.assertIn(f"pkgname={pkg}-bin", aur_pkgbuild)
        self.assertIn(f"provides=('{pkg}')", aur_pkgbuild)
        self.assertIn(f"pkgbase = {pkg}-bin", aur_srcinfo)
        self.assertIn("\tsha256sums_x86_64 = " + "1" * 64, aur_srcinfo)
        self.assertIn("\tsha256sums_aarch64 = " + "2" * 64, aur_srcinfo)

        # Homebrew formula (must use Homebrew dual-license DSL `any_of:`)
        formula = (tmp / f"homebrew/Formula/{pkg}.rb").read_text(encoding="utf-8")
        self.assertIn(f"class {formula_class} < Formula", formula)
        self.assertIn('license any_of: ["MIT", "Apache-2.0"]', formula)
        self.assertIn('sha256 "' + "3" * 64 + '"', formula)
        self.assertIn('sha256 "' + "4" * 64 + '"', formula)
        self.assertIn('sha256 "' + "1" * 64 + '"', formula)
        self.assertIn('sha256 "' + "2" * 64 + '"', formula)

        # WinGet portable zip manifests
        wg_base = tmp / f"winget/manifests/{first}/{pub_id}/{pkg_seg}/{version}"
        ver_yaml = (wg_base / f"{winget_id}.yaml").read_text(encoding="utf-8")
        inst_yaml = (wg_base / f"{winget_id}.installer.yaml").read_text(encoding="utf-8")
        loc_yaml = (wg_base / f"{winget_id}.locale.en-US.yaml").read_text(encoding="utf-8")
        self.assertIn(f"PackageIdentifier: {winget_id}", ver_yaml)
        self.assertIn("InstallerType: zip", inst_yaml)
        self.assertIn("NestedInstallerType: portable", inst_yaml)
        self.assertIn(f"RelativeFilePath: {binary}.exe", inst_yaml)
        self.assertIn("InstallerSha256: " + "A" * 64, inst_yaml)
        if include_win_arm64:
            self.assertIn("InstallerSha256: " + "B" * 64, inst_yaml)
        self.assertIn("License: MIT OR Apache-2.0", loc_yaml)
        return tmp

    def test_generates_manifests_for_active_config(self) -> None:
        self._assert_manifests_for(self.config, "0.3.0", include_win_arm64=True)

    def test_single_config_rename_propagates_to_all_manifests(self) -> None:
        old_pkg = self.config["package_name"]
        renamed = json.loads(json.dumps(self.config))
        renamed["package_name"] = "hgit"
        renamed["binary_name"] = "hgit"
        renamed["display_name"] = "hgit"
        renamed["repository"] = "pwrdrvr/hgit"
        renamed["homepage"] = "https://github.com/pwrdrvr/hgit"
        renamed["windows"]["winget_package_identifier"] = "PwrDrvr.hgit"
        renamed["windows"]["winget_moniker"] = "hgit"
        renamed["homebrew"]["formula_class"] = "Hgit"

        out_dir = self._assert_manifests_for(renamed, "1.0.0", include_win_arm64=False)
        for path in out_dir.rglob("*"):
            if path.is_file():
                text = path.read_text(encoding="utf-8")
                if old_pkg != "hgit":
                    self.assertNotIn(old_pkg, text, f"Leftover old package name in {path}")

    def test_prerelease_version_sanitizes_arch_pkgver(self) -> None:
        pkg = self.config["package_name"]
        repo = self.config["repository"]
        self.assertEqual(manifests.arch_pkgver("0.1.0-dev.7"), "0.1.0_dev.7")
        checksums = self._sample_checksums(pkg, "0.1.0-dev.7")
        with tempfile.TemporaryDirectory() as tmp:
            out_dir = Path(tmp)
            manifests.generate_all(
                self.config,
                version="0.1.0-dev.7",
                tag="v0.1.0-dev.7",
                repo=repo,
                checksums=checksums,
                out_dir=out_dir,
                only={"omarchy", "aur"},
            )
            pkgbuild = (out_dir / f"omarchy/pkgbuilds/{pkg}/PKGBUILD").read_text(encoding="utf-8")
            self.assertIn("pkgver=0.1.0_dev.7", pkgbuild)
            self.assertIn("_upstream_ver=0.1.0-dev.7", pkgbuild)


class ShellScriptTests(unittest.TestCase):
    def setUp(self) -> None:
        self.config = pkg_linux.load_config(ROOT / "packaging/release-config.json")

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
        self.assertIn(f"GITHUB_REPOSITORY={self.config['repository']}", result.stderr)
        self.assertIn(f"GITHUB_ENVIRONMENT={self.config['apple']['environment']}", result.stderr)

    def _run_macos_sign_with_stubs(self, notary_status: str) -> tuple[subprocess.CompletedProcess, Path, str]:
        pkg = self.config["package_name"]
        binary = self.config["binary_name"]
        team_id = self.config["apple"]["team_id"]
        identity = self.config["apple"]["identity"]
        target = "aarch64-apple-darwin"
        version = "0.1.0"

        tmp = Path(tempfile.mkdtemp())
        self.addCleanup(shutil.rmtree, tmp)
        stub_dir = tmp / "stubs"
        stub_dir.mkdir()
        log_file = tmp / "stub.log"

        def write_stub(name: str, body: str) -> None:
            p = stub_dir / name
            p.write_text("#!/usr/bin/env bash\nset -euo pipefail\n" + body, encoding="utf-8")
            p.chmod(0o755)

        write_stub(
            "lipo",
            'echo "lipo $*" >> "$STUB_LOG"\necho "arm64"\n',
        )
        write_stub(
            "security",
            f'''echo "security $*" >> "$STUB_LOG"
case "$1" in
  list-keychains)
    if [[ "$*" != *" -s"* ]]; then
      echo '    "/Users/test/Library/Keychains/login.keychain-db"'
    fi
    ;;
  find-identity)
    echo '  1) DEADBEEF "{identity}"'
    ;;
esac
''',
        )
        write_stub(
            "codesign",
            f'''echo "codesign $*" >> "$STUB_LOG"
if [[ "$*" == *"--display"* ]]; then
  echo "Authority={identity}" >&2
  echo "TeamIdentifier={team_id}" >&2
  echo "Timestamp=Jan 2, 2027 at 12:00:00 PM" >&2
fi
''',
        )
        write_stub(
            "ditto",
            'echo "ditto $*" >> "$STUB_LOG"\ntouch "${@: -1}"\n',
        )
        write_stub(
            "xcrun",
            f'''echo "xcrun $*" >> "$STUB_LOG"
if [[ "$1" == "notarytool" && "$2" == "submit" ]]; then
  printf '{{"id":"sub-test-123","status":"{notary_status}"}}\\n'
elif [[ "$1" == "notarytool" && "$2" == "log" ]]; then
  echo '{{"status":"{notary_status}","issues":[{{"message":"mock issue"}}]}}'
fi
''',
        )

        # Build a valid signing-input tarball + .sha256.
        stage_root = tmp / "input-stage"
        pkg_dir = stage_root / f"{pkg}-{version}-{target}"
        pkg_dir.mkdir(parents=True)
        (pkg_dir / binary).write_bytes(b"fake-macho")
        (pkg_dir / binary).chmod(0o755)
        input_dir = tmp / "signing-input"
        input_dir.mkdir()
        input_tgz = input_dir / f"{pkg}-{target}-signing-input.tgz"
        with tarfile.open(input_tgz, "w:gz") as archive:
            archive.add(pkg_dir, arcname=pkg_dir.name)
        digest = hashlib.sha256(input_tgz.read_bytes()).hexdigest()
        (input_dir / f"{pkg}-{target}-signing-input.tgz.sha256").write_text(
            f"{digest}  {input_tgz.name}\n", encoding="utf-8"
        )

        out_dir = tmp / "out"
        env = os.environ.copy()
        env.update(
            {
                "PATH": f"{stub_dir}:{env['PATH']}",
                "STUB_LOG": str(log_file),
                "RUNNER_TEMP": str(tmp),
                "CSC_LINK": base64.b64encode(b"mock-p12").decode("ascii"),
                "CSC_KEY_PASSWORD": "mock-password",
                "APPLE_API_KEY_BASE64": base64.b64encode(b"mock-p8").decode("ascii"),
                "APPLE_API_KEY_ID": "KEY1234567",
                "APPLE_API_ISSUER": "00000000-0000-0000-0000-000000000000",
                "APPLE_TEAM_ID": team_id,
                "APPLE_IDENTITY": identity,
                "TARGET": target,
                "PACKAGE_NAME": pkg,
                "BINARY_NAME": binary,
                "VERSION": version,
                "SIGNING_INPUT_DIR": str(input_dir),
                "OUT_DIR": str(out_dir),
            }
        )
        proc = subprocess.run(
            ["bash", str(SCRIPTS_DIR / "sign-and-notarize-macos.sh")],
            env=env,
            capture_output=True,
            text=True,
        )
        return proc, out_dir, log_file.read_text(encoding="utf-8") if log_file.is_file() else ""

    def test_rejected_notarization_fails_closed_and_restores_keychains(self) -> None:
        proc, out_dir, stub_log = self._run_macos_sign_with_stubs("Invalid")
        self.assertNotEqual(proc.returncode, 0, "Rejected notarization must fail non-zero")
        self.assertEqual(list(out_dir.glob("*.tar.gz")), [], "Rejected notarization must not emit final archive")
        self.assertIn("xcrun notarytool log sub-test-123", stub_log)
        self.assertIn("security list-keychains -d user -s /Users/test/Library/Keychains/login.keychain-db", stub_log)
        self.assertIn("security delete-keychain", stub_log)

    def test_accepted_notarization_packages_and_restores_keychains(self) -> None:
        pkg = self.config["package_name"]
        proc, out_dir, stub_log = self._run_macos_sign_with_stubs("Accepted")
        self.assertEqual(proc.returncode, 0, f"Accepted notarization failed: {proc.stderr}")
        expected_tar = out_dir / f"{pkg}-0.1.0-aarch64-apple-darwin.tar.gz"
        self.assertTrue(expected_tar.is_file(), "Accepted notarization must produce final tarball")
        self.assertIn("security list-keychains -d user -s /Users/test/Library/Keychains/login.keychain-db", stub_log)
        self.assertIn("security delete-keychain", stub_log)


if __name__ == "__main__":
    unittest.main()
