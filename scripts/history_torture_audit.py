#!/usr/bin/env python3
"""Compare rgit with Git across history. Findings go to JSONL, not the exit status."""

import argparse
from collections import defaultdict, deque
from concurrent.futures import ThreadPoolExecutor
from contextlib import ExitStack
import hashlib
import json
import math
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tempfile
import threading
import time

import bench_commands as commands
from bench_rgit_vs_git import ROOT, executable
from replay_lifecycle_bench import ENV, MAINT, READS, blobs

ENV = dict(
    ENV,
    GIT_CONFIG_COUNT="1",
    GIT_CONFIG_KEY_0="gc.auto",
    GIT_CONFIG_VALUE_0="0",
    GIT_ATTR_NOSYSTEM="1",
    TZ="UTC",
)
EMPTY = "4b825dc642cb6eb9a060e54bf8d69288fbee4904"
MERGE = ["merge", "--no-ff", "--no-commit", "--allow-unrelated-histories"]
BINARY = ["-M", "--binary", "--full-index"]
MODES = {
    "default": [],
    "renames-binary": BINARY,
    "histogram": ["--histogram"],
    "patience": ["--patience"],
}
OPS = {**READS, **MAINT, "fsck": "fsck --strict --no-dangling"}
SIDES = ("git", "rgit")


def git(repo, *args, data=None):
    return commands.check_output(["git", *args], cwd=repo, env=ENV, stderr=subprocess.PIPE, input=data)


def oid(repo, *args, data=None):
    return git(repo, *args, data=data).decode().strip()


def probe(repo, *args):
    try:
        return oid(repo, *args)
    except subprocess.CalledProcessError:
        return None


def copy_repo(source, dest):
    if dest.exists() or dest.is_symlink():
        raise ValueError("copy destination must be new")
    if sys.platform == "darwin":
        try:
            commands.check_output(["cp", "-cR", source, dest], env=ENV, stderr=subprocess.PIPE)
            return
        except subprocess.CalledProcessError:
            if dest.exists():
                shutil.rmtree(dest)
    shutil.copytree(source, dest, symlinks=True)


def mirror(source, repo, tip):
    """Read only Git plumbing from the source. Never inherit hooks, config or gitdirs."""
    commit = oid(source, "rev-parse", "--verify", "--end-of-options", tip + "^{commit}")
    if len(commit) != 40 or oid(source, "rev-parse", "--is-shallow-repository") != "false":
        raise ValueError("expected a complete SHA-1 repository")
    objects = Path(
        os.fsdecode(
            git(source, "rev-parse", "--path-format=absolute", "--git-path", "objects").rstrip(b"\n")
        )
    )
    repo.mkdir()
    git(repo, "init", "-q", "-b", "audit")
    meta = repo / ".git"
    shutil.rmtree(meta / "objects")
    copy_repo(objects, meta / "objects")
    store = meta / "objects"
    if (store / "info/alternates").exists() or any(p.is_symlink() for p in store.rglob("*")):
        raise ValueError("expected an independent object store without symlinks")
    # One packed snapshot avoids tens of thousands of loose ref writes per slot.
    refs = git(source, "for-each-ref", "--format=%(objectname) %(refname)")
    (meta / "packed-refs").write_bytes(refs)
    (meta / "HEAD").write_text(commit + "\n")
    git(repo, "config", "gc.auto", "0")
    if oid(repo, "hash-object", "-w", "-t", "tree", "--stdin", data=b"") != EMPTY:
        raise ValueError("unexpected empty tree")
    return commit


def run(repo, binary, args, *, env=ENV, patch=None, save=None):
    """Measure just the child. Spool patches on disk and bound diagnostics."""
    with ExitStack() as stack:
        out = stack.enter_context(save.open("w+b") if save else tempfile.TemporaryFile())
        err = stack.enter_context(tempfile.TemporaryFile())
        stdin = stack.enter_context(patch.open("rb")) if patch else subprocess.DEVNULL
        start = time.perf_counter()
        try:
            with commands.process(
                [binary, *args], cwd=repo, env=env, stdin=stdin, stdout=out, stderr=err
            ) as child:
                usage = commands.wait_usage(child)
                code = child.returncode
        except commands.Timeout as exc:
            if exc.details["scope"] == "total":
                raise
            code, usage = 124, None
            err.write(b"command timed out")
        wall = (time.perf_counter() - start) * 1000
        out.seek(0)
        digest = hashlib.sha256()
        while chunk := out.read(131072):
            digest.update(chunk)
        err.seek(0)
        out.seek(0)
        return dict(
            exit_code=code,
            wall_ms=wall,
            total_cpu_ms=None if usage is None else 1000 * (usage.ru_utime + usage.ru_stime),
            peak_rss_mib=None
            if usage is None
            else usage.ru_maxrss / (1048576 if sys.platform == "darwin" else 1024),
            stdout_sha256=digest.hexdigest(),
            **({"stdout": out.read(2048).decode(errors="replace")} if args[0] == "fsck" else {}),
            stderr=err.read(2048).decode(errors="replace"),
        )


def fsck(repo):
    result = run(repo, "git", ["fsck", "--strict", "--no-dangling"])
    return dict(
        rgit_fsck_ok=result["exit_code"] == 0,
        rgit_fsck_stderr=result["stderr"],
        rgit_fsck_stdout=result["stdout"],
    )


def pair(args, repos, argv, **kwargs):
    return [run(p, exe, argv, **kwargs) for p, exe in zip(repos, ("git", args.rgit))]


def event(context, op, results, **fields):
    row = dict(context, op=op, **fields)
    for side, result in zip(SIDES, results):
        if result is not None:
            row[side] = result
            row[side + "_exit"] = result["exit_code"]
            row[side + "_stderr"] = result["stderr"]
    return row


