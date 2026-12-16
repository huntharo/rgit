#!/usr/bin/env python3
"""Seeded, disposable differential SIGKILL and on-disk corruption audit."""

import argparse
from contextlib import contextmanager
import errno
import hashlib
import json
import os
from pathlib import Path
import random
import shutil
import signal
import stat
import subprocess
import tempfile
import time


OPERATIONS = {
    "repack": ["repack"],
    "repack_all": ["repack", "-a"],
    "repack_delete": ["repack", "-a", "-d"],
    "repack_bitmap": ["repack", "-a", "-b"],
    "repack_midx": ["repack", "-a", "--write-midx"],
    "repack_geometric": ["repack", "--geometric=2"],
    "repack_cruft": ["repack", "--cruft"],
    "repack_local": ["repack", "-a", "-l"],
    "repack_all_delete_bitmap": ["repack", "-a", "-d", "-b"],
    "repack_geometric_bitmap": ["repack", "--geometric=2", "--write-midx", "-b"],
    "repack_cruft_expire": ["repack", "--cruft", "--cruft-expiration=now"],
    "repack_cruft_delete": ["repack", "--cruft", "-d"],
    "gc": ["gc", "--no-detach"],
    "prune": ["prune", "--expire=now"],
    "commit-graph": ["commit-graph", "write", "--reachable", "--changed-paths"],
    "multi-pack-index": ["multi-pack-index", "write"],
    "fetch": ["fetch", "origin"],
    "pull": ["pull", "--ff-only", "origin", "main"],
    "push": ["push", "origin", "HEAD:refs/heads/pushed"],
    "clone": ["clone"],
    "add": ["add", "-A"],
    "commit": ["commit", "-m", "crash target"],
    "checkout": ["checkout", "topic"],
    "switch": ["switch", "topic"],
    "restore": ["restore", "tracked.txt"],
    "reset": ["reset", "--hard", "HEAD~1"],
    "merge": ["merge", "--no-ff", "-m", "merge topic", "topic"],
    "rebase": ["rebase", "main"],
    "cherry-pick": ["cherry-pick", "topic"],
    "revert": ["revert", "--no-edit", "HEAD"],
    "stash": ["stash", "push"],
    "apply": ["apply", "change.patch"],
    "am": ["am", "change.mail"],
    "branch": ["branch", "new-branch"],
    "tag": ["tag", "new-tag"],
    "update-ref": ["update-ref", "refs/heads/new-ref", "HEAD"],
    "pack-refs": ["pack-refs", "--all"],
    "worktree": ["worktree", "add"],
    "notes": ["notes", "add", "-m", "note", "HEAD"],
    "config": ["config", "--local", "audit.value", "changed"],
    "rm": ["rm", "tracked.txt"],
    "mv": ["mv", "tracked.txt", "moved.txt"],
    "bundle": ["bundle", "create"],
    "reftable_compact": ["refs", "optimize"],
}

CORRUPTIONS = ("torn_write", "truncate", "zero_header", "zero_trailer", "bit_flip")

TAG_MESSAGE = "".join(hashlib.sha256(str(number).encode()).hexdigest()
                      for number in range(750))
OPERATIONS["tag"] = ["tag", "-a", "-m", TAG_MESSAGE, "new-tag"]


@contextmanager
def temporary_fixture(root):
    path = Path(tempfile.mkdtemp(dir=root))
    try:
        yield path
    finally:
        for attempt in range(10):
            try:
                shutil.rmtree(path)
                break
            except FileNotFoundError:
                break
            except OSError as error:
                if error.errno != errno.ENOTEMPTY or attempt == 9:
                    raise
                time.sleep(0.05)


