#!/usr/bin/env python3
"""Replay a commit DAG in two disposable repositories and compare every step."""

import argparse
import bench_commands as commands
from collections import Counter, defaultdict
import hashlib
import json
import math
import os
from pathlib import Path
import platform
import random
import re
import shutil
import subprocess
import sys
import tempfile
import time

from bench_rgit_vs_git import ROOT, isolated_env

TOOLS = ("git", "rgit")
READS = dict(
    status="status --porcelain=v2 -b",
    diff="diff --stat",
    log="log -n 50 --oneline",
    **{"rev-list": "rev-list --count HEAD", "for-each-ref": "for-each-ref"},
    grep="grep -F the",
)
MAINT = {
    "repack": "repack -ad --write-midx --write-bitmap-index",
    "commit-graph": "commit-graph write --reachable --changed-paths",
}
OPS = [*READS, "blame", "push", "fetch", "pull", *MAINT, "fsck"]
ENV = dict(
    isolated_env(ROOT),
    GIT_NO_LAZY_FETCH="1",
    GIT_NO_REPLACE_OBJECTS="1",
    GIT_EDITOR="false",
    GIT_MERGE_AUTOEDIT="no",
)
for key in ("GIT_SSL_CAINFO", "RGIT_HTTP_CA_DER", "RGIT_TRANSPORT_TELEMETRY"):
    ENV.pop(key)


def git(path, *args, data=None, env=ENV):
    return commands.check_output(
        ["git", *args], cwd=path, env=env, input=data, stderr=subprocess.PIPE
    )


def local_mirror(source, first, fast):
    """Only expose a private object store to checkout and maintenance."""
    if fast and os.name == "posix" and source.stat().st_dev == first.stat().st_dev:
        try:
            # Let Git construct fresh refs and config. Never copy source hooks,
            # locks, worktree pointers or config into a runnable repository.
            with tempfile.TemporaryDirectory(dir=first.parent) as scratch:
                staging = Path(scratch) / "mirror"
                git(first, "clone", "--mirror", "--local", str(source), staging)
                objects = staging / "objects"
                if (objects / "info/alternates").exists():
                    raise OSError("dependent object store")
                private = Path(scratch) / "private"
                # The staging links are read-only inputs. Break every link,
                # including loose objects and mutable pack sidecars, before use.
                if sys.platform == "darwin":
                    commands.check_output(
                        ["cp", "-cR", objects, private], env=ENV, stderr=subprocess.PIPE
                    )
                else:
                    shutil.copytree(objects, private)
                objects.rename(Path(scratch) / "links")
                private.rename(objects)
                staging.rename(first / ".git")
                return "local"
        except (OSError, subprocess.CalledProcessError):
            if (first / ".git").exists():
                raise
    git(first, "clone", "--mirror", "--no-local", str(source), ".git")
    return "transport"


def rev(path, name="HEAD"):
    return git(path, "rev-parse", "--verify", "--end-of-options", name).decode().strip()


def rev_or_none(path, name):
    try:
        return rev(path, name + "^{commit}")
    except subprocess.CalledProcessError:
        return None


def measure(path, argv, env, trace):
    with tempfile.TemporaryFile() as out, tempfile.TemporaryFile() as err:
        stats = path.parent / "trace"
        if trace:
            argv = ["strace", "-f", "-c", "-o", stats, *argv]
        start = time.perf_counter()
        with commands.process(
            argv, cwd=path, env=env, stdin=subprocess.DEVNULL, stdout=out, stderr=err
        ) as child:
            u = commands.wait_usage(child)
            wall = (time.perf_counter() - start) * 1000
        out.seek(0)
        digest = hashlib.sha256()
        while block := out.read(65536):
            digest.update(block)
        err.seek(0)
        result = dict(
            exit_code=child.returncode,
            wall_ms=wall,
            user_ms=None if u is None else u.ru_utime * 1000,
            sys_ms=None if u is None else u.ru_stime * 1000,
            total_cpu_ms=None if u is None else (u.ru_utime + u.ru_stime) * 1000,
            peak_rss_mib=None if u is None else u.ru_maxrss / (1048576 if sys.platform == "darwin" else 1024),
            in_blocks=None if u is None else u.ru_inblock,
            out_blocks=None if u is None else u.ru_oublock,
            stdout_sha256=digest.hexdigest(),
            stderr=err.read(2048).decode(errors="replace"),
        )
        if trace:
            result["syscalls"] = stats.read_text()
        return result


class Halt(Exception):
    """Stop at the first unsafe continuation, preserving the partial report."""


def mismatch(row, note, fatal=False):
    row["parity"].update(status="mismatch")
    row["parity"]["notes"].append(note)
    if fatal:
        raise Halt(note)


