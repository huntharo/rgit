#!/usr/bin/env python3
"""Run one Windows CI shard of the locked workspace tests."""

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
SUITE = [*CARGO, "test", "-p", "rgit-cli", "--test", "cli_suite", "--locked", "--"]
EXACT = [*SUITE, "--exact", "--nocapture"]
# Leave headroom for Cargo replacing its prefix with the path to the test binary.
MAX_UNITS = 7800
# Took 724 s on Windows in CI run 48911177256, about a whole shard.
LONG_TEST = "merge_strategies_and_power_cmds::merge_strategies_and_options_match_c_git"
DEFAULT_LOCAL_CPU_BUDGET = 4
BUDGET_ENV_KEYS = (
    "CARGO_BUILD_JOBS",
    "RUST_TEST_THREADS",
    "RAYON_NUM_THREADS",
    "TOKIO_WORKER_THREADS",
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


def partition(names, k, n):
    ordered = sorted(names)
    if n == 4 and LONG_TEST in ordered:
        # Libtest schedules in name order regardless of filter order. Start the
        # long test immediately on shard 4, filling its other threads with one
        # round-robin batch of later names. No second batch waits behind it.
        last = next(chunks(ordered[ordered.index(LONG_TEST)::n]))
        if k == n:
            return last
        reserved = set(last)
        ordered = [name for name in ordered if name not in reserved]
        n -= 1
    return ordered[k - 1::n]


def command_units(command):
    return len(subprocess.list2cmdline(command).encode("utf-16-le")) // 2 + 1


def chunks(names):
    chunk = []
    for name in names:
        if command_units([*EXACT, *chunk, name]) > MAX_UNITS:
            if command_units([*EXACT, name]) > MAX_UNITS:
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


def run(k, n, dry_run):
    env = subprocess_env(cwd=ROOT)
    listing = [*SUITE, "--list", "--format=terse"]
    # Terse output doesn't mark ignored tests. Ask libtest for their names.
    all_tests = parse_list(output(listing, env=env))
    ignored = parse_list(output([*listing, "--ignored"], env=env))
    if not ignored < all_tests:
        raise ValueError("empty or inconsistent cli_suite inventory")
    runnable = all_tests - ignored
    selected = partition(runnable, k, n)
    print(f"Shard {k}/{n}: {len(selected)} of {len(runnable)} CLI tests "
          f"({len(ignored)} ignored)", flush=True)

    commands = [
        [*CARGO, "test", "--workspace", "--locked", "--no-fail-fast", *group, "--", "--nocapture"]
        for index, group in enumerate(workspace_groups(env=env)) if index % n == k - 1
    ]
    commands.extend([*EXACT, *chunk] for chunk in chunks(selected))
    failed = False
    for command in commands:
        print(subprocess.list2cmdline(command), flush=True)
        if not dry_run and subprocess.run(command, cwd=ROOT, env=env).returncode:
            failed = True
    return int(failed)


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
            self.assertLess(command_units([*EXACT, *batch]), 8192)
        self.assertEqual(list(chunks([])), [])
        with self.assertRaises(ValueError):
            list(chunks(["x" * MAX_UNITS]))

    def test_long_test_starts_first(self):
        names = ["a::first", LONG_TEST] + [f"z::{i}_" + "x" * 100 for i in range(600)]
        parts = [partition(names, k, 4) for k in range(1, 5)]
        self.assertEqual(parts[-1][0], LONG_TEST)
        self.assertEqual(len(list(chunks(parts[-1]))), 1)
        self.assertCountEqual([name for part in parts for name in part], names)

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
            [name for cmd in commands if "--exact" in cmd for name in cmd[len(EXACT):]],
            [f"m::case_{i}" for i in range(9)],
        )
        # A later passing chunk must not hide an earlier failure.
        discover.side_effect = ["x" * 4000 + ": test\n" + "y" * 4000 + ": test\n", "", metadata]
        execute.side_effect = [subprocess.CompletedProcess([], rc) for rc in (0, 0, 0, 1, 0)]
        self.assertNotEqual(run(1, 1, False), 0)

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
    mode = parser.add_mutually_exclusive_group(required=True)
    mode.add_argument("--self-test", action="store_true")
    mode.add_argument("--shard", metavar="K/N")
    parser.add_argument("--dry-run", action="store_true", help="build and list, then print test commands")
    args = parser.parse_args()
    if args.self_test:
        return int(not unittest.main(argv=[sys.argv[0]], exit=False).result.wasSuccessful())
    try:
        k, n = map(int, args.shard.split("/"))
        if not 1 <= k <= n:
            raise ValueError
    except ValueError:
        parser.error("--shard requires K/N with 1 <= K <= N")
    return run(k, n, args.dry_run)


if __name__ == "__main__":
    sys.exit(main())