def compare(row, output=False, allowed=(0,)):
    if row["git_exit"] != row["rgit_exit"]:
        return "exit_mismatch"
    if row["git_exit"] not in allowed:
        return "both_failed"
    if output and row["git"]["stdout_sha256"] != row["rgit"]["stdout_sha256"]:
        return "output_mismatch"
    return None


def record(log, repo, row, reason=None, *, complete=False, resync=None):
    row.update(status="pass", complete=complete)
    if reason == "skip:gitlink":
        row.update(status="skip", failure_signature=reason)
    elif reason:
        if row.get("sweep", {}).get("skip_failure_fsck"):
            row["rgit_fsck_skipped"] = True
        elif "rgit_fsck_ok" not in row:
            row.update(fsck(repo))
        row.update(status="fail", failure_signature=row["op"] + ":" + reason)
        if resync:
            row["resync_mode"] = resync
    log.write(row)


class Journal:
    def __init__(self, stream, command):
        self.stream = stream
        self.command = command
        self.lock = threading.Lock()

    def write(self, row):
        line = json.dumps(dict(row, command=self.command), sort_keys=True) + "\n"
        with self.lock:
            self.stream.write(line.encode())
            self.stream.flush()


def reset(repo, base, clear=True):
    meta = repo / ".git"
    if clear:
        for p in [*meta.glob("MERGE_*"), meta / "AUTO_MERGE", *meta.glob("*.lock")]:
            p.unlink(missing_ok=True)
        if base != EMPTY:
            (meta / "HEAD").write_text(base + "\n")
    git(repo, "read-tree", "--reset", "-u", base)
    git(repo, "clean", "-fdx")


def prepare(repo, base, source):
    try:
        reset(repo, base)
    except subprocess.CalledProcessError:
        # A previous failure may have left an unreadable index or missing object.
        shutil.rmtree(repo)
        copy_repo(source, repo)
        reset(repo, base)


def paths(repo, base, tree):
    if not tree or base == tree:
        return []
    try:
        raw = git(repo, "diff-tree", "-r", "--no-renames", "--name-only", "-z", base, tree)
        return [os.fsdecode(p) for p in raw.split(b"\0")[:-1][:50]]
    except subprocess.CalledProcessError:
        return None


def stages(repo):
    result = defaultdict(list)
    try:
        raw = git(repo, "ls-files", "-u", "-z")
    except subprocess.CalledProcessError:
        return None
    for entry in raw.split(b"\0")[:-1]:
        fields, name = entry.split(b"\t", 1)
        mode, blob, stage = fields.decode().split()
        result[os.fsdecode(name)].append([int(stage), mode, blob])
    return result


def marker(repo, name):
    p = repo / name
    if p.parent.resolve() != p.parent:
        return None
    if p.is_symlink():
        data = os.fsencode(os.readlink(p))
    elif p.is_file():
        data = p.read_bytes()
    else:
        return None
    return hashlib.sha256(data).hexdigest()


def merge_result(row, repos, tree):
    indexes = []
    heads = []
    for side, repo in zip(SIDES, repos):
        head = repo / ".git/MERGE_HEAD"
        heads.append(head.read_bytes().decode(errors="replace") if head.is_file() else None)
        row[side + "_merge_head"] = heads[-1]
        indexes.append(stages(repo))
        actual = probe(repo, "write-tree") if indexes[-1] == {} else None
        row[side + "_tree_oid"] = actual
        row[side + "_historical_match"] = actual == tree
    left, right = indexes
    if left is None or right is None:
        return "unreadable_index"
    row["conflict_stage_diff"] = {
        p: [left.get(p), right.get(p)]
        for p in sorted(left.keys() | right.keys())
        if left.get(p) != right.get(p)
    }
    row["marker_diff"] = {
        p: hashes
        for p in sorted(left.keys() & right.keys())
        if (hashes := [marker(repo, p) for repo in repos])[0] != hashes[1]
    }
    if {row["git_exit"], row["rgit_exit"]} == {0, 1}:
        return "clean_vs_conflict"
    mismatch = compare(row, allowed=(0, 1))
    if mismatch:
        return mismatch
    if left != right:
        return "stage_mismatch"
    if heads[0] != heads[1]:
        return "merge_head_mismatch"
    if row["marker_diff"]:
        return "stage_match_marker_diff"
    if not left and (not row["git_tree_oid"] or row["git_tree_oid"] != row["rgit_tree_oid"]):
        return "different_clean_tree"
    return None


def context(i, commit, parents, tree):
    return dict(
        step_index=i,
        commit_oid=commit,
        source_commit_oid=commit,
        source_parent_oids=parents,
        base_oid=parents[0] if parents else EMPTY,
        historical_tree_oid=tree,
    )


def changes(source, ctx):
    data = git(
        source, "diff-tree", "-r", "--no-renames", "--no-abbrev", "-z", ctx["base_oid"], ctx["commit_oid"]
    )
    fields = iter(data.split(b"\0")[:-1])
    result = []
    for header, name in zip(fields, fields):
        old, new, _, blob, _ = header.split()
        result.append((os.fsdecode(name), old[1:], new, blob))
    return result


def has_links(edits):
    return any(b"160000" in (old, new) for _, old, new, _ in edits)