class Run:
    def __init__(self, tmp, args, report):
        self.root = tmp
        self.args = args
        self.report = report
        self.work = [tmp / t / "work" for t in TOOLS]
        self.step = "init"
        self.active = set(args.ops.split(",")) - set(args.skip_ops.split(","))
        self.mapping = report["mapping"]

    def pair(self, *args, env=ENV, secondary=False, allowed=(0,), fatal=True):
        family = args[0]
        row = dict(
            op_index=len(self.report["operations"]) + 1,
            op_family=family,
            step_label=self.step,
            argv_summary=list(args),
            parity=dict(
                status="ok", tree_oid_match=None, commit_oid_match=None, stdout_match=None, notes=[]
            ),
        )
        for tool, work in zip(TOOLS, self.work):
            path = work.parent / "reader" if secondary else work
            oracle = family == "fsck" and not self.args.native_fsck
            exe = "git" if tool == "git" or oracle else self.args.rgit
            row[tool] = measure(path, [exe, *args], env, self.args.syscalls)
        self.report["operations"].append(row)
        a, b = row["git"], row["rgit"]
        same = a["stdout_sha256"] == b["stdout_sha256"]
        row["parity"]["stdout_match"] = same
        if a["exit_code"] != b["exit_code"] or a["exit_code"] not in allowed:
            mismatch(row, f"exit codes {a['exit_code']} / {b['exit_code']}", fatal)
        if not same:
            if family in (*READS, "blame", "fsck"):
                mismatch(row, "stdout differs")
            else:
                row["parity"]["notes"].append("porcelain output differs")
        for metric, limit in (("wall_ms", self.args.max_wall_ratio),
                              ("total_cpu_ms", self.args.max_cpu_ratio)):
            if limit and b[metric] > limit * a[metric]:
                ratio = b[metric] / a[metric] if a[metric] else math.inf
                raise Halt(f"{family} {metric} ratio {ratio:.3f} exceeds budget {limit:g}")
        return row

    def fetch_all(self, source, upstream, ref):
        """Refresh already packed wildcard namespaces against fixed local snapshots."""
        first, second = self.work
        first.mkdir(parents=True)
        git(first, "init", "-b", "main")
        git(first, "config", "gc.auto", "0")
        expected = {}
        snapshots = self.report["metadata"]["branches"] = {}
        for name, remote in (("origin", source), ("upstream", upstream)):
            if not remote:
                continue
            heads = git(
                remote, "for-each-ref", "--format=%(refname:strip=2) %(objectname)", "refs/heads"
            )
            snapshots[name] = dict(
                count=len(heads.splitlines()), sha256=hashlib.sha256(heads).hexdigest()
            )
            for line in heads.splitlines():
                branch, oid = line.split()
                expected[name.encode() + b"/" + branch] = oid
            git(first, "remote", "add", name, str(remote))
            git(first, "fetch", name)
        branch = ref.removeprefix("refs/heads/")
        git(first, "checkout", "-B", "main", "--track", "origin/" + branch)
        git(first, "pack-refs", "--all")

        def tracking(path):
            rows = git(
                path,
                "for-each-ref",
                "--format=%(refname:strip=2) %(objectname) %(symref)",
                "refs/remotes",
            )
            return dict(line.split() for line in rows.splitlines() if len(line.split()) == 2)

        if tracking(first) != expected:
            raise Halt("incomplete wildcard seed")
        shutil.copytree(first, second, symlinks=True)
        cases = [("tracked branch", ["origin", ref]), ("origin wildcard", ["origin"])]
        if upstream:
            cases.append(("both wildcards", ["--multiple", "origin", "upstream"]))
        for self.step, targets in cases:
            for path in self.work:
                (path / ".git/FETCH_HEAD").unlink(missing_ok=True)
            flags = ["--progress"] if self.args.progress else []
            row = self.pair("fetch", "--prune", *flags, *targets, fatal=False)
            fetched_ids = []
            for tool, path in zip(TOOLS, self.work):
                if tracking(path) != expected:
                    mismatch(row, tool + " tracking refs differ")
                fetched = path / ".git/FETCH_HEAD"
                lines = fetched.read_bytes().splitlines() if fetched.exists() else []
                row[tool]["fetch_head_entries"] = len(lines)
                fetched_ids.append(Counter(line.partition(b"\t")[0] for line in lines))
                if not lines:
                    mismatch(row, tool + " did not publish FETCH_HEAD")
            if fetched_ids[0] != fetched_ids[1]:
                mismatch(row, "FETCH_HEAD object IDs or multiplicities differ")

    def setup(self, source, base):
        for p in self.work:
            p.mkdir(parents=True)
        if base:
            # One mirror, copied after checkout, preserves all advertised refs and packs.
            first, second = self.work
            mirror = local_mirror(source, first, getattr(self.args, "fast_local_mirror", False))
            git(first, "--git-dir=.git", "config", "core.bare", "false")
            git(first, "config", "--remove-section", "remote.origin")
            git(first, "checkout", "-q", "--detach", base)
            # Read the seed facts before the copies exist. A probe that ran in
            # one tool's copy alone would warm only that tool's page cache.
            seed = dict(
                mirror=mirror,
                base=base,
                refs=len(git(first, "for-each-ref").splitlines()),
                packs=len(list((first / ".git/objects/pack").glob("*.pack"))),
            )
            if mirror == "local" and sys.platform == "darwin":
                # An APFS clone shares extents, never inodes or cached pages.
                # The checkout and the probe above warmed the seed, so both
                # tools get a clone of it and start equally cold.
                origin = self.root / "seed"
                first.rename(origin)
                for p in self.work:
                    p.mkdir(exist_ok=True)
                    commands.check_output(
                        ["cp", "-cR", str(origin) + "/.", p], env=ENV, stderr=subprocess.PIPE
                    )
                shutil.rmtree(origin)
                seed["copies"] = "clone"
            else:
                # A byte copy reads the seed and writes the copy, caching both.
                shutil.copytree(first, second, symlinks=True, dirs_exist_ok=True)
                seed["copies"] = "bytes"
            for p in self.work:
                if rev(p) != base or git(p, "status", "--porcelain"):
                    raise Halt("dirty or incorrect window seed")
            self.report["seed"] = seed
        else:
            self.pair("init", "-q", "-b", "replay")
        for p in self.work:
            git(p, "config", "gc.auto", "0")
            if self.active.intersection(("push", "fetch", "pull")):
                git(p, "init", "--bare", "-b", "main", "../remote")
                git(p, "clone", "../remote", "../reader")

    def checkpoint(self, oid, hot):
        self.report["checkpoints"].append(self.step)
        for family, cmd in READS.items():
            if family in self.active:
                self.pair(*cmd.split(), allowed=(0, 1) if family == "grep" else (0,), fatal=False)
        if "blame" in self.active:
            if not hot:
                # Merges and deletions may have no newly written text file.
                entries = git(self.work[0], "ls-tree", "-rzl", "HEAD").split(b"\0")
                for entry in entries[:-1]:
                    info, name = entry.split(b"\t", 1)
                    mode, _, blob, size = info.split()
                    if mode.startswith(b"100") and 0 < int(size) <= 65536:
                        if b"\0" not in git(self.work[0], "cat-file", "blob", blob):
                            hot = os.fsdecode(name)
                            break
            if hot:
                self.pair("blame", "--line-porcelain", "HEAD", "--", hot, fatal=False)
            else:
                self.report.setdefault("skips", []).append(
                    f"{self.step}: no small text file for blame"
                )
        # A topo walk can switch to a sibling. Give each line a fast-forwardable remote.
        if self.active.intersection(("push", "fetch", "pull")):
            branch = "step-" + str(len(self.report["checkpoints"]))
            if "push" in self.active:
                row = self.pair("push", "../remote", "HEAD:refs/heads/" + branch, fatal=False)
                self.verify_remote(row, "remote", "refs/heads/" + branch, oid)
            else:
                for p in self.work:
                    git(p, "push", "../remote", "HEAD:refs/heads/" + branch)
            if "fetch" in self.active:
                row = self.pair("fetch", "origin", secondary=True, fatal=False)
                self.verify_remote(row, "reader", "refs/remotes/origin/" + branch, oid)
            if "pull" in self.active:
                for p in self.work:
                    reader = p.parent / "reader"
                    if "fetch" not in self.active:
                        git(reader, "fetch", "origin")
                    start = git(p, "rev-list", "--parents", "-1", "HEAD").split()
                    if rev_or_none(reader, oid):
                        git(reader, "checkout", "-q", "-B", "main", start[min(1, len(start) - 1)])
                row = self.pair("pull", "--ff-only", "origin", branch, secondary=True, fatal=False)
                self.verify_remote(row, "reader", "HEAD", oid)
        for family, cmd in MAINT.items():
            if family in self.active:
                self.pair(*cmd.split(), fatal=False)
        if "fsck" in self.active:
            row = self.pair("fsck", "--strict", "--no-dangling", fatal=False)
            if any(row[t]["stderr"] for t in TOOLS):
                mismatch(row, "fsck diagnostics")
            if self.args.native_fsck:
                # Keep the independent integrity check on rgit's output.
                oracle = measure(self.work[1], ["git", *row["argv_summary"]], ENV, False)
                row["git_oracle"] = oracle
                if (oracle["exit_code"] or oracle["stderr"]
                        or oracle["stdout_sha256"] != row["git"]["stdout_sha256"]):
                    mismatch(row, "C Git fsck failed on rgit output")

    def verify_remote(self, row, directory, name, oid):
        for tool, p in zip(TOOLS, self.work):
            try:
                if rev(p.parent / directory, name) == oid:
                    continue
            except subprocess.CalledProcessError:
                pass
            mismatch(row, tool + " destination ref differs")

    def replay(self, source, tip, base):
        history = (
            git(source, "rev-list", "--topo-order", "--reverse", base + ".." + tip if base else tip)
            .decode()
            .splitlines()
        )
        history = history[: self.args.max_commits]
        if not history:
            raise Halt("empty range")
        if len(tip) != 40:
            raise Halt("only SHA-1 replay is supported")
        self.setup(source, base)
        names = defaultdict(list)
        if self.args.command == "synth":
            for line in (
                git(source, "for-each-ref", "--format=%(objectname) %(refname)")
                .decode()
                .splitlines()
            ):
                target, name = line.split()
                names[target].append(name)
        current = base
        for n, oid in enumerate(history, 1):
            self.step = f"{n} {oid[:12]}"
            headers, _, message = git(source, "cat-file", "commit", oid).partition(b"\n\n")
            tree = headers.splitlines()[0].split()[1].decode()
            parents = [p.decode() for p in re.findall(rb"^parent (\w+)$", headers, re.M)]
            mapped = [self.mapping[p]["git"] if p in self.mapping else p for p in parents]
            env = ENV.copy()
            expected = [b"tree " + tree.encode(), *(b"parent " + p.encode() for p in mapped)]
            for role in ("author", "committer"):
                line = next(x for x in headers.splitlines() if x.startswith(role.encode() + b" "))
                expected.append(line)
                identity, email, date = re.fullmatch(rb"\w+ (.*) <(.*)> (.*)", line).groups()
                for key, value in zip(("NAME", "EMAIL", "DATE"), (identity, email, b"@" + date)):
                    env[f"GIT_{role.upper()}_{key}"] = os.fsdecode(value)
            body = b"\n".join(expected) + b"\n\n" + message
            # A signature changes the ID of every descendant. Recompute only
            # when a header must be omitted or a parent was actually remapped.
            extra_headers = len(headers.split(b"\n")) != len(expected)
            want = oid
            if extra_headers or mapped != parents:
                want = (
                    git(source, "hash-object", "-t", "commit", "--stdin", data=body)
                    .decode()
                    .strip()
                )
            if mapped and mapped[0] != current:
                self.pair("checkout", "--detach", mapped[0])
            elif not mapped and current:
                for p in self.work:
                    git(p, "checkout", "--orphan", "root-" + oid)
                    git(p, "read-tree", "--empty")
                    git(p, "clean", "-fdx")
            clean = False
            if len(mapped) > 1:
                row = self.pair(
                    "merge",
                    "--no-ff",
                    "--no-commit",
                    "--allow-unrelated-histories",
                    *mapped[1:],
                    env=env,
                    allowed=(0, 1),
                )
                conflict = row["git"]["exit_code"] == 1
                if any(
                    bool(git(p, "ls-files", "-u")) != conflict
                    or not (p / ".git/MERGE_HEAD").exists()
                    for p in self.work
                ):
                    mismatch(row, "unexpected merge state", True)
                if not conflict:
                    trees = [git(p, "write-tree").decode().strip() for p in self.work]
                    row["parity"]["tree_oid_match"] = trees[0] == trees[1]
                    if trees[0] != trees[1]:
                        mismatch(row, "automatic merge trees differ")
                    clean = trees == [tree, tree]
                row["classification"] = "clean-merge" if clean else "manual-resolution"
                if not clean:
                    for p in self.work:
                        git(p, "read-tree", "--reset", "-u", "HEAD")
                        git(p, "clean", "-fdx")
            hot = None
            if not clean:
                hot = apply_changes(source, self.work, parents, oid)
                row = self.pair("add", "-A", "-f")
                trees = [git(p, "write-tree").decode().strip() for p in self.work]
                row["parity"]["tree_oid_match"] = trees == [tree, tree]
                if trees != [tree, tree]:
                    mismatch(row, f"expected tree {tree}, got {trees}", True)
            for p in self.work:
                (p.parent / "message").write_bytes(message)
            row = self.pair(
                "commit",
                "-q",
                "--allow-empty",
                "--allow-empty-message",
                "--cleanup=verbatim",
                "-F",
                "../message",
                env=env,
            )
            ids = [rev(p) for p in self.work]
            trees = [rev(p, "HEAD^{tree}") for p in self.work]
            self.mapping[oid] = dict(
                zip(TOOLS, ids), tree=tree, expected=want, extra_headers=extra_headers
            )
            row["parity"].update(
                tree_oid_match=trees == [tree, tree], commit_oid_match=ids == [want, want]
            )
            if ids != [want, want] or trees != [tree, tree]:
                mismatch(row, f"expected {want} / {tree}, got {ids} / {trees}", True)
            current = want
            for p in self.work:
                git(p, "update-ref", "refs/replay/" + oid, want)
                for name in names[oid]:
                    git(p, "update-ref", name, want)
            if n % self.args.checkpoint_every == 0 or n == len(history):
                self.checkpoint(want, hot)


