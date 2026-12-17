"""Replay PwrGit remote:syncFork against two private local remotes (POSIX)."""

import argparse
import hashlib
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import time
from concurrent.futures import ThreadPoolExecutor
from itertools import zip_longest

OLD = "9399eccfe4076de1f74151ce0f837a3a05ff8f28"
NEW = "cde9d54ffd2fe7911a3188dfa38524e25f4a678c"
STATUS = [
    ("tracking", "rev-parse --symbolic-full-name @{u}"),
    ("origin", "symbolic-ref --quiet refs/remotes/origin/HEAD"),
    ("upstream", "symbolic-ref --quiet refs/remotes/upstream/HEAD"),
    ("counts", "rev-list --left-right --count HEAD...upstream/main"),
]
STEPS = (
    STATUS
    + [
        ("fetch", "fetch --prune --progress --multiple origin upstream"),
        ("added", f"diff --name-only -z --diff-filter=A --no-renames {OLD} {NEW} --"),
        ("clean", "status --porcelain"),
        ("merge", f"merge --ff-only --progress {NEW}"),
        ("count", f"rev-list --count {OLD}..{NEW}"),
    ]
    + [("post-" + name, cmd) for name, cmd in STATUS]
    + [
        ("refs", "for-each-ref"),
        ("ancestor", f"merge-base --is-ancestor {OLD} {NEW}"),
        ("format", "check-ref-format refs/heads/main"),
        (
            "push",
            f"push --progress --force-with-lease=refs/heads/main:{OLD} -- origin {NEW}:refs/heads/main",
        ),
    ]
)


def git(repo, *args, **kwargs):
    return subprocess.check_output(
        ["git", "--no-optional-locks", "-c", "core.fsmonitor=false", *args],
        cwd=repo,
        **kwargs,
    )


def check_source(source):
    if os.path.lexists(source / ".git/rgit-apfs-gen") or git(
        source, "status", "--porcelain"
    ):
        raise RuntimeError("reference checkout dirty or has APFS sidecar")


def copy_objects(objects, destination):
    if sys.platform == "darwin":
        subprocess.run(["cp", "-cR", objects, destination], check=True)
    else:
        shutil.copytree(objects, destination / "objects")


def freeze(root, source):
    refs = git(
        source, "for-each-ref", "--format=%(objectname) %(refname) %(symref)"
    ).splitlines()
    print("refs", len(refs), git(source, "count-objects", "-v").decode(), flush=True)
    objects = source / ".git/objects"
    if (objects / "info/alternates").exists() or objects.is_symlink():
        raise ValueError("need self-contained source")
    copy_objects(objects, root)
    return root / "objects", refs


def seed(root, objects, refs):
    for name in ("origin", "upstream", "local"):
        local = name == "local"
        repo = root / (name if local else name + ".git")
        repo.mkdir()
        git(repo, "init", "-q", "-b", "main", *([] if local else ["--bare"]))
        db = repo / ".git" if local else repo
        # No hardlinks, alternates, source config, hooks or worktree metadata.
        shutil.rmtree(db / "objects")
        copy_objects(objects, db)
        direct = {}
        prefix = f"refs/remotes/{name}/".encode()
        for row in refs:
            oid, ref, target = row.split(b" ")
            if local:
                if target:
                    git(repo, "symbolic-ref", ref, target)
                    continue
                if ref in (b"refs/heads/main", b"refs/remotes/origin/main"):
                    oid = OLD.encode()
                if ref == b"refs/remotes/upstream/main":
                    oid = NEW.encode()
            elif ref.startswith(prefix) and not target:
                ref = b"refs/heads/" + ref[len(prefix) :]
                if ref == b"refs/heads/main":
                    oid = (NEW if name == "upstream" else OLD).encode()
            elif not ref.startswith(b"refs/tags/"):
                continue
            direct[ref] = oid
        with (db / "packed-refs").open("wb") as out:
            out.write(b"# pack-refs with: sorted\n")
            for ref, oid in sorted(direct.items()):
                out.write(oid + b" " + ref + b"\n")
        git(repo, "config", "gc.auto", "0")
    for remote in ("origin", "upstream"):
        git(repo, "remote", "add", remote, str(root / (remote + ".git")))
    git(repo, "branch", "--set-upstream-to=origin/main")
    git(repo, "reset", "--hard", "-q", OLD)
    return repo


def measure(repo, exe, cmd):
    with tempfile.TemporaryFile() as stdout, tempfile.TemporaryFile() as stderr:
        start = time.perf_counter_ns()
        with subprocess.Popen(
            [exe, *cmd.split()], cwd=repo, stdout=stdout, stderr=stderr
        ) as child:
            _, status, usage = os.wait4(child.pid, 0)
            child.returncode = os.waitstatus_to_exitcode(status)
        wall = (time.perf_counter_ns() - start) / 1e6
        stdout.seek(0)
        stderr.seek(0)
        return (
            (
                wall,
                (usage.ru_utime + usage.ru_stime) * 1000,
                usage.ru_maxrss / (1048576 if sys.platform == "darwin" else 1024),
            ),
            child.returncode,
            stdout.read(),
            stderr.read(),
        )