def run(command, cwd, timeout=30, env=None):
    if env is None:
        env = os.environ.copy()
    env.update({"GIT_CONFIG_NOSYSTEM": "1", "GIT_CONFIG_GLOBAL": os.devnull,
                "GIT_TERMINAL_PROMPT": "0", "LC_ALL": "C"})
    child = subprocess.Popen(command, cwd=cwd, stdout=subprocess.PIPE,
                             stderr=subprocess.PIPE, start_new_session=True, env=env)
    try:
        stdout, stderr = child.communicate(timeout=timeout)
    except subprocess.TimeoutExpired:
        os.killpg(child.pid, signal.SIGKILL)
        stdout, stderr = child.communicate()
        return {"code": "timeout", "stdout": stdout.decode(errors="replace"),
                "stderr": stderr.decode(errors="replace")}
    return {"code": child.returncode, "stdout": stdout.decode(errors="replace"),
            "stderr": stderr.decode(errors="replace")}


def git(git_bin, repo, *args):
    result = run([git_bin, *args], repo)
    if result["code"] != 0:
        raise RuntimeError(f"fixture git {args}: {result}")
    return result["stdout"].strip()


def make_fixture(root, git_bin, hash_format, ref_format, op):
    repo = root / "repo"
    repo.mkdir()
    git(git_bin, repo, "init", "-b", "main", f"--object-format={hash_format}",
        f"--ref-format={ref_format}")
    git(git_bin, repo, "config", "user.name", "Crash Fuzz")
    git(git_bin, repo, "config", "user.email", "crash@example.invalid")
    git(git_bin, repo, "config", "commit.gpgSign", "false")
    git(git_bin, repo, "config", "maintenance.auto", "false")
    git(git_bin, repo, "config", "gc.auto", "0")
    (repo / "untouched.txt").write_text("untouched\n")
    (repo / "tracked.txt").write_text("base\n" * (200_000 if op == "restore" else 1))
    for number in range(256):
        digest = hashlib.sha256(str(number).encode())
        (repo / f"blob-{number:03d}.txt").write_text((digest.hexdigest() + "\n") * 16)
    git(git_bin, repo, "add", ".")
    git(git_bin, repo, "commit", "-m", "base")
    for number in range(3):
        (repo / f"history-{number}.txt").write_text(f"history {number}\n")
        git(git_bin, repo, "add", ".")
        git(git_bin, repo, "commit", "-m", f"history {number}")
    if op == "commit-graph":
        for number in range(320):
            git(git_bin, repo, "commit", "--allow-empty", "-m", f"graph {number}")
    git(git_bin, repo, "branch", "topic")
    git(git_bin, repo, "checkout", "topic")
    (repo / "topic.txt").write_text("topic\n")
    for number in range(64):
        (repo / f"blob-{number:03d}.txt").write_bytes(b"topic\n" * 256)
    git(git_bin, repo, "add", ".")
    git(git_bin, repo, "commit", "-m", "topic")
    git(git_bin, repo, "checkout", "main")
    if op in {"rebase", "cherry-pick"}:
        (repo / "main-only.txt").write_text("main\n")
        git(git_bin, repo, "add", ".")
        git(git_bin, repo, "commit", "-m", "main advance")
    if op == "rebase":
        git(git_bin, repo, "checkout", "topic")
    if op in {"add", "commit", "stash"}:
        (repo / "tracked.txt").write_text("edited\n")
        for number in range(64, 128):
            (repo / f"blob-{number:03d}.txt").write_bytes(b"edited\n" * 256)
    if op == "commit":
        git(git_bin, repo, "add", "tracked.txt")
    if op == "restore":
        (repo / "tracked.txt").write_text("restore me\n")
    if op in {"apply", "am"}:
        (repo / "change.patch").write_text(
            "diff --git a/tracked.txt b/tracked.txt\n"
            "--- a/tracked.txt\n+++ b/tracked.txt\n@@ -1 +1 @@\n-base\n+applied\n")
        git(git_bin, repo, "checkout", "-b", "mail-source")
        (repo / "mail-only.txt").write_text("mail\n")
        git(git_bin, repo, "add", "mail-only.txt")
        git(git_bin, repo, "commit", "-m", "mail")
        mail = run([git_bin, "format-patch", "-1", "--stdout"], repo)
        (repo / "change.mail").write_text(mail["stdout"])
        git(git_bin, repo, "checkout", "main")
    if op in {"fetch", "pull", "push", "clone"}:
        remote = root / "remote.git"
        git(git_bin, root, "init", "--bare", "-b", "main",
            f"--object-format={hash_format}", f"--ref-format={ref_format}", str(remote))
        git(git_bin, repo, "remote", "add", "origin", str(remote))
        git(git_bin, repo, "push", "origin", "main")
        if op in {"fetch", "pull"}:
            git(git_bin, repo, "checkout", "topic")
            (repo / "remote-new.txt").write_text("remote\n")
            git(git_bin, repo, "add", "remote-new.txt")
            git(git_bin, repo, "commit", "-m", "remote new")
            git(git_bin, repo, "push", "origin", "topic:main")
            git(git_bin, repo, "checkout", "main")
    if op in {"prune", "repack_cruft", "repack_cruft_expire", "repack_cruft_delete"}:
        orphan = repo / "orphan-payload"
        orphan.write_bytes(b"unreachable" * 2048)
        git(git_bin, repo, "hash-object", "-w", "orphan-payload")
        orphan.unlink()
    if op.startswith("repack") or op in {"multi-pack-index", "gc"}:
        if op in {"repack_geometric", "repack_geometric_bitmap", "multi-pack-index"}:
            git(git_bin, repo, "repack", "-a")
            for number in range(3 if op == "repack_geometric" else 1):
                (repo / f"extra-pack-{number}.txt").write_text(f"extra {number}\n" * 128)
                git(git_bin, repo, "add", ".")
                git(git_bin, repo, "commit", "-m", f"extra pack {number}")
                git(git_bin, repo, "repack")
    command = list(OPERATIONS[op])
    if op == "clone":
        command += [str(root / "remote.git"), str(root / "cloned")]
    if op == "worktree":
        command += [str(root / "linked"), "topic"]
    if op == "bundle":
        command += [str(root / "result.bundle"), "--all"]
    return repo, command