def diff_step(args, source, repos, log, ctx, done):
    base, commit, target = ctx["base_oid"], ctx["commit_oid"], ctx["historical_tree_oid"]
    ctx = dict(ctx, tree_diff_paths=[])
    if has_links(changes(source, ctx)):
        record(log, repos[1], dict(ctx, op="diff_parity", mode="all"), "skip:gitlink", complete=True)
        return
    for repo in repos:
        prepare(repo, base, source)
    patches = [p.parent / (p.name + ".patch") for p in repos]
    applications = [(0, "rgit_diff_to_git_apply", "index"), (1, "git_diff_to_rgit_apply", "index")]
    if args.include_3way:
        applications.append((1, "git_diff_to_rgit_apply", "3way"))
    pending = [(slot, op, mode) for slot, op, mode in applications if (op, mode) not in done]
    needed = {1 - slot for slot, _, _ in pending}
    for mode in dict.fromkeys([*args.diff_modes, "renames-binary"]):
        previous = done.get(("diff_parity", mode))
        measure = mode in args.diff_modes and not previous
        binary = mode == "renames-binary"
        if not measure and not binary:
            continue
        argv = ["diff", *MODES[mode], base, commit]
        results = [None, None]
        for i, exe in enumerate(("git", args.rgit)):
            if not measure and i not in needed:
                continue
            # Scratch patches disappear on interruption. A failed producer
            # has no patch to regenerate, even if a retry would now succeed.
            prior = previous and previous[SIDES[i]]
            if prior and prior["exit_code"]:
                results[i] = prior
            else:
                results[i] = run(repos[i], exe, argv, save=patches[i] if binary else None)
        if binary:
            producers = results
        if measure:
            row = event(ctx, "diff_parity", results, mode=mode)
            reason = compare(row, output=True)
            if reason:
                row["tree_diff_paths"] = paths(source, base, commit)
            record(log, repos[1], row, reason)
            if reason:
                prepare(repos[1], base, source)
    # Each cross-apply row measures the consumer only. Producer timings belong to diff_parity.
    recorded = done.get(("diff_parity", "renames-binary"))
    for slot, op, mode in pending:
        consumer = repos[slot]
        producer = producers[1 - slot]
        patch = patches[1 - slot]
        row = dict(ctx, op=op, mode=mode)
        writer = SIDES[1 - slot]
        row[writer + "_exit"] = producer["exit_code"]
        row[writer + "_stderr"] = producer["stderr"]
        if mode == "3way":
            prepare(consumer, base, source)
        reason = None
        if producer["exit_code"]:
            reason = "diff_failed"
        elif recorded and producer["stdout_sha256"] != recorded[writer]["stdout_sha256"]:
            reason = "patch_mismatch"
            row["expected_patch_sha256"] = recorded[writer]["stdout_sha256"]
            row["actual_patch_sha256"] = producer["stdout_sha256"]
        if reason:
            row[SIDES[slot] + "_exit"] = None
            row[SIDES[slot] + "_stderr"] = ""
        else:
            argv = ["apply", "--" + mode]
            if not patch.stat().st_size:
                argv.append("--allow-empty")
            measures = [None, None]
            measures[slot] = run(consumer, args.rgit if slot else "git", argv, patch=patch)
            row = event(row, op, measures)
            if measures[slot]["exit_code"]:
                reason = "apply_failed"
        actual = probe(consumer, "write-tree")
        row[SIDES[slot] + "_tree_oid"] = actual
        if actual != target:
            reason = reason or "tree_mismatch"
            row["tree_diff_paths"] = paths(consumer, target, actual)
        record(log, repos[1], row, reason, complete=(slot, op, mode) == applications[-1])


def sweep(args, source, history, log, done, partial):
    start = args.start_index
    stop = None if args.limit is None else start + args.limit
    jobs = [
        (i, line.split())
        for i, line in enumerate(history[start:stop], start + 1)
        if line.split()[0] not in done
    ]
    count = min(args.workers, len(jobs))

    def worker(slot):
        with tempfile.TemporaryDirectory(dir=source.parent) as scratch:
            repos = [Path(scratch) / side for side in SIDES]
            for repo in repos:
                copy_repo(source, repo)
            for i, (commit, tree, *parents) in jobs[slot::count]:
                ctx = dict(context(i, commit, parents, tree), sweep=args.sweep)
                if args.command == "diff-apply-sweep":
                    diff_step(args, source, repos, log, ctx, partial.get(commit, {}))
                else:
                    for repo in repos:
                        prepare(repo, parents[0], source)
                    row = event(ctx, "merge", pair(args, repos, [*MERGE, *parents[1:]]))
                    record(log, repos[1], row, merge_result(row, repos, tree), complete=True)

    if count:
        with ThreadPoolExecutor(count) as pool:
            list(pool.map(worker, range(count)))


def materialize(source, repos, edits):
    """Unlink first, including file/directory transitions. Never follow a tracked symlink."""
    writes = []
    for name, old, new, blob in edits:
        path = Path(name)
        if path.is_absolute() or any(x.lower() in ("..", ".git") for x in path.parts):
            raise ValueError("unsafe tree path")
        if old != b"000000":
            for repo in repos:
                target = repo / path
                if target.parent.resolve() != target.parent:
                    raise ValueError("symlink ancestor")
                if old == b"160000":
                    if target.exists():
                        target.rmdir()
                else:
                    target.unlink()
                while target.parent != repo:
                    target = target.parent
                    try:
                        target.rmdir()
                    except OSError:
                        break
        if new not in (b"000000", b"160000"):
            writes.append((path, new, blob))
    for data, (path, mode, _) in zip(blobs(source, [item[2] for item in writes]), writes):
        for repo in repos:
            target = repo / path
            if target.parent.resolve() != target.parent:
                raise ValueError("symlink ancestor")
            target.parent.mkdir(parents=True, exist_ok=True)
            if mode == b"120000":
                target.symlink_to(os.fsdecode(data))
            else:
                with target.open("xb") as output:
                    output.write(data)
                target.chmod(int(mode, 8) & 0o777)