def apply_changes(source, work, parents, oid):
    raw = git(
        source,
        "diff-tree",
        "--root",
        "--no-commit-id",
        "-r",
        "--no-renames",
        "--no-abbrev",
        "-z",
        *parents[:1],
        oid,
    )
    fields = iter(raw.split(b"\0")[:-1])
    writes = []
    for header, name in zip(fields, fields):
        old, mode, _, blob, _ = header.split()
        path = Path(os.fsdecode(name))
        if path.is_absolute() or any(part.lower() in ("..", ".git") for part in path.parts):
            raise Halt("unsafe tree path")
        if b"160000" in (old[1:], mode):
            raise Halt("unsupported gitlink at " + str(path))
        if old != b":000000":
            for p in work:
                target = p / path
                if target.parent.resolve() != target.parent:
                    raise Halt("symlink ancestor")
                target.unlink()
                while target.parent != p:
                    target = target.parent
                    try:
                        target.rmdir()
                    except OSError:
                        break
        if mode != b"000000":
            writes.append((path, mode, blob))
    smallest = 65537
    hot = None
    # Exhaust the streaming helper, including its final status check.
    for data, (path, mode, _) in zip(blobs(source, [x[2] for x in writes]), writes):
        for p in work:
            target = p / path
            if target.parent.resolve() != target.parent:
                raise Halt("symlink ancestor")
            target.parent.mkdir(parents=True, exist_ok=True)
            if mode == b"120000":
                target.symlink_to(os.fsdecode(data))
            else:
                with target.open("xb") as f:
                    f.write(data)
                target.chmod(int(mode, 8) & 0o777)
                if 0 < len(data) < smallest and b"\0" not in data:
                    smallest = len(data)
                    hot = str(path)
    return hot