def file_inventory(repo):
    inventory = {}
    for path in repo.rglob("*"):
        try:
            if path.is_file():
                stat = path.stat()
                inventory[str(path.relative_to(repo))] = [stat.st_size, stat.st_mtime_ns]
        except FileNotFoundError:
            continue
    return inventory


def artifacts(repo):
    found = {name for name in file_inventory(repo)
             if name.endswith((".lock", ".new")) or "tmp" in Path(name).name.lower()
             or "quarantine" in name.lower()}
    for path in repo.rglob("*"):
        if path.is_dir() and (path.name.startswith(".rgit-wt-")
                              or "quarantine" in path.name.lower()
                              or path.name.lower().startswith("tmp")):
            found.add(str(path.relative_to(repo)) + "/")
    return sorted(found)


def kill_in_window(command, cwd, delay, timeout=30, watch_root=None):
    watch_root = watch_root or cwd
    before = file_inventory(watch_root)
    env = os.environ.copy()
    env.update({"GIT_CONFIG_NOSYSTEM": "1", "GIT_CONFIG_GLOBAL": os.devnull,
                "GIT_TERMINAL_PROMPT": "0", "LC_ALL": "C"})
    child = subprocess.Popen(command, cwd=cwd, stdout=subprocess.PIPE,
                             stderr=subprocess.PIPE, start_new_session=True, env=env)
    started = time.monotonic()
    kill_error = None
    try:
        while time.monotonic() - started < delay:
            if child.poll() is not None:
                break
            time.sleep(0.0005)
        alive = child.poll() is None
        exited_before_kill = not alive
        if alive:
            try:
                os.killpg(child.pid, signal.SIGKILL)
            except (ProcessLookupError, PermissionError) as error:
                kill_error = repr(error)
                exited_before_kill = child.poll() is not None
                alive = not exited_before_kill
                if alive:
                    try:
                        child.kill()
                    except ProcessLookupError:
                        alive = False
        stdout, stderr = child.communicate(timeout=timeout)
    except BaseException:
        os.killpg(child.pid, signal.SIGKILL)
        stdout, stderr = child.communicate()
        raise
    changed = file_inventory(watch_root) != before
    return {"killed_mid_flight": alive and changed, "exited_before_kill": exited_before_kill,
            "kill_error": kill_error,
            "write_observed": changed, "elapsed_ms": round((time.monotonic()-started)*1000, 3),
            "code": child.returncode, "stdout": stdout.decode(errors="replace"),
            "stderr": stderr.decode(errors="replace")}


