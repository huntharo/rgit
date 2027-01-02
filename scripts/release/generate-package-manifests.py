#!/usr/bin/env python3
"""Generate downstream package-manager manifests from a release's SHA256SUMS.

Emits ready-to-submit definitions for:
  - Omarchy (`omacom/omarchy-pkgs`: PKGBUILD + .omarchy/package.json)
  - Arch User Repository (`<pkg>-bin`: PKGBUILD + .SRCINFO)
  - Homebrew (`Formula/<pkg>.rb`, macOS + Linux arm64/x86_64)
  - WinGet (`microsoft/winget-pkgs` portable zip manifests, schema 1.10.0)
"""

from __future__ import annotations

import argparse
import json
from pathlib import Path
import re


ROOT = Path(__file__).resolve().parents[2]
DEFAULT_CONFIG = ROOT / "packaging/release-config.json"

CHECKSUM_LINE_RE = re.compile(r"^([0-9a-fA-F]{64})\s+\*?(.+)$")
SEMVER_RE = re.compile(
    r"^(?P<core>[0-9]+\.[0-9]+\.[0-9]+)(?:-(?P<pre>[0-9A-Za-z.-]+))?(?:\+[0-9A-Za-z.-]+)?$"
)


def load_config(path: Path) -> dict:
    return json.loads(path.read_text(encoding="utf-8"))


def parse_checksums(path: Path) -> dict[str, str]:
    checksums: dict[str, str] = {}
    for raw_line in path.read_text(encoding="utf-8").splitlines():
        line = raw_line.strip()
        if not line:
            continue
        match = CHECKSUM_LINE_RE.match(line)
        if not match:
            raise ValueError(f"Malformed checksum line in {path}: {raw_line!r}")
        digest, name = match.group(1).lower(), Path(match.group(2)).name
        if name in checksums:
            raise ValueError(f"Duplicate checksum entry for {name!r}")
        checksums[name] = digest
    return checksums


def arch_pkgver(version: str) -> str:
    """Convert SemVer into an Arch-legal pkgver (no hyphens)."""
    match = SEMVER_RE.match(version)
    if not match:
        raise ValueError(f"Invalid SemVer version: {version!r}")
    core = match.group("core")
    pre = match.group("pre")
    if not pre:
        return core
    sanitized = re.sub(r"[^0-9A-Za-z._]", "", pre)
    return f"{core}_{sanitized}"


def yaml_quote(value: str) -> str:
    return json.dumps(value, ensure_ascii=False)