def identity(source, commit):
    headers, _, message = git(source, "cat-file", "commit", commit).partition(b"\n\n")
    env = ENV.copy()
    for role in ("author", "committer"):
        match = re.search(rb"^" + role.encode() + rb" (.*) <(.*)> (.*)$", headers, re.M)
        name, email, date = match.groups()
        for key, value in zip(("NAME", "EMAIL", "DATE"), (name, email, b"@" + date)):
            env[f"GIT_{role.upper()}_{key}"] = os.fsdecode(value)
    return env, message


def snapshot(repo):
    return (
        (repo / ".git/HEAD").read_bytes(),
        git(repo, "for-each-ref"),
        git(repo, "ls-files", "-s", "-z"),
        git(repo, "status", "--porcelain", "-z"),
    )


def sync(repos):
    # A clean copy also handles failed publication, stale locks and corrupt packs.
    truth, candidate = repos
    if candidate.exists():
        shutil.rmtree(candidate)
    copy_repo(truth, candidate)
    if snapshot(truth) != snapshot(candidate):
        raise RuntimeError("resync failed to restore HEAD, refs, index and worktree")


def atomic_json(path, value):
    tmp = path.with_suffix(".tmp")
    with tmp.open("x") as output:
        json.dump(value, output, sort_keys=True)
        output.write("\n")
    tmp.replace(path)