def fsck_pair(repo, git_bin, rgit_bin):
    checks = {"git": run([git_bin, "fsck", "--full", "--strict"], repo),
              "rgit": run([rgit_bin, "fsck", "--full", "--strict"], repo)}
    for check in checks.values():
        output = (check["stdout"] + check["stderr"]).lower()
        check["diagnostic_classes"] = [name for name, words in {
            "missing": ("missing", "invalid sha1 pointer", "invalid sha256 pointer"),
            "corrupt": ("corrupt", "checksum", "bad ", "invalid", "empty", "truncat"),
            "dangling": ("dangling",),
            "broken": ("broken", "error:", "fatal:"),
        }.items() if any(word in output for word in words)]
    return checks


def clear_standard_locks(repo):
    removed = []
    bare = (repo / "HEAD").is_file() and (repo / "objects").is_dir()
    for path in repo.rglob("*.lock"):
        if (bare or ".git" in path.parts) and path.is_file():
            removed.append(str(path.relative_to(repo)))
            path.unlink()
    return removed


def calibrate(root, git_bin, binary, hash_format, ref_format, op):
    with temporary_fixture(root) as temp:
        repo, args = make_fixture(Path(temp), git_bin, hash_format, ref_format, op)
        start = time.monotonic()
        outcome = run([binary, *args], repo)
        return max(0.004, time.monotonic() - start), outcome


