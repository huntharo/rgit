#!/usr/bin/env python3
"""Report LOC and commit churn for clean Git checkouts using metadata and loccount."""

import argparse
from collections import Counter, defaultdict
from datetime import datetime, timezone
import hashlib
import json
import os
from pathlib import Path
import stat
import subprocess
import sys
import unittest

BUCKETS = (
    "Product Core",
    "Compat/Out-of-Scope",
    "Tests & Oracles",
    "Docs",
    "Build/CI/i18n",
    "Extras/Vendored",
)
PRODUCT, COMPAT_OUT_OF_SCOPE, TESTS, DOCS, BUILD, EXTRAS = BUCKETS
WINDOWS = (7, 30, 90, 180, 365)
LOC_BIN = Path.home() / ".local/bin/loccount"
DEFAULT_REPOS = tuple(Path.home() / "github" / name for name in ("rgit", "gitoxide", "git"))

# C Git porting/compat layers, duplicate Rust experiment, legacy VCS bridges,
# and explicitly refused/out-of-scope transports, daemons, mail/web/GUI tools.
GIT_COMPAT_OUT_OF_SCOPE_ROOTS = frozenset({
    b"compat",
    b"compiler-tricks",
    b"block-sha1",
    b"sha1",
    b"sha256",
    b"src",
    b"perl",
})
GIT_COMPAT_OUT_OF_SCOPE_PATHS = frozenset({
    # Legacy VCS importers/exporters (SVN, CVS, Perforce, Arch, Quilt)
    b"git-cvsserver.perl",
    b"git-cvsimport.perl",
    b"git-cvsexportcommit.perl",
    b"git-svn.perl",
    b"git-p4.py",
    b"git-archimport.perl",
    b"git-quiltimport.sh",
    # Remote helpers and legacy dumb HTTP (explicitly refused in rgit)
    b"transport-helper.c",
    b"builtin/remote-ext.c",
    b"builtin/remote-fd.c",
    b"http-fetch.c",
    b"http-push.c",
    b"http-walker.c",
    b"walker.c",
    b"walker.h",
    # Standalone servers, restricted login shell, and separate monorepo CLI
    b"daemon.c",
    b"http-backend.c",
    b"shell.c",
    b"scalar.c",
    # Mail, web, GUI tool launchers, deprecated/refused commands
    b"git-send-email.perl",
    b"imap-send.c",
    b"git-instaweb.sh",
    b"git-web--browse.sh",
    b"git-filter-branch.sh",
    b"git-mergetool.sh",
    b"git-mergetool--lib.sh",
    b"git-difftool--helper.sh",
    b"builtin/difftool.c",
    b"builtin/pack-redundant.c",
    # Legacy shell i18n/setup shims, hash-backend glue, and build/resource data
    b"git-sh-setup.sh",
    b"git-sh-i18n.sh",
    b"sh-i18n--envsubst.c",
    b"gettext.c",
    b"gettext.h",
    b"sha1dc_git.c",
    b"sha1dc_git.h",
    b"git.rc.in",
    b"unimplemented.sh",
    b"command-list.txt",
})


def is_lockfile(path):
    name = path.rsplit(b"/", 1)[-1].lower()
    return name.endswith(b".lock") or name in {
        b"package-lock.json", b"npm-shrinkwrap.json", b"cargo-lock.json", b"bun.lockb",
    }


