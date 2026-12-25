#!/usr/bin/env python3
"""Run one CI shard or scoped native/targeted slice of the locked workspace tests."""

import argparse
import json
import math
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import time
import unittest
from unittest.mock import patch

ROOT = Path(__file__).resolve().parents[1]
CARGO = ["cargo", "+1.100.1"]
CLI_SUITE = [*CARGO, "test", "-p", "rgit-cli", "--test", "cli_suite", "--locked", "--"]
CLI_EXACT = [*CLI_SUITE, "--exact", "--nocapture"]
# Use `--workspace` for `core_suite` so `rgit-cli`'s dev-dependency on
# `rgit-core/failpoints` stays unified across all commands and avoids rebuilding
# `rgit-core` without `failpoints`.
CORE_SUITE = [*CARGO, "test", "--workspace", "--test", "core_suite", "--locked", "--"]
CORE_EXACT = [*CORE_SUITE, "--exact", "--nocapture"]
# Leave headroom for Cargo replacing its prefix with the path to the test binary
# (safe within the 8192 UTF-16 code unit Windows command-line limit).
MAX_UNITS = 7800
# Slowest single Windows test; start it on wave 1 of the final full shard while
# keeping every shard balanced within +/- 1 test.
LONG_TEST = "merge_strategies_and_power_cmds::merge_strategies_and_options_match_c_git"
DEFAULT_LOCAL_CPU_BUDGET = 4
BUDGET_ENV_KEYS = (
    "CARGO_BUILD_JOBS",
    "RUST_TEST_THREADS",
    "RAYON_NUM_THREADS",
    "TOKIO_WORKER_THREADS",
)

# Focused Darwin-native CLI modules: APFS/COW/mmap/hardening/lock/fsmonitor/smoke.
# Additionally, any test in any module matching MACOS_NATIVE_TOKENS is included
# automatically so new APFS live/final-unmap write gates (PWR-174) are always covered.
MACOS_NATIVE_MODULES = frozenset({
    "apfs_generation_cache",
    "apfs_mmap_detection",
    "cgit_disk_lock_interop",
    "conformance",
    "cow_lfs_filter_sharing",
    "cow_multivolume_donors",
    "cow_reflink_worktree",
    "cow_sampled_repair",
    "daily_workflows",
    "fs_hardening",
    "fsmonitor",
    "in_process_runner",
    "lifecycle_write_gates",
    "submodules_fs_security_p0_matrix",
})
MACOS_NATIVE_TOKENS = (
    "apfs",
    "macos",
    "unmap",
    "mapped",
    "cow_",
    "reflink",
    "native_shared_mmap",
    "native_path_bytes",
)

# Focused Windows-native CLI modules: NTFS/locks/CRLF/hardening/fsmonitor/trust/smoke.
WINDOWS_NATIVE_MODULES = frozenset({
    "cgit_disk_lock_interop",
    "conformance",
    "daily_workflows",
    "eol_encoding_fuzz_matrix",
    "fs_hardening",
    "fsmonitor",
    "in_process_runner",
    "lifecycle_bare_init",
    "lifecycle_concurrency",
    "status_trust",
    "submodules_fs_security_p0_matrix",
})
WINDOWS_NATIVE_TOKENS = (
    "windows",
    "ntfs",
    "crlf",
    "symlink",
    "case_insensitive",
    "backslash",
    "drive_letter",
    "dos_",
)


def is_ci(env):
    value = str(env.get("CI", "")).strip().lower()
    return bool(value and value not in {"0", "false"})


def parse_positive_int(value):
    if isinstance(value, bool):
        return None
    if isinstance(value, int):
        return value if value >= 1 else None
    if isinstance(value, str):
        trimmed = value.strip()
        if trimmed and trimmed.isascii() and trimmed.isdigit() and not trimmed.startswith("0"):
            return int(trimmed)
    return None


def resolve_pwragent_root(env):
    explicit = str(env.get("PWRAGENT_HOME", "")).strip()
    if explicit:
        return Path(explicit).resolve()
    return Path.home() / ".pwragent"


def normalize_directory(directory):
    return os.path.normcase(os.path.realpath(os.path.abspath(os.fspath(directory))))


def directory_match_depth(cwd_normalized, grant_dir_normalized):
    try:
        relative = os.path.relpath(cwd_normalized, grant_dir_normalized)
    except ValueError:
        return None
    if relative == ".":
        return len(grant_dir_normalized)
    if relative == ".." or relative.startswith(".." + os.sep) or os.path.isabs(relative):
        return None
    return len(grant_dir_normalized)


