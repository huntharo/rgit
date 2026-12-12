#!/usr/bin/env python3
"""Run one Windows CI shard of the locked workspace tests."""

import argparse
import json
from pathlib import Path
import subprocess
import sys
import unittest
from unittest.mock import patch

ROOT = Path(__file__).resolve().parents[1]
CARGO = ["cargo", "+1.94.1"]
SUITE = [*CARGO, "test", "-p", "rgit-cli", "--test", "cli_suite", "--locked", "--"]
EXACT = [*SUITE, "--exact", "--nocapture"]
# Leave headroom for Cargo replacing its prefix with the path to the test binary.
MAX_UNITS = 7800
# Took 724 s on Windows in CI run 48911177256, about a whole shard.
LONG_TEST = "merge_strategies_and_power_cmds::merge_strategies_and_options_match_c_git"


def output(command):
    return subprocess.check_output(command, cwd=ROOT, encoding="utf-8")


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


def workspace_groups():
    # Select targets within --workspace so rgit-cli's dev dependencies still
    # enable rgit-core/failpoints. The CLI itself has a binary, no library.
    metadata = json.loads(output([*CARGO, "metadata", "--locked", "--no-deps", "--format-version=1"]))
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
    listing = [*SUITE, "--list", "--format=terse"]
    # Terse output doesn't mark ignored tests. Ask libtest for their names.
    all_tests = parse_list(output(listing))
    ignored = parse_list(output([*listing, "--ignored"]))
    if not ignored < all_tests:
        raise ValueError("empty or inconsistent cli_suite inventory")
    runnable = all_tests - ignored
    selected = partition(runnable, k, n)
    print(f"Shard {k}/{n}: {len(selected)} of {len(runnable)} CLI tests "
          f"({len(ignored)} ignored)", flush=True)

    commands = [
        [*CARGO, "test", "--workspace", "--locked", "--no-fail-fast", *group, "--", "--nocapture"]
        for index, group in enumerate(workspace_groups()) if index % n == k - 1
    ]
    commands.extend([*EXACT, *chunk] for chunk in chunks(selected))
    failed = False
    for command in commands:
        print(subprocess.list2cmdline(command), flush=True)
        if not dry_run and subprocess.run(command, cwd=ROOT).returncode:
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