class Walk:
    def __init__(self, args, source, log):
        self.args = args
        self.source = source
        self.log = log
        self.repos = [args.state_dir / side for side in SIDES]
        self.truth, self.candidate = self.repos
        self.checkpoint = args.state_dir / "checkpoint.json"
        self.pending = deque()
        self.state = dict(next_index=1, current_oid=None, mapping={}, repack_count=0, resync_count=0)

    def save(self):
        if self.pending:
            return  # The journal still leads the reconstructed repository.
        self.state.update(
            log_offset=self.log.stream.tell(),
            head=(self.truth / ".git/HEAD").read_text(),
            refs=oid(self.truth, "for-each-ref", "--format=%(refname) %(objectname)"),
        )
        self.checkpoint.with_suffix(".tmp").unlink(missing_ok=True)
        atomic_json(self.checkpoint, self.state)

    def restore(self, history):
        # Rewind a partial interval, even if the interruption followed a Git commit
        # but preceded its peer. All checkpoint tips are reachable via replay refs.
        self.state = json.loads(self.checkpoint.read_text())
        offset = self.state["log_offset"]
        if self.log.stream.tell() < offset:
            raise ValueError("event log shorter than checkpoint")
        self.log.stream.seek(offset)
        for row in journal_rows(self.log.stream):
            i = row["step_index"]
            if (
                row["command"] != "walk"
                or not self.state["next_index"] <= i <= len(history)
                or row["commit_oid"] != history[i - 1].split()[0]
            ):
                raise ValueError("walk journal does not match requested history")
            self.pending.append(row)
        meta = self.truth / ".git"
        for lock in meta.rglob("*.lock"):
            lock.unlink()
        (meta / "HEAD").write_text(self.state["head"])
        refs = dict(line.split() for line in self.state["refs"].splitlines())
        current = oid(self.truth, "for-each-ref", "--format=%(refname) %(objectname)")
        existing = dict(line.split() for line in current.splitlines())
        updates = [f"delete {name}\n" for name in sorted(existing.keys() - refs.keys())]
        updates.extend(
            f"update {name} {target}\n" for name, target in refs.items() if existing.get(name) != target
        )
        if updates:
            git(self.truth, "update-ref", "--stdin", data="".join(updates).encode())
        reset(self.truth, self.state["current_oid"] or EMPTY)
        (meta / "HEAD").write_text(self.state["head"])
        if not self.pending:
            sync(self.repos)

    @property
    def active(self):
        return [self.truth] if self.pending else self.repos

    def assist_links(self, repo, edits):
        for name, _, mode, blob in edits:
            if mode == b"160000":
                git(repo, "update-index", "--add", "--cacheinfo", "160000," + blob.decode() + "," + name)
                (repo / name).mkdir(parents=True, exist_ok=True)

    def operation(self, argv, *, env=ENV, patch=None, edits=()):
        op = argv[0]
        if self.pending:
            # Replay only the Git writes needed to reconstruct the checkout.
            # Reads and maintenance already ran in this same object store.
            row = self.pending.popleft()
            if (row["step_index"], row["op"]) != (self.ctx["step_index"], op):
                raise ValueError("unexpected walk operation in journal")
            # The caller rebuilds these failures from the base, tree or commit
            # metadata. Retrying the failed write could change that decision.
            fallback = row["git_exit"] and op in ("checkout", "apply", "add", "commit")
            if op not in OPS and not fallback:
                result = run(self.truth, "git", argv, env=env, patch=patch)
                if result["exit_code"] != row["git_exit"]:
                    raise ValueError("Git exit changed during recovery")
                if op == "add" and not row["git_exit"]:
                    self.assist_links(self.truth, edits)
                if op == "commit" and not row["git_exit"]:
                    if oid(self.truth, "rev-parse", "HEAD") != row["git_commit_oid"]:
                        raise ValueError("Git commit changed during recovery")
            self.state["resync_count"] += int(bool(row.get("resync_mode")))
            if not self.pending:
                sync(self.repos)
            return row
        results = pair(self.args, self.repos, argv, env=env, patch=patch)
        row = event(self.ctx, op, results)
        reason = compare(row, output=op in READS, allowed=(0, 1) if op == "grep" else (0,))
        if op == "merge":
            reason = merge_result(row, self.repos, self.ctx["historical_tree_oid"])
        if op == "add":
            for side, repo, result in zip(SIDES, self.repos, results):
                if not result["exit_code"]:
                    self.assist_links(repo, edits)
                row[side + "_tree_oid"] = probe(repo, "write-tree")
            if row["git_tree_oid"] != row["rgit_tree_oid"]:
                reason = reason or "tree_mismatch"
            if row["git_tree_oid"] != self.ctx["historical_tree_oid"]:
                reason = reason or "historical_tree_mismatch"
        if op in ("checkout", "commit"):
            for side, repo in zip(SIDES, self.repos):
                row[side + "_commit_oid"] = probe(repo, "rev-parse", "--verify", "HEAD")
            if not row["git_commit_oid"] or row["git_commit_oid"] != row["rgit_commit_oid"]:
                reason = reason or "commit_mismatch"
        if op in ("apply", "checkout") and not reason:
            try:
                if op == "apply":
                    # An unstaged patch can create files invisible to git diff.
                    for name, *_ in edits:
                        if marker(self.truth, name) != marker(self.candidate, name):
                            reason = "worktree_mismatch"
                            break
                elif snapshot(self.truth) != snapshot(self.candidate):
                    reason = "worktree_mismatch"
            except subprocess.CalledProcessError:
                reason = "unreadable_index"
        if reason:
            self.recover(row, reason)
        else:
            record(self.log, self.candidate, row)
        return row

    def recover(self, row, reason):
        op = row["op"]
        row.update(fsck(self.candidate))
        for side, repo in zip(SIDES, self.repos):
            if side + "_commit_oid" not in row:
                row[side + "_commit_oid"] = probe(repo, "rev-parse", "--verify", "HEAD")
            if side + "_tree_oid" not in row:
                row[side + "_tree_oid"] = probe(repo, "write-tree")
        if "conflict_stage_diff" not in row:
            left, right = [stages(p) for p in self.repos]
            row["conflict_stage_diff"] = {} if left == right else dict(git=left, rgit=right)
        row["tree_diff_summary"] = {
            side: paths(repo, self.ctx["historical_tree_oid"], row[side + "_tree_oid"])
            for side, repo in zip(SIDES, self.repos)
        }
        mode = "object_and_repo_sync"
        # A failed read can leave the worktree dirty without changing objects.
        # Only take the cheap path when refs and the index still match.
        if (
            row["rgit_fsck_ok"]
            and op in READS
            and row["git_commit_oid"] == row["rgit_commit_oid"]
            and row["git_tree_oid"] == row["rgit_tree_oid"]
        ):
            try:
                if snapshot(self.truth)[:3] == snapshot(self.candidate)[:3]:
                    mode = "worktree_index_reset"
            except subprocess.CalledProcessError:
                pass
        record(self.log, self.candidate, row, reason, resync=mode)
        if mode == "worktree_index_reset":
            head = (self.truth / ".git/HEAD").read_bytes()
            reset(self.candidate, row["git_commit_oid"])
            (self.candidate / ".git/HEAD").write_bytes(head)
            if snapshot(self.truth) != snapshot(self.candidate):
                sync(self.repos)
        else:
            sync(self.repos)
        self.state["resync_count"] += 1

    def edit(self, edits, base):
        if self.pending:
            # An add receipt means we used tree edits. Consume a failed
            # apply without regenerating the patch that led to the fallback.
            use_patch = self.pending[0]["op"] == "apply"
            if use_patch and self.pending[0]["git_exit"]:
                self.operation(["apply"])
                use_patch = False
        else:
            use_patch = self.args.edit_source == "patch" and edits and not has_links(edits)
        if use_patch:
            patch = self.source.parent / "edits.patch"
            diff = run(
                self.source,
                "git",
                ["diff", *BINARY, self.ctx["base_oid"], self.ctx["commit_oid"]],
                save=patch,
            )
            if not diff["exit_code"]:
                row = self.operation(["apply"], patch=patch, edits=edits)
                if not row["git_exit"]:
                    return
                for repo in self.active:
                    reset(repo, base, clear=False)
        materialize(self.source, self.active, edits)

    def step(self):
        ctx = self.ctx
        commit = ctx["commit_oid"]
        parents = [self.state["mapping"][p] for p in ctx["source_parent_oids"]]
        ctx["replay_parent_oids"] = parents
        base = parents[0] if parents else EMPTY
        current = self.state["current_oid"]
        edits = changes(self.source, ctx)
        if has_links(edits):
            ctx["gitlink_assisted"] = True
        env, message = identity(self.source, commit)
        if current and base != current:
            # Pin tips before hopping away so repack can't discard a future parent.
            for repo in self.active:
                git(repo, "update-ref", "refs/replay/" + current, current)
            if parents:
                checkout = self.operation(["checkout", "--detach", base])
                if checkout["git_exit"]:
                    reset(self.truth, base)
                    sync(self.repos)
            else:
                for repo in self.active:
                    reset(repo, EMPTY)
                    git(repo, "symbolic-ref", "HEAD", "refs/heads/root-" + commit)
        if len(parents) > 1:
            self.operation([*MERGE, *parents[1:]], env=env)
            # The historical resolution may differ even when both merges agree.
            # Keep the stopped merge while replaying edits from its first parent.
            for repo in self.active:
                reset(repo, base, clear=False)
                (repo / ".git/MERGE_HEAD").write_text("".join(p + "\n" for p in parents[1:]))
                (repo / ".git/MERGE_MODE").write_text("no-ff")
        self.edit(edits, base)
        added = self.operation(["add", "-A", "-f"], edits=edits)
        if added["git_exit"] or added["git_tree_oid"] != ctx["historical_tree_oid"]:
            # Local clean conversions (e.g. text attributes) can prevent even
            # Git add from reproducing the original bytes. Import just the tree
            # delta from the private seed without preloading future history.
            target = ctx["historical_tree_oid"]
            revisions = f"{target}\n^{ctx['base_oid']}\n".encode()
            pack = git(self.source, "pack-objects", "--stdout", "--revs", data=revisions)
            git(self.truth, "index-pack", "--stdin", data=pack)
            git(self.truth, "read-tree", "--reset", "-u", target)
            sync(self.repos)
        (self.source.parent / "message").write_bytes(message)
        row = self.operation(
            [
                "commit",
                "-q",
                "--allow-empty",
                "--allow-empty-message",
                "--cleanup=verbatim",
                "-F",
                str(self.source.parent / "message"),
            ],
            env=env,
        )
        replayed = row["git_commit_oid"]
        if row["git_exit"]:
            # No porcelain ground truth. Rebuild the unsigned commit from its
            # exact source identities, message and already mapped parents.
            headers = git(self.source, "cat-file", "commit", commit).partition(b"\n\n")[0]
            identities = re.findall(rb"^(?:author|committer) .*$", headers, re.M)
            lines = [
                b"tree " + ctx["historical_tree_oid"].encode(),
                *(b"parent " + parent.encode() for parent in parents),
                *identities,
            ]
            body = b"\n".join(lines) + b"\n\n" + message
            replayed = oid(self.truth, "hash-object", "-w", "-t", "commit", "--stdin", data=body)
            git(self.truth, "reset", "--hard", replayed)
            sync(self.repos)
        self.state["current_oid"] = self.state["mapping"][commit] = replayed
        i = ctx["step_index"]
        for op in self.args.ops:
            period = self.args.repack_every if op in MAINT else self.args.checkpoint_every
            if period and i % period == 0:
                self.operation(OPS[op].split())
                if op == "repack":
                    self.state["repack_count"] += 1
        self.state["next_index"] = i + 1

    def replay(self, history):
        if self.args.resume:
            self.restore(history)
        else:
            for repo in self.repos:
                repo.mkdir()
            self.ctx = dict(
                step_index=0,
                source_commit_oid=None,
                source_parent_oids=[],
                commit_oid=None,
                base_oid=EMPTY,
                historical_tree_oid=EMPTY,
            )
            self.operation(["init", "-q", "-b", "replay"])
            for repo in self.repos:
                git(repo, "config", "gc.auto", "0")
            self.save()
        for i in range(self.state["next_index"], len(history) + 1):
            commit, tree, *parents = history[i - 1].split()
            self.ctx = context(i, commit, parents, tree)
            self.step()
            if i % self.args.checkpoint_every == 0 or i == len(history):
                self.save()


