#!/usr/bin/env python3
"""Run rgit's locked dependency audit or generate its third-party notices."""

import argparse
import hashlib
import os
from pathlib import Path
import platform
import re
import runpy
import subprocess
import sys
import tempfile
import tomllib

ROOT = Path(__file__).resolve().parents[1]
TOOLS = ROOT / ".local" / "license-tools"
# Both Cargo.lock files pin huntharo/spdx at 5fa04540eb0284a3b7502f1998d1b3746d40f847.
# The same versions from crates.io do not identify these builds.
PINS = {
    "cargo-about": ("0.9.3", "8777176246e3462a9008b693a5758fb2368cc3ca", ["--features", "cli"]),
    "cargo-deny": ("0.22.3", "112307bfd6832d5a2c2758db0b909ad9a6c9afd1", []),
}
OS_ALIASES = {
    "darwin": "macos",
    "linux": "linux",
    "win32": "windows",
    "windows": "windows",
}
ARCH_ALIASES = {
    "amd64": "x64",
    "x86_64": "x64",
    "x64": "x64",
    "aarch64": "arm64",
    "arm64": "arm64",
    "i386": "x86",
    "i686": "x86",
    "x86": "x86",
}


def _platform_token(value, aliases, fallback):
    token = re.sub(r"[^a-z0-9_]+", "-", value.strip().lower()).strip("-")
    if not token:
        return fallback
    return aliases.get(token, token)


def host_platform():
    # Match the CI cache key's OS and architecture dimensions so a checkout
    # shared across hosts never reuses an executable built for another host.
    os_name = _platform_token(platform.system() or sys.platform, OS_ALIASES, "unknown-os")
    arch = _platform_token(platform.machine(), ARCH_ALIASES, "unknown-arch")
    return f"{os_name}-{arch}"


def tool_env():
    # Reuse the shard runner's local CPU grants and explicit overrides. Bound
    # the tools in CI too, where the runner normally leaves parallelism unset.
    shard = runpy.run_path(str(ROOT / "scripts/run-ci-shard.py"))
    env = shard["subprocess_env"]()
    env.update(shard["budget_env_overrides"](min(4, os.cpu_count() or 1), env))
    return env


def executable(binary):
    return not binary.is_symlink() and binary.is_file() and os.access(binary, os.X_OK)


def receipt(binary, package, host):
    with binary.open("rb") as stream:
        digest = hashlib.file_digest(stream, "sha256").hexdigest()
    return f"{package}\n{host}\n{digest}\n".encode()


def tool(name, env):
    version, rev, features = PINS[name]
    url = f"https://github.com/huntharo/{name}.git"
    package = f"{name} {version} (git+{url}?rev={rev}#{rev})"
    host = host_platform()
    # Keep each host platform and revision isolated so another host or an older
    # invocation cannot satisfy or overwrite a verified binary path.
    cache = TOOLS / host / rev
    binary = cache / (name + (".exe" if os.name == "nt" else ""))
    stamp = cache / f"{name}.receipt"
    if (
        executable(binary)
        and not stamp.is_symlink()
        and stamp.is_file()
        and stamp.read_bytes() == receipt(binary, package, host)
    ):
        return binary

    # A fresh install root prevents a stale binary or Cargo record from
    # satisfying this check. Keep build products out of both CI caches.
    TOOLS.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(dir=TOOLS) as directory:
        install = Path(directory)
        subprocess.run(
            ["cargo", "install", "--locked", "--git", url, "--rev", rev,
             "--root", install, "--target-dir", ROOT / ".local/license-build" / host / "target",
             "--bin", name, *features, name],
            cwd=ROOT, env=env, stdout=sys.stderr, check=True,
        )
        built = install / "bin" / binary.name
        if not executable(built):
            sys.exit(f"Cargo did not produce {binary.name}")
        with (install / ".crates.toml").open("rb") as stream:
            bins = tomllib.load(stream).get("v1", {}).get(package)
        if bins != [binary.name]:
            sys.exit(f"Cargo did not install the expected {package}")
        new_stamp = install / stamp.name
        new_stamp.write_bytes(receipt(built, package, host))
        cache.mkdir(parents=True, exist_ok=True)
        built.replace(binary)
        new_stamp.replace(stamp)
    return binary


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "command", choices=["deny", "about", "update-notices"],
        help="audit dependencies, print notices, or replace THIRD_PARTY_LICENSES",
    )
    args = parser.parse_args(argv)
    env = tool_env()
    if args.command == "deny":
        command = [tool("cargo-deny", env), "--locked", "check"]
    else:
        command = [tool("cargo-about", env), "generate", "--locked", "--fail", "licenses/about.hbs"]
    if args.command == "update-notices":
        with tempfile.TemporaryDirectory(dir=TOOLS) as directory:
            notice = Path(directory) / "THIRD_PARTY_LICENSES"
            with notice.open("wb") as stream:
                subprocess.run(command, cwd=ROOT, env=env, stdout=stream, check=True)
            notice.replace(ROOT / notice.name)
    else:
        subprocess.run(command, cwd=ROOT, env=env, check=True)


if __name__ == "__main__":
    try:
        main()
    except subprocess.CalledProcessError as error:
        sys.exit(error.returncode)