def bucket(path, profile):
    parts = path.lower().split(b"/")
    root, name = parts[0], parts[-1]
    dirs = set(parts[:-1])
    if dirs & {b"vendor", b"vendored", b"third_party"} or (
        profile == "git" and (
            root in {b"git-gui", b"gitk-git", b"gitweb", b"contrib", b"subprojects",
                     b"sha1dc", b"ewah", b"xdiff"}
            or path.lower().startswith((
                b"compat/nedmalloc/", b"compat/regex/", b"compat/poll/",
                b"perl/fromcpan/", b"templates/hooks/",
            ))
        )
    ):
        return EXTRAS
    if dirs & {b"test", b"tests", b"fixtures", b"testdata", b"benches", b"fuzz", b"oss-fuzz",
               b"formal", b"oracles"} or root in {b"t", b"gix-testtools"}:
        return TESTS
    if dirs & {b"documentation", b"doc", b"docs", b"man", b"manpages"} or name.endswith(
        (b".md", b".adoc", b".rst")
    ) or name in {b"copying", b"install", b"lgpl-2.1", b"license", b"license-mit",
                  b"license-apache", b"notice"}:
        return DOCS
    if dirs & {b".github", b".cargo", b".config", b".agents", b".devcontainer", b".gov",
               b".zed", b"ci", b"po", b"locale", b"locales", b"i18n", b"l10n", b"xtask",
               b"scripts"} or name.endswith((b".po", b".pot", b".cmake", b".mak", b".m4")) or (
        name in {b"build.rs", b"makefile", b"meson.build", b"meson_options.txt",
                 b"justfile", b"cmakelists.txt", b"configure.ac", b".gitmodules", b".gitignore",
                 b".gitattributes", b".mailmap", b".clang-format", b".editorconfig"}
        or name.endswith((b".toml", b".yaml", b".yml"))
        or (profile == "git" and (
            root in {b"tools", b"bin-wrappers"}
            or name.startswith((b"git-build-options", b"git-version-", b"config.mak."))
            or name in {b".b4-config", b".b4-cover-template", b".tsan-suppressions",
                        b"version-def.h.in"}
        ))
    ):
        return BUILD
    if dirs & {b"examples", b"etc"}:
        return EXTRAS
    if profile == "git" and (
        root in GIT_COMPAT_OUT_OF_SCOPE_ROOTS
        or path.lower() in GIT_COMPAT_OUT_OF_SCOPE_PATHS
    ):
        return COMPAT_OUT_OF_SCOPE
    if profile == "gitoxide":
        if root == b"src" or ((root.startswith(b"gix-") or root in {b"gix", b"gitoxide-core"})
                              and len(parts) > 2 and parts[1] == b"src"):
            return PRODUCT
        return EXTRAS
    if profile == "rgit" and not (root == b"crates" and len(parts) > 3 and parts[2] == b"src"):
        return EXTRAS
    return PRODUCT


def run(repo, *args, capture_stderr=False):
    result = subprocess.run(args, cwd=repo, stdout=subprocess.PIPE,
                            stderr=subprocess.PIPE if capture_stderr else None, check=False)
    if result.returncode:
        message = f"{args[0]} exited {result.returncode}"
        if result.stderr:
            message += f" ({os.fsdecode(result.stderr.splitlines()[0])})"
        raise ValueError(message)
    return result


def git(repo, *args):
    return run(repo, "git", "--no-optional-locks", "-c", "core.fsmonitor=false", *args).stdout


def index_tree(index, algorithm):
    """Rebuild the tree ID using staged mode, path and object ID metadata."""
    root = {}
    for path, (mode, oid) in index.items():
        *parents, name = path.split(b"/")
        node = root
        for directory in parents:
            node = node.setdefault(directory, {})
        node[name] = (mode, oid)

    def digest(node):
        def sort_name(item):
            name, value = item
            return name + b"/" if isinstance(value, dict) else name

        entries = []
        for name, value in sorted(node.items(), key=sort_name):
            mode, oid = (b"40000", digest(value)) if isinstance(value, dict) else value
            entries.append(mode + b" " + name + b"\0" + oid)
        data = b"".join(entries)
        return hashlib.new(algorithm, b"tree " + str(len(data)).encode() + b"\0" + data).digest()

    return digest(root).hex()


def clean_index(repo, head):
    tree, algorithm = git(repo, "rev-parse", f"{head}^{{tree}}", "--show-object-format").decode().split()
    index = {}
    for record in git(repo, "ls-files", "-v", "--stage", "-z").split(b"\0"):
        if not record:
            continue
        header, path = record.split(b"\t", 1)
        flag, mode, oid, stage = header.split()
        if flag != b"H" or stage != b"0":
            raise ValueError(f"index cannot be verified clean at {os.fsdecode(path)!r}")
        index[path] = (mode, bytes.fromhex(oid.decode()))
    if index_tree(index, algorithm) != tree:
        raise ValueError("index differs from HEAD (staged changes)")
    dirty = git(repo, "ls-files", "--modified", "--deleted", "-z")
    if dirty:
        path = os.fsdecode(dirty.split(b"\0", 1)[0])
        raise ValueError(f"tracked worktree files differ from the index, including {path!r}")
    return index


