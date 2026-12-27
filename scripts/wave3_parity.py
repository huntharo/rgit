"""Replay seeded Wave 3 boundary cases on disposable independent Git fixtures.

Requires symlinks and Git 2.56 with reftable and PCRE. Run from a CPU
checkout with a built binary. Replay a failure with --seed N --runs 1.
Each case compares exit status, stdout and stderr, including empty diffs.
"""

import argparse
import collections
import os
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path
from random import Random
from subprocess import PIPE, run
from tempfile import TemporaryDirectory

env = {k: v for k, v in os.environ.items() if not k.startswith("GIT_")}
env.update(
    GIT_CONFIG_NOSYSTEM="1",
    GIT_CONFIG_GLOBAL=os.devnull,
    GIT_OPTIONAL_LOCKS="0",
    LC_ALL="C",
    TZ="UTC",
    GIT_AUTHOR_NAME="Example",
    GIT_AUTHOR_EMAIL="test@example.invalid",
    GIT_COMMITTER_NAME="Example",
    GIT_COMMITTER_EMAIL="test@example.invalid",
)


def check(seed, binpath):
    rand = Random(seed)
    errors = []
    total = 0
    with TemporaryDirectory() as d:
        root = Path(d)
        config = dict(env, HOME=d, XDG_CONFIG_HOME=d)

        def git(*args):
            return (
                run(
                    ["git", *args],
                    cwd=d,
                    env=config,
                    stdout=PIPE,
                    stderr=PIPE,
                    timeout=15,
                    check=True,
                )
                .stdout.strip()
                .decode()
            )

        def compare(*args):
            nonlocal total
            total += 1
            expected, actual = [
                run(
                    [exe, *args],
                    cwd=d,
                    env=config,
                    stdout=PIPE,
                    stderr=PIPE,
                    timeout=10,
                )
                for exe in ("git", binpath)
            ]
            if expected.returncode not in ({0, 1} if args[0] == "grep" else {0}):
                raise RuntimeError(
                    f"Git oracle failed at seed {seed} {args}: {expected.stderr!r}"
                )
            if (
                expected.returncode != actual.returncode
                or expected.stdout != actual.stdout
                or expected.stderr != actual.stderr
            ):
                off = next(
                    (
                        i
                        for i, (x, y) in enumerate(zip(expected.stdout, actual.stdout))
                        if x != y
                    ),
                    min(len(expected.stdout), len(actual.stdout)),
                )
                errors.append(
                    (
                        args,
                        seed,
                        off,
                        *[
                            (
                                x.returncode,
                                x.stdout[max(0, off - 35) : off + 80],
                                x.stderr[:100],
                            )
                            for x in (expected, actual)
                        ],
                    )
                )

        def clock(i):
            config.update(
                GIT_AUTHOR_DATE=f"{1704067200 + rand.randrange(-10, 10)} {rand.choice(['-0800', '+0530', '+0000'])}",
                GIT_COMMITTER_DATE=f"{1704067200 + i} +0100",
            )

        git(
            "init",
            "-qb",
            "main",
            "--object-format=" + ["sha1", "sha256"][seed % 2],
            "--ref-format=" + ["files", "reftable"][seed // 2 % 2],
        )
        git("config", "core.autocrlf", "false")
        (root / "src").mkdir()
        (root / "link").symlink_to("src/test.c")
        (root / ".gitattributes").write_text("*.c diff=cpp\n*.txt text\n")
        (root / "src/raw.txt").write_bytes(b"hello\n")
        (root / "src/grep").write_text(
            "".join(
                rand.choice(
                    [
                        "aa bb",
                        "abc x",
                        "xxyy",
                        "ab cc aa",
                        "cat dog",
                        "xyz",
                        "cater",
                        "abc123",
                        "cat",
                    ]
                )
                + "\n"
                for _ in range(12)
            )
        )
        for i in range(4):
            clock(i)
            (root / "src/test.c").write_text(
                "int f(void)\n{\n  // a\n  // b\n  // c\n  // d\n  return "
                + rand.choice(["f", "g", "foo->field", "a + b", "ptr[i]", "a == b"])
                + f" + {i};\n}}\n"
            )
            git("add", ".")
            git(
                "commit",
                "-qm",
                f"change {i}\n\n"
                + rand.choice(
                    [
                        "Signed-off-by: X\nfree text\nOther: Y",
                        "(cherry picked from commit abc)",
                        "Reviewed-by: A\n  cont\nOther: B",
                        "Other: B",
                        "no trailers",
                    ]
                ),
            )
        git("tag", "-am", "marker", "v1")
        for cmd in [
            ["format-patch", "-2", "--stdout", "--no-signature"],
            ["diff", "--word-diff=plain", "HEAD^", "HEAD"],
            ["-c", "diff.cpp.xfuncname=^int", "diff", "HEAD~2", "HEAD"],
            ["log", "--format=%as %cs <%(trailers:key=Other,only=false,separator=|)>"],
            [
                "log",
                "--format=%s",
                rand.choice(["--dirstat=lines,0", "--dirstat=files,0", "--dirstat"]),
            ],
            [
                "grep",
                "-no",
                "--column",
                "-e",
                "aa",
                "--or",
                "-e",
                "cat",
                "--",
                "src/grep",
            ],
            [
                "grep",
                "-no",
                "-e",
                "a",
                "--and",
                "(",
                "--not",
                "-e",
                "b",
                "--or",
                "-e",
                "c",
                ")",
                "--",
                "src/grep",
            ],
            [
                "grep",
                "-P",
                "-no",
                rand.choice(
                    [
                        r"\bcat\b",
                        r"([a-z])\1",
                        r"(?<=a)b",
                        r"c(?!c)",
                        r"a+|b+",
                        r"\d+",
                        r"a.*?b",
                    ]
                ),
                "--",
                "src/grep",
            ],
            [
                "-c",
                f"core.abbrev={8 + seed % 6}",
                "blame",
                "-e",
                "-t",
                "HEAD",
                "--",
                "src/test.c",
            ],
            ["blame", "-e", "-t", "HEAD", "--", "link"],
        ]:
            compare(*cmd)
        (root / ".gitattributes").write_text("*.txt -text\n")
        (root / "src/raw.txt").write_bytes(b"hello\r\n")
        for prefix in [["--attr-source=HEAD"], ["-c", "attr.tree=HEAD"], []]:
            if not prefix:
                config["GIT_ATTR_SOURCE"] = "HEAD"
            compare(*prefix, "diff", "--", "src/raw.txt")
        del config["GIT_ATTR_SOURCE"]
        # All siblings modify the same paths independently of the tip.
        # The merge resolves each path differently from every parent.
        parents = []
        arity = 2 + seed % 3
        for i in range(arity + 1):
            clock(5 + i)
            for j in range(1 + seed % 4):
                (root / f"src/p{j}").write_text(
                    "before\n" + f"parent {i} path {j}\n" + "after\n"
                )
            git("add", "src")
            tree = git("write-tree")
            if i < arity:
                parents += [
                    "-p",
                    git("commit-tree", tree, "-p", "HEAD", "-m", f"parent{i}"),
                ]
            else:
                merge = git("commit-tree", tree, *parents, "-m", "merge")
        git("update-ref", "refs/heads/main", merge)
        git("tag", "-am", "tip", "v2")
        if seed % 2:
            git("repack", "-adq")
        git("commit-graph", "write", "--reachable")
        for cmd in [
            ["show", "--format=", "--cc", "HEAD"],
            ["diff-tree", "--no-commit-id", "-c", "-p", "HEAD"],
            ["diff-tree", "--cc", "--raw", "HEAD"],
            ["rev-list", "--author-date-order", "-n", str(2 + seed % 5), "HEAD"],
            ["log", "--format=%H", "-n", "3", "--simplify-merges", "HEAD"],
            ["name-rev", "HEAD^2", "HEAD~2"],
            ["describe", "--contains", "HEAD^2", "HEAD~2"],
        ]:
            compare(*cmd)
        git("config", "core.bare", "true")
        compare("log", "--follow", "-n", "2", "--format=%H", "HEAD", "--", "src/test.c")
        return total, errors


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("--seed", type=int, default=0)
    parser.add_argument("--runs", type=int, default=4)
    parser.add_argument("--jobs", type=int, default=1)
    args = parser.parse_args()
    if args.jobs < 1 or args.runs < 1:
        parser.error("jobs and runs must be positive")
    binary = args.binary.resolve(strict=True)
    counts = collections.Counter()
    n = 0
    seeds = range(args.seed, args.seed + args.runs)
    with ThreadPoolExecutor(max_workers=args.jobs) as pool:
        for total, errors in pool.map(lambda seed: check(seed, binary), seeds):
            n += total
            for argv, seed, offset, expected, actual in errors:
                key = argv[0]
                if counts[key] < 2:
                    print(
                        f"seed {seed} {argv} at stdout byte {offset}, Git {expected!r}, rgit {actual!r}",
                        flush=True,
                    )
                counts[key] += 1
    print(f"{n} comparisons, {sum(counts.values())} differences", dict(counts))
    return int(bool(counts))


if __name__ == "__main__":
    raise SystemExit(main())
