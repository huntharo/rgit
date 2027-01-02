#!/usr/bin/env python3
"""Build Linux release archives (.tar.gz, .deb, .rpm, .pkg.tar.zst).

Reads single-source package metadata from packaging/release-config.json,
produces a deterministic root-owned portable .tar.gz archive, and invokes
pinned nFPM (verified by SHA-256) to emit native Debian, Fedora/RPM, and
Arch/Omarchy pacman packages for x86_64 and aarch64.
"""

from __future__ import annotations

import argparse
import gzip
import hashlib
import json
import os
from pathlib import Path
import platform
import re
import shutil
import stat
import subprocess
import tarfile
import tempfile
import urllib.request


ROOT = Path(__file__).resolve().parents[2]
DEFAULT_CONFIG = ROOT / "packaging/release-config.json"

TARGET_ARCH_MAP = {
    "x86_64-unknown-linux-gnu": {
        "nfpm_arch": "amd64",
        "deb_arch": "amd64",
        "rpm_arch": "x86_64",
        "archlinux_arch": "x86_64",
    },
    "aarch64-unknown-linux-gnu": {
        "nfpm_arch": "arm64",
        "deb_arch": "arm64",
        "rpm_arch": "aarch64",
        "archlinux_arch": "aarch64",
    },
}

HOST_NFPM_ARCH = {
    "x86_64": ("x86_64", "x86_64"),
    "amd64": ("x86_64", "x86_64"),
    "aarch64": ("aarch64", "arm64"),
    "arm64": ("aarch64", "arm64"),
}

SEMVER_RE = re.compile(
    r"^(?P<core>[0-9]+\.[0-9]+\.[0-9]+)(?:-(?P<pre>[0-9A-Za-z.-]+))?(?:\+[0-9A-Za-z.-]+)?$"
)


def load_config(path: Path) -> dict:
    return json.loads(path.read_text(encoding="utf-8"))


def split_semver(version: str) -> tuple[str, str]:
    """Return (core_version, prerelease) after validating SemVer syntax."""
    match = SEMVER_RE.match(version)
    if not match:
        raise ValueError(f"Invalid SemVer version: {version!r}")
    return match.group("core"), match.group("pre") or ""


def yaml_quote(value: str) -> str:
    return json.dumps(value, ensure_ascii=False)


def render_nfpm_config(
    config: dict,
    *,
    version: str,
    target: str,
    binary_path: Path,
    repo_root: Path,
) -> str:
    if target not in TARGET_ARCH_MAP:
        raise ValueError(f"Unsupported Linux target: {target!r}")
    arch = TARGET_ARCH_MAP[target]
    core_version, prerelease = split_semver(version)

    pkg = config["package_name"]
    binary = config["binary_name"]
    maintainer = config["maintainer"]
    vendor = config["vendor"]
    homepage = config["homepage"]
    license_expr = config["license"]
    summary = config["summary"]
    description = config["description"]

    lines = [
        f"name: {yaml_quote(pkg)}",
        f"arch: {yaml_quote(arch['nfpm_arch'])}",
        'platform: "linux"',
        f"version: {yaml_quote(core_version)}",
        'version_schema: "semver"',
        'release: "1"',
    ]
    if prerelease:
        lines.append(f"prerelease: {yaml_quote(prerelease)}")
    lines.extend(
        [
            'section: "vcs"',
            'priority: "optional"',
            f"maintainer: {yaml_quote(maintainer)}",
            f"vendor: {yaml_quote(vendor)}",
            f"homepage: {yaml_quote(homepage)}",
            f"license: {yaml_quote(license_expr)}",
            f"description: {yaml_quote(description)}",
            "contents:",
            f"  - src: {yaml_quote(str(binary_path.resolve()))}",
            f"    dst: {yaml_quote(f'/usr/bin/{binary}')}",
            "    file_info:",
            "      mode: 0755",
            '      owner: "root"',
            '      group: "root"',
            f"  - src: {yaml_quote(str((repo_root / 'README.md').resolve()))}",
            f"    dst: {yaml_quote(f'/usr/share/doc/{pkg}/README.md')}",
            "    file_info:",
            "      mode: 0644",
            '      owner: "root"',
            '      group: "root"',
            f"  - src: {yaml_quote(str((repo_root / 'THIRD_PARTY_LICENSES').resolve()))}",
            f"    dst: {yaml_quote(f'/usr/share/doc/{pkg}/THIRD_PARTY_LICENSES')}",
            "    file_info:",
            "      mode: 0644",
            '      owner: "root"',
            '      group: "root"',
            f"  - src: {yaml_quote(str((repo_root / 'LICENSE-MIT').resolve()))}",
            f"    dst: {yaml_quote(f'/usr/share/licenses/{pkg}/LICENSE-MIT')}",
            "    file_info:",
            "      mode: 0644",
            '      owner: "root"',
            '      group: "root"',
            f"  - src: {yaml_quote(str((repo_root / 'LICENSE-APACHE').resolve()))}",
            f"    dst: {yaml_quote(f'/usr/share/licenses/{pkg}/LICENSE-APACHE')}",
            "    file_info:",
            "      mode: 0644",
            '      owner: "root"',
            '      group: "root"',
            "rpm:",
            f"  summary: {yaml_quote(summary)}",
            '  group: "Development/Tools"',
            "archlinux:",
            f"  packager: {yaml_quote(maintainer)}",
            "overrides:",
            "  deb:",
            "    depends:",
            "      - libc6 (>= 2.35)",
            "  rpm:",
            "    depends:",
            "      - glibc",
            "  archlinux:",
            "    depends:",
            "      - glibc",
        ]
    )
    return "\n".join(lines) + "\n"