def render_arch_pkgbuild(
    config: dict,
    *,
    pkgname: str,
    version: str,
    tag: str,
    repo: str,
    sha_x86_64: str,
    sha_aarch64: str,
    is_aur_bin: bool,
) -> str:
    pkg = config["package_name"]
    binary = config["binary_name"]
    pkgver = arch_pkgver(version)
    licenses = " ".join(f"'{lic}'" for lic in config["arch_licenses"])
    dl = f"https://github.com/{repo}/releases/download/{tag}"
    x86_asset = f"{pkg}-{version}-x86_64-unknown-linux-gnu.tar.gz"
    arm_asset = f"{pkg}-{version}-aarch64-unknown-linux-gnu.tar.gz"
    extra_meta = ""
    if is_aur_bin:
        extra_meta = f"provides=('{pkg}')\nconflicts=('{pkg}')\n"

    tag_expr = f"v${{_upstream_ver}}" if tag == f"v{version}" else tag
    upstream_var = ""
    ver_ref = "${pkgver}"
    if pkgver != version:
        upstream_var = f"_upstream_ver={version}\n"
        ver_ref = "${_upstream_ver}"
        dl_template = f"https://github.com/{repo}/releases/download/{tag_expr}"
    else:
        dl_template = f"https://github.com/{repo}/releases/download/{'v${pkgver}' if tag == f'v{version}' else tag}"

    x86_src = f"{pkg}-{ver_ref}-x86_64.tar.gz::${{_dl}}/{pkg}-{ver_ref}-x86_64-unknown-linux-gnu.tar.gz"
    arm_src = f"{pkg}-{ver_ref}-aarch64.tar.gz::${{_dl}}/{pkg}-{ver_ref}-aarch64-unknown-linux-gnu.tar.gz"
    if dl == "" or x86_asset == "" or arm_asset == "":
        raise AssertionError("unreachable")

    return (
        f"# Maintainer: {config['maintainer']}\n"
        f"pkgname={pkgname}\n"
        f"pkgver={pkgver}\n"
        f"{upstream_var}"
        "pkgrel=1\n"
        f'pkgdesc="{config["summary"]}"\n'
        "arch=('x86_64' 'aarch64')\n"
        f'url="{config["homepage"]}"\n'
        f"license=({licenses})\n"
        "depends=('glibc')\n"
        f"{extra_meta}"
        "options=('!strip' '!debug')\n"
        f'_dl="{dl_template}"\n'
        f'source_x86_64=("{x86_src}")\n'
        f'source_aarch64=("{arm_src}")\n'
        f'noextract=("{pkg}-{ver_ref}-x86_64.tar.gz" "{pkg}-{ver_ref}-aarch64.tar.gz")\n'
        f"sha256sums_x86_64=('{sha_x86_64}')\n"
        f"sha256sums_aarch64=('{sha_aarch64}')\n"
        "\n"
        "package() {\n"
        f'  local _stage="${{srcdir}}/extract-${{CARCH}}"\n'
        '  local _root="${_stage}/' + f'{pkg}-{ver_ref}-${{CARCH}}-unknown-linux-gnu"\n'
        '  rm -rf "${_stage}"\n'
        '  mkdir -p "${_stage}"\n'
        f'  bsdtar --no-same-owner -xf "${{srcdir}}/{pkg}-{ver_ref}-${{CARCH}}.tar.gz" -C "${{_stage}}"\n'
        f'  install -Dm755 "${{_root}}/{binary}" "${{pkgdir}}/usr/bin/{binary}"\n'
        f'  install -Dm644 "${{_root}}/LICENSE-MIT" "${{pkgdir}}/usr/share/licenses/${{pkgname}}/LICENSE-MIT"\n'
        f'  install -Dm644 "${{_root}}/LICENSE-APACHE" "${{pkgdir}}/usr/share/licenses/${{pkgname}}/LICENSE-APACHE"\n'
        f'  install -Dm644 "${{_root}}/README.md" "${{pkgdir}}/usr/share/doc/${{pkgname}}/README.md"\n'
        f'  install -Dm644 "${{_root}}/THIRD_PARTY_LICENSES" "${{pkgdir}}/usr/share/doc/${{pkgname}}/THIRD_PARTY_LICENSES"\n'
        "}\n"
    )


def render_aur_srcinfo(
    config: dict,
    *,
    pkgname: str,
    version: str,
    tag: str,
    repo: str,
    sha_x86_64: str,
    sha_aarch64: str,
) -> str:
    pkg = config["package_name"]
    pkgver = arch_pkgver(version)
    dl = f"https://github.com/{repo}/releases/download/{tag}"
    lines = [
        f"pkgbase = {pkgname}",
        f"\tpkgdesc = {config['summary']}",
        f"\tpkgver = {pkgver}",
        "\tpkgrel = 1",
        f"\turl = {config['homepage']}",
        "\tarch = x86_64",
        "\tarch = aarch64",
    ]
    for lic in config["arch_licenses"]:
        lines.append(f"\tlicense = {lic}")
    lines.extend(
        [
            "\tdepends = glibc",
            f"\tprovides = {pkg}",
            f"\tconflicts = {pkg}",
            f"\tnoextract = {pkg}-{version}-x86_64.tar.gz",
            f"\tnoextract = {pkg}-{version}-aarch64.tar.gz",
            "\toptions = !strip",
            "\toptions = !debug",
            f"\tsource_x86_64 = {pkg}-{version}-x86_64.tar.gz::{dl}/{pkg}-{version}-x86_64-unknown-linux-gnu.tar.gz",
            f"\tsha256sums_x86_64 = {sha_x86_64}",
            f"\tsource_aarch64 = {pkg}-{version}-aarch64.tar.gz::{dl}/{pkg}-{version}-aarch64-unknown-linux-gnu.tar.gz",
            f"\tsha256sums_aarch64 = {sha_aarch64}",
            "",
            f"pkgname = {pkgname}",
        ]
    )
    return "\n".join(lines) + "\n"