def blobs(source, oids):
    if not oids:
        return
    with tempfile.TemporaryFile() as batch:
        batch.write(b"\n".join(oids) + b"\n")
        batch.seek(0)
        with commands.process(
            ["git", "cat-file", "--batch"], cwd=source, env=ENV, stdin=batch, stdout=subprocess.PIPE
        ) as proc:
            for oid in oids:
                actual, kind, size = proc.stdout.readline().split()
                if actual != oid or kind != b"blob":
                    raise Halt("missing blob")
                yield proc.stdout.read(int(size))
                if proc.stdout.read(1) != b"\n":
                    raise Halt("short blob")
            if proc.wait():
                raise Halt("cat-file failed")


EXTENSIONS = (
    "rs py js ts go c h cpp java json md toml yml yaml txt html css sh png jpg pdf lock".split()
)
SIZES = (0, 128, 1024, 4096, 16384, 65536, 262144, 1048576, 4194304)


def shape(repo):
    depths, extensions, sizes = Counter(), Counter(), Counter()
    oids = []
    for entry in git(repo, "ls-tree", "-rzl", "HEAD").split(b"\0")[:-1]:
        info, name = entry.split(b"\t", 1)
        mode, kind, oid, size = info.split()
        if kind != b"blob":
            continue
        depths[str(name.count(b"/"))] += 1
        ext = Path(os.fsdecode(name)).suffix[1:].lower()
        extensions[ext if ext in EXTENSIONS else "other"] += 1
        sizes[str(next((n for n in SIZES if n >= int(size)), SIZES[-1]))] += 1
        oids.append(oid)
    binary = sum(b"\0" in data[:8000] for data in blobs(repo, oids))

    def count(*args):
        return int(git(repo, "rev-list", "--count", *args, "HEAD"))

    def refs(prefix):
        return len(git(repo, "for-each-ref", prefix).splitlines())

    commits = count()
    with commands.process(
        ["git", "log", "--root", "--no-renames", "--format=", "--name-only", "-z", "HEAD"],
        cwd=repo,
        env=ENV,
        stdout=subprocess.PIPE,
    ) as log:
        touched = sum(chunk.count(b"\0") for chunk in iter(lambda: log.stdout.read(65536), b""))
        if log.wait():
            raise Halt("cannot read history")
    return dict(
        files=len(oids),
        depths=depths,
        extensions=extensions,
        sizes=sizes,
        binary_ratio=binary / max(1, len(oids)),
        branches=refs("refs/heads"),
        tags=refs("refs/tags"),
        commits=commits,
        merge_ratio=count("--merges") / commits,
        average_touched=touched / commits,
    )