def replay(repo, exe):
    results = {}
    total = [0, 0, 0]
    for name, cmd in STEPS:
        stats, code, out, err = measure(repo, exe, cmd)
        print(exe, name, *("%.1f" % x for x in stats), code, len(out), flush=True)
        total = [total[0] + stats[0], total[1] + stats[1], max(total[2], stats[2])]
        if code:
            print(exe, "failed total", *("%.1f" % x for x in total), flush=True)
            raise RuntimeError((cmd, code, err[-1000:]))
        results[name] = out
    print(exe, "total", *("%.1f" % x for x in total), flush=True)
    if results["count"] != b"1618\n" or results["clean"]:
        raise RuntimeError("unexpected revision range or dirty input")
    return results


def snapshot(repo):
    # Include ignored/untracked leaves, modes and symlink bytes. The raw index
    # contains per-checkout inode numbers and times, so compare logical entries.
    state = {
        "index": git(repo, "ls-files", "--stage", "-z"),
        "status": git(repo, "status", "--porcelain", "-z"),
    }
    if state["status"] or state["index"].count(b"\0") != 40855:
        raise RuntimeError(("unexpected checkout", state["status"][:500]))
    tree = hashlib.sha256()
    for path in sorted(repo.rglob("*")):
        relative = path.relative_to(repo)
        if relative.parts[0] == ".git":
            continue
        if path.is_symlink():
            data = os.fsencode(os.readlink(path))
        elif path.is_dir():
            continue
        else:
            data = path.read_bytes()
        tree.update(os.fsencode(relative) + b"\0")
        tree.update(path.lstat().st_mode.to_bytes(4, "big"))
        tree.update(hashlib.sha256(data).digest())
    state["tree"] = tree.digest()
    roots = (repo, repo.parent / "origin.git", repo.parent / "upstream.git")
    for root in roots:
        state[root.name] = git(
            root, "for-each-ref", "--format=%(refname) %(objectname) %(symref)"
        )
        if git(root, "rev-parse", "HEAD").strip() != NEW.encode():
            raise RuntimeError(f"{root.name} not at target")

    def verify(root):
        git(root, "fsck", "--strict", "--no-dangling", "--no-progress")
        print(root.name, "strict fsck passed", flush=True)

    with ThreadPoolExecutor(max_workers=3) as pool:
        list(pool.map(verify, roots))
    return state


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("source", type=Path)
    parser.add_argument("binary", type=Path)
    args = parser.parse_args()
    source = args.source.resolve()
    for key in list(os.environ):
        if key.startswith("GIT_"):
            del os.environ[key]
    os.environ.update(
        GIT_CONFIG_NOSYSTEM="1",
        GIT_CONFIG_GLOBAL=os.devnull,
        LC_ALL="C",
        GIT_AUTHOR_NAME="Test",
        GIT_AUTHOR_EMAIL="a@example.org",
        GIT_COMMITTER_NAME="Test",
        GIT_COMMITTER_EMAIL="a@example.org",
    )
    check_source(source)
    try:
        expected = None
        print("command wall_ms cpu_ms peak_rss_MiB exit stdout_bytes", flush=True)
        with tempfile.TemporaryDirectory() as frozen:
            objects, refs = freeze(Path(frozen).resolve(), source)
            for exe in ("git", args.binary.resolve()):
                with tempfile.TemporaryDirectory() as tmp:
                    repo = seed(Path(tmp).resolve(), objects, refs)
                    actual = replay(repo, exe)
                    actual.update(snapshot(repo))
                    if expected is None:
                        expected = actual
                        continue
                    mismatches = []
                    for key, value in actual.items():
                        if value != expected[key]:
                            start = next(
                                (
                                    i
                                    for i, (a, b) in enumerate(
                                        zip(value, expected[key])
                                    )
                                    if a != b
                                ),
                                min(len(value), len(expected[key])),
                            )
                            print(
                                key,
                                start,
                                "expected",
                                expected[key][start : start + 120],
                                "got",
                                value[start : start + 120],
                            )
                            if key == "merge":
                                rows = zip_longest(
                                    value.splitlines(), expected[key].splitlines()
                                )
                                print(
                                    sum(a != b for a, b in rows),
                                    "differing merge output lines",
                                )
                            mismatches.append(key)
                        else:
                            print(key, "matches")
                    if mismatches:
                        raise RuntimeError(("parity failures", mismatches))
                    print("stdout, files, index and refs match")
    finally:
        check_source(source)
        print("source clean, APFS sidecar absent", flush=True)


if __name__ == "__main__":
    main()