def render_omarchy_package_json(config: dict, *, repo: str) -> str:
    payload = {
        "source": "local",
        "auto_merge": bool(config["omarchy"].get("auto_merge", True)),
        "release_ring": config["omarchy"].get("release_ring", "fast"),
        "upstream": {
            "watch": {
                "github": repo,
                "pattern": r"v(?P<version>[0-9]+(?:\.[0-9]+)*)",
            }
        },
    }
    return json.dumps(payload, indent=2) + "\n"


def render_homebrew_license(license_expr: str) -> str:
    """Render SPDX expression using Homebrew's Ruby license DSL."""
    if " OR " in license_expr:
        parts = [part.strip() for part in license_expr.split(" OR ") if part.strip()]
        quoted = ", ".join(json.dumps(part) for part in parts)
        return f"any_of: [{quoted}]"
    if " AND " in license_expr:
        parts = [part.strip() for part in license_expr.split(" AND ") if part.strip()]
        quoted = ", ".join(json.dumps(part) for part in parts)
        return f"all_of: [{quoted}]"
    return json.dumps(license_expr.strip())


def render_homebrew_formula(
    config: dict,
    *,
    version: str,
    tag: str,
    repo: str,
    checksums: dict[str, str],
) -> str:
    pkg = config["package_name"]
    binary = config["binary_name"]
    formula_class = config["homebrew"]["formula_class"]
    dl = f"https://github.com/{repo}/releases/download/{tag}"
    license_dsl = render_homebrew_license(config["license"])

    mac_arm = f"{pkg}-{version}-aarch64-apple-darwin.tar.gz"
    mac_x64 = f"{pkg}-{version}-x86_64-apple-darwin.tar.gz"
    lin_arm = f"{pkg}-{version}-aarch64-unknown-linux-gnu.tar.gz"
    lin_x64 = f"{pkg}-{version}-x86_64-unknown-linux-gnu.tar.gz"

    for asset in (mac_arm, mac_x64, lin_arm, lin_x64):
        if asset not in checksums:
            raise KeyError(f"Missing release asset checksum for Homebrew formula: {asset}")

    return f'''class {formula_class} < Formula
  desc "{config["summary"]}"
  homepage "{config["homepage"]}"
  version "{version}"
  license {license_dsl}

  on_macos do
    on_arm do
      url "{dl}/{mac_arm}"
      sha256 "{checksums[mac_arm]}"
    end

    on_intel do
      url "{dl}/{mac_x64}"
      sha256 "{checksums[mac_x64]}"
    end
  end

  on_linux do
    on_arm do
      url "{dl}/{lin_arm}"
      sha256 "{checksums[lin_arm]}"
    end

    on_intel do
      url "{dl}/{lin_x64}"
      sha256 "{checksums[lin_x64]}"
    end
  end

  def install
    bin.install "{binary}"
    doc.install "README.md", "THIRD_PARTY_LICENSES", "LICENSE-MIT", "LICENSE-APACHE"
  end

  test do
    assert_match version.to_s, shell_output("#{{bin}}/{binary} --version")
  end
end
'''