def crash_case(root, git_bin, rgit_bin, op, engine, hash_format, ref_format,
               round_number, storm_kills, seed, replay_delays=None):
    binary = git_bin if engine == "git" else rgit_bin
    duration, calibration = calibrate(root, git_bin, binary, hash_format, ref_format, op)
    case = {"seed": seed, "op": op, "engine": engine, "hash_format": hash_format,
            "ref_format": ref_format, "round": round_number, "calibration_ms": round(duration*1000, 3),
            "calibration": calibration, "kills": []}
    if calibration["code"] != 0:
        case["status"] = "unsupported_or_fixture_error"
        return case
    with temporary_fixture(root) as temp:
        repo, args = make_fixture(Path(temp), git_bin, hash_format, ref_format, op)
        baseline = set(git(git_bin, repo, "rev-list", "--all").splitlines())
        baseline_head = git(git_bin, repo, "rev-parse", "HEAD")
        untouched = hashlib.sha256((repo / "untouched.txt").read_bytes()).hexdigest()
        for attempt in range(storm_kills):
            jitter = random.Random(seed ^ round_number ^ attempt).random()
            fraction = 0.1 + 1.0 * (attempt + jitter) / storm_kills
            delay = (replay_delays[attempt] / 1000 if replay_delays is not None
                     else max(0.001, duration * fraction))
            kill = kill_in_window([binary, *args], repo, delay, watch_root=Path(temp))
            kill["delay_ms"] = round(delay * 1000, 3)
            kill["artifacts"] = artifacts(Path(temp))
            kill["file_listing"] = file_inventory(Path(temp))
            checked_repo = Path(temp) / "remote.git" if op == "push" else repo
            if op == "clone" and (Path(temp) / "cloned" / ".git").exists():
                checked_repo = Path(temp) / "cloned"
            kill["fsck"] = fsck_pair(checked_repo, git_bin, rgit_bin)
            kill["clone_head_absent"] = (op == "clone" and checked_repo != repo
                                         and not (checked_repo / ".git" / "HEAD").exists())
            kill["cleared_locks"] = clear_standard_locks(repo)
            if op == "bundle" and (Path(temp) / "result.bundle.lock").exists():
                (Path(temp) / "result.bundle.lock").unlink()
                kill["cleared_locks"].append("result.bundle.lock")
            if op == "bundle" and (Path(temp) / "result.bundle").exists():
                bundle = Path(temp) / "result.bundle"
                kill["removed_bundle_bytes"] = bundle.stat().st_size
                bundle.unlink()
            if op == "push":
                kill["cleared_locks"] += clear_standard_locks(Path(temp) / "remote.git")
            case["kills"].append(kill)
        if op == "clone" and (Path(temp) / "cloned").exists():
            shutil.rmtree(Path(temp) / "cloned")
        if op == "bundle" and (Path(temp) / "result.bundle").exists():
            bundle = Path(temp) / "result.bundle"
            case["removed_incomplete_bundle_bytes"] = bundle.stat().st_size
            bundle.unlink()
        if op == "bundle" and (Path(temp) / "result.bundle.lock").exists():
            (Path(temp) / "result.bundle.lock").unlink()
            case["removed_stale_bundle_lock"] = True
        if op == "pack-refs" and (repo / ".git" / "packed-refs.new").exists():
            case["removed_incomplete_packed_refs"] = True
            (repo / ".git" / "packed-refs.new").unlink()
        published_commit = (op in {"reset", "commit", "merge", "cherry-pick", "revert", "pull", "am"}
                            and git(git_bin, repo, "rev-parse", "HEAD") != baseline_head)
        if published_commit:
            case["retry"] = run([binary, "reset", "--hard", "HEAD"], repo)
        else:
            case["retry"] = run([binary, *args], repo)
        abort = {"merge": "merge", "rebase": "rebase", "cherry-pick": "cherry-pick",
                 "revert": "revert", "am": "am", "pull": "merge"}.get(op)
        if case["retry"]["code"] != 0 and abort:
            case["abort"] = run([binary, abort, "--abort"], repo)
            if case["abort"]["code"] == 0:
                case["retry_after_abort"] = run([binary, *args], repo)
        if (case["retry"]["code"] != 0
                and case.get("retry_after_abort", {}).get("code") != 0
                and op in {"checkout", "switch", "pull", "merge", "cherry-pick", "revert"}):
            case["reset"] = run([binary, "reset", "--hard", "HEAD"], repo)
            if case["reset"]["code"] == 0:
                case["clean"] = run([binary, "clean", "-fd"], repo)
                case["retry_after_reset"] = run([binary, *args], repo)
        if (op == "mv" and case["retry"]["code"] != 0
                and not (repo / "tracked.txt").exists()
                and (repo / "moved.txt").exists()
                and run([git_bin, "ls-files", "--error-unmatch", "moved.txt"], repo)["code"] != 0):
            shutil.move(repo / "moved.txt", repo / "tracked.txt")
            case["retry_after_restore"] = run([binary, *args], repo)
        if op == "apply" and case["retry"]["code"] != 0:
            case["restore"] = run([binary, "restore", "--", "tracked.txt"], repo)
            if case["restore"]["code"] == 0:
                case["retry_after_restore"] = run([binary, *args], repo)
        case["already_published"] = published_commit
        if op in {"branch", "tag", "update-ref"}:
            reference = {"branch": "refs/heads/new-branch", "tag": "refs/tags/new-tag",
                         "update-ref": "refs/heads/new-ref"}[op]
            case["already_published"] = (run([git_bin, "show-ref", "--verify", reference], repo)["code"] == 0)
        if op == "notes":
            case["already_published"] = (run([git_bin, "notes", "show", "HEAD"], repo)["code"] == 0)
        if op == "apply":
            target = repo / "tracked.txt"
            case["already_published"] = target.is_file() and target.read_text() == "applied\n"
        if op == "rm":
            case["already_published"] = (run([git_bin, "ls-files", "--error-unmatch", "tracked.txt"], repo)["code"] != 0)
        if op == "mv":
            case["already_published"] = (run([git_bin, "ls-files", "--error-unmatch", "moved.txt"], repo)["code"] == 0)
        if op == "worktree":
            case["already_published"] = (Path(temp) / "linked" / ".git").exists()
        case["recovery_success"] = any(result.get("code") == 0 for result in
                                       (case["retry"], case.get("abort", {}),
                                        case.get("retry_after_abort", {}),
                                        case.get("retry_after_reset", {}),
                                        case.get("retry_after_restore", {}))) or (
                                            case["already_published"] and not published_commit)
        recovered_repo = Path(temp) / "remote.git" if op == "push" else repo
        if op == "clone" and (Path(temp) / "cloned" / ".git").exists():
            recovered_repo = Path(temp) / "cloned"
        case["recovery_fsck"] = fsck_pair(recovered_repo, git_bin, rgit_bin)
        case["history_preserved"] = all(run([git_bin, "cat-file", "-e", oid], repo)["code"] == 0
                                        for oid in baseline)
        case["untouched_preserved"] = hashlib.sha256((repo / "untouched.txt").read_bytes()).hexdigest() == untouched
        case["final_artifacts"] = artifacts(Path(temp))
        case["file_listing"] = file_inventory(repo)
        case["fsck_exit_parity"] = all((k["fsck"]["git"]["code"] == 0) == (k["fsck"]["rgit"]["code"] == 0)
                                       for k in case["kills"])
        case["diagnostic_class_parity"] = all(
            set(k["fsck"]["git"]["diagnostic_classes"]) - {"broken"}
            == set(k["fsck"]["rgit"]["diagnostic_classes"]) - {"broken"}
            for k in case["kills"])
        case["rgit_extra_detection"] = any(
            k["clone_head_absent"] and k["fsck"]["git"]["code"] == 0
            and k["fsck"]["rgit"]["code"] != 0 for k in case["kills"])
        unexplained_fsck_gap = any(
            (k["fsck"]["git"]["code"] == 0) != (k["fsck"]["rgit"]["code"] == 0)
            and not (k["clone_head_absent"] and k["fsck"]["git"]["code"] == 0
                     and k["fsck"]["rgit"]["code"] != 0)
            for k in case["kills"])
        clean = (case["history_preserved"] and case["untouched_preserved"]
                 and not unexplained_fsck_gap
                 and all(x["code"] == 0 for x in case["recovery_fsck"].values()))
        if not clean:
            case["status"] = "failure"
        elif not any(k["killed_mid_flight"] for k in case["kills"]):
            case["status"] = "missed_window"
        elif case["recovery_success"]:
            case["status"] = "rgit_extra_detection" if case["rgit_extra_detection"] else "pass"
        else:
            case["status"] = "retry_failed"
        if case["status"] in {"failure", "retry_failed"}:
            bundle = root / "failures" / f"{op}-{engine}-{hash_format}-{ref_format}-{round_number}"
            bundle.mkdir(parents=True, exist_ok=True)
            shutil.copytree(Path(temp), bundle / "fixture")
            (bundle / "case.json").write_text(json.dumps(case, indent=2, sort_keys=True))
            case["reproducer"] = str(bundle)
    return case