def read_active_budget_grants(budget_dir, now_ms):
    try:
        entries = sorted(Path(budget_dir).iterdir(), key=lambda path: path.name)
    except OSError:
        return []
    active = []
    for path in entries:
        if not path.name.endswith(".json"):
            continue
        try:
            parsed = json.loads(path.read_text(encoding="utf-8"))
        except (OSError, ValueError):
            continue
        if (
            not isinstance(parsed, dict)
            or isinstance(parsed.get("version"), bool)
            or parsed.get("version") != 1
            or not isinstance(parsed.get("grants"), list)
        ):
            continue
        for grant in parsed["grants"]:
            if not isinstance(grant, dict):
                continue
            units = parse_positive_int(grant.get("units"))
            deadline_at = grant.get("deadlineAt")
            if (
                units is None
                or isinstance(deadline_at, bool)
                or not isinstance(deadline_at, (int, float))
                or not math.isfinite(deadline_at)
                or deadline_at <= now_ms
            ):
                continue
            directories = grant.get("directories")
            active.append({
                "allocation_id": grant.get("allocationId") if isinstance(grant.get("allocationId"), str) else "",
                "units": units,
                "deadline_at": deadline_at,
                "backend": grant.get("backend") if isinstance(grant.get("backend"), str) else "",
                "thread_id": grant.get("threadId") if isinstance(grant.get("threadId"), str) else "",
                "directories": [
                    entry for entry in directories
                    if isinstance(entry, str) and entry.strip()
                ] if isinstance(directories, list) else [],
            })
    return active


def select_limiting_grant(grants):
    return min(grants, key=lambda grant: (grant["units"], grant["deadline_at"], grant["allocation_id"]))


def resolve_local_cpu_budget(
    cwd=ROOT,
    env=None,
    now_ms=None,
    budget_dir=None,
    fallback=DEFAULT_LOCAL_CPU_BUDGET,
    host_cpus=None,
):
    env = os.environ if env is None else env
    if is_ci(env):
        return None

    explicit = parse_positive_int(env.get("PWRAGENT_CPU_BUDGET"))
    if explicit is not None:
        return explicit

    now_ms = int(time.time() * 1000) if now_ms is None else now_ms
    directory = (
        Path(budget_dir)
        if budget_dir is not None
        else resolve_pwragent_root(env) / "runtime" / "machine-cpu-budgets"
    )
    grants = read_active_budget_grants(directory, now_ms)
    if grants:
        thread_id = str(env.get("PWRAGENT_THREAD_ID", "")).strip()
        backend = str(env.get("PWRAGENT_BACKEND", "")).strip()
        if thread_id:
            matched = [
                grant for grant in grants
                if grant["thread_id"] == thread_id and (not backend or grant["backend"] == backend)
            ]
            if matched:
                return select_limiting_grant(matched)["units"]
        else:
            normalized_cwd = normalize_directory(cwd)
            best_depth = -1
            best_matches = []
            for grant in grants:
                grant_best = -1
                for candidate in grant["directories"]:
                    depth = directory_match_depth(normalized_cwd, normalize_directory(candidate))
                    if depth is not None and depth > grant_best:
                        grant_best = depth
                if grant_best < 0:
                    continue
                if grant_best > best_depth:
                    best_depth = grant_best
                    best_matches = [grant]
                elif grant_best == best_depth:
                    best_matches.append(grant)
            if best_matches:
                return select_limiting_grant(best_matches)["units"]

    fallback_units = parse_positive_int(fallback)
    if fallback_units is not None:
        cpus = max(1, (os.cpu_count() or 1) if host_cpus is None else host_cpus)
        return min(fallback_units, cpus)
    return None


def budget_env_overrides(units, base_env):
    validated = parse_positive_int(units)
    if validated is None:
        return {}
    value = str(validated)
    return {
        key: value for key in BUDGET_ENV_KEYS
        if not str(base_env.get(key, "")).strip()
    }


def subprocess_env(cwd=ROOT, base_env=None):
    base = dict(os.environ if base_env is None else base_env)
    units = resolve_local_cpu_budget(cwd=cwd, env=base)
    base.update(budget_env_overrides(units, base))
    return base


def output(command, env=None):
    return subprocess.check_output(
        command,
        cwd=ROOT,
        env=subprocess_env(cwd=ROOT) if env is None else env,
        encoding="utf-8",
    )


def parse_list(listing):
    names = set()
    for line in listing.splitlines():
        name, _, kind = line.rpartition(": ")
        if not name or kind != "test" or name in names:
            raise ValueError(f"unexpected or duplicate libtest entry: {line!r}")
        names.add(name)
    return names