def countable_paths(repo, index):
    paths = set()
    skipped = defaultdict(list)
    directory = {repo: True}

    def real_parent(path):
        if path not in directory:
            directory[path] = real_parent(path.parent) and stat.S_ISDIR(path.lstat().st_mode)
        return directory[path]

    for path, (mode, _) in index.items():
        local = repo / os.fsdecode(path)
        if mode == b"160000":
            skipped["gitlink"].append(path)
        elif mode == b"120000":
            skipped["symlink"].append(path)
        elif mode not in {b"100644", b"100755"}:
            skipped["non-regular mode"].append(path)
        elif is_lockfile(path):
            skipped["lockfile"].append(path)
        elif b"\n" in path or b"\r" in path:
            skipped["line break in path"].append(path)
        elif real_parent(local.parent) and stat.S_ISREG(local.lstat().st_mode):
            paths.add(path)
        else:
            skipped["non-regular worktree path"].append(path)
    return paths, skipped


def parse_loccount(output):
    for row in output.split(b"\n"):
        if row:
            path, _, sloc, _ = row.rsplit(b":", 3)
            yield path.removeprefix(b"./"), int(sloc)


def loc(repo, loccount, paths, skipped, profile):
    counts = Counter()
    sloc = Counter()
    seen = set()
    diagnostics = []
    if paths:
        # One invocation keeps content deduplication global across buckets.
        args = ["./" + os.fsdecode(path) for path in sorted(paths)]
        result = run(repo, loccount, "-k", "-i", "--no-duplicates", "--no-gitmodules",
                     *args, capture_stderr=True)
        diagnostics = result.stderr.splitlines()
        for path, lines in parse_loccount(result.stdout):
            if path not in paths or path in seen:
                raise ValueError(f"unexpected loccount path {os.fsdecode(path)!r}")
            seen.add(path)
            label = bucket(path, profile)
            counts[label] += 1
            sloc[label] += lines
    skipped["no loccount row"].extend(sorted(paths - seen))
    return counts, sloc, diagnostics


def velocity(repo, head, end, profile):
    cutoffs = {days: end - days * 86400 for days in WINDOWS}
    # Use committer time and walk through skewed dates. Disable rename
    # detection so each numstat row has exactly one path.
    since = datetime.fromtimestamp(min(cutoffs.values()), timezone.utc).isoformat()
    log = git(repo, "log", "--numstat", "-z", "--no-merges", "--no-renames", "--no-ext-diff",
              "--no-textconv", "--ignore-submodules=all", "--format=%x00commit %ct",
              f"--since-as-filter={since}", head)
    commits = Counter()
    added = Counter()
    deleted = Counter()
    active = []
    for row in log.split(b"\0"):
        if not row:
            continue
        if row.startswith(b"commit "):
            stamp = int(row[len(b"commit "):])
            active = [days for days, cutoff in cutoffs.items() if cutoff < stamp <= end]
            commits.update(active)
            continue
        ins, outs, path = row.removeprefix(b"\n").split(b"\t", 2)
        if ins == b"-" or outs == b"-" or is_lockfile(path):
            continue
        label = bucket(path, profile)
        for days in active:
            added[days, label] += int(ins)
            deleted[days, label] += int(outs)
    return commits, added, deleted