def render_winget_manifests(
    config: dict,
    *,
    version: str,
    tag: str,
    repo: str,
    checksums: dict[str, str],
) -> dict[str, str]:
    pkg = config["package_name"]
    binary = config["binary_name"]
    win_cfg = config["windows"]
    pkg_id = win_cfg["winget_package_identifier"]
    publisher_id, package_segment = pkg_id.split(".", 1)
    first_letter = publisher_id[0].lower()
    rel_prefix = f"manifests/{first_letter}/{publisher_id}/{package_segment}/{version}"
    dl = f"https://github.com/{repo}/releases/download/{tag}"

    arch_entries = []
    for winget_arch, rust_target in (
        ("x64", "x86_64-pc-windows-msvc"),
        ("arm64", "aarch64-pc-windows-msvc"),
    ):
        asset = f"{pkg}-{version}-{rust_target}.zip"
        if asset in checksums:
            arch_entries.append((winget_arch, asset, checksums[asset].upper()))

    if not arch_entries:
        raise KeyError(
            f"No Windows release zip checksums found for {pkg} {version}"
        )

    version_yaml = (
        "# yaml-language-server: $schema=https://aka.ms/winget-manifest.version.1.10.0.schema.json\n"
        f"PackageIdentifier: {pkg_id}\n"
        f"PackageVersion: {version}\n"
        "DefaultLocale: en-US\n"
        "ManifestType: version\n"
        "ManifestVersion: 1.10.0\n"
    )

    installer_lines = [
        "# yaml-language-server: $schema=https://aka.ms/winget-manifest.installer.1.10.0.schema.json",
        f"PackageIdentifier: {pkg_id}",
        f"PackageVersion: {version}",
        "InstallerType: zip",
        "NestedInstallerType: portable",
        "NestedInstallerFiles:",
        f"  - RelativeFilePath: {binary}.exe",
        f"    PortableCommandAlias: {binary}",
        "Installers:",
    ]
    for winget_arch, asset, sha_upper in arch_entries:
        installer_lines.extend(
            [
                f"  - Architecture: {winget_arch}",
                f"    InstallerUrl: {dl}/{asset}",
                f"    InstallerSha256: {sha_upper}",
            ]
        )
    installer_lines.extend(
        [
            "ManifestType: installer",
            "ManifestVersion: 1.10.0",
        ]
    )
    installer_yaml = "\n".join(installer_lines) + "\n"

    tags_lines = "\n".join(f"  - {tag_item}" for tag_item in win_cfg["winget_tags"])
    locale_yaml = (
        "# yaml-language-server: $schema=https://aka.ms/winget-manifest.defaultLocale.1.10.0.schema.json\n"
        f"PackageIdentifier: {pkg_id}\n"
        f"PackageVersion: {version}\n"
        "PackageLocale: en-US\n"
        f"Publisher: {yaml_quote(config['publisher'])}\n"
        f"PublisherUrl: {config['homepage']}\n"
        f"PublisherSupportUrl: {config['homepage']}/issues\n"
        f"PackageName: {yaml_quote(config['display_name'])}\n"
        f"PackageUrl: {config['homepage']}\n"
        f"License: {config['license']}\n"
        f"LicenseUrl: {config['homepage']}/blob/{tag}/LICENSE-MIT\n"
        f"ShortDescription: {yaml_quote(config['summary'])}\n"
        f"Description: {yaml_quote(config['description'])}\n"
        f"Moniker: {win_cfg['winget_moniker']}\n"
        "Tags:\n"
        f"{tags_lines}\n"
        f"ReleaseNotesUrl: https://github.com/{repo}/releases/tag/{tag}\n"
        "ManifestType: defaultLocale\n"
        "ManifestVersion: 1.10.0\n"
    )

    return {
        f"{rel_prefix}/{pkg_id}.yaml": version_yaml,
        f"{rel_prefix}/{pkg_id}.installer.yaml": installer_yaml,
        f"{rel_prefix}/{pkg_id}.locale.en-US.yaml": locale_yaml,
    }