BUCKETS = (100, 500, 2000, 5000, 10000, 20000)


def bucket(index):
    start = 1
    for end in BUCKETS:
        if index <= end:
            return f"{start}-{end}"
        start = end + 1
    return f"{start}+"


def metrics(samples):
    result = {}
    for side in SIDES:
        values = samples[side]
        wall = sorted(s[0] for s in values)
        cpu = [s[1] for s in values if s[1] is not None]
        rss = [s[2] for s in values if s[2] is not None]
        result[side] = dict(
            count=len(values),
            total_wall_ms=sum(wall),
            p50_wall_ms=wall[math.ceil(0.50 * len(wall)) - 1] if wall else None,
            p95_wall_ms=wall[math.ceil(0.95 * len(wall)) - 1] if wall else None,
            total_cpu_ms=sum(cpu) if cpu else None,
            peak_rss_mib=max(rss, default=None),
        )
    result["ratios"] = {
        key: result["rgit"][key] / value
        if value and result["rgit"][key] is not None and result["git"]["count"] == result["rgit"]["count"]
        else None
        for key, value in result["git"].items()
        if key != "count"
    }
    return result


SUMMARIES = {
    "stage_mismatch": "Conflict index entries differ in path, stage, mode or object ID",
    "stage_match_marker_diff": "The conflict stages agree but the worktree resolutions differ",
    "different_clean_tree": "Both merges succeeded with different index trees",
    "clean_vs_conflict": "Only one implementation reported a conflict",
    "merge_head_mismatch": "Stopped merges recorded different parents",
    "exit_mismatch": "The commands returned different exit codes",
    "output_mismatch": "Exit codes agree but the SHA-256 digests of stdout differ",
    "tree_mismatch": "The staged tree differs from the expected tree",
    "commit_mismatch": "The resulting HEAD object IDs differ",
    "apply_failed": "The consumer rejected the other implementation's patch",
    "diff_failed": "The patch producer failed before application",
    "patch_mismatch": "The regenerated patch differs from the recorded output and was not applied",
}


def diagnostic(row):
    for side in ("rgit", "git"):
        if row.get(side + "_exit") and row.get(side + "_stderr"):
            line = row[side + "_stderr"].strip().split("\n", 1)[0]
            return re.sub(r"\b[0-9a-f]{40}\b", "<oid>", line)[:160]
    return ""