def corrupt_bytes(data, mode, rng):
    if not data:
        raise ValueError("cannot corrupt an empty file")
    result = bytearray(data)
    if mode == "torn_write":
        if len(result) == 1:
            result[0] ^= 0xff
            return bytes(result)
        cut = rng.randrange(1, len(result))
        result[cut:] = bytes(len(result) - cut)
        return bytes(result)
    if mode == "truncate":
        return bytes(result[:max(1, len(result) // 2)])
    if mode == "zero_header":
        result[:min(16, len(result))] = bytes(min(16, len(result)))
    elif mode == "zero_trailer":
        count = min(16, len(result))
        result[-count:] = bytes(count)
    elif mode == "bit_flip":
        offset = rng.randrange(len(result))
        result[offset] ^= 1 << rng.randrange(8)
    else:
        raise ValueError(mode)
    return bytes(result)


def byte_targets(repo):
    git_dir = repo / ".git"
    patterns = {
        "loose_object": "objects/[0-9a-f][0-9a-f]/*",
        "pack": "objects/pack/*.pack",
        "idx": "objects/pack/*.idx",
        "midx": "objects/pack/multi-pack-index",
        "bitmap": "objects/pack/*.bitmap",
        "commit_graph": "objects/info/commit-graph",
        "index": "index",
        "packed_refs": "packed-refs",
        "loose_ref": "refs/heads/loose-fuzz",
        "head": "HEAD",
        "reftable": "reftable/*.ref",
        "config": "config",
    }
    return {name: sorted(git_dir.glob(pattern))[0] for name, pattern in patterns.items()
            if sorted(git_dir.glob(pattern))}


def byte_case(root, git_bin, rgit_bin, hash_format, ref_format, target, mode, seed):
    with temporary_fixture(root) as temp:
        repo, _ = make_fixture(Path(temp), git_bin, hash_format, ref_format, "repack_geometric")
        git(git_bin, repo, "repack", "-a", "-b")
        git(git_bin, repo, "multi-pack-index", "write")
        git(git_bin, repo, "commit-graph", "write", "--reachable")
        git(git_bin, repo, "pack-refs", "--all")
        git(git_bin, repo, "update-ref", "refs/heads/loose-fuzz", "HEAD")
        targets = byte_targets(repo)
        if target not in targets:
            return {"target": target, "mode": mode, "hash_format": hash_format,
                    "ref_format": ref_format, "status": "artifact_absent"}
        path = targets[target]
        original = path.read_bytes()
        rng = random.Random(seed ^ int.from_bytes(hashlib.sha256(
            f"{hash_format}:{ref_format}:{target}:{mode}".encode()).digest()[:8], "big"))
        path.chmod(path.stat().st_mode | stat.S_IWUSR)
        path.write_bytes(corrupt_bytes(original, mode, rng))
        checks = fsck_pair(repo, git_bin, rgit_bin)
        case = {"seed": seed, "target": target, "mode": mode,
                "hash_format": hash_format, "ref_format": ref_format,
                "path": str(path.relative_to(repo)), "fsck": checks,
                "detection_parity": (checks["git"]["code"] == 0) == (checks["rgit"]["code"] == 0),
                "diagnostic_class_parity": (set(checks["git"]["diagnostic_classes"]) - {"broken"}
                                             == set(checks["rgit"]["diagnostic_classes"]) - {"broken"})}
        if target in {"midx", "bitmap", "commit_graph", "index"}:
            path.unlink()
            command = {"midx": ["multi-pack-index", "write"],
                       "bitmap": ["repack", "-a", "-b"],
                       "commit_graph": ["commit-graph", "write", "--reachable"],
                       "index": ["reset", "--mixed", "HEAD"]}[target]
            case["repair"] = run([git_bin, *command], repo)
            case["repair_fsck"] = fsck_pair(repo, git_bin, rgit_bin)
        if case["detection_parity"]:
            case["status"] = "pass"
        elif checks["git"]["code"] == 0:
            case["status"] = "rgit_extra_detection"
        else:
            case["status"] = "failure"
        if case["status"] == "failure":
            bundle = root / "failures" / f"byte-{hash_format}-{ref_format}-{target}-{mode}"
            bundle.mkdir(parents=True, exist_ok=True)
            shutil.copytree(Path(temp), bundle / "fixture")
            (bundle / "case.json").write_text(json.dumps(case, indent=2, sort_keys=True))
            case["reproducer"] = str(bundle)
        return case


def parse_args():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--seed", type=int, default=1)
    parser.add_argument("--ops", default="all")
    parser.add_argument("--rounds", type=int, default=1)
    parser.add_argument("--storm-kills", type=int, default=1)
    parser.add_argument("--hash-formats", default="sha1,sha256")
    parser.add_argument("--ref-formats", default="files,reftable")
    parser.add_argument("--include-byte-fuzz", action="store_true")
    parser.add_argument("--rgit-bin", required=True)
    parser.add_argument("--git-bin", default="git")
    parser.add_argument("--report-dir", required=True)
    parser.add_argument("--replay-case")
    args = parser.parse_args()
    if args.seed < 0 or args.seed >= 2**64 or args.rounds < 1 or args.storm_kills < 1:
        parser.error("seed must be u64 and rounds/storm-kills must be positive")
    return args


def main():
    args = parse_args()
    report = Path(args.report_dir).resolve()
    report.mkdir(parents=True, exist_ok=True)
    ops = list(OPERATIONS) if args.ops == "all" else args.ops.split(",")
    replay = json.loads(Path(args.replay_case).read_text()) if args.replay_case else None
    if replay and "op" in replay:
        ops = [replay["op"]]
        args.seed = replay["seed"]
        args.hash_formats = replay["hash_format"]
        args.ref_formats = replay["ref_format"]
        args.rounds = 1
        args.storm_kills = len(replay["kills"])
    if replay and "target" in replay:
        ops = []
        args.include_byte_fuzz = True
        args.hash_formats = replay["hash_format"]
        args.ref_formats = replay["ref_format"]
        args.seed = replay["seed"]
    unknown = set(ops) - OPERATIONS.keys()
    if unknown:
        raise SystemExit(f"unknown operations: {', '.join(sorted(unknown))}")
    cases = []
    for op in ops:
        for hash_format in args.hash_formats.split(","):
            for ref_format in args.ref_formats.split(","):
                for round_number in range(args.rounds):
                    for engine in ((replay["engine"],) if replay else ("git", "rgit")):
                        try:
                            case = crash_case(report, args.git_bin, args.rgit_bin, op, engine,
                                              hash_format, ref_format,
                                              replay["round"] if replay else round_number,
                                              args.storm_kills, args.seed,
                                              [k["delay_ms"] for k in replay["kills"]] if replay else None)
                        except Exception as error:
                            case = {"op": op, "engine": engine, "hash_format": hash_format,
                                    "ref_format": ref_format, "round": round_number,
                                    "status": "harness_error", "error": repr(error)}
                        cases.append(case)
                        (report / "scorecard.json").write_text(json.dumps(cases, indent=2, sort_keys=True))
                        print(op, hash_format, ref_format, round_number, engine, case["status"], flush=True)
    byte_cases = []
    if args.include_byte_fuzz:
        for hash_format in args.hash_formats.split(","):
            for ref_format in args.ref_formats.split(","):
                targets = ([replay["target"]] if replay else
                           ("loose_object", "pack", "idx", "midx", "bitmap", "commit_graph",
                            "index", "packed_refs", "loose_ref", "head", "reftable", "config"))
                for target in targets:
                    for mode in ((replay["mode"],) if replay else CORRUPTIONS):
                        try:
                            case = byte_case(report, args.git_bin, args.rgit_bin,
                                             hash_format, ref_format, target, mode, args.seed)
                        except Exception as error:
                            case = {"target": target, "mode": mode, "hash_format": hash_format,
                                    "ref_format": ref_format, "status": "harness_error", "error": repr(error)}
                        byte_cases.append(case)
                        (report / "byte-scorecard.json").write_text(json.dumps(byte_cases, indent=2, sort_keys=True))
                        print("byte", hash_format, ref_format, target, mode, case["status"], flush=True)
    lines = ["# Crash fuzz scorecard", "", "| Op | Engine | Cases | Mid-flight kills | Early exits | Locks/temps | Fsck parity | Recovery | Missed windows | Failures |",
             "| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |"]
    for op in ops:
        for engine in ("git", "rgit"):
            group = [c for c in cases if c["op"] == op and c["engine"] == engine]
            lines.append(f"| {op} | {engine} | {len(group)} | "
                         f"{sum(k['killed_mid_flight'] for c in group for k in c.get('kills', []))} | "
                         f"{sum(k['exited_before_kill'] for c in group for k in c.get('kills', []))} | "
                         f"{sum(bool(k['artifacts']) for c in group for k in c.get('kills', []))} | "
                         f"{sum(c.get('fsck_exit_parity', False) for c in group)} | "
                         f"{sum(c.get('status') == 'pass' for c in group)} | "
                         f"{sum(c['status'] == 'missed_window' for c in group)} | "
                         f"{sum(c['status'] in {'failure', 'retry_failed', 'harness_error'} for c in group)} |")
    if byte_cases:
        lines += ["", "## Byte corruption", "", "| Target | Mode | Format | Detection parity | Status |",
                  "| --- | --- | --- | --- | --- |"]
        for case in byte_cases:
            lines.append(f"| {case['target']} | {case['mode']} | {case['hash_format']}/{case['ref_format']} | "
                         f"{case.get('detection_parity', 'n/a')} | {case['status']} |")
    (report / "scorecard.md").write_text("\n".join(lines) + "\n")


if __name__ == "__main__":
    main()