def generate_all(
    config: dict,
    *,
    version: str,
    tag: str,
    repo: str,
    checksums: dict[str, str],
    out_dir: Path,
    only: set[str] | None = None,
) -> list[Path]:
    selected = only or {"omarchy", "aur", "homebrew", "winget"}
    pkg = config["package_name"]
    written: list[Path] = []

    def write_rel(rel_path: str, content: str) -> None:
        dest = out_dir / rel_path
        dest.parent.mkdir(parents=True, exist_ok=True)
        dest.write_text(content, encoding="utf-8")
        written.append(dest)

    lin_x64 = f"{pkg}-{version}-x86_64-unknown-linux-gnu.tar.gz"
    lin_arm = f"{pkg}-{version}-aarch64-unknown-linux-gnu.tar.gz"

    if "omarchy" in selected:
        for asset in (lin_x64, lin_arm):
            if asset not in checksums:
                raise KeyError(f"Missing Linux tarball checksum for Omarchy PKGBUILD: {asset}")
        write_rel(
            f"omarchy/pkgbuilds/{pkg}/PKGBUILD",
            render_arch_pkgbuild(
                config,
                pkgname=pkg,
                version=version,
                tag=tag,
                repo=repo,
                sha_x86_64=checksums[lin_x64],
                sha_aarch64=checksums[lin_arm],
                is_aur_bin=False,
            ),
        )
        write_rel(
            f"omarchy/pkgbuilds/{pkg}/.omarchy/package.json",
            render_omarchy_package_json(config, repo=repo),
        )

    if "aur" in selected:
        for asset in (lin_x64, lin_arm):
            if asset not in checksums:
                raise KeyError(f"Missing Linux tarball checksum for AUR PKGBUILD: {asset}")
        aur_name = f"{pkg}-bin"
        write_rel(
            f"aur/{aur_name}/PKGBUILD",
            render_arch_pkgbuild(
                config,
                pkgname=aur_name,
                version=version,
                tag=tag,
                repo=repo,
                sha_x86_64=checksums[lin_x64],
                sha_aarch64=checksums[lin_arm],
                is_aur_bin=True,
            ),
        )
        write_rel(
            f"aur/{aur_name}/.SRCINFO",
            render_aur_srcinfo(
                config,
                pkgname=aur_name,
                version=version,
                tag=tag,
                repo=repo,
                sha_x86_64=checksums[lin_x64],
                sha_aarch64=checksums[lin_arm],
            ),
        )

    if "homebrew" in selected:
        write_rel(
            f"homebrew/Formula/{pkg}.rb",
            render_homebrew_formula(
                config,
                version=version,
                tag=tag,
                repo=repo,
                checksums=checksums,
            ),
        )

    if "winget" in selected:
        for rel_path, content in render_winget_manifests(
            config,
            version=version,
            tag=tag,
            repo=repo,
            checksums=checksums,
        ).items():
            write_rel(f"winget/{rel_path}", content)

    return written


def parse_args(argv: list[str] | None = None) -> argparse.Namespace:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--config", type=Path, default=DEFAULT_CONFIG)
    parser.add_argument("--checksums", type=Path, required=True)
    parser.add_argument("--version", required=True, help="SemVer version (without leading v)")
    parser.add_argument("--tag", default=None, help="Release tag (default: v<version>)")
    parser.add_argument("--repo", default=None, help="GitHub repository override (owner/name)")
    parser.add_argument("--out-dir", type=Path, required=True)
    parser.add_argument(
        "--only",
        nargs="+",
        choices=("omarchy", "aur", "homebrew", "winget"),
        default=None,
        help="Generate only the selected package-manager manifests",
    )
    return parser.parse_args(argv)


def main(argv: list[str] | None = None) -> int:
    args = parse_args(argv)
    config = load_config(args.config)
    checksums = parse_checksums(args.checksums)
    tag = args.tag or f"v{args.version}"
    repo = args.repo or config["repository"]
    written = generate_all(
        config,
        version=args.version,
        tag=tag,
        repo=repo,
        checksums=checksums,
        out_dir=args.out_dir,
        only=set(args.only) if args.only else None,
    )
    for path in written:
        print(path.relative_to(args.out_dir))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