def summarize(inputs):
    totals = defaultdict(
        int,
        dict.fromkeys(("steps", "passed", "failed", "skipped", "resync_count", "rgit_fsck_failures"), 0),
    )
    commits = set()
    clusters = {}
    operations = defaultdict(lambda: defaultdict(list))
    depths = defaultdict(lambda: defaultdict(list))
    for path in inputs:
        with path.open() as stream:
            for line in stream:
                row = json.loads(line)
                op, status = row["op"], row["status"]
                totals["steps"] += 1
                totals[{"pass": "passed", "fail": "failed", "skip": "skipped"}[status]] += 1
                totals["resync_count"] += int(bool(row.get("resync_mode")))
                totals["rgit_fsck_failures"] += int(row.get("rgit_fsck_ok") is False)
                commit = row.get("commit_oid") or row.get("source_commit_oid")
                if commit:
                    commits.add(commit)
                if status == "fail":
                    signature = row["failure_signature"]
                    cause = signature.split(":")[-1]
                    exits = [row.get(side + "_exit") for side in SIDES]
                    error = diagnostic(row)
                    cluster = clusters.setdefault(
                        (op, signature, *exits, error),
                        dict(
                            op=op,
                            failure_signature=signature,
                            exits=exits,
                            diagnostic=error,
                            summary=SUMMARIES.get(cause, cause.replace("_", " ")),
                            count=0,
                            reproducers=[],
                        ),
                    )
                    cluster["count"] += 1
                    example = dict(
                        base_oid=row.get("base_oid"),
                        commit_oid=commit,
                        mode=row.get("mode"),
                        source_parent_oids=row.get("source_parent_oids", []),
                        replay_parent_oids=row.get("replay_parent_oids", []),
                        step_index=row["step_index"],
                        command=row.get("command"),
                    )
                    examples = cluster["reproducers"]
                    examples.append(example)
                    # Keep the walk's mapped parents and step for duplicate
                    # transitions, independent of journal order.
                    examples.sort(
                        key=lambda e: (
                            e["commit_oid"] or "",
                            e["base_oid"] or "",
                            not e["replay_parent_oids"],
                            json.dumps(e, sort_keys=True),
                        )
                    )
                    unique = {}
                    for item in examples:
                        unique.setdefault((item["base_oid"], item["commit_oid"]), item)
                    cluster["reproducers"] = list(unique.values())[:5]
                for side in SIDES:
                    if side not in row:
                        continue
                    m = row[side]
                    sample = (m["wall_ms"], m["total_cpu_ms"], m["peak_rss_mib"])
                    operations[op][side].append(sample)
                    # Only paired measurements have a meaningful depth ratio.
                    if row["step_index"] and all(s in row for s in SIDES):
                        depths[bucket(row["step_index"])][side].append(sample)
    totals["commits"] = len(commits)
    return dict(
        scorecard=totals,
        clusters=sorted(
            clusters.values(),
            key=lambda c: (-c["count"], c["op"], c["failure_signature"], str(c["exits"]), c["diagnostic"]),
        ),
        operations={op: metrics(samples) for op, samples in sorted(operations.items())},
        depth={
            key: metrics(depths[key]) for key in map(bucket, (*BUCKETS, BUCKETS[-1] + 1)) if key in depths
        },
    )


def report(args):
    data = summarize(args.inputs)
    lines = ["# History audit", "", "## Scorecard", ""]
    for key, value in data["scorecard"].items():
        lines.append(f"- {key.replace('_', ' ')} {value}")
    lines.extend(["", "## Clustered failure taxonomy", ""])
    for c in data["clusters"]:
        lines.append(f"### {c['op']} · `{c['failure_signature']}` ({c['count']})")
        lines.extend(["", c["summary"], ""])
        lines.append(f"Git / rgit exits {c['exits'][0]} / {c['exits'][1]} · {c['diagnostic']}")
        lines.append("")
        for e in c["reproducers"]:
            parents = " ".join(e["source_parent_oids"][1:])
            extra = f" · other parents `{parents}`" if parents else ""
            if e["replay_parent_oids"] and e["replay_parent_oids"] != e["source_parent_oids"]:
                extra += f" · replay parents `{' '.join(e['replay_parent_oids'])}`"
            lines.append(
                f"- Step {e['step_index']} · `{e['base_oid']}` → `{e['commit_oid']}` {e['mode'] or ''}{extra}"
            )
        lines.append("")
    for title, key in [
        ("Operation totals & ratios", "operations"),
        ("Performance by commit depth", "depth"),
    ]:
        lines.extend(
            [
                f"## {title}",
                "",
                "| Group | Tool | Count | Wall ms | p50 ms | p95 ms | CPU ms | Peak RSS MiB |",
                "|---|---|---:|---:|---:|---:|---:|---:|",
            ]
        )
        for group, values in data[key].items():
            for tool, stats in values.items():
                cells = ["—" if x is None else f"{x:.3f}" for k, x in stats.items() if k != "count"]
                label = "rgit/git" if tool == "ratios" else tool
                lines.append(
                    f"| {group} | {label} | {stats.get('count', '—')} | " + " | ".join(cells) + " |"
                )
        lines.append("")
    args.out.parent.mkdir(parents=True, exist_ok=True)
    args.out.with_suffix(".md").write_text("\n".join(lines))
    args.out.with_suffix(".json").write_text(json.dumps(data, indent=2) + "\n")


def journal_rows(stream):
    """Only an unterminated final line can be discarded safely."""
    while line := stream.readline():
        if not line.endswith(b"\n"):
            stream.seek(-len(line), os.SEEK_CUR)
            stream.truncate()
            break
        yield json.loads(line)


def completed(path, settings):
    done = set()
    partial = defaultdict(dict)
    with path.open("r+b") as stream:
        for row in journal_rows(stream):
            if row.get("sweep") != settings:
                raise ValueError("sweep settings differ from event log")
            commit = row["commit_oid"]
            key = row["op"], row.get("mode")
            if commit in done or key in partial[commit]:
                raise ValueError("duplicate sweep step")
            if row["complete"]:
                done.add(commit)
                partial.pop(commit, None)
            else:
                partial[commit][key] = row
    return done, partial


