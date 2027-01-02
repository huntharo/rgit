#!/usr/bin/env python3
"""Pin fail-closed invariants in the release signing and packaging workflows.

Ensures:
  1. Build/preparation jobs never access signing environments or secrets.
  2. Tagged releases fail closed on macOS Developer ID signing + notarization.
  3. Linux packaging validates .deb, .rpm, and Arch/Omarchy .pkg.tar.zst in containers.
  4. Windows Trusted Signing remains isolated with out-of-band SHA-256 verification
     and WinGet portable manifest verification.
  5. Single-source metadata in packaging/release-config.json stays in sync with Cargo.toml.
"""

from __future__ import annotations

import json
from pathlib import Path
import re
import sys
import tomllib


ROOT = Path(__file__).resolve().parents[2]
SHA256_RE = re.compile(r"^[0-9a-f]{64}$")


def fail(message: str) -> None:
    raise ValueError(f"release contract: {message}")


def require(text: str, fragment: str, scope: str) -> None:
    if fragment not in text:
        fail(f"{scope} must contain {fragment!r}")


def extract_job(workflow: str, name: str) -> str:
    match = re.search(
        rf"(?ms)^  {re.escape(name)}:\n(.*?)(?=^  [a-z0-9][a-z0-9-]*:\n|\Z)",
        workflow,
    )
    if match is None:
        fail(f"workflow job {name!r} is missing")
    return match.group(0)