def synthetic(repo, profile, seed, scale):
    rng = random.Random(seed)

    def sample(key, default):
        counts = profile[key]
        return rng.choices(list(counts), list(counts.values()))[0] if counts else default

    def scaled(key, minimum):
        return max(minimum, round(profile[key] * scale))

    git(repo, "init", "-b", "main")
    paths = []
    for i in range(scaled("files", 2)):
        depth = int(sample("depths", 0))
        ext = sample("extensions", "txt")
        if depth < 0 or depth > 256 or ext not in [*EXTENSIONS, "other"]:
            raise ValueError("invalid shape")
        path = repo / ("d/" * depth) / f"file{i}.{ext}"
        path.parent.mkdir(parents=True, exist_ok=True)
        size = int(sample("sizes", 128))
        if size not in SIZES:
            raise ValueError("invalid size bucket")
        paths.append((path, size, rng.random() < profile["binary_ratio"]))

    def edit(files):
        for path, size, binary in files:
            data = (
                b"\0" + rng.randbytes(size)
                if binary
                else (f"the {rng.getrandbits(64):016x}\n".encode() * (size // 21 + 1))
            )
            path.write_bytes(data[:size])

    def commit(n, files):
        edit(files)
        git(repo, "add", "-A")
        git(repo, "commit", "--allow-empty", "-m", f"change {n}")

    commit(0, paths)
    total = scaled("commits", 4)
    merges = min((total - 1) // 3, max(1, round(total * profile["merge_ratio"])))
    touches = min(len(paths), max(1, round(profile["average_touched"] * scale)))
    for i in range(merges):
        git(repo, "checkout", "-b", f"side{i}")
        commit(3 * i + 1, paths[::2][:touches])
        git(repo, "checkout", "main")
        commit(3 * i + 2, paths[1::2][:touches])
        git(repo, "merge", "--no-ff", "-m", f"merge {i}", f"side{i}")
    for i in range(3 * merges + 1, total):
        commit(i, rng.sample(paths, touches))
    # Replay these lightweight names as their target commits become available.
    history = git(repo, "rev-list", "HEAD").splitlines()
    for key, kind in (("branches", "branch"), ("tags", "tag")):
        for i in range(scaled(key, 0) - (merges + 1 if key == "branches" else 0)):
            git(repo, kind, f"{kind}{i}", rng.choice(history))


def ratio(a, b):
    return b / a if a else None


def summary(rows, top):
    result = dict(totals={}, families={}, outliers={}, mismatches=[])
    groups = defaultdict(list)
    for row in rows:
        groups[row["op_family"]].append(row)
        if row["parity"]["status"] != "ok":
            result["mismatches"].append(row["op_index"])
    for tool in TOOLS:
        result["totals"][tool] = {
            k: None if any(r[tool][k] is None for r in rows) else sum(r[tool][k] for r in rows)
            for k in ("wall_ms", "user_ms", "sys_ms", "total_cpu_ms")
        }
        result["totals"][tool].update(
            peak_rss_mib=max((r[tool]["peak_rss_mib"] for r in rows
                              if r[tool]["peak_rss_mib"] is not None), default=None)
        )
    result.update(
        ops=len(rows),
        passed=len(rows) - len(result["mismatches"]),
        failed=len(result["mismatches"]),
        fsck="failed"
        if any(r["parity"]["status"] != "ok" for r in groups.get("fsck", []))
        else "passed"
        if "fsck" in groups
        else "not run",
    )
    for name, group in groups.items():
        family = result["families"][name] = dict(count=len(group))
        for tool in TOOLS:
            times = sorted(r[tool]["wall_ms"] for r in group)
            family[tool] = dict(
                total=sum(times),
                p50=times[math.ceil(len(times) * 0.5) - 1],
                p95=times[math.ceil(len(times) * 0.95) - 1],
            )
        a, b = [family[t]["total"] for t in TOOLS]
        family.update(ratio=ratio(a, b), delta=b - a)
    for title, key in (
        ("Wall ratio", "wall_ms"),
        ("Wall delta (ms)", "wall_ms"),
        ("Peak RSS ratio", "peak_rss_mib"),
    ):
        scores = []
        for r in rows:
            a, b = [r[t][key] for t in TOOLS]
            score = ratio(a, b) if "ratio" in title else b - a
            if score is not None:
                scores.append(dict(index=r["op_index"], value=score))
        result["outliers"][title] = sorted(scores, key=lambda x: -x["value"])[:top]
    return result


def save(report, out, top):
    rows = report["operations"]
    s = report["summary"] = summary(rows, top)
    lines = ["# Lifecycle replay", report.get("error", "")]

    lines.extend(report.get("skips", []))

    def table(title, header, values):
        lines.extend(["", "## " + title, "", header, "|".join(["---"] * len(header.split("|")))])
        for row in values:
            lines.append(" | ".join(f"{x:.3f}" if isinstance(x, float) else str(x) for x in row))

    if s["failed"]:
        table(
            "Parity mismatches",
            "Index|Step|Command|Reason",
            [
                (
                    i,
                    rows[i - 1]["step_label"],
                    rows[i - 1]["op_family"],
                    ", ".join(rows[i - 1]["parity"]["notes"]),
                )
                for i in s["mismatches"]
            ],
        )
    lines.extend(
        [
            "",
            "~~~json",
            json.dumps(report["metadata"], indent=2),
            "~~~",
            "",
            f"{s['ops']} pairs, {s['passed']} passed, {s['failed']} failed. Strict fsck {s['fsck']}.",
        ]
    )
    table(
        "Lifetime totals",
        "Tool|Wall ms|User ms|System ms|CPU ms|Peak MiB",
        [[t, *v.values()] for t, v in s["totals"].items()],
    )
    if report["metadata"].get("mode") == "fetch-all":
        table(
            "Packed branch refresh (ms)",
            "Scope|Git|rgit|Ratio",
            [
                [
                    r["step_label"],
                    r["git"]["wall_ms"],
                    r["rgit"]["wall_ms"],
                    ratio(r["git"]["wall_ms"], r["rgit"]["wall_ms"]),
                ]
                for r in rows
            ],
        )
    table(
        "Families (ms)",
        "Command|Count|Git|rgit|Ratio|Delta|Git p50|Git p95|rgit p50|rgit p95",
        [
            [
                name,
                f["count"],
                f["git"]["total"],
                f["rgit"]["total"],
                f["ratio"],
                f["delta"],
                *(f[t][k] for t in TOOLS for k in ("p50", "p95")),
            ]
            for name, f in s["families"].items()
        ],
    )
    for title, ranking in s["outliers"].items():
        table(
            title,
            "Index|Step|Command|Value",
            [
                (
                    x["index"],
                    rows[x["index"] - 1]["step_label"],
                    rows[x["index"] - 1]["op_family"],
                    x["value"],
                )
                for x in ranking
            ],
        )
    out.parent.mkdir(parents=True, exist_ok=True)
    out.with_suffix(".json").write_text(json.dumps(report, indent=2) + "\n")
    out.with_suffix(".md").write_text("\n".join(lines) + "\n", errors="backslashreplace")
    print(
        out.with_suffix(".md"), s["ops"], "pairs,", s["failed"], "failed", report.get("error", "")
    )


def positive(x):
    if int(x) < 1:
        raise argparse.ArgumentTypeError("expected positive integer")
    return int(x)


def check_pin(source, pin, ref, strict, meta):
    tip = rev_or_none(source, pin)
    if not tip or (
        strict and (not rev_or_none(source, ref) or not ancestor(source, tip, rev(source, ref)))
    ):
        meta["history"] = "HISTORY_REWRITTEN"
        raise Halt(f"HISTORY_REWRITTEN: {pin} missing or unreachable from {ref}")
    return tip


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    sub = parser.add_subparsers(dest="command", required=True)
    extract = sub.add_parser("extract-shape")
    commands.options(extract)
    extract.add_argument("--repo", type=Path, required=True)
    extract.add_argument("--out", type=Path, required=True)
    corpus = {
        e["id"]: e for e in json.loads(Path(__file__).with_name("replay_corpus.json").read_text())
    }
    for name in ("replay", "verify-corpus", "fetch-all", "synth", "report"):
        p = sub.add_parser(name)
        p.add_argument("--out", type=Path)
        p.add_argument("--top", type=positive, default=10)
        if name == "report":
            p.add_argument("input", type=Path)
            continue
        commands.options(p)
        p.add_argument("--max-wall-ratio", type=commands.positive)
        p.add_argument("--max-cpu-ratio", type=commands.positive)
        p.add_argument("--syscalls", action="store_true")
        p.add_argument("--rgit", default=str(ROOT / "target/release/rgit"))
        if name == "synth":
            p.add_argument("--shape", type=Path, required=True)
            p.add_argument("--scale", type=float, default=0.05)
            p.add_argument("--seed", type=int, default=42)
        else:
            g = p.add_mutually_exclusive_group(required=True)
            g.add_argument("--local-repo", type=Path)
            if name == "replay":
                p.add_argument("--fast-local-mirror", action="store_true",
                               help="seed local replay windows without repacking")
            g.add_argument("--corpus", choices=corpus)
            p.add_argument("--strict-ref", action="store_true")
            p.add_argument("--checkpoint")
            p.add_argument("--ref", default="HEAD")
            if name == "fetch-all":
                upstream = p.add_mutually_exclusive_group()
                upstream.add_argument("--upstream-corpus", choices=corpus)
                upstream.add_argument("--upstream-repo", type=Path)
                p.add_argument("--progress", action="store_true")
                p.set_defaults(
                    base=None,
                    last_n=None,
                    full=False,
                    ops="fetch",
                    skip_ops="",
                    max_commits=None,
                    checkpoint_every=None,
                )
                continue
            g = p.add_mutually_exclusive_group()
            g.add_argument("--base")
            g.add_argument("--last-n", type=positive)
            g.add_argument("--full", action="store_true")
        p.add_argument("--max-commits", type=positive)
        p.add_argument("--checkpoint-every", type=positive)
        p.add_argument("--native-fsck", action="store_true",
                       help="time native fsck and also check rgit output with C Git")
        p.add_argument("--ops", default=",".join(OPS))
        p.add_argument("--skip-ops", default="")
    a = parser.parse_args()
    if getattr(a, "fast_local_mirror", False) and not a.local_repo:
        parser.error("--fast-local-mirror requires --local-repo")
    if a.command != "report":
        commands.configure(a)
    if a.command == "extract-shape":
        a.out.parent.mkdir(parents=True, exist_ok=True)
        try:
            a.out.write_text(json.dumps(shape(a.repo), indent=2) + "\n")
        except commands.Timeout as error:
            a.out.write_text(json.dumps(error.details, indent=2) + "\n")
            a.out.with_suffix(".md").write_text(str(error) + "\n")
            return 1
        return 0
    if a.command == "report":
        save(json.loads(a.input.read_text()), a.out or a.input, a.top)
        return 0
    if a.max_cpu_ratio and not hasattr(os, "wait4"):
        parser.error("--max-cpu-ratio needs Unix wait4")
    if a.syscalls and (sys.platform != "linux" or not shutil.which("strace")):
        parser.error("--syscalls needs Linux strace")
    if (set(a.ops.split(",")) | set(a.skip_ops.split(","))) - set(OPS) - {""}:
        parser.error("unknown operation, choose from " + ",".join(OPS))
    a.rgit = shutil.which(a.rgit)
    if not a.rgit and a.command != "verify-corpus":
        parser.error("build release rgit or pass --rgit")
    entry = corpus.get(getattr(a, "corpus", None), {})
    if entry and a.checkpoint:
        parser.error("cannot override a corpus pin")
    a.checkpoint_every = a.checkpoint_every or entry.get("checkpoint_every", 5)
    out = a.out or ROOT / ".local/replay-reports" / (
        entry.get("id", a.command) + "-" + time.strftime("%Y%m%d-%H%M%S")
    )
    meta = dict(
        os=platform.platform(),
        cpu=platform.processor() or platform.machine(),
        command_timeout=a.command_timeout,
        total_timeout=a.total_timeout,
        max_wall_ratio=a.max_wall_ratio,
        max_cpu_ratio=a.max_cpu_ratio,
        history="unchecked",
        syscalls=a.syscalls,
        max_commits=a.max_commits,
        checkpoint_every=a.checkpoint_every,
        ops=a.ops,
        skip_ops=a.skip_ops,
        native_fsck=getattr(a, "native_fsck", False),
    )
    report = dict(metadata=meta, operations=[], mapping={}, checkpoints=[])
    with tempfile.TemporaryDirectory() as folder:
        tmp = Path(folder).resolve()
        source = tmp / "source"
        try:
            meta["git"] = git(ROOT, "--version").decode().strip()
            if a.command == "synth":
                if not math.isfinite(a.scale) or a.scale <= 0:
                    parser.error("scale must be positive")
                source.mkdir()
                synthetic(source, json.loads(a.shape.read_text()), a.seed, a.scale)
                meta.update(repo="synthetic", seed=a.seed, scale=a.scale)
                pin, ref, base, window, strict = rev(source), "HEAD", None, None, False
            else:
                meta["repo"] = entry.get("id", "local")
                if entry:
                    git(tmp, "clone", "--mirror", entry["url"], source)
                else:
                    source = a.local_repo.resolve()
                pin = entry.get("checkpoint_oid") or a.checkpoint or rev(source)
                ref = entry.get("ref", a.ref)
                strict = a.strict_ref
                base, window = a.base, a.last_n
                if (
                    a.command != "fetch-all"
                    and not (base or window or a.full)
                    and entry.get("default_mode") == "window"
                ):
                    base, window = entry.get("window_base_oid"), entry.get("window_commits")
            meta.update(checkpoint=pin, ref=ref, strict_ref=strict)
            tip = check_pin(source, pin, ref, strict, meta)
            if git(source, "rev-parse", "--is-shallow-repository").strip() == b"true":
                raise Halt("shallow source cannot establish complete lineage")
            if window:
                base = rev_or_none(source, f"{tip}~{window}")
            if base:
                original = base
                base = rev_or_none(source, base)
                if not base or not ancestor(source, base, tip):
                    meta["history"] = "HISTORY_REWRITTEN"
                    raise Halt(f"HISTORY_REWRITTEN: invalid base {original}")
            meta.update(history="verified", base=base, checkpoint=tip)
            if a.command != "verify-corpus":
                a.rgit = str(Path(a.rgit).absolute())
                meta["rgit"] = (
                    commands.check_output([a.rgit, "--version"], env=ENV).decode().strip()
                )
                run = Run(tmp, a, report)
                if a.command == "fetch-all":
                    upstream = a.upstream_repo.resolve() if a.upstream_repo else None
                    if a.upstream_corpus:
                        other = corpus[a.upstream_corpus]
                        upstream = tmp / "upstream"
                        git(tmp, "clone", "--mirror", other["url"], upstream)
                        meta.update(
                            upstream=other["id"], upstream_checkpoint=other["checkpoint_oid"]
                        )
                        check_pin(upstream, other["checkpoint_oid"], other["ref"], strict, meta)
                    if ref == "HEAD":
                        ref = git(source, "symbolic-ref", "HEAD").decode().strip()
                    meta.update(ref=ref, mode="fetch-all", progress=a.progress, ops="fetch")
                    run.fetch_all(source, upstream, ref)
                else:
                    run.replay(source, tip, base)
        except commands.Timeout as error:
            report.update(error=str(error), **error.details)
        except (Halt, ValueError, OSError, subprocess.CalledProcessError) as e:
            report["error"] = (
                str(e) + " " + (getattr(e, "stderr", None) or b"").decode(errors="replace")
            )
    save(report, out, a.top)
    return int("error" in report or report["summary"]["failed"] > 0)


def ancestor(repo, a, b):
    return (
        commands.run(["git", "merge-base", "--is-ancestor", a, b], cwd=repo, env=ENV).returncode
        == 0
    )


if __name__ == "__main__":
    sys.exit(main())