def list_runnable(suite_cmd, env=None):
    listing = [*suite_cmd, "--list", "--format=terse"]
    # Terse output doesn't mark ignored tests. Ask libtest for their names.
    all_tests = parse_list(output(listing, env=env))
    ignored = parse_list(output([*listing, "--ignored"], env=env))
    if not ignored <= all_tests or not all_tests:
        raise ValueError("empty or inconsistent test suite inventory")
    return all_tests - ignored, ignored


def select_native_cli_tests(runnable, platform, extra_modules=()):
    extras = set(extra_modules)
    if platform == "macos":
        modules, tokens = MACOS_NATIVE_MODULES, MACOS_NATIVE_TOKENS
    elif platform == "windows":
        modules, tokens = WINDOWS_NATIVE_MODULES, WINDOWS_NATIVE_TOKENS
    else:
        raise ValueError(f"native scope is only defined for macos/windows, not {platform!r}")
    selected = []
    for name in sorted(runnable):
        mod = name.split("::", 1)[0]
        lower = name.lower()
        if mod in modules or mod in extras or any(token in lower for token in tokens):
            selected.append(name)
    return selected


def is_platform_gated_cli_module(module, platform, root=ROOT):
    """Return True when `module` is conditionally compiled out on `platform`."""
    tests_dir = root / "crates" / "rgit-cli" / "tests"
    suite_rs = tests_dir / "cli_suite.rs"
    if suite_rs.is_file():
        lines = suite_rs.read_text(encoding="utf-8").splitlines()
        for idx, line in enumerate(lines):
            if line.strip() == f"mod {module};" and idx > 0:
                prev = lines[idx - 1].strip()
                if prev == "#[cfg(unix)]" and platform == "windows":
                    return True
                if prev == '#[cfg(target_os = "macos")]' and platform != "macos":
                    return True
                if prev == "#[cfg(windows)]" and platform != "windows":
                    return True
    for candidate in (
        tests_dir / f"{module}.rs",
        tests_dir / "cli_suite" / f"{module}.rs",
        tests_dir / module / "mod.rs",
    ):
        if candidate.is_file():
            head = candidate.read_text(encoding="utf-8")[:512]
            if '#![cfg(target_os = "macos")]' in head and platform != "macos":
                return True
            if "#![cfg(windows)]" in head and platform != "windows":
                return True
            if "#![cfg(unix)]" in head and platform == "windows":
                return True
    return False


def select_targeted_cli_tests(runnable, extra_modules):
    extras = set(extra_modules)
    if not extras:
        return []
    return [name for name in sorted(runnable) if name.split("::", 1)[0] in extras]


def select_non_perf_core_tests(runnable):
    """Exclude pure `*_perf` core_suite modules on native-scoped Windows PRs."""
    return [
        name for name in sorted(runnable)
        if not name.split("::", 1)[0].endswith("_perf")
    ]


def partition(names, k, n):
    ordered = sorted(names)
    if n >= 2 and LONG_TEST in ordered:
        # Keep every shard balanced within +/- 1 test while starting LONG_TEST
        # in the first batch of shard `n` alongside later tests from its share.
        rest = [name for name in ordered if name != LONG_TEST]
        if k == n:
            own = rest[n - 1::n]
            later = [name for name in own if name > LONG_TEST]
            earlier = [name for name in own if name < LONG_TEST]
            return [LONG_TEST, *later, *earlier]
        return rest[k - 1::n]
    return ordered[k - 1::n]


def command_units(command):
    return len(subprocess.list2cmdline(command).encode("utf-16-le")) // 2 + 1


def chunks(names, prefix=CLI_EXACT):
    chunk = []
    for name in names:
        if command_units([*prefix, *chunk, name]) > MAX_UNITS:
            if command_units([*prefix, name]) > MAX_UNITS:
                raise ValueError(f"test name exceeds command line budget: {name!r}")
            yield chunk
            chunk = []
        chunk.append(name)
    if chunk:
        yield chunk


def workspace_groups(env=None):
    # Select targets within --workspace so rgit-cli's dev dependencies still
    # enable rgit-core/failpoints. The CLI itself has a binary, no library.
    metadata = json.loads(
        output([*CARGO, "metadata", "--locked", "--no-deps", "--format-version=1"], env=env)
    )
    integrations = sorted(
        target["name"]
        for package in metadata["packages"]
        for target in package["targets"]
        if target["kind"] == ["test"] and target["test"]
        and (package["name"], target["name"]) != ("rgit-cli", "cli_suite")
    )
    yield ["--lib", "--bins"]
    if integrations:
        yield [arg for name in integrations for arg in ("--test", name)]
    yield ["--doc"]


def detect_platform():
    if sys.platform == "darwin":
        return "macos"
    if sys.platform.startswith("win"):
        return "windows"
    return "linux"