def check_workspace(root: Path = ROOT) -> None:
    config_path = root / "packaging/release-config.json"
    release_wf_path = root / ".github/workflows/release.yml"
    win_wf_path = root / ".github/workflows/windows-signing.yml"
    mac_sign_script_path = root / "scripts/release/sign-and-notarize-macos.sh"
    op_upload_script_path = root / "scripts/release/upload-csc-link-from-1password.sh"
    pkg_linux_script_path = root / "scripts/release/package-linux.py"
    win_prepare_script_path = root / "scripts/release/prepare-trusted-signing.ps1"
    win_verify_script_path = root / "scripts/release/verify-trusted-signing-tools.ps1"
    win_sign_script_path = root / "scripts/release/sign-windows-binaries.ps1"
    cargo_toml_path = root / "Cargo.toml"

    for required_file in (
        config_path,
        release_wf_path,
        win_wf_path,
        mac_sign_script_path,
        op_upload_script_path,
        win_prepare_script_path,
        win_verify_script_path,
        win_sign_script_path,
        root / "LICENSE-MIT",
        root / "LICENSE-APACHE",
    ):
        if not required_file.is_file():
            fail(f"missing required release file: {required_file.relative_to(root)}")

    config = json.loads(config_path.read_text(encoding="utf-8"))
    cargo = tomllib.loads(cargo_toml_path.read_text(encoding="utf-8"))
    workspace_license = cargo.get("workspace", {}).get("package", {}).get("license")
    if workspace_license != config.get("license"):
        fail(
            f"Cargo.toml workspace license ({workspace_license!r}) must match "
            f"packaging/release-config.json ({config.get('license')!r})"
        )

    nfpm_hashes = config.get("nfpm", {}).get("sha256", {})
    for arch in ("x86_64", "aarch64"):
        digest = nfpm_hashes.get(arch, "")
        if not SHA256_RE.match(digest):
            fail(f"packaging/release-config.json nfpm.sha256.{arch} must be a 64-hex SHA-256")

    release_wf = release_wf_path.read_text(encoding="utf-8")
    win_wf = win_wf_path.read_text(encoding="utf-8")
    mac_sign_script = mac_sign_script_path.read_text(encoding="utf-8")
    op_upload_script = op_upload_script_path.read_text(encoding="utf-8")
    pkg_linux_script = pkg_linux_script_path.read_text(encoding="utf-8")
    win_prepare_script = win_prepare_script_path.read_text(encoding="utf-8")
    win_verify_script = win_verify_script_path.read_text(encoding="utf-8")
    win_sign_script = win_sign_script_path.read_text(encoding="utf-8")

    # 1. Release workflow: no-secret build jobs and tag vs Cargo version guard
    for no_secret_job in ("policy", "build-linux", "build-macos", "build-windows", "verification"):
        section = extract_job(release_wf, no_secret_job)
        if "environment:" in section or "secrets." in section:
            fail(f"release.yml job {no_secret_job!r} must not access environments or secrets")
    policy_job = extract_job(release_wf, "policy")
    require(policy_job, 'if [[ "$version" != "$base_version" ]]; then', "release.yml policy")

    # 2. Release workflow: Linux multi-format packaging + container install checks
    build_linux = extract_job(release_wf, "build-linux")
    for fragment in (
        "scripts/release/package-linux.py",
        "debian:bookworm-slim",
        "dpkg -i /packages/*.deb",
        "fedora:41",
        "dnf install -y /packages/*.rpm",
        "archlinux:base",
        "pacman -U --noconfirm /packages/*.pkg.tar.zst",
        ".PKGINFO",
    ):
        require(build_linux, fragment, "release.yml build-linux")

    # 3. Release workflow: macOS build never uploads unsigned release on tags
    build_macos = extract_job(release_wf, "build-macos")
    require(build_macos, "signing-input-${{ matrix.target }}", "release.yml build-macos")
    require(
        build_macos,
        "needs.policy.outputs.sign_macos != 'true' && !startsWith(github.ref, 'refs/tags/v')",
        "release.yml build-macos unsigned guard",
    )

    # 4. Release workflow: isolated fail-closed macOS signing + notarization
    macos_sign = extract_job(release_wf, "macos-sign")
    for fragment in (
        "environment: apple-signing",
        "startsWith(github.ref, 'refs/tags/v')",
        "CSC_LINK: ${{ secrets.CSC_LINK }}",
        "CSC_KEY_PASSWORD: ${{ secrets.CSC_KEY_PASSWORD }}",
        "APPLE_API_KEY_BASE64: ${{ secrets.APPLE_API_KEY_BASE64 }}",
        "APPLE_API_KEY_ID: ${{ secrets.APPLE_API_KEY_ID }}",
        "APPLE_API_ISSUER: ${{ secrets.APPLE_API_ISSUER }}",
        "scripts/release/sign-and-notarize-macos.sh",
    ):
        require(macos_sign, fragment, "release.yml macos-sign")

    # 5. Release workflow: assemble & publish require macos-sign on tags
    assemble = extract_job(release_wf, "assemble")
    publish = extract_job(release_wf, "publish")
    for fragment in (
        "macos-sign",
        "scripts/release/generate-package-manifests.py",
        "actions/attest@",
        "sha256sum --check SHA256SUMS.txt",
    ):
        require(assemble, fragment, "release.yml assemble")
    require(publish, "needs: [policy, macos-sign, assemble]", "release.yml publish")
    require(publish, "sha256sum --check SHA256SUMS.txt", "release.yml publish")

    # 6. macOS sign + notarize script invariants
    for fragment in (
        "set +x",
        "shasum -a 256 --check",
        "existing_keychains=()",
        'security list-keychains -d user -s "${existing_keychains[@]}"',
        "--options runtime",
        "--timestamp",
        "codesign --verify --all-architectures --strict",
        "Authority=${APPLE_IDENTITY}",
        "TeamIdentifier=${APPLE_TEAM_ID}",
        "xcrun notarytool submit",
        'notary_status" != "Accepted"',
    ):
        require(mac_sign_script, fragment, "sign-and-notarize-macos.sh")

    # 7. 1Password secret uploader invariants
    for fragment in (
        "set +x",
        "CSC_LINK",
        "CSC_KEY_PASSWORD",
        "APPLE_API_KEY_BASE64",
        "APPLE_API_KEY_ID",
        "APPLE_API_ISSUER",
        'expected_p8="AuthKey_${apple_api_key_id}.p8"',
        "protection_rules",
        "deployment_branch_policy",
    ):
        require(op_upload_script, fragment, "upload-csc-link-from-1password.sh")
    if "--method PUT" in op_upload_script:
        fail("upload-csc-link-from-1password.sh must not auto-create unprotected environments via PUT")

    # 7b. Linux packager uses pinned nFPM by default (never silently falling back to PATH)
    if 'shutil.which("nfpm")' in pkg_linux_script:
        fail("package-linux.py must not silently fall back to an unpinned nfpm on PATH")

    # 8. Separate Windows signing workflow invariants
    win_prepare = extract_job(win_wf, "windows-prepare")
    win_sign = extract_job(win_wf, "windows-sign")
    if "environment:" in win_prepare or "secrets." in win_prepare:
        fail("windows-signing.yml windows-prepare must not access environments or secrets")
    for fragment in (
        "ci:windows-signing",
        "scripts/release/prepare-trusted-signing.ps1",
        "signing-input-sha256:",
    ):
        require(win_prepare, fragment, "windows-signing.yml windows-prepare")
    for fragment in (
        "environment: windows-signing",
        "EXPECTED_SHA256: ${{ needs.windows-prepare.outputs.signing-input-sha256 }}",
        "WIN_AZURE_SIGN_PUBLISHER_NAME: ${{ vars.WIN_AZURE_SIGN_PUBLISHER_NAME }}",
        "WIN_AZURE_SIGN_ENDPOINT: ${{ vars.WIN_AZURE_SIGN_ENDPOINT }}",
        "WIN_AZURE_SIGN_ACCOUNT: ${{ vars.WIN_AZURE_SIGN_ACCOUNT }}",
        "WIN_AZURE_SIGN_PROFILE: ${{ vars.WIN_AZURE_SIGN_PROFILE }}",
        "AZURE_TENANT_ID: ${{ secrets.AZURE_TENANT_ID }}",
        "AZURE_CLIENT_ID: ${{ secrets.AZURE_CLIENT_ID }}",
        "AZURE_CLIENT_SECRET: ${{ secrets.AZURE_CLIENT_SECRET }}",
        "scripts/release/sign-windows-binaries.ps1",
        "scripts/release/verify-winget-manifest.ps1",
        "-RequireSigned",
    ):
        require(win_sign, fragment, "windows-signing.yml windows-sign")
    if "Install-Module" in win_sign or "Save-Module" in win_sign:
        fail("windows-signing.yml windows-sign must not acquire PowerShell modules inside protected job")

    # 9. Pinned TrustedSigning version consistency across Windows scripts and config
    expected_ts_ver = config["windows"]["trusted_signing_module_version"]
    require(win_prepare_script, f'$trustedSigningVersion = "{expected_ts_ver}"', "prepare-trusted-signing.ps1")
    require(win_verify_script, f'$trustedSigningVersion = "{expected_ts_ver}"', "verify-trusted-signing-tools.ps1")
    require(win_sign_script, "http://timestamp.acs.microsoft.com", "sign-windows-binaries.ps1")


def main() -> int:
    try:
        check_workspace(ROOT)
    except ValueError as exc:
        print(str(exc), file=sys.stderr)
        return 1
    print("Release signing and packaging contract passed.")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