def audit(args):
    commands.configure(args)
    source = args.repo.resolve(strict=True)
    common = Path(
        os.fsdecode(git(source, "rev-parse", "--path-format=absolute", "--git-common-dir").rstrip(b"\n"))
    ).resolve()
    if oid(source, "rev-parse", "--is-bare-repository") == "false":
        top = Path(os.fsdecode(git(source, "rev-parse", "--show-toplevel").rstrip(b"\n"))).resolve()
        if top != source:
            raise ValueError("--repo must name the worktree root")
    with ExitStack() as stack:
        if not args.state_dir:
            if args.resume and args.command == "walk":
                raise ValueError("walk --resume needs --state-dir")
            args.state_dir = Path(stack.enter_context(tempfile.TemporaryDirectory()))
            args.out = args.out or Path(args.command + ".jsonl")
        state = args.state_dir = args.state_dir.resolve()
        path = (args.out or state / "events.jsonl").resolve()
        for target in (state, path):
            if any(p == target or p in target.parents for p in (source, common)):
                raise ValueError("state and event log must be outside the source repository")
        if path.exists() and (not args.resume or path.stat().st_nlink != 1):
            raise ValueError("expected a new event log or a private log with --resume")
        if args.command == "walk" and any(
            state / side in path.parents or state / side == path for side in SIDES
        ):
            raise ValueError("event log cannot be inside a replay checkout")
        state.mkdir(parents=True, exist_ok=True)
        path.parent.mkdir(parents=True, exist_ok=True)
        scratch = Path(stack.enter_context(tempfile.TemporaryDirectory(dir=state)))
        seed = scratch / "mirror"
        tip = mirror(source, seed, args.tip)
        kind = {"merge-sweep": "--merges", "diff-apply-sweep": "--no-merges", "walk": "--topo-order"}[
            args.command
        ]
        history = oid(
            seed, "rev-list", kind, "--reverse", "--format=%H %T %P", "--no-commit-header", tip
        ).splitlines()
        if args.command == "walk":
            manifest = state / "audit.json"
            settings = dict(
                tip=tip,
                edit_source=args.edit_source,
                ops=args.ops,
                repack_every=args.repack_every,
                checkpoint_every=args.checkpoint_every,
                log=str(path),
            )
            if args.resume:
                if json.loads(manifest.read_text()) != settings:
                    raise ValueError("walk settings differ from checkpoint")
                for side in SIDES:
                    if (state / side).is_symlink() or (state / side / ".git").is_symlink():
                        raise ValueError("expected private state directories")
            else:
                if any((state / name).exists() for name in (*SIDES, "checkpoint.json", "audit.json")):
                    raise ValueError("existing state, use --resume or a new directory")
                atomic_json(manifest, settings)
        else:
            args.sweep = dict(
                command=args.command,
                tip=tip,
                modes=getattr(args, "diff_modes", []),
                three_way=getattr(args, "include_3way", False),
            )
            if args.skip_failure_fsck:
                args.sweep["skip_failure_fsck"] = True
            done, partial = completed(path, args.sweep) if args.resume else (set(), {})
        stream = stack.enter_context(path.open("r+b" if args.resume else "x+b"))
        stream.seek(0, os.SEEK_END)
        log = Journal(stream, args.command)
        if args.command == "walk":
            Walk(args, seed, log).replay(history[: args.max_commits])
        else:
            sweep(args, seed, history, log, done, partial)
        print(path)


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    sub = parser.add_subparsers(dest="command", required=True)
    for command in ("merge-sweep", "diff-apply-sweep", "walk"):
        p = sub.add_parser(command)
        commands.options(p)
        p.add_argument("--repo", "--local-repo", type=Path, required=True)
        p.add_argument("--tip", "--ref", default="HEAD")
        p.add_argument("--rgit", type=executable, default=str(ROOT / "target/release/rgit"))
        p.add_argument("--state-dir", type=Path)
        p.add_argument("--out", "--jsonl", type=Path, help="event log (default STATE/events.jsonl)")
        p.add_argument("--resume", action="store_true")
        if command == "walk":
            p.add_argument("--max-commits", type=int, help="absolute prefix length, including on resume")
            p.add_argument("--checkpoint-every", type=int, default=100)
            p.add_argument(
                "--repack-every", type=int, default=1000, help="maintenance interval, 0 disables"
            )
            p.add_argument("--edit-source", choices=("tree", "patch"), default="tree")
            p.add_argument(
                "--ops",
                default="status,rev-list,repack,commit-graph,fsck",
                help="comma-separated: " + ", ".join(OPS),
            )
        else:
            p.add_argument(
                "--skip-failure-fsck",
                action="store_true",
                help="skip per-divergence Git fsck in independent sweeps (recorded in each failure)",
            )
            p.add_argument("--workers", type=int, default=4)
            p.add_argument(
                "--start-index",
                type=int,
                default=0,
                help="zero-based offset before skipping completed OIDs",
            )
            p.add_argument("--limit", type=int)
            if command == "diff-apply-sweep":
                p.add_argument("--diff-modes", default=",".join(MODES))
                p.add_argument("--include-3way", action="store_true")
    p = sub.add_parser("report")
    p.add_argument("inputs", type=Path, nargs="+")
    p.add_argument("--out", type=Path, required=True, help="output prefix for .json and .md")
    args = parser.parse_args(argv)
    if args.command == "report":
        return report(args)
    for name, choices in (("diff_modes", MODES), ("ops", OPS)):
        if hasattr(args, name):
            values = list(dict.fromkeys(filter(None, getattr(args, name).split(","))))
            if set(values) - choices.keys():
                parser.error("unknown " + name)
            setattr(args, name, values)
    for name in ("workers", "checkpoint_every", "limit", "max_commits", "start_index", "repack_every"):
        value = getattr(args, name, None)
        if value is not None and value < (0 if name in ("start_index", "repack_every") else 1):
            parser.error("invalid " + name)
    audit(args)


if __name__ == "__main__":
    try:
        main()
    except subprocess.CalledProcessError as exc:
        sys.exit(f"{exc}: {exc.stderr.decode(errors='replace')}")
    except (commands.Timeout, ValueError, RuntimeError, OSError) as exc:
        sys.exit(str(exc))