def report(repo, loccount, list_skipped, output_format):
    root = Path(os.fsdecode(git(repo, "rev-parse", "--show-toplevel").rstrip(b"\n"))).resolve()
    if repo != root:
        raise ValueError(f"use checkout root {root}")
    head, shallow = git(repo, "rev-parse", "HEAD", "--is-shallow-repository").decode().split()
    if shallow == "true":
        raise ValueError("complete history is required for velocity")
    index = clean_index(repo, head)
    paths, skipped = countable_paths(repo, index)
    profile = "generic"
    if b"docs/compatibility.md" in index and b"crates/rgit-core/Cargo.toml" in index:
        profile = "rgit"
    elif b"gix/Cargo.toml" in index and b"gitoxide-core/Cargo.toml" in index:
        profile = "gitoxide"
    elif b"GIT-VERSION-GEN" in index and b"git.c" in index:
        profile = "git"
    counts, sloc, diagnostics = loc(repo, loccount, paths, skipped, profile)
    commit_time = git(repo, "log", "--numstat", "--no-walk", "--format=%ct", "-1",
                      "--no-ext-diff", "--no-textconv", head)
    end = int(commit_time.split(b"\n", 1)[0])
    commits, added, deleted = velocity(repo, head, end, profile)
    if head != git(repo, "rev-parse", "HEAD").decode().strip() or clean_index(repo, head) != index:
        raise ValueError("checkout changed during measurement")

    if output_format == "json":
        reasons = sorted(skipped.keys() | {"gitlink", "symlink", "lockfile"})
        return {
            "repository": repo.name,
            "commit": head,
            "commit_time": datetime.fromtimestamp(end, timezone.utc).isoformat(),
            "profile": profile,
            "tracked_entries": len(index),
            "loccount_inputs": len(paths),
            "buckets": {
                label: {"files": counts[label], "sloc": sloc[label]} for label in BUCKETS
            },
            "total": {"files": counts.total(), "sloc": sloc.total()},
            "skipped": {reason: len(skipped[reason]) for reason in reasons},
            "skipped_paths": {
                reason: [os.fsdecode(path) for path in sorted(skipped[reason])]
                for reason in reasons if list_skipped or reason in {"gitlink", "lockfile"}
            },
            "diagnostics": len(diagnostics),
            "velocity": [
                {"days": days, "commits": commits[days],
                 "product_added": added[days, PRODUCT], "product_deleted": deleted[days, PRODUCT],
                 "tests_net": added[days, TESTS] - deleted[days, TESTS]}
                for days in WINDOWS
            ],
        }

    print(f"## {repo.name}\n")
    print(f"{head} ({datetime.fromtimestamp(end, timezone.utc).isoformat()})")
    print(f"{profile} rules. {len(index):,} index entries, {len(paths):,} inputs to loccount.\n")
    print("| Bucket | Counted files | SLOC |\n| --- | ---: | ---: |")
    for label in BUCKETS:
        print(f"| {label} | {counts[label]:,} | {sloc[label]:,} |")
    print(f"| Total | {counts.total():,} | {sloc.total():,} |\n")
    for reason in sorted(skipped.keys() | {"gitlink", "symlink", "lockfile"}):
        rows = skipped[reason]
        print(f"- {reason}: {len(rows):,}")
        if list_skipped or reason in {"gitlink", "lockfile"}:
            for path in sorted(rows):
                print(f"  - {os.fsdecode(path)!r}")
    if diagnostics:
        print(f"- loccount diagnostic lines: {len(diagnostics):,}")

    print("\n| Days | Non-merge commits | Commits/day | Product + | Product − | "
          "Product net | Product net/day | Tests net |")
    print("| ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |")
    for days in WINDOWS:
        plus, minus = added[days, PRODUCT], deleted[days, PRODUCT]
        tests_net = added[days, TESTS] - deleted[days, TESTS]
        print(f"| {days} | {commits[days]:,} | {commits[days] / days:.1f} | {plus:,} | "
              f"{minus:,} | {plus - minus:+,} | {(plus - minus) / days:+.1f} | {tests_net:+,} |")
    print()