def execute_commands(commands, dry_run, env):
    failed = False
    for command in commands:
        print(subprocess.list2cmdline(command), flush=True)
        if not dry_run and subprocess.run(command, cwd=ROOT, env=env).returncode:
            failed = True
    return int(failed)


def run(k, n, dry_run, scope="full", platform=None, extra_modules=()):
    env = subprocess_env(cwd=ROOT)
    platform = platform or detect_platform()
    extra = tuple(m.strip() for m in extra_modules if m.strip())

    if scope == "native":
        runnable_cli, ignored_cli = list_runnable(CLI_SUITE, env=env)
        selected_cli = select_native_cli_tests(runnable_cli, platform, extra)
        if not selected_cli:
            raise ValueError(f"native {platform} CLI selection matched 0 tests")
        shard_cli = partition(selected_cli, k, n)
        print(
            f"Native {platform} shard {k}/{n}: {len(shard_cli)} of {len(selected_cli)} native CLI tests "
            f"({len(runnable_cli)} total, {len(ignored_cli)} ignored, extra={list(extra)})",
            flush=True,
        )
        commands = []
        # Distribute unit/doc tests (group 0) and core_suite (group 1) across shards
        # so multi-shard native runs (e.g. 2 balanced Windows shards) skip compiling
        # and running the other shard's suite. Cargo forbids combining `--doc` with
        # `--lib`/`--bins`.
        if 0 % n == k - 1:
            commands.extend([
                [*CARGO, "test", "--workspace", "--locked", "--no-fail-fast", "--lib", "--bins", "--", "--nocapture"],
                [*CARGO, "test", "--workspace", "--locked", "--no-fail-fast", "--doc", "--", "--nocapture"],
            ])
        if 1 % n == k - 1:
            if platform == "windows":
                runnable_core, ignored_core = list_runnable(CORE_SUITE, env=env)
                selected_core = select_non_perf_core_tests(runnable_core)
                if not selected_core:
                    raise ValueError("native windows core_suite selection matched 0 tests")
                print(
                    f"Native windows core_suite: {len(selected_core)} of {len(runnable_core)} tests "
                    f"({len(ignored_core)} ignored)",
                    flush=True,
                )
                commands.extend([*CORE_EXACT, *chunk] for chunk in chunks(selected_core, prefix=CORE_EXACT))
            else:
                commands.append(
                    [*CARGO, "test", "--workspace", "--locked", "--no-fail-fast", "--test", "core_suite", "--", "--nocapture"]
                )
        if shard_cli:
            commands.extend([*CLI_EXACT, *chunk] for chunk in chunks(shard_cli, prefix=CLI_EXACT))
        return execute_commands(commands, dry_run, env)

    if scope == "targeted":
        commands = [
            [*CARGO, "test", "--workspace", "--locked", "--no-fail-fast", "--lib", "--bins", "--", "--nocapture"],
            [*CARGO, "test", "--workspace", "--locked", "--no-fail-fast", "--doc", "--", "--nocapture"],
            [*CARGO, "test", "--workspace", "--locked", "--no-fail-fast", "--test", "core_suite", "--", "--nocapture"],
        ]
        if extra:
            runnable_cli, ignored_cli = list_runnable(CLI_SUITE, env=env)
            selected_cli = select_targeted_cli_tests(runnable_cli, extra)
            if not selected_cli:
                unmatched_non_gated = [
                    mod for mod in extra if not is_platform_gated_cli_module(mod, platform)
                ]
                if unmatched_non_gated:
                    raise ValueError(
                        f"targeted CLI selection for {unmatched_non_gated!r} matched 0 tests on {platform}"
                    )
                print(
                    f"Targeted {platform} scope: skipping platform-gated CLI module(s) {list(extra)}",
                    flush=True,
                )
            else:
                print(
                    f"Targeted {platform} scope: {len(selected_cli)} of {len(runnable_cli)} CLI tests "
                    f"({len(ignored_cli)} ignored, modules={list(extra)})",
                    flush=True,
                )
                commands.extend([*CLI_EXACT, *chunk] for chunk in chunks(selected_cli, prefix=CLI_EXACT))
        else:
            print(f"Targeted {platform} scope: lib/bins/doc + core_suite (0 CLI modules requested)", flush=True)
        return execute_commands(commands, dry_run, env)

    # Full sharded workspace run.
    runnable, ignored = list_runnable(CLI_SUITE, env=env)
    selected = partition(runnable, k, n)
    print(f"Shard {k}/{n}: {len(selected)} of {len(runnable)} CLI tests "
          f"({len(ignored)} ignored)", flush=True)

    commands = [
        [*CARGO, "test", "--workspace", "--locked", "--no-fail-fast", *group, "--", "--nocapture"]
        for index, group in enumerate(workspace_groups(env=env)) if index % n == k - 1
    ]
    commands.extend([*CLI_EXACT, *chunk] for chunk in chunks(selected, prefix=CLI_EXACT))
    return execute_commands(commands, dry_run, env)