def sha256_file(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as handle:
        for chunk in iter(lambda: handle.read(65536), b""):
            digest.update(chunk)
    return digest.hexdigest()


def extract_verified_nfpm_from_tarball(
    tarball_path: Path, expected_tarball_sha256: str, nfpm_bin: Path
) -> Path:
    actual_sha256 = sha256_file(tarball_path)
    if actual_sha256 != expected_tarball_sha256:
        raise RuntimeError(
            f"nFPM SHA-256 mismatch for {tarball_path.name}: expected {expected_tarball_sha256}, got {actual_sha256}"
        )
    with tarfile.open(tarball_path, "r:gz") as archive:
        member = archive.getmember("nfpm")
        extracted = archive.extractfile(member)
        if extracted is None:
            raise RuntimeError(f"{tarball_path.name} does not contain an executable nfpm entry")
        expected_bytes = extracted.read()
    expected_bin_sha256 = hashlib.sha256(expected_bytes).hexdigest()
    if nfpm_bin.is_file() and sha256_file(nfpm_bin) == expected_bin_sha256:
        return nfpm_bin
    nfpm_bin.parent.mkdir(parents=True, exist_ok=True)
    tmp_bin = nfpm_bin.with_suffix(".tmp")
    tmp_bin.write_bytes(expected_bytes)
    tmp_bin.chmod(0o755)
    tmp_bin.replace(nfpm_bin)
    return nfpm_bin


def ensure_pinned_nfpm(config: dict, cache_dir: Path) -> Path:
    """Download and SHA-256 verify the pinned Linux nFPM release binary."""
    if platform.system() != "Linux":
        raise RuntimeError(
            "Automatic nFPM download is supported on Linux hosts; pass --nfpm-bin or --skip-nfpm."
        )
    machine = platform.machine().lower()
    if machine not in HOST_NFPM_ARCH:
        raise RuntimeError(f"Unsupported host architecture for nFPM: {machine!r}")
    config_arch_key, release_arch = HOST_NFPM_ARCH[machine]

    nfpm_cfg = config["nfpm"]
    version = nfpm_cfg["version"]
    expected_sha256 = nfpm_cfg["sha256"][config_arch_key].lower()

    install_dir = cache_dir / f"nfpm-{version}-{release_arch}"
    tarball_name = f"nfpm_{version}_Linux_{release_arch}.tar.gz"
    cached_tarball = install_dir / tarball_name
    nfpm_bin = install_dir / "nfpm"

    if cached_tarball.is_file():
        return extract_verified_nfpm_from_tarball(cached_tarball, expected_sha256, nfpm_bin)

    url = f"https://github.com/goreleaser/nfpm/releases/download/v{version}/{tarball_name}"
    install_dir.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(prefix="nfpm-dl-") as tmp:
        downloaded = Path(tmp) / tarball_name
        urllib.request.urlretrieve(url, downloaded)
        actual_sha256 = sha256_file(downloaded)
        if actual_sha256 != expected_sha256:
            raise RuntimeError(
                f"nFPM SHA-256 mismatch for {tarball_name}: expected {expected_sha256}, got {actual_sha256}"
            )
        shutil.copy2(downloaded, cached_tarball)
    return extract_verified_nfpm_from_tarball(cached_tarball, expected_sha256, nfpm_bin)


def build_tarball(
    config: dict,
    *,
    version: str,
    target: str,
    binary_path: Path,
    repo_root: Path,
    out_dir: Path,
) -> Path:
    """Create a deterministic, root-owned portable .tar.gz archive."""
    pkg = config["package_name"]
    binary = config["binary_name"]
    stem = f"{pkg}-{version}-{target}"
    tarball_path = out_dir / f"{stem}.tar.gz"
    entries = [
        (binary_path, f"{stem}/{binary}", 0o755),
        (repo_root / "README.md", f"{stem}/README.md", 0o644),
        (repo_root / "LICENSE-MIT", f"{stem}/LICENSE-MIT", 0o644),
        (repo_root / "LICENSE-APACHE", f"{stem}/LICENSE-APACHE", 0o644),
        (repo_root / "THIRD_PARTY_LICENSES", f"{stem}/THIRD_PARTY_LICENSES", 0o644),
    ]
    for src, _, _ in entries:
        if not src.is_file():
            raise FileNotFoundError(f"Required package input missing: {src}")

    with tarball_path.open("wb") as raw_out:
        with gzip.GzipFile(filename="", mode="wb", fileobj=raw_out, mtime=0) as gz_out:
            with tarfile.open(fileobj=gz_out, mode="w", format=tarfile.GNU_FORMAT) as archive:
                dir_info = tarfile.TarInfo(name=stem)
                dir_info.type = tarfile.DIRTYPE
                dir_info.mode = 0o755
                dir_info.uid = 0
                dir_info.gid = 0
                dir_info.uname = "root"
                dir_info.gname = "root"
                dir_info.mtime = 0
                archive.addfile(dir_info)

                for src, arcname, mode in entries:
                    info = tarfile.TarInfo(name=arcname)
                    info.size = src.stat().st_size
                    info.mode = mode
                    info.uid = 0
                    info.gid = 0
                    info.uname = "root"
                    info.gname = "root"
                    info.mtime = 0
                    with src.open("rb") as stream:
                        archive.addfile(info, fileobj=stream)
    return tarball_path


def expected_native_filenames(pkg: str, version: str, target: str) -> dict[str, str]:
    arch = TARGET_ARCH_MAP[target]
    core_version, prerelease = split_semver(version)
    deb_ver = f"{core_version}~{prerelease}" if prerelease else core_version
    rpm_ver = f"{core_version}~{prerelease}" if prerelease else core_version
    arch_ver = (
        f"{core_version}{re.sub(r'[^0-9A-Za-z._]', '', prerelease)}"
        if prerelease
        else core_version
    )
    return {
        "deb": f"{pkg}_{deb_ver}-1_{arch['deb_arch']}.deb",
        "rpm": f"{pkg}-{rpm_ver}-1.{arch['rpm_arch']}.rpm",
        "archlinux": f"{pkg}-{arch_ver}-1-{arch['archlinux_arch']}.pkg.tar.zst",
    }


def build_native_packages(
    config: dict,
    *,
    version: str,
    target: str,
    binary_path: Path,
    repo_root: Path,
    out_dir: Path,
    nfpm_bin: Path,
) -> list[Path]:
    pkg = config["package_name"]
    nfpm_yaml = render_nfpm_config(
        config,
        version=version,
        target=target,
        binary_path=binary_path,
        repo_root=repo_root,
    )
    filenames = expected_native_filenames(pkg, version, target)
    outputs: list[Path] = []
    with tempfile.TemporaryDirectory(prefix="nfpm-build-") as tmp:
        cfg_file = Path(tmp) / "nfpm.yaml"
        cfg_file.write_text(nfpm_yaml, encoding="utf-8")
        for packager, filename in filenames.items():
            target_path = out_dir / filename
            subprocess.run(
                [
                    str(nfpm_bin),
                    "package",
                    "--config",
                    str(cfg_file),
                    "--packager",
                    packager,
                    "--target",
                    str(target_path),
                ],
                check=True,
            )
            if not target_path.is_file() or target_path.stat().st_size == 0:
                raise RuntimeError(f"nFPM did not produce {target_path}")
            outputs.append(target_path)
    return outputs


def parse_args(argv: list[str] | None = None) -> argparse.Namespace:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--config", type=Path, default=DEFAULT_CONFIG)
    parser.add_argument("--repo-root", type=Path, default=ROOT)
    parser.add_argument("--binary", type=Path, required=True)
    parser.add_argument("--target", choices=sorted(TARGET_ARCH_MAP), required=True)
    parser.add_argument("--version", required=True, help="SemVer release version (without leading v)")
    parser.add_argument("--out-dir", type=Path, required=True)
    parser.add_argument("--nfpm-bin", type=Path, default=None)
    parser.add_argument(
        "--nfpm-cache-dir",
        type=Path,
        default=Path(os.environ.get("RUNNER_TEMP", tempfile.gettempdir())) / "rgit-nfpm-cache",
    )
    parser.add_argument("--skip-nfpm", action="store_true")
    return parser.parse_args(argv)


def main(argv: list[str] | None = None) -> int:
    args = parse_args(argv)
    config = load_config(args.config)
    args.out_dir.mkdir(parents=True, exist_ok=True)

    if not args.binary.is_file():
        raise SystemExit(f"Release binary not found: {args.binary}")
    # Ensure the binary carries execute permission before archiving.
    mode = args.binary.stat().st_mode
    if not (mode & stat.S_IXUSR):
        args.binary.chmod(mode | 0o755)

    outputs = [
        build_tarball(
            config,
            version=args.version,
            target=args.target,
            binary_path=args.binary,
            repo_root=args.repo_root,
            out_dir=args.out_dir,
        )
    ]

    if not args.skip_nfpm:
        nfpm_bin = args.nfpm_bin if args.nfpm_bin is not None else ensure_pinned_nfpm(config, args.nfpm_cache_dir)
        outputs.extend(
            build_native_packages(
                config,
                version=args.version,
                target=args.target,
                binary_path=args.binary,
                repo_root=args.repo_root,
                out_dir=args.out_dir,
                nfpm_bin=nfpm_bin,
            )
        )

    for path in outputs:
        print(f"{sha256_file(path)}  {path.name}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