class SelfTest(unittest.TestCase):
    def test_buckets_are_exclusive(self):
        cases = [
            ("git", b"builtin/add.c", PRODUCT),
            ("git", b"builtin/bugreport.c", PRODUCT),
            ("git", b"compat/mingw.c", COMPAT_OUT_OF_SCOPE),
            ("git", b"compat/regex/regex.c", EXTRAS),
            ("git", b"perl/Git/SVN.pm", COMPAT_OUT_OF_SCOPE),
            ("git", b"perl/fromcpan/Error.pm", EXTRAS),
            ("git", b"git-svn.perl", COMPAT_OUT_OF_SCOPE),
            ("git", b"git-send-email.perl", COMPAT_OUT_OF_SCOPE),
            ("git", b"transport-helper.c", COMPAT_OUT_OF_SCOPE),
            ("git", b"http-push.c", COMPAT_OUT_OF_SCOPE),
            ("git", b"src/loose.rs", COMPAT_OUT_OF_SCOPE),
            ("git", b"t/helper/test-run.c", TESTS),
            ("git", b"Documentation/git.txt", DOCS),
            ("git", b"po/de.po", BUILD),
            ("git", b"contrib/tests/README.md", EXTRAS),
            ("gitoxide", b"gix-ref/src/store.rs", PRODUCT),
            ("gitoxide", b"gix-ref/tests/fixtures/README.md", TESTS),
            ("gitoxide", b"gix-testtools/src/lib.rs", TESTS),
            ("gitoxide", b"gix-ref/Cargo.toml", BUILD),
            ("gitoxide", b"gix/examples/demo.rs", EXTRAS),
            ("rgit", b"crates/rgit-core/src/write/lock.rs", PRODUCT),
            ("rgit", b"formal/spec/RgitSpec/PathSafety.lean", TESTS),
            ("rgit", b"scripts/loc-report.py", BUILD),
        ]
        for profile, path, expected in cases:
            with self.subTest(profile=profile, path=path):
                self.assertEqual([label for label in BUCKETS if bucket(path, profile) == label],
                                 [expected])
        self.assertTrue(is_lockfile(b"crates/demo/Cargo.lock"))
        self.assertTrue(is_lockfile(b"demo/package-lock.json"))
        self.assertFalse(is_lockfile(b"crates/rgit-core/src/write/lock.rs"))

    def test_loccount_colons(self):
        output = b"./src/a:b:c.rs:Rust:21:13\n./docs/note.md:Markdown:4:0\n"
        self.assertEqual(list(parse_loccount(output)),
                         [(b"src/a:b:c.rs", 21), (b"docs/note.md", 4)])

    def test_empty_git_tree(self):
        self.assertEqual(index_tree({}, "sha1"), "4b825dc642cb6eb9a060e54bf8d69288fbee4904")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--repo", action="append", type=Path, metavar="CHECKOUT",
                        help="checkout root (repeatable, defaults to ~/github/{rgit,gitoxide,git})")
    parser.add_argument("--rgit", type=Path, metavar="CHECKOUT",
                        help="report on one rgit checkout without defaulting to other repositories")
    parser.add_argument("--format", choices=("markdown", "json"), default="markdown")
    parser.add_argument("--list-skipped", action="store_true", help="print every skipped path")
    parser.add_argument("--self-test", action="store_true", help="run unit tests without Git or loccount")
    args = parser.parse_args()
    if args.self_test:
        return 0 if unittest.main(argv=[sys.argv[0]], exit=False).result.wasSuccessful() else 1

    repos = []
    if args.rgit is not None and args.repo:
        parser.error("--rgit and --repo are mutually exclusive")
    inputs = [args.rgit] if args.rgit is not None else args.repo or DEFAULT_REPOS
    for path in inputs:
        repo = path.expanduser().resolve()
        if not repo.is_dir():
            print(f"Skipping missing checkout {repo}", file=sys.stderr)
        elif repo not in repos:
            repos.append(repo)
    if not repos:
        if args.format == "json":
            print(json.dumps({"status": "skipped", "reason": "no checkout found"}))
        return int(args.rgit is not None)

    loccount = str(LOC_BIN) if LOC_BIN.is_file() else "loccount"
    try:
        version = run(None, loccount, "-V").stdout.decode().strip()
        if version != "loccount 2.29":
            raise ValueError(f"expected loccount 2.29, found {version}")
    except FileNotFoundError:
        if args.format == "json":
            print(json.dumps({"status": "skipped", "reason": "loccount 2.29 is unavailable"}))
            return 0
        print("loccount 2.29 is unavailable", file=sys.stderr)
        return 1
    except (OSError, ValueError) as error:
        print(error, file=sys.stderr)
        return 1
    if args.format == "markdown":
        print(f"{version} (-k -i --no-duplicates --no-gitmodules)\n")
    reports = []
    failed = False
    for repo in repos:
        try:
            result = report(repo, loccount, args.list_skipped, args.format)
            if args.format == "json":
                reports.append(result)
        except (OSError, ValueError) as error:
            print(f"{repo}: {error}", file=sys.stderr)
            failed = True
    if args.format == "json" and not failed:
        print(json.dumps({"status": "ok", "loccount": version, "reports": reports}, indent=2))
    return int(failed)


if __name__ == "__main__":
    sys.exit(main())