class ShardTests(unittest.TestCase):
    def test_list(self):
        self.assertEqual(parse_list("m::one: test\r\nm::two: test\r\n"), {"m::one", "m::two"})
        self.assertEqual(parse_list(""), set())
        for listing in ("unrecognized", "m: test\nm: test", ": test", "m: something"):
            with self.assertRaises(ValueError):
                parse_list(listing)

    def test_partition(self):
        names = [f"submodules::case_{i}" for i in range(603)]
        for n in (1, 2, 4, 7, 605):
            parts = [partition(reversed(names), k, n) for k in range(1, n + 1)]
            self.assertCountEqual([name for part in parts for name in part], names)
            self.assertLessEqual(max(map(len, parts)) - min(map(len, parts)), 1)
            self.assertEqual(parts[0], sorted(names)[::n])

    def test_chunks(self):
        names = [f"module {i}::" + "𐐀" * 80 for i in range(160)]
        batches = list(chunks(names))
        self.assertGreater(len(batches), 1)
        self.assertEqual([name for batch in batches for name in batch], names)
        for batch in batches:
            self.assertTrue(batch)
            self.assertLess(command_units([*CLI_EXACT, *batch]), 8192)
        self.assertEqual(list(chunks([])), [])
        with self.assertRaises(ValueError):
            list(chunks(["x" * MAX_UNITS]))

    def test_long_test_starts_first_and_shards_stay_balanced(self):
        names = ["a::first", LONG_TEST] + [f"z::{i:04d}_" + "x" * 100 for i in range(1800)]
        for n in (2, 4):
            parts = [partition(names, k, n) for k in range(1, n + 1)]
            self.assertEqual(parts[-1][0], LONG_TEST)
            self.assertCountEqual([name for part in parts for name in part], names)
            # Every shard must stay balanced (previously shard 4 starved at 1 chunk).
            self.assertLessEqual(max(map(len, parts)) - min(map(len, parts)), 2)

    def test_native_and_targeted_selection(self):
        inventory = {
            "apfs_generation_cache::t1",
            "cow_reflink_worktree::t1",
            "refs_p1_matrix::ref_writes_leave_live_and_final_unmap_apfs_edits_intact",
            "refs_p1_matrix::portable_ref_check",
            "eol_encoding_fuzz_matrix::crlf_case",
            "fs_hardening::boundary",
            "diff::basic_diff",
            "status::native_shared_mmap_live_with_closed_mapper_fd",
            "submodules::windows_path_case",
        }
        mac = select_native_cli_tests(inventory, "macos", extra_modules=["diff"])
        self.assertIn("apfs_generation_cache::t1", mac)
        self.assertIn("cow_reflink_worktree::t1", mac)
        self.assertIn("refs_p1_matrix::ref_writes_leave_live_and_final_unmap_apfs_edits_intact", mac)
        self.assertIn("status::native_shared_mmap_live_with_closed_mapper_fd", mac)
        self.assertIn("diff::basic_diff", mac)
        self.assertNotIn("refs_p1_matrix::portable_ref_check", mac)

        win = select_native_cli_tests(inventory, "windows", extra_modules=["diff"])
        self.assertIn("eol_encoding_fuzz_matrix::crlf_case", win)
        self.assertIn("fs_hardening::boundary", win)
        self.assertIn("submodules::windows_path_case", win)
        self.assertIn("diff::basic_diff", win)
        self.assertNotIn("apfs_generation_cache::t1", win)
        self.assertNotIn("refs_p1_matrix::portable_ref_check", win)

        targeted = select_targeted_cli_tests(inventory, ["diff"])
        self.assertEqual(targeted, ["diff::basic_diff"])

        core_inv = {"fsx_windows_lock::a", "add_write_perf::b", "reftable_lifecycle::c"}
        self.assertEqual(select_non_perf_core_tests(core_inv), ["fsx_windows_lock::a", "reftable_lifecycle::c"])

    @patch("builtins.print")
    @patch("subprocess.run")
    @patch("subprocess.check_output")
    def test_dispatch(self, discover, execute, _print):
        listing = "m::ignored: test\n" + "".join(f"m::case_{i}: test\n" for i in range(9))
        metadata = json.dumps({"packages": [
            {"name": package, "targets": [{"kind": ["test"], "name": suite, "test": True}]}
            for package, suite in [("rgit-cli", "cli_suite"), ("rgit-core", "core_suite")]
        ]})
        discover.side_effect = [listing, "m::ignored: test\n", metadata] * 4
        execute.return_value.returncode = 0
        for k in range(1, 5):
            self.assertEqual(run(k, 4, False), 0)
        commands = [call.args[0] for call in execute.call_args_list]
        for flag in ("--lib", "--bins", "--doc", "core_suite"):
            self.assertEqual(sum(flag in cmd for cmd in commands), 1)
        self.assertCountEqual(
            [name for cmd in commands if "--exact" in cmd for name in cmd[len(CLI_EXACT):]],
            [f"m::case_{i}" for i in range(9)],
        )
        # A later passing chunk must not hide an earlier failure.
        discover.side_effect = ["x" * 4000 + ": test\n" + "y" * 4000 + ": test\n", "", metadata]
        execute.side_effect = [subprocess.CompletedProcess([], rc) for rc in (0, 0, 0, 1, 0)]
        self.assertNotEqual(run(1, 1, False), 0)

    @patch("builtins.print")
    @patch("subprocess.run")
    @patch("subprocess.check_output")
    def test_native_and_targeted_dispatch(self, discover, execute, _print):
        cli_list = "apfs_generation_cache::one: test\nfs_hardening::two: test\ndiff::three: test\n"
        core_list = "fsx_windows_lock::one: test\nadd_write_perf::two: test\n"
        execute.return_value.returncode = 0

        # macOS native runs lib/bins, doc, full core_suite, and macOS native CLI subset.
        discover.side_effect = [cli_list, ""]
        self.assertEqual(run(1, 1, False, scope="native", platform="macos"), 0)
        mac_cmds = [call.args[0] for call in execute.call_args_list]
        self.assertEqual(len(mac_cmds), 4)
        self.assertIn("--lib", mac_cmds[0])
        self.assertNotIn("--doc", mac_cmds[0])
        self.assertIn("--doc", mac_cmds[1])
        self.assertNotIn("--lib", mac_cmds[1])
        self.assertIn("core_suite", mac_cmds[2])
        self.assertEqual(mac_cmds[3][len(CLI_EXACT):], ["apfs_generation_cache::one", "fs_hardening::two"])

        # Windows native keeps --workspace feature unification on core_suite,
        # skips *_perf core_suite modules, and never mixes --doc with --lib/--bins.
        execute.reset_mock()
        discover.side_effect = [cli_list, "", core_list, ""]
        self.assertEqual(run(1, 1, False, scope="native", platform="windows", extra_modules=["diff"]), 0)
        win_cmds = [call.args[0] for call in execute.call_args_list]
        self.assertEqual(len(win_cmds), 4)
        for cmd in win_cmds:
            self.assertFalse("--doc" in cmd and ("--lib" in cmd or "--bins" in cmd))
        self.assertIn("--workspace", win_cmds[2])
        self.assertEqual(win_cmds[2][len(CORE_EXACT):], ["fsx_windows_lock::one"])
        self.assertEqual(win_cmds[3][len(CLI_EXACT):], ["diff::three", "fs_hardening::two"])

        # 2-shard Windows native splits unit/doc (shard 1) and non-perf core_suite (shard 2)
        # and partitions native CLI tests disjointly across both shards without even
        # listing core_suite on shard 1.
        win_cli_list = (
            "eol_encoding_fuzz_matrix::a: test\n"
            "eol_encoding_fuzz_matrix::b: test\n"
            "fs_hardening::a: test\n"
            "fs_hardening::b: test\n"
        )
        execute.reset_mock()
        discover.side_effect = [win_cli_list, ""]
        self.assertEqual(run(1, 2, False, scope="native", platform="windows"), 0)
        s1_cmds = [call.args[0] for call in execute.call_args_list]
        self.assertEqual(len(s1_cmds), 3)
        self.assertIn("--lib", s1_cmds[0])
        self.assertIn("--doc", s1_cmds[1])
        self.assertFalse(any("core_suite" in cmd for cmd in s1_cmds))
        s1_cli = s1_cmds[2][len(CLI_EXACT):]

        execute.reset_mock()
        discover.side_effect = [win_cli_list, "", core_list, ""]
        self.assertEqual(run(2, 2, False, scope="native", platform="windows"), 0)
        s2_cmds = [call.args[0] for call in execute.call_args_list]
        self.assertEqual(len(s2_cmds), 2)
        self.assertFalse(any("--lib" in cmd or "--doc" in cmd for cmd in s2_cmds))
        self.assertEqual(s2_cmds[0][len(CORE_EXACT):], ["fsx_windows_lock::one"])
        s2_cli = s2_cmds[1][len(CLI_EXACT):]
        self.assertEqual(len(s1_cli), 2)
        self.assertEqual(len(s2_cli), 2)
        self.assertCountEqual(
            s1_cli + s2_cli,
            [
                "eol_encoding_fuzz_matrix::a",
                "eol_encoding_fuzz_matrix::b",
                "fs_hardening::a",
                "fs_hardening::b",
            ],
        )

        # main() forwards --shard K/N for native scope.
        with patch(f"{__name__}.run", return_value=0) as mock_run:
            with patch.object(sys, "argv", ["run-ci-shard.py", "--scope", "native", "--platform", "windows", "--shard", "2/2"]):
                self.assertEqual(main(), 0)
            mock_run.assert_called_once_with(2, 2, False, scope="native", platform="windows", extra_modules=[])

        # Targeted Linux runs lib/bins, doc, core_suite, and only the requested CLI module.
        execute.reset_mock()
        discover.side_effect = [cli_list, ""]
        self.assertEqual(run(1, 1, False, scope="targeted", platform="linux", extra_modules=["diff"]), 0)
        lin_cmds = [call.args[0] for call in execute.call_args_list]
        self.assertEqual(len(lin_cmds), 4)
        for cmd in lin_cmds:
            self.assertFalse("--doc" in cmd and ("--lib" in cmd or "--bins" in cmd))
        self.assertEqual(lin_cmds[3][len(CLI_EXACT):], ["diff::three"])

        # Targeted Linux tolerates a macOS-only cfg-gated module (apfs_generation_cache)
        # while still raising ValueError for an unknown/non-gated module.
        execute.reset_mock()
        discover.side_effect = ["diff::three: test\n", ""]
        self.assertEqual(
            run(1, 1, False, scope="targeted", platform="linux", extra_modules=["apfs_generation_cache"]),
            0,
        )
        self.assertEqual(len(execute.call_args_list), 3)

        discover.side_effect = ["diff::three: test\n", ""]
        with self.assertRaises(ValueError):
            run(1, 1, False, scope="targeted", platform="linux", extra_modules=["nonexistent_module"])

    def test_local_cpu_budget_resolution(self):
        now_ms = 1_700_000_000_000
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            budget_dir = root / "pwragent" / "runtime" / "machine-cpu-budgets"
            budget_dir.mkdir(parents=True)
            workspace = root / "repo"
            nested = workspace / "sub" / "dir"
            sibling = root / "repo2"
            nested.mkdir(parents=True)
            sibling.mkdir(parents=True)

            # CI disables local capping unless explicitly 0/false/blank.
            for truthy in ("1", "true", "TRUE", "yes"):
                self.assertIsNone(resolve_local_cpu_budget(
                    cwd=nested, env={"CI": truthy, "PWRAGENT_CPU_BUDGET": "6"},
                    now_ms=now_ms, budget_dir=budget_dir, host_cpus=18,
                ))
            for falsy in ("", "0", "false", "FALSE"):
                self.assertEqual(resolve_local_cpu_budget(
                    cwd=nested, env={"CI": falsy},
                    now_ms=now_ms, budget_dir=budget_dir, host_cpus=18,
                ), 4)

            # Fallback caps at host CPUs.
            self.assertEqual(resolve_local_cpu_budget(
                cwd=nested, env={}, now_ms=now_ms, budget_dir=budget_dir, host_cpus=2,
            ), 2)

            # Explicit PWRAGENT_CPU_BUDGET wins over grants and fallback; invalid values fall through.
            self.assertEqual(resolve_local_cpu_budget(
                cwd=nested, env={"PWRAGENT_CPU_BUDGET": "7"},
                now_ms=now_ms, budget_dir=budget_dir, host_cpus=18,
            ), 7)
            for invalid in ("0", "-3", "04", "abc", ""):
                self.assertEqual(resolve_local_cpu_budget(
                    cwd=nested, env={"PWRAGENT_CPU_BUDGET": invalid},
                    now_ms=now_ms, budget_dir=budget_dir, host_cpus=18,
                ), 4)

            # Grant files: expired, wrong version, invalid JSON, boolean units are ignored.
            (budget_dir / "broken.json").write_text("{not-json", encoding="utf-8")
            (budget_dir / "wrong-version.json").write_text(json.dumps({
                "version": 2,
                "grants": [{"units": 1, "deadlineAt": now_ms + 60_000, "directories": [str(workspace)]}],
            }), encoding="utf-8")
            (budget_dir / "default.json").write_text(json.dumps({
                "version": 1,
                "grants": [
                    {
                        "allocationId": "expired",
                        "units": 2,
                        "deadlineAt": now_ms,
                        "threadId": "t-1",
                        "backend": "acp:antigravity",
                        "directories": [str(nested)],
                    },
                    {
                        "allocationId": "bool-units",
                        "units": True,
                        "deadlineAt": now_ms + 60_000,
                        "directories": [str(nested)],
                    },
                    {
                        "allocationId": "broad-dir",
                        "units": 2,
                        "deadlineAt": now_ms + 60_000,
                        "threadId": "t-other",
                        "backend": "acp:antigravity",
                        "directories": [str(workspace)],
                    },
                    {
                        "allocationId": "deep-b",
                        "units": 8,
                        "deadlineAt": now_ms + 90_000,
                        "threadId": "t-deep",
                        "backend": "acp:antigravity",
                        "directories": [str(nested)],
                    },
                    {
                        "allocationId": "deep-a",
                        "units": 6,
                        "deadlineAt": now_ms + 30_000,
                        "threadId": "t-deep",
                        "backend": "acp:antigravity",
                        "directories": [str(nested)],
                    },
                ],
            }), encoding="utf-8")

            # Deepest directory match wins over broader parent; limiting units breaks ties.
            self.assertEqual(resolve_local_cpu_budget(
                cwd=nested, env={}, now_ms=now_ms, budget_dir=budget_dir, host_cpus=18,
            ), 6)
            # Sibling prefix `/repo2` must not match `/repo`.
            self.assertEqual(resolve_local_cpu_budget(
                cwd=sibling, env={}, now_ms=now_ms, budget_dir=budget_dir, host_cpus=18,
            ), 4)
            # Thread match respects optional backend and does not borrow another thread's directory grant.
            self.assertEqual(resolve_local_cpu_budget(
                cwd=sibling,
                env={"PWRAGENT_THREAD_ID": "t-deep", "PWRAGENT_BACKEND": "acp:antigravity"},
                now_ms=now_ms, budget_dir=budget_dir, host_cpus=18,
            ), 6)
            self.assertEqual(resolve_local_cpu_budget(
                cwd=nested,
                env={"PWRAGENT_THREAD_ID": "t-deep", "PWRAGENT_BACKEND": "other-backend"},
                now_ms=now_ms, budget_dir=budget_dir, host_cpus=18,
            ), 4)
            # PWRAGENT_HOME locates `<pwragentRoot>/runtime/machine-cpu-budgets/*.json`.
            self.assertEqual(resolve_local_cpu_budget(
                cwd=nested,
                env={"PWRAGENT_HOME": str(root / "pwragent")},
                now_ms=now_ms, host_cpus=18,
            ), 6)

    def test_budget_env_preserves_explicit_overrides(self):
        base = {
            "CARGO_BUILD_JOBS": "2",
            "RAYON_NUM_THREADS": "   ",
            "TOKIO_WORKER_THREADS": "3",
        }
        self.assertEqual(budget_env_overrides(6, base), {
            "RUST_TEST_THREADS": "6",
            "RAYON_NUM_THREADS": "6",
        })
        self.assertEqual(budget_env_overrides(None, base), {})

        with patch.dict(os.environ, {"PWRAGENT_CPU_BUDGET": "5", "RUST_TEST_THREADS": "2"}, clear=True):
            env = subprocess_env(cwd=ROOT)
            self.assertEqual(env["CARGO_BUILD_JOBS"], "5")
            self.assertEqual(env["RUST_TEST_THREADS"], "2")
            self.assertEqual(env["RAYON_NUM_THREADS"], "5")
            self.assertEqual(env["TOKIO_WORKER_THREADS"], "5")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--self-test", action="store_true")
    parser.add_argument("--shard", metavar="K/N")
    parser.add_argument("--scope", choices=["full", "native", "targeted"], default="full")
    parser.add_argument("--platform", choices=["linux", "macos", "windows"])
    parser.add_argument("--extra-modules", default="", help="comma-separated cli_suite modules to include")
    parser.add_argument("--dry-run", action="store_true", help="build and list, then print test commands")
    args = parser.parse_args()
    if args.self_test:
        return int(not unittest.main(argv=[sys.argv[0]], exit=False).result.wasSuccessful())
    extra_modules = [m for m in args.extra_modules.split(",") if m.strip()]
    k, n = 1, 1
    if args.shard:
        try:
            k, n = map(int, args.shard.split("/"))
            if not 1 <= k <= n:
                raise ValueError
        except ValueError:
            parser.error("--shard requires K/N with 1 <= K <= N")
    elif args.scope == "full":
        parser.error("--shard K/N is required when --scope=full")
    return run(k, n, args.dry_run, scope=args.scope, platform=args.platform, extra_modules=extra_modules)


if __name__ == "__main__":
    sys.exit(main())
