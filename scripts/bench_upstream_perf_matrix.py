#!/usr/bin/env python3
"""
Clean-Room Head-to-Head Upstream Performance Matrix Suite (`p0000`-`p9999`).

Benchmarks `rgit` against `git 2.56.1` (ppa:git-core/ppa on Boat, or local Git)
on 100% standard C Git on-disk repository structures across:
  1. Mega-repo mode (`--linux-repo /home/user/linux.git`): real 1.51M-commit /
     88k-file Linux kernel benchmarks covering Wave 11 (`W11-P1`..`W11-P4`) and
     upstream `pXXXX` DAG, log, grep, diff, pack/ODB, fsck, refs, and worktree
     operations.
  2. Clean-room synthetic suite (`--synthetic-suite --scale smoke|medium|mega|wave18`):
     isolated fixtures for large worktrees, cone sparse-checkout (`p2000`),
     many-ref & tombstone reftables (`p1400`/`p1401`/`p6300`/`p5413`/`p5516`/
     `p5550`/`p5552`), multi-pack MIDX & bitmaps (`p5302`..`p5332`/`p5601`/
     `p9300`), and controlled `n / 2n / 4n` DAG scaling ladders.

Self-contained Python 3.11+ stdlib script designed for single-file deployment
onto Boat sandboxes with `--shard K --num-shards M`, `--resume`, and built-in
`--aggregate-dir` scorecard generation (`perf-matrix-scorecard.{json,md}`).
"""

from __future__ import annotations

import argparse
from collections import defaultdict
from dataclasses import dataclass, field
from datetime import datetime, timezone
import gzip
import hashlib
import http.server
import socketserver
import threading
import json
import os
from pathlib import Path
import platform
import re
import shutil
import signal
import statistics
import subprocess
import sys
import tempfile
import threading
import time
from typing import Any, Callable, Dict, Iterable, List, Optional, Sequence, Tuple


SCALE_PROFILES: Dict[str, Dict[str, Any]] = {
    "smoke": {
        "worktree_files": 400,
        "sparse_cones": 16,
        "sparse_files_per_cone": 16,
        "sparse_ladder": (1, 2, 4),
        "refs_count": 400,
        "tombstone_refs": 400,
        "pack_count": 6,
        "pack_commits_per_pack": 20,
        "dag_ladder": (120, 240, 480),
        "batch_oids": 400,
        "rebase_commits": 6,
        "packed_delete_refs": 400,
        "rename_dir_files": 60,
    },
    "medium": {
        "worktree_files": 5000,
        "sparse_cones": 40,
        "sparse_files_per_cone": 50,
        "sparse_ladder": (1, 2, 4),
        "refs_count": 5000,
        "tombstone_refs": 5000,
        "pack_count": 16,
        "pack_commits_per_pack": 60,
        "dag_ladder": (1000, 2000, 4000),
        "batch_oids": 5000,
        "rebase_commits": 20,
        "packed_delete_refs": 10000,
        "rename_dir_files": 500,
    },
    "mega": {
        "worktree_files": 50000,
        "sparse_cones": 100,
        "sparse_files_per_cone": 100,
        "sparse_ladder": (1, 2, 4),
        "refs_count": 50000,
        "tombstone_refs": 50000,
        "pack_count": 40,
        "pack_commits_per_pack": 200,
        "dag_ladder": (4000, 8000, 16000),
        "batch_oids": 50000,
        "rebase_commits": 40,
        "packed_delete_refs": 100000,
        "rename_dir_files": 2500,
    },
}

# Reproduce the audit sizes without changing historical mega baselines.
SCALE_PROFILES["wave18"] = dict(SCALE_PROFILES["mega"], worktree_files=40000, refs_count=20000)



def utc_now() -> str:
    return datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")


def isolated_env(extra: Optional[Dict[str, str]] = None) -> Dict[str, str]:
    env = {
        k: v
        for k, v in os.environ.items()
        if not k.startswith(("GIT_", "RGIT_"))
    }
    env.update(
        GIT_CONFIG_NOSYSTEM="1",
        GIT_CONFIG_GLOBAL=os.devnull,
        GIT_TERMINAL_PROMPT="0",
        GIT_OPTIONAL_LOCKS="0",
        GIT_PAGER="cat",
        PAGER="cat",
        NO_COLOR="1",
        LC_ALL="C",
        GIT_AUTHOR_NAME="Perf Bench",
        GIT_AUTHOR_EMAIL="perf@example.invalid",
        GIT_COMMITTER_NAME="Perf Bench",
        GIT_COMMITTER_EMAIL="perf@example.invalid",
        GIT_AUTHOR_DATE="2026-01-01T00:00:00Z",
        GIT_COMMITTER_DATE="2026-01-01T00:00:00Z",
    )
    if extra:
        env.update(extra)
    return env


def _terminate_child(child: subprocess.Popen[bytes]) -> None:
    if os.name != "posix":
        child.kill()
        return
    try:
        os.killpg(child.pid, signal.SIGTERM)
        time.sleep(0.2)
        os.killpg(child.pid, signal.SIGKILL)
    except (PermissionError, ProcessLookupError):
        if child.poll() is None:
            try:
                child.kill()
            except OSError:
                pass


def run_setup(
    argv: Sequence[str],
    *,
    cwd: Optional[Path] = None,
    env: Optional[Dict[str, str]] = None,
    stdin_bytes: Optional[bytes] = None,
    timeout: float = 300.0,
    check: bool = True,
) -> subprocess.CompletedProcess[bytes]:
    run_env = isolated_env(env)
    # Setup commands may need to update indexes/locks normally.
    run_env.pop("GIT_OPTIONAL_LOCKS", None)
    run_kwargs: Dict[str, Any] = {
        "cwd": str(cwd) if cwd else None,
        "stdout": subprocess.PIPE,
        "stderr": subprocess.PIPE,
        "env": run_env,
        "timeout": timeout,
        "check": False,
    }
    if stdin_bytes is not None:
        run_kwargs["input"] = stdin_bytes
    else:
        run_kwargs["stdin"] = subprocess.DEVNULL
    proc = subprocess.run(list(argv), **run_kwargs)
    if check and proc.returncode != 0:
        err = proc.stderr.decode("utf-8", "replace").strip()
        raise RuntimeError(
            f"Setup command failed (rc={proc.returncode}): {' '.join(argv)}\n{err}"
        )
    return proc


def measure_command(
    argv: Sequence[str],
    *,
    cwd: Optional[Path] = None,
    env: Optional[Dict[str, str]] = None,
    stdin_bytes: Optional[bytes] = None,
    stdin_path: Optional[Path] = None,
    timeout: float = 120.0,
    hash_stdout: bool = True,
) -> Dict[str, Any]:
    """Run one fresh process and measure wall ms, CPU ms, peak RSS MiB, rc, stdout hash."""
    run_env = isolated_env(env)
    stdin_file = None
    try:
        if stdin_path is not None:
            stdin_file = stdin_path.open("rb")
            stdin_arg: Any = stdin_file
        elif stdin_bytes is not None:
            stdin_arg = subprocess.PIPE
        else:
            stdin_arg = subprocess.DEVNULL

        stdout_arg = subprocess.PIPE if hash_stdout else subprocess.DEVNULL

        started = time.perf_counter()
        timed_out = False
        child = subprocess.Popen(
            list(argv),
            cwd=str(cwd) if cwd else None,
            env=run_env,
            stdin=stdin_arg,
            stdout=stdout_arg,
            stderr=subprocess.PIPE,
            start_new_session=(os.name == "posix"),
        )

        finished = threading.Event()

        def watchdog() -> None:
            nonlocal timed_out
            if not finished.wait(timeout):
                timed_out = True
                _terminate_child(child)

        timer = threading.Thread(target=watchdog, daemon=True)
        timer.start()

        stdout_hasher = hashlib.sha256()
        stdout_bytes = 0
        stderr_chunks: List[bytes] = []

        def drain_stdout() -> None:
            nonlocal stdout_bytes
            if child.stdout is None:
                return
            while True:
                chunk = child.stdout.read(65536)
                if not chunk:
                    break
                stdout_bytes += len(chunk)
                stdout_hasher.update(chunk)
            child.stdout.close()

        def drain_stderr() -> None:
            if child.stderr is None:
                return
            captured = 0
            while True:
                chunk = child.stderr.read(16384)
                if not chunk:
                    break
                if captured < 8192:
                    stderr_chunks.append(chunk[: 8192 - captured])
                    captured += len(chunk)
            child.stderr.close()

        t_out = threading.Thread(target=drain_stdout, daemon=True)
        t_err = threading.Thread(target=drain_stderr, daemon=True)
        t_out.start()
        t_err.start()

        if stdin_bytes is not None and child.stdin is not None:
            try:
                child.stdin.write(stdin_bytes)
                child.stdin.close()
            except BrokenPipeError:
                pass

        usage = None
        try:
            if hasattr(os, "wait4"):
                _, status, usage = os.wait4(child.pid, 0)
                child.returncode = os.waitstatus_to_exitcode(status)
            else:
                child.wait()
        finally:
            finished.set()
            timer.join()
            t_out.join()
            t_err.join()

        elapsed_ms = (time.perf_counter() - started) * 1000.0
        rss_scale = 1 if platform.system() == "Darwin" else 1024
        cpu_ms = (
            (usage.ru_utime + usage.ru_stime) * 1000.0
            if usage is not None
            else None
        )
        rss_mib = (
            usage.ru_maxrss * rss_scale / (1024.0 * 1024.0)
            if usage is not None
            else None
        )
        stderr_text = b"".join(stderr_chunks).decode("utf-8", "replace").strip()

        return {
            "rc": -9 if timed_out else child.returncode,
            "timed_out": timed_out,
            "wall_ms": round(elapsed_ms, 3),
            "cpu_ms": round(cpu_ms, 3) if cpu_ms is not None else None,
            "peak_rss_mib": round(rss_mib, 2) if rss_mib is not None else None,
            "stdout_bytes": stdout_bytes if hash_stdout else None,
            "stdout_sha256": stdout_hasher.hexdigest() if hash_stdout else None,
            "stderr_excerpt": stderr_text[:400],
        }
    finally:
        if stdin_file is not None:
            stdin_file.close()


def _file_fingerprint(path: Path) -> Optional[Tuple[int, str]]:
    """Size and SHA-256 of a file, or None when it does not exist."""
    try:
        with path.open("rb") as fh:
            digest = hashlib.sha256()
            size = 0
            while True:
                chunk = fh.read(1 << 20)
                if not chunk:
                    break
                size += len(chunk)
                digest.update(chunk)
    except FileNotFoundError:
        return None
    return size, digest.hexdigest()


class ProtectedFiles:
    """Shared fixture files that no trial may change.

    A trial that works on a private copy must leave the shared original
    alone, or every later trial measures a different fixture. Each file is
    fingerprinted and backed up once. `check_and_restore` puts back any
    file that changed and names it, so that the trial is reported as failed
    and the next one starts from the original bytes again.
    """

    def __init__(self, paths: Sequence[Path], scratch_root: Path) -> None:
        self._backup_dir = Path(
            tempfile.mkdtemp(prefix="pm-protected-", dir=str(scratch_root))
        )
        self._entries: List[Tuple[Path, Optional[Tuple[int, str]], Path]] = []
        for number, path in enumerate(paths):
            backup = self._backup_dir / f"{number}.orig"
            fingerprint = _file_fingerprint(path)
            if fingerprint is not None:
                shutil.copy2(path, backup)
            self._entries.append((path, fingerprint, backup))

    def check_and_restore(self) -> List[str]:
        changed: List[str] = []
        for path, fingerprint, backup in self._entries:
            if _file_fingerprint(path) == fingerprint:
                continue
            changed.append(str(path))
            if fingerprint is None:
                path.unlink(missing_ok=True)
                continue
            # Replace by rename, so that no reader sees a partial file.
            staged = path.with_name(f"{path.name}.pm-restore-{os.getpid()}")
            shutil.copy2(backup, staged)
            os.replace(staged, path)
        return changed

    def close(self) -> None:
        shutil.rmtree(self._backup_dir, ignore_errors=True)


def make_private_git_dir(worktree_dir: Path, ephemeral: Path) -> Path:
    """Build a throwaway Git directory that shares only objects with a worktree.

    The copy has its own index, HEAD, refs and config. It borrows the
    objects of `worktree_dir` through `objects/info/alternates`, so new
    objects land in the copy. With `GIT_DIR` and `GIT_WORK_TREE` pointing
    at it, an index-mutating command cannot reach the shared index or
    object store, whether or not the tool honors `GIT_INDEX_FILE`.
    """
    source = worktree_dir / ".git"
    private = ephemeral / "gitdir"
    (private / "objects" / "info").mkdir(parents=True)
    for name in ("HEAD", "config", "packed-refs", "index"):
        if (source / name).is_file():
            shutil.copy2(source / name, private / name)
    if (source / "refs").is_dir():
        shutil.copytree(source / "refs", private / "refs")
    else:
        (private / "refs").mkdir()
    (private / "objects" / "info" / "alternates").write_bytes(
        os.fsencode(str((source / "objects").resolve())) + b"\n"
    )
    return private


def summarize_samples(samples: List[Dict[str, Any]]) -> Dict[str, Any]:
    wall = [s["wall_ms"] for s in samples if s.get("wall_ms") is not None]
    cpu = [s["cpu_ms"] for s in samples if s.get("cpu_ms") is not None]
    rss = [s["peak_rss_mib"] for s in samples if s.get("peak_rss_mib") is not None]
    violations = sorted(
        {path for s in samples for path in s.get("isolation_violations", ())}
    )
    return {
        "rc": samples[-1]["rc"],
        "timed_out": any(s["timed_out"] for s in samples),
        "wall_ms": round(statistics.median(wall), 3) if wall else None,
        "cpu_ms": round(statistics.median(cpu), 3) if cpu else None,
        "peak_rss_mib": round(statistics.median(rss), 2) if rss else None,
        "stdout_bytes": samples[-1]["stdout_bytes"],
        "stdout_sha256": samples[-1]["stdout_sha256"],
        "stderr_excerpt": samples[-1]["stderr_excerpt"],
        "samples_wall_ms": wall,
        "isolation_violations": violations,
    }


@dataclass
class BenchCase:
    case_id: str
    upstream: str
    subsystem: str
    description: str
    build_args: Callable[[str, Path], Sequence[str]]
    expected_rcs: Tuple[int, ...] = (0,)
    check_stdout_parity: bool = True
    hash_stdout: bool = True
    mutating: bool = False
    wave_tag: Optional[str] = None
    cold: bool = False
    scale_group: Optional[str] = None
    scale_n: Optional[int] = None
    env_extra: Optional[Dict[str, str]] = None
    stdin_bytes: Optional[bytes] = None
    stdin_path: Optional[Path] = None
    prepare_trial: Optional[Callable[[Path], Path]] = None
    verify_trial: Optional[Callable[[Path], bool]] = None
    # Shared fixture files that a trial must leave byte-identical.
    protected_paths: Tuple[Path, ...] = ()


def run_bench_case(
    case: BenchCase,
    *,
    fixture_name: str,
    fixture_dir: Path,
    git_bin: str,
    rgit_bin: str,
    samples: int,
    warmup: int,
    timeout: float,
    scratch_root: Path,
) -> Dict[str, Any]:
    """Execute one head-to-head benchmark case for git and rgit."""
    per_impl: Dict[str, Dict[str, Any]] = {}
    guard = (
        ProtectedFiles(case.protected_paths, scratch_root)
        if case.protected_paths
        else None
    )
    try:
        # First invocation only. Never flush the host's shared page cache.
        if case.cold:
            warmup, samples = 0, 1
        for label, binary in (("git", git_bin), ("rgit", rgit_bin)):
            trial_results: List[Dict[str, Any]] = []
            total_iters = (0 if case.mutating else warmup) + samples
            for idx in range(total_iters):
                trial_dir = fixture_dir
                ephemeral: Optional[Path] = None
                prep_env = None
                changed: List[str] = []
                try:
                    if case.prepare_trial is not None:
                        ephemeral = Path(
                            tempfile.mkdtemp(
                                prefix=f"pm-{case.case_id}-{label}-{idx}-",
                                dir=str(scratch_root),
                            )
                        )
                        prepared = case.prepare_trial(ephemeral)
                        if isinstance(prepared, tuple):
                            trial_dir, prep_env = prepared
                        else:
                            trial_dir = prepared
                    argv = list(case.build_args(binary, trial_dir))
                    env_extra = dict(case.env_extra or {})
                    if prep_env:
                        env_extra.update(prep_env)
                    if case.mutating:
                        env_extra.pop("GIT_OPTIONAL_LOCKS", None)
                    obs = measure_command(
                        argv,
                        cwd=trial_dir,
                        env=env_extra if env_extra else None,
                        stdin_bytes=case.stdin_bytes,
                        stdin_path=case.stdin_path,
                        timeout=timeout,
                        hash_stdout=case.hash_stdout,
                    )
                    # Check mutating postconditions outside the measured interval,
                    # while the private trial directory still exists.
                    if (case.verify_trial and not obs["timed_out"]
                            and obs["rc"] in case.expected_rcs
                            and not case.verify_trial(trial_dir)):
                        obs["rc"] = 125
                        obs["stderr_excerpt"] = "trial result failed verification"
                finally:
                    # Restore even when the trial raised, so that the next
                    # case starts from the original shared files.
                    if guard is not None:
                        changed = guard.check_and_restore()
                    if ephemeral is not None:
                        shutil.rmtree(ephemeral, ignore_errors=True)
                obs["isolation_violations"] = changed
                if changed:
                    note = (
                        "isolation violation: the trial changed shared "
                        + ", ".join(changed)
                        + " (restored)"
                    )
                    obs["stderr_excerpt"] = f"{note}; {obs['stderr_excerpt']}"[:400]

                is_warmup = (not case.mutating) and (idx < warmup)
                if not is_warmup:
                    trial_results.append(obs)
                    # Abort remaining trials on failure, timeout or a violation.
                    if (
                        obs["timed_out"]
                        or obs["rc"] not in case.expected_rcs
                        or changed
                    ):
                        break
            per_impl[label] = summarize_samples(trial_results)
    finally:
        if guard is not None:
            guard.close()

    g = per_impl["git"]
    r = per_impl["rgit"]
    git_ok = (
        (not g["timed_out"])
        and (g["rc"] in case.expected_rcs)
        and not g["isolation_violations"]
    )
    rgit_ok = (
        (not r["timed_out"])
        and (r["rc"] in case.expected_rcs)
        and not r["isolation_violations"]
    )

    parity: str
    if not git_ok:
        status = "git_error"
        parity = "skipped"
    elif not rgit_ok:
        status = "rgit_timeout" if r["timed_out"] else "rgit_error"
        parity = "failed"
    else:
        status = "ok"
        if not case.check_stdout_parity or not case.hash_stdout:
            parity = "n/a"
        elif g["rc"] != r["rc"]:
            parity = "rc_mismatch"
        elif g["stdout_sha256"] != r["stdout_sha256"]:
            parity = "stdout_mismatch"
        else:
            parity = "exact"

    wall_ratio = None
    if (
        status == "ok"
        and g["wall_ms"]
        and r["wall_ms"] is not None
        and g["wall_ms"] > 0
    ):
        wall_ratio = round(r["wall_ms"] / g["wall_ms"], 3)

    cpu_ratio = None
    if (
        status == "ok"
        and g["cpu_ms"]
        and r["cpu_ms"] is not None
        and g["cpu_ms"] > 0
    ):
        cpu_ratio = round(r["cpu_ms"] / g["cpu_ms"], 3)

    rss_ratio = None
    if (
        status == "ok"
        and g["peak_rss_mib"]
        and r["peak_rss_mib"] is not None
        and g["peak_rss_mib"] > 0
    ):
        rss_ratio = round(r["peak_rss_mib"] / g["peak_rss_mib"], 3)

    return {
        "ts": utc_now(),
        "fixture": fixture_name,
        "case_id": case.case_id,
        "upstream": case.upstream,
        "subsystem": case.subsystem,
        "wave_tag": case.wave_tag,
        "description": case.description,
        "scale_group": case.scale_group,
        "scale_n": case.scale_n,
        "status": status,
        "parity": parity,
        "git": g,
        "rgit": r,
        "wall_ratio": wall_ratio,
        "cpu_ratio": cpu_ratio,
        "rss_ratio": rss_ratio,
    }


def _fi_data(payload: bytes) -> bytes:
    return f"data {len(payload)}\n".encode("ascii") + payload


def _copy_repo(src: Path, dst: Path) -> Path:
    target = dst / "repo"
    shutil.copytree(src, target, symlinks=True)
    return target


def _fast_import_dag(
    git_bin: str,
    repo: Path,
    *,
    num_commits: int,
    num_files: int = 32,
    merge_every: int = 15,
    tag_every: int = 50,
    bare: bool = True,
) -> Dict[str, Any]:
    """Generate a clean-room multi-branch merge DAG via `git fast-import`."""
    repo.mkdir(parents=True, exist_ok=True)
    init_cmd = [git_bin, "init", "-q"]
    if bare:
        init_cmd.append("--bare")
    init_cmd += ["-b", "main", str(repo)]
    run_setup(init_cmd)

    lines: List[bytes] = []
    base_ts = 1700000000
    mark = 0
    main_mark = 0
    side_mark = 0
    tag_marks: List[Tuple[str, int]] = []

    # Initial seed commit with `num_files` files across subdirectories.
    mark += 1
    main_mark = mark
    lines.append(b"commit refs/heads/main\n")
    lines.append(f"mark :{mark}\n".encode())
    lines.append(
        f"committer Perf Bench <perf@example.invalid> {base_ts} +0000\n".encode()
    )
    msg = b"seed commit\n"
    lines.append(f"data {len(msg)}\n".encode() + msg)
    for fi in range(num_files):
        d = f"d{fi // 8:02d}"
        body = f"file {fi} line 0\nEXPORT_SYMBOL_BENCH_{fi}\n".encode()
        lines.append(f"M 100644 inline {d}/f{fi:04d}.c\n".encode())
        lines.append(f"data {len(body)}\n".encode() + body)
    # Add a hot source file (`init/main.c`) for path-filtered log / line-log / blame.
    hot_body = (
        "int bench_entry(int seed)\n{\n"
        + "\n".join(f"    int line_{i:03d} = seed + {i};" for i in range(1, 56))
        + "\n    return line_001;\n}\n"
    ).encode()
    lines.append(b"M 100644 inline init/main.c\n")
    lines.append(f"data {len(hot_body)}\n".encode() + hot_body)

    for ci in range(1, num_commits):
        ts = base_ts + ci * 60
        is_side = (ci % 4 == 2)
        is_merge = (ci % merge_every == 0) and (side_mark != 0)
        mark += 1
        target_ref = b"refs/heads/side" if is_side else b"refs/heads/main"
        lines.append(b"commit " + target_ref + b"\n")
        lines.append(f"mark :{mark}\n".encode())
        lines.append(
            f"committer Perf Bench <perf@example.invalid> {ts} +0000\n".encode()
        )
        prefix = "fix" if ci % 7 == 0 else ("revert" if ci % 29 == 0 else "feat")
        cmsg = (
            f"{prefix}: update component {ci}\n\n"
            f"Signed-off-by: Perf Bench <perf@example.invalid>\n"
        ).encode()
        lines.append(f"data {len(cmsg)}\n".encode() + cmsg)
        if is_side:
            parent = side_mark if side_mark else main_mark
            lines.append(f"from :{parent}\n".encode())
            side_mark = mark
        else:
            lines.append(f"from :{main_mark}\n".encode())
            if is_merge:
                lines.append(f"merge :{side_mark}\n".encode())
                side_mark = 0
            main_mark = mark

        fi = ci % num_files
        d = f"d{fi // 8:02d}"
        token = f"RARE_PICKAXE_TOKEN_{ci}" if ci % 97 == 0 else f"val_{ci}"
        body = (
            f"file {fi} rev {ci}\n"
            f"EXPORT_SYMBOL_BENCH_{fi}\n"
            f"{token}\n"
        ).encode()
        lines.append(f"M 100644 inline {d}/f{fi:04d}.c\n".encode())
        lines.append(f"data {len(body)}\n".encode() + body)
        if ci % 25 == 0 and not is_side:
            # Touch init/main.c periodically so path-filtered log has real hits.
            hbody = (
                "int bench_entry(int seed)\n{\n"
                + f"    int line_001 = seed + {ci};\n"
                + "\n".join(f"    int line_{i:03d} = seed + {i};" for i in range(2, 56))
                + "\n    return line_001;\n}\n"
            ).encode()
            lines.append(b"M 100644 inline init/main.c\n")
            lines.append(f"data {len(hbody)}\n".encode() + hbody)

        if not is_side and ci % tag_every == 0:
            tag_marks.append((f"v0.{ci}", mark))

    for tname, tmark in tag_marks:
        lines.append(f"tag {tname}\n".encode())
        lines.append(f"from :{tmark}\n".encode())
        lines.append(
            f"tagger Perf Bench <perf@example.invalid> {base_ts + tmark * 60} +0000\n".encode()
        )
        tmsg = f"Release {tname}\n".encode()
        lines.append(f"data {len(tmsg)}\n".encode() + tmsg)

    lines.append(b"done\n")
    run_setup([git_bin, "-C", str(repo), "fast-import", "--quiet"], stdin_bytes=b"".join(lines))
    run_setup([git_bin, "-C", str(repo), "repack", "-adbq"])
    run_setup(
        [
            git_bin,
            "-C",
            str(repo),
            "commit-graph",
            "write",
            "--reachable",
            "--changed-paths",
        ]
    )

    # Locate a real recent 2-parent merge commit for merge-base / merge-tree.
    merges = (
        run_setup(
            [git_bin, "-C", str(repo), "rev-list", "--merges", "-n", "1", "--parents", "main"]
        )
        .stdout.decode()
        .strip()
        .split()
    )
    mid_tag = tag_marks[len(tag_marks) // 2][0] if tag_marks else "main~10"
    return {
        "merge": merges[0] if len(merges) >= 3 else None,
        "p1": merges[1] if len(merges) >= 3 else None,
        "p2": merges[2] if len(merges) >= 3 else None,
        "mid_tag": mid_tag,
        "hot_path": "init/main.c",
    }


# ---------------------------------------------------------------------------
# Suite A: Mega-repo (`--linux-repo`, e.g. Boat linux.git snapshot bx_4pqtkghy)
# ---------------------------------------------------------------------------

def _sample_mixed_objects(git_bin: str, repo: Path, limit: int = 10000) -> bytes:
    argv = [git_bin, "-C", str(repo), "rev-list", "--objects",
            "--no-object-names", "-n", "500", "HEAD"]
    with subprocess.Popen(argv, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE,
                          env=isolated_env()) as proc:
        assert proc.stdout is not None
        sample = bytearray()
        for _ in range(limit):
            row = proc.stdout.readline(66)
            if not row:
                break
            if not row.endswith(b"\n"):
                raise ValueError("unexpected rev-list object ID")
            sample.extend(row)
        else:
            proc.stdout.close()
            if proc.poll() is None:
                proc.terminate()
            return bytes(sample)
        if proc.wait():
            raise subprocess.CalledProcessError(proc.returncode, argv)
        return bytes(sample)


def _batch_case(sample: bytes) -> BenchCase:
    return BenchCase(
        "mega_p0003_cat_file_batch_check_10k", "p0003", "pack_odb",
        "cat-file --batch-check over up to 10,000 commits, trees and blobs",
        lambda b, d: [b, "cat-file", "--batch-check"], stdin_bytes=sample,
        wave_tag="W18-P4",
    )


def _verify_range_bundle(git_bin: str, info: Dict[str, Any], trial: Path) -> bool:
    # Build the prerequisite closure once, outside timing. Only this seed can
    # serve as an alternate, never the source with the expected tip.
    bundle = str((trial / "range.bundle").resolve())
    source = [git_bin, "-C", str(info["repo"])]
    base = info["export_range"].split("..")[0]
    oid = run_setup([*source, "rev-parse", base + "^{commit}"]).stdout.decode().strip()
    seed = info["bundle_cache"] / oid
    if not seed.exists():
        fmt = run_setup([*source, "rev-parse", "--show-object-format"]).stdout.decode().strip()
        run_setup([git_bin, "init", "--bare", "--object-format=" + fmt, str(seed)])
        run_setup([git_bin, "-C", str(seed), "fetch", "--no-tags", "--no-auto-maintenance",
                   str(info["repo"].resolve()), oid + ":refs/heads/base"], timeout=1800)
    receiver = trial / "receiver.git"
    run_setup([git_bin, "clone", "-q", "--bare", "--shared", str(seed), str(receiver)])
    git = [git_bin, "-C", str(receiver)]
    tip = info["head"]
    expected = (tip + " HEAD").encode()
    heads = run_setup([*git, "bundle", "list-heads", bundle], check=False)
    if heads.returncode or heads.stdout.splitlines() != [expected]:
        return False
    if run_setup([*git, "cat-file", "-e", tip], check=False).returncode == 0:
        return False
    for action in ("verify", "unbundle"):
        if run_setup([*git, "bundle", action, bundle], check=False, timeout=600).returncode:
            return False
    return run_setup([*git, "rev-list", "--objects", "--quiet", "--missing=error",
                      tip, "^" + oid], check=False, timeout=600).returncode == 0


def discover_mega_repo(
    git_bin: str, repo: Path, scratch: Path, only_filter: Optional[set[str]] = None
) -> Dict[str, Any]:
    """Probe a real mega-repo (like linux.git) for clean-room benchmark targets."""
    head = (
        run_setup([git_bin, "-C", str(repo), "rev-parse", "--verify", "HEAD"])
        .stdout.decode()
        .strip()
    )
    # Find a recent 2-parent merge commit with non-trivial parents.
    merge_lines = (
        run_setup(
            [
                git_bin,
                "-C",
                str(repo),
                "rev-list",
                "--merges",
                "--first-parent",
                "-n",
                "20",
                "--parents",
                "HEAD",
            ]
        )
        .stdout.decode()
        .splitlines()
    )
    p1 = p2 = merge_oid = None
    for line in merge_lines:
        parts = line.split()
        if len(parts) == 3:
            merge_oid, p1, p2 = parts[0], parts[1], parts[2]
            break

    # Filter before sampling: e.g. Linux v2.6.11 peels to a tree.
    rows = run_setup([
        git_bin, "-C", str(repo), "for-each-ref", "--sort=-creatordate",
        "--format=%(objecttype)%09%(*objecttype)%09%(objectname)%09%(refname)%09%(refname:short)",
        "refs/heads/", "refs/tags/",
    ]).stdout.splitlines()
    commits = []
    for row in rows:
        kind, peeled, oid, name, short = row.split(b"\t")
        if b"commit" in (kind, peeled):
            commits.append((oid.decode(), name.startswith(b"refs/tags/"), os.fsdecode(short)))
    tags = [short for _, tag, short in commits if tag]
    all_tags = [oid for oid, tag, _ in commits if tag]
    tips = [oid for oid, _, _ in commits[:16]]
    base_ref = tags[min(5, len(tags) - 1)] if tags else "HEAD~50"

    # Pick a known active file (`init/main.c` on Linux, else first tracked text file).
    hot_path = "init/main.c"
    chk = run_setup(
        [git_bin, "-C", str(repo), "cat-file", "-e", f"HEAD:{hot_path}"],
        check=False,
    )
    if chk.returncode != 0:
        tree_files = (
            run_setup([git_bin, "-C", str(repo), "ls-tree", "-r", "--name-only", "HEAD"])
            .stdout.decode("utf-8", "replace")
            .splitlines()
        )
        hot_path = next(
            (p for p in tree_files if p.endswith((".c", ".rs", ".py", ".md", ".txt"))),
            tree_files[0] if tree_files else "README",
        )
    top_dir = hot_path.split("/", 1)[0] if "/" in hot_path else "."

    # Sample up to 5000 OIDs for `cat-file --batch-check` (p0003).
    oids_path = scratch / "mega_sample_oids.txt"
    oids_raw = run_setup(
        [git_bin, "-C", str(repo), "rev-list", "-n", "5000", "HEAD"]
    ).stdout
    oids_path.write_bytes(oids_raw)

    mixed = (_sample_mixed_objects(git_bin, repo)
             if _matches_filter(_batch_case(b""), only_filter) else b"")

    # Locate largest pack `.idx` and check for `.bitmap`.
    pack_dir = repo / "objects" / "pack"
    if not pack_dir.is_dir():
        pack_dir = repo / ".git" / "objects" / "pack"
    idxs = sorted(
        pack_dir.glob("*.idx"),
        key=lambda p: p.stat().st_size,
        reverse=True,
    )
    largest_idx = idxs[0] if idxs else None
    has_bitmap = bool(list(pack_dir.glob("*.bitmap")))

    if len(tips) < 2 and p1 and p2:
        tips = [p1, p2]

    # Wave 13 & 14 probes: bisect range, Linux directories, tag match, all tags, C funcname.
    bisect_range = f"{base_ref}..HEAD"
    for cand in ("HEAD~500", "HEAD~50", "HEAD~20"):
        if (
            run_setup([git_bin, "-C", str(repo), "rev-parse", "--verify", cand], check=False).returncode
            == 0
        ):
            bisect_range = f"{cand}..HEAD"
            break

    def has_tree_path(rel: str) -> bool:
        out = run_setup(
            [git_bin, "-C", str(repo), "ls-tree", "HEAD", "--", rel],
            check=False,
        ).stdout
        return bool(out.strip())

    gpu_dir = "drivers/gpu/" if has_tree_path("drivers/gpu") else f"{top_dir}/" if top_dir != "." else "."
    tools_dir = "tools" if has_tree_path("tools") else top_dir

    if len(all_tags) < 2:
        all_tags = list(tips)

    tag_match = "*"
    if tags:
        if any(t.startswith("v6.") for t in tags):
            tag_match = "v6.*"
        else:
            first_tag = tags[0]
            dot = first_tag.find(".")
            tag_match = f"{first_tag[:dot + 1]}*" if dot > 0 else f"{first_tag[:1]}*"

    hot_text = run_setup(
        [git_bin, "-C", str(repo), "show", f"HEAD:{hot_path}"],
        check=False,
    ).stdout.decode("utf-8", "replace")
    line_func: Optional[str] = None
    for cand in ("start_kernel", "bench_entry"):
        if re.search(rf"\b{re.escape(cand)}\s*\(", hot_text):
            line_func = cand
            break
    if line_func is None:
        m = re.search(
            r"^(?:static\s+)?[a-zA-Z_][a-zA-Z0-9_*\s]+\b([a-zA-Z_][a-zA-Z0-9_]*)\s*\([^;]*$",
            hot_text,
            re.MULTILINE,
        )
        if m:
            line_func = m.group(1)

    return {
        "head": head,
        "repo": repo,
        "pickaxe_range": "HEAD~300..HEAD" if run_setup(
            [git_bin, "-C", str(repo), "rev-parse", "--verify", "HEAD~300"], check=False
        ).returncode == 0 else bisect_range,
        "distant": "v5.4" if "v5.4" in tags else bisect_range.split("..")[0],
        "combined_range": "v3.10..v3.11" if {"v3.10", "v3.11"}.issubset(tags) else bisect_range,
        "linux_rename": "v5.4" in tags and has_tree_path("drivers/hwmon"),
        "merge_oid": merge_oid,
        "p1": p1,
        "p2": p2,
        "base_ref": base_ref,
        "hot_path": hot_path,
        "top_dir": top_dir,
        "oids_path": oids_path,
        "batch_10k": mixed,
        "bundle_cache": scratch / "bundle-prerequisites",
        "export_range": "HEAD~100..HEAD" if run_setup(
            [git_bin, "-C", str(repo), "rev-parse", "--verify", "HEAD~100"], check=False
        ).returncode == 0 else bisect_range,
        "cherry_pair": ("v6.1", "v6.2") if {"v6.1", "v6.2"} <= set(tags) else (base_ref, "HEAD"),
        "largest_idx": largest_idx,
        "has_bitmap": has_bitmap,
        "tips": tips,
        "bisect_range": bisect_range,
        "gpu_dir": gpu_dir,
        "tools_dir": tools_dir,
        "all_tags": all_tags,
        "tag_match": tag_match,
        "line_func": line_func,
    }


def build_mega_repo_cases(
    info: Dict[str, Any],
    *,
    worktree_dir: Optional[Path] = None,
    git_bin: str = "git",
) -> List[BenchCase]:
    cases: List[BenchCase] = []
    p1 = info["p1"]
    p2 = info["p2"]
    base_ref = info["base_ref"]
    hot_path = info["hot_path"]
    top_dir = info["top_dir"]
    oids_path = info["oids_path"]

    export_range = info["export_range"]
    upstream, tip = info["cherry_pair"]
    cases.extend([
        BenchCase(
            "mega_p9300_fast_export_100", "p9300", "history", f"fast-export {export_range}",
            lambda b, d: [b, "fast-export", export_range], wave_tag="W18-P1",
        ),
        BenchCase(
            "mega_p0001_rev_list_objects_500", "p0001", "dag", "rev-list --objects -n 500 HEAD",
            lambda b, d: [b, "rev-list", "--objects", "-n", "500", "HEAD"], wave_tag="W18-P2",
        ),
        BenchCase(
            "mega_p5600_bundle_create_100", "p5600", "pack_odb", f"bundle create {export_range}",
            lambda b, d: [b, "-C", str(info["repo"]), "bundle", "create", str(d / "range.bundle"),
                          export_range],
            wave_tag="W18-P3", mutating=True, prepare_trial=lambda tmp: tmp,
            verify_trial=lambda d: _verify_range_bundle(git_bin, info, d),
        ),
        _batch_case(info["batch_10k"]),
        BenchCase(
            "mega_p4200_cherry", "p4200", "history", f"cherry {upstream} {tip}",
            lambda b, d: [b, "cherry", upstream, tip], wave_tag="W18-P5",
        ),
    ])

    def shared_clone(tmp: Path, bare: bool = True) -> Path:
        dest = tmp / "source"
        run_setup([git_bin, "clone", "-q", "--shared", *(["--bare"] if bare else []),
                   str(info["repo"]), str(dest)])
        return dest

    cases.extend([
        BenchCase(
            "mega_p0001_alternates_walk", "p0001", "history",
            "rev-list -n 50000 HEAD through objects/info/alternates",
            lambda b, d: [b, "rev-list", "-n", "50000", "HEAD"],
            wave_tag="W16-P2", prepare_trial=shared_clone,
        ),
        BenchCase(
            "mega_p4200_pickaxe_literal", "p4200", "history",
            f"log -S PM_RESUME --oneline {info['pickaxe_range']}",
            lambda b, d: [b, "log", "-S", "PM_RESUME", "--oneline", info["pickaxe_range"]],
            wave_tag="W16-P7",
        ),
    ])

    def prep_filter(tmp: Path) -> Path:
        source = shared_clone(tmp)
        run_setup([git_bin, "-C", str(source), "config", "uploadpack.allowFilter", "true"])
        return tmp

    def verify_filter(tmp: Path, shallow: bool) -> bool:
        dest = tmp / "result"
        git = [git_bin, "-C", str(dest)]
        if not (dest / ".git").is_dir():
            return False
        # Only inspect the tip. A tree-less Linux clone can have over a
        # million missing trees. Never fetch them during verification.
        tree = run_setup([git_bin, "-C", str(info["repo"]), "rev-parse", "HEAD^{tree}"]).stdout.strip()
        objects = run_setup([*git, "rev-list", "-1", "--objects", "--no-object-names",
                             "--missing=print", "HEAD"], env={"GIT_NO_LAZY_FETCH": "1"}).stdout.splitlines()
        return (run_setup([*git, "rev-parse", "HEAD"]).stdout.decode().strip() == info["head"]
                and (dest / ".git/shallow").is_file() == shallow
                and any((dest / ".git/objects/pack").glob("*.promisor"))
                and ((tree in objects and any(row.startswith(b"?") for row in objects))
                     if shallow else b"?" + tree in objects))

    for suffix, filter_name, depth in (("tree", "tree:0", []), ("blob_depth", "blob:none", ["--depth=1"])):
        cases.append(BenchCase(
            "mega_p5601_clone_" + suffix, "p5601", "transport",
            "clone --no-checkout --filter=" + filter_name + " " + " ".join(depth),
            lambda b, d, f=filter_name, extra=depth: [
                b, "clone", "-q", "--no-checkout", "--filter=" + f, *extra,
                (d / "source").absolute().as_uri(), "result"],
            wave_tag="W16-P3", mutating=True, prepare_trial=prep_filter,
            verify_trial=lambda d, shallow=bool(depth): verify_filter(d, shallow),
        ))

    def verify_checkout(d: Path) -> bool:
        git = [git_bin, "-C", str(d)]
        return (run_setup([*git, "rev-parse", "HEAD"]).stdout
                == run_setup([git_bin, "-C", str(info["repo"]), "rev-parse", info["distant"] + "^{commit}"]).stdout
                and not run_setup([*git, "status", "--porcelain"]).stdout)

    cases.append(BenchCase(
        "mega_p0006_checkout_distant", "p0006", "worktree",
        f"checkout --detach {info['distant']} from HEAD",
        lambda b, d: [b, "checkout", "-q", "--detach", info["distant"]],
        wave_tag="W16-P6", mutating=True, prepare_trial=lambda tmp: shared_clone(tmp, False),
        verify_trial=verify_checkout,
    ))

    def prep_merged(tmp: Path) -> Path:
        # Exercise graph lookup through alternates when the source has one.
        d = tmp / "merged.git"
        run_setup([git_bin, "clone", "--bare", "--shared", "-q", str(info["repo"]), str(d)])
        git = [git_bin, "-C", str(d)]
        source = run_setup([git_bin, "-C", str(info["repo"]), "rev-parse",
                            "--path-format=absolute", "--git-path", "objects/info"]).stdout
        graph_dir = Path(os.fsdecode(source.rstrip(b"\n")))
        if not any((graph_dir / name).is_file() for name in ("commit-graph", "commit-graphs/commit-graph-chain")):
            run_setup([*git, "commit-graph", "write", "--reachable"])
        root = run_setup([*git, "rev-list", "--max-parents=0", "HEAD"]).stdout.splitlines()[0]
        run_setup([*git, "update-ref", "--stdin"], stdin_bytes=b"".join(
            f"update refs/heads/bench-{i} ".encode() + root + b"\n" for i in range(1, 10001)
        ))
        return d

    for flag in ("merged", "no-merged"):
        cases.append(BenchCase(
            case_id="mega_p1400_for_each_ref_" + flag.replace("-", "_"),
            upstream="p1400", subsystem="refs", wave_tag="W15-P1",
            description=f"for-each-ref --{flag} HEAD (10k root refs)",
            build_args=lambda b, d, f=flag: [b, "-C", str(d), "for-each-ref", "--" + f, "HEAD"],
            prepare_trial=prep_merged,
        ))

    cases.extend([
        BenchCase(
            case_id="mega_p6030_cold_bisect", upstream="p6030", subsystem="dag",
            wave_tag="W15-P7", cold=True,
            description=f"rev-list --bisect {info['bisect_range']} (first call, no warmup)",
            build_args=lambda b, d: [b, "-C", str(d), "rev-list", "--bisect", info["bisect_range"]],
        ),
        BenchCase(
            case_id="mega_p4205_combined_range", upstream="p4205", subsystem="log_grep",
            wave_tag="W15-P7", description=f"log -c --merges {info['combined_range']}",
            build_args=lambda b, d: [b, "-C", str(d), "log", "--raw", "--no-abbrev",
                                     "--no-renames", "-c", "--merges", info["combined_range"]],
        ),
        BenchCase(
            case_id="mega_p7820_mac_ere_aws", upstream="p7820", subsystem="log_grep",
            wave_tag="W15-A", description="grep -E with AWS-style escaped punctuation",
            build_args=lambda b, d: [b, "-C", str(d), "grep", "-E",
                r"""(AWS[_\-]ACCESS_KEY_ID\s*=\s*['"]?[A-Z0-9]{16}|aws\-secret\-key\s*[:=]\s*['"]?[A-Za-z0-9/\+=]{40})""",
                "HEAD"],
            expected_rcs=(0, 1),
        ),
    ])

    if info["linux_rename"]:
        def prep_rename(tmp: Path) -> Path:
            d = tmp / "linux"
            run_setup([git_bin, "clone", "-q", "--shared", "--no-checkout", str(info["repo"]), str(d)])
            git = [git_bin, "-C", str(d)]
            run_setup([*git, "checkout", "-q", "-b", "hwmon-updates", "v5.4"])
            for name in ("Kconfig", "Makefile"):
                path = "drivers/hwmon/" + name
                with (d / path).open("ab") as f:
                    f.write(b"\n# Wave 15 update\n")
                run_setup([*git, "commit", "-qm", "update " + name, "--", path])
            run_setup([*git, "checkout", "-q", "-b", "rename-upstream", "v5.4"])
            run_setup([*git, "mv", "drivers", "pilots"])
            run_setup([*git, "commit", "-qm", "rename drivers"])
            # Construct the expected tree independently from the topic's
            # edited blobs and the renamed index, without replaying commits.
            env = {"GIT_INDEX_FILE": str((tmp / "expected-index").resolve())}
            run_setup([*git, "read-tree", "HEAD"], env=env)
            for name in ("Kconfig", "Makefile"):
                oid = run_setup([*git, "rev-parse", f"hwmon-updates:drivers/hwmon/{name}"])
                run_setup([*git, "update-index", "--cacheinfo", "100644",
                           oid.stdout.decode().strip(), f"pilots/hwmon/{name}"], env=env)
            (tmp / "expected-tree").write_bytes(run_setup([*git, "write-tree"], env=env).stdout)
            return d

        cases.append(BenchCase(
            case_id="mega_p3400_mega_renames", upstream="p3400", subsystem="merge_diff",
            wave_tag="W15-P4", description="Linux v5.4 rebase across drivers to pilots rename",
            build_args=lambda b, d: [b, "-C", str(d), "rebase", "--merge", "--onto",
                                     "HEAD", "v5.4", "hwmon-updates"],
            mutating=True, prepare_trial=prep_rename, check_stdout_parity=False,
            verify_trial=lambda d: run_setup(
                [git_bin, "-C", str(d), "rev-parse", "HEAD^{tree}"], check=False
            ).stdout == (d.parent / "expected-tree").read_bytes(),
        ))

    # 1. DAG / rev-list / merge-base / commit-graph
    cases.extend(
        [
            BenchCase(
                case_id="mega_p0001_rev_list_count_head",
                upstream="p0001",
                subsystem="dag",
                description="rev-list --count HEAD",
                build_args=lambda b, d: [b, "-C", str(d), "rev-list", "--count", "HEAD"],
            ),
            BenchCase(
                case_id="mega_p0001_rev_list_first_parent_50",
                upstream="p0001",
                subsystem="dag",
                description="rev-list --first-parent HEAD~50..HEAD",
                build_args=lambda b, d: [b, "-C", str(d), "rev-list", "--first-parent", "HEAD~50..HEAD"],
            ),
            BenchCase(
                case_id="mega_p0001_rev_list_count_range",
                upstream="p0001",
                subsystem="dag",
                description=f"rev-list --count {base_ref}..HEAD",
                build_args=lambda b, d, r=base_ref: [b, "-C", str(d), "rev-list", "--count", f"{r}..HEAD"],
            ),
            BenchCase(
                case_id="mega_p1500_log_date_order_20",
                upstream="p1500",
                subsystem="dag",
                wave_tag="W11-P2",
                description="log --date-order -n 20 --oneline (W11-P2)",
                build_args=lambda b, d: [b, "-C", str(d), "log", "--date-order", "-n", "20", "--oneline"],
            ),
            BenchCase(
                case_id="mega_p1500_rev_list_topo_100",
                upstream="p1500",
                subsystem="dag",
                description="rev-list --topo-order -n 100 HEAD",
                build_args=lambda b, d: [b, "-C", str(d), "rev-list", "--topo-order", "-n", "100", "HEAD"],
            ),
            BenchCase(
                case_id="mega_p1501_rev_parse_verify",
                upstream="p1501",
                subsystem="dag",
                description="rev-parse --verify HEAD",
                build_args=lambda b, d: [b, "-C", str(d), "rev-parse", "--verify", "HEAD"],
            ),
            BenchCase(
                case_id="mega_p6100_describe_tags",
                upstream="p6100",
                subsystem="dag",
                description="describe --tags --always HEAD",
                build_args=lambda b, d: [b, "-C", str(d), "describe", "--tags", "--always", "HEAD"],
            ),
            # Wave 13 Linux backfill
            BenchCase(
                case_id="mega_p6030_rev_list_bisect",
                upstream="p6030",
                subsystem="dag",
                wave_tag="W13",
                description=f"rev-list --bisect {info['bisect_range']} (W13)",
                build_args=lambda b, d, r=info["bisect_range"]: [
                    b, "-C", str(d), "rev-list", "--bisect", r,
                ],
            ),
            BenchCase(
                case_id="mega_p0001_rev_list_objects_100",
                upstream="p0001",
                subsystem="dag",
                wave_tag="W13",
                description="rev-list --objects --no-object-names -n 100 HEAD (W13)",
                build_args=lambda b, d: [
                    b, "-C", str(d), "rev-list", "--objects", "--no-object-names", "-n", "100", "HEAD",
                ],
            ),
            BenchCase(
                case_id="mega_p0002_ls_tree_gpu",
                upstream="p0002",
                subsystem="index_worktree",
                wave_tag="W13",
                description=f"ls-tree -r -l --abbrev HEAD -- {info['gpu_dir']} (W13)",
                build_args=lambda b, d, gd=info["gpu_dir"]: [
                    b, "-C", str(d), "ls-tree", "-r", "-l", "--abbrev", "HEAD", "--", gd,
                ],
            ),
            # Wave 14 Linux DAG/history cliffs
            BenchCase(
                case_id="mega_p1500_topo_tools",
                upstream="p1500",
                subsystem="dag",
                wave_tag="W14",
                description=f"rev-list --topo-order -100 HEAD -- {info['tools_dir']} (W14 topo-tools)",
                build_args=lambda b, d, td=info["tools_dir"]: [
                    b, "-C", str(d), "rev-list", "--topo-order", "-100", "HEAD", "--", td,
                ],
            ),
            BenchCase(
                case_id="mega_p6100_linux_describe",
                upstream="p6100",
                subsystem="dag",
                wave_tag="W14",
                description=f"describe --match={info['tag_match']} --always HEAD (W14 linux-describe)",
                build_args=lambda b, d, pat=info["tag_match"]: [
                    b, "-C", str(d), "describe", f"--match={pat}", "--always", "HEAD",
                ],
            ),
        ]
    )

    if p1 and p2:
        cases.extend(
            [
                BenchCase(
                    case_id="mega_p6010_merge_base",
                    upstream="p6010",
                    subsystem="dag",
                    wave_tag="W11-P1",
                    description="merge-base P1 P2 on real HEAD merge (W11-P1)",
                    build_args=lambda b, d, a=p1, c=p2: [b, "-C", str(d), "merge-base", a, c],
                ),
                BenchCase(
                    case_id="mega_p6010_merge_base_all",
                    upstream="p6010",
                    subsystem="dag",
                    wave_tag="W11-P1",
                    description="merge-base --all P1 P2",
                    build_args=lambda b, d, a=p1, c=p2: [b, "-C", str(d), "merge-base", "--all", a, c],
                ),
                BenchCase(
                    case_id="mega_p6010_merge_tree_write_tree",
                    upstream="p6010",
                    subsystem="merge_diff",
                    wave_tag="W11-P1",
                    description="merge-tree --write-tree P1 P2 (W11-P1)",
                    build_args=lambda b, d, a=p1, c=p2: [b, "-C", str(d), "merge-tree", "--write-tree", a, c],
                    expected_rcs=(0, 1),
                    mutating=True,
                ),
                BenchCase(
                    case_id="mega_p6011_rev_list_left_right_count",
                    upstream="p6011",
                    subsystem="dag",
                    description="rev-list --left-right --count P1...P2",
                    build_args=lambda b, d, a=p1, c=p2: [b, "-C", str(d), "rev-list", "--left-right", "--count", f"{a}...{c}"],
                ),
            ]
        )

    if len(info["tips"]) >= 2:
        tips = list(info["tips"])
        cases.append(
            BenchCase(
                case_id="mega_p6011_merge_base_independent",
                upstream="p6011",
                subsystem="dag",
                description=f"merge-base --independent ({len(tips)} tips)",
                build_args=lambda b, d, t=tips: [b, "-C", str(d), "merge-base", "--independent", *t],
            )
        )

    if len(info["all_tags"]) >= 2:
        all_tags = list(info["all_tags"])
        cases.append(
            BenchCase(
                case_id="mega_p6011_all_tags",
                upstream="p6011",
                subsystem="dag",
                wave_tag="W14",
                description=f"merge-base --independent across {len(all_tags)} tags (W14 all-tags)",
                build_args=lambda b, d, t=all_tags: [
                    b, "-C", str(d), "merge-base", "--independent", *t,
                ],
            )
        )

    # 2. Log / Blame / Grep / Path-Filters
    cases.extend(
        [
            BenchCase(
                case_id="mega_p4205_log_pretty_1000",
                upstream="p4205",
                subsystem="log_grep",
                description="log -n 1000 --format=%H %aN <%aE> %ad %s",
                build_args=lambda b, d: [
                    b, "-C", str(d), "log", "-n", "1000",
                    "--format=%H %aN <%aE> %ad %s",
                ],
            ),
            BenchCase(
                case_id="mega_p4209_pickaxe_path",
                upstream="p4209",
                subsystem="log_grep",
                description=f"log -S init -n 5 --oneline -- {hot_path}",
                build_args=lambda b, d, p=hot_path: [
                    b, "-C", str(d), "log", "-S", "init", "-n", "5", "--oneline", "--", p,
                ],
            ),
            BenchCase(
                case_id="mega_p4211_line_log",
                upstream="p4211",
                subsystem="log_grep",
                description=f"log -L 1,25:{hot_path} -n 5 --no-patch",
                build_args=lambda b, d, p=hot_path: [
                    b, "-C", str(d), "log", f"-L1,25:{p}", "-n", "5", "--no-patch",
                ],
            ),
            BenchCase(
                case_id="mega_p4220_log_grep_ere",
                upstream="p4220",
                subsystem="log_grep",
                description="log -E --grep=(fix|revert) -n 100 --oneline",
                build_args=lambda b, d: [
                    b, "-C", str(d), "log", "-E", "--grep=(fix|revert)", "-n", "100", "--oneline",
                ],
            ),
            BenchCase(
                case_id="mega_p4221_log_grep_fixed",
                upstream="p4221",
                subsystem="log_grep",
                description="log -F --grep=Signed-off-by: -n 100 --oneline",
                build_args=lambda b, d: [
                    b, "-C", str(d), "log", "-F", "--grep=Signed-off-by:", "-n", "100", "--oneline",
                ],
            ),
            BenchCase(
                case_id="mega_p8020_log_path_50",
                upstream="p8020",
                subsystem="log_grep",
                wave_tag="W11-P3",
                description=f"log -n 50 --oneline -- {hot_path} (W11-P3)",
                build_args=lambda b, d, p=hot_path: [
                    b, "-C", str(d), "log", "-n", "50", "--oneline", "--", p,
                ],
            ),
            BenchCase(
                case_id="mega_p8020_blame_hot_path",
                upstream="p8020",
                subsystem="log_grep",
                description=f"blame HEAD -- {hot_path}",
                build_args=lambda b, d, p=hot_path: [
                    b, "-C", str(d), "blame", "HEAD", "--", p,
                ],
            ),
            BenchCase(
                case_id="mega_p7821_grep_fixed_head",
                upstream="p7821",
                subsystem="log_grep",
                description=f"grep -F -c init HEAD -- {top_dir}",
                build_args=lambda b, d, td=top_dir: [
                    b, "-C", str(d), "grep", "-F", "-c", "init", "HEAD", "--", td,
                ],
                expected_rcs=(0, 1),
            ),
            BenchCase(
                case_id="mega_p7820_grep_ere_head",
                upstream="p7820",
                subsystem="log_grep",
                description=f"grep -E -c (init|exit)_ HEAD -- {top_dir}",
                build_args=lambda b, d, td=top_dir: [
                    b, "-C", str(d), "grep", "-E", "-c", "(init|exit)_", "HEAD", "--", td,
                ],
                expected_rcs=(0, 1),
            ),
            BenchCase(
                case_id="mega_p7822_grep_perl_head",
                upstream="p7822",
                subsystem="log_grep",
                description=f"grep -P -c \\b\\w+_init\\b HEAD -- {top_dir}",
                build_args=lambda b, d, td=top_dir: [
                    b, "-C", str(d), "grep", "-P", "-c", r"\b\w+_init\b", "HEAD", "--", td,
                ],
                expected_rcs=(0, 1),
            ),
            # Wave 14 log / grep / last-modified cliffs
            BenchCase(
                case_id="mega_p4216_follow_linux",
                upstream="p4216",
                subsystem="log_grep",
                wave_tag="W14",
                description=f"log --stat --follow -- {hot_path} (W14 follow-linux)",
                build_args=lambda b, d, p=hot_path: [
                    b, "-C", str(d), "log", "--stat", "--follow", "--", p,
                ],
            ),
            BenchCase(
                case_id="mega_p4205_linux_numstat",
                upstream="p4205",
                subsystem="log_grep",
                wave_tag="W14",
                description="log --numstat -n 200 HEAD (W14 linux-numstat)",
                build_args=lambda b, d: [
                    b, "-C", str(d), "log", "--numstat", "-n", "200", "HEAD",
                ],
            ),
            BenchCase(
                case_id="mega_p4205_ignore_missing",
                upstream="p4205",
                subsystem="log_grep",
                wave_tag="W14-C",
                description="log --ignore-missing with an unresolved range and a valid tip",
                build_args=lambda b, d: [
                    b, "-C", str(d), "log", "--ignore-missing", "--format=%H",
                    "-n", "100", "refs/heads/absent-wave14..HEAD", "HEAD",
                ],
            ),
            BenchCase(
                case_id="mega_p4205_combined",
                upstream="p4205",
                subsystem="log_grep",
                wave_tag="W14",
                description="log --raw --no-abbrev --no-renames -c --merges -n 50 HEAD (W14 combined)",
                build_args=lambda b, d: [
                    b, "-C", str(d), "log", "--raw", "--no-abbrev", "--no-renames",
                    "-c", "--merges", "-n", "50", "HEAD",
                ],
            ),
            BenchCase(
                case_id="mega_p8020_zig_last",
                upstream="p8020",
                subsystem="log_grep",
                wave_tag="W14",
                description=f"last-modified -z -t --max-depth=0 HEAD -- {top_dir}/ (W14 zig-last)",
                build_args=lambda b, d, td=top_dir: [
                    b, "-C", str(d), "last-modified", "-z", "-t", "--max-depth=0", "HEAD",
                    "--", f"{td}/" if td != "." else ".",
                ],
            ),
            BenchCase(
                case_id="mega_p7820_mac_ere",
                upstream="p7820",
                subsystem="log_grep",
                wave_tag="W14",
                description=f"grep -E with \\s/{{16}}/{{40}} HEAD -- {top_dir} (W14 mac-ere)",
                build_args=lambda b, d, td=top_dir: [
                    b, "-C", str(d), "grep", "-E", "-c", r"[0-9a-f]{40}|\s+[a-z_]{16}", "HEAD", "--", td,
                ],
                expected_rcs=(0, 1),
            ),
        ]
    )

    if info.get("line_func"):
        func = info["line_func"]
        cases.append(
            BenchCase(
                case_id="mega_p4211_line_full",
                upstream="p4211",
                subsystem="log_grep",
                wave_tag="W14",
                description=f"log -L:{func}:{hot_path} -n 10 --no-patch (W14 line-full)",
                build_args=lambda b, d, fn=func, p=hot_path: [
                    b, "-C", str(d), "log", f"-L:{fn}:{p}", "-n", "10", "--no-patch",
                ],
            )
        )

    # 3. Diff
    if p1 and p2:
        cases.extend(
            [
                BenchCase(
                    case_id="mega_p0009_diff_pathspec",
                    upstream="p0009",
                    subsystem="merge_diff",
                    description=f"diff-tree -r --name-only P1 P2 -- {top_dir}",
                    build_args=lambda b, d, a=p1, c=p2, td=top_dir: [
                        b, "-C", str(d), "diff-tree", "-r", "--name-only", a, c, "--", td,
                    ],
                ),
                BenchCase(
                    case_id="mega_p4000_diff_histogram",
                    upstream="p4000",
                    subsystem="merge_diff",
                    description="diff --diff-algorithm=histogram P1 P2",
                    build_args=lambda b, d, a=p1, c=p2: [
                        b, "-C", str(d), "diff", "--diff-algorithm=histogram", a, c,
                    ],
                ),
                BenchCase(
                    case_id="mega_p4002_diff_color_moved",
                    upstream="p4002",
                    subsystem="merge_diff",
                    description="diff --color=always --color-moved=zebra P1 P2",
                    build_args=lambda b, d, a=p1, c=p2: [
                        b, "-C", str(d), "diff", "--color=always", "--color-moved=zebra", a, c,
                    ],
                    check_stdout_parity=False,
                ),
            ]
        )

    # 4. Pack / ODB / Fsck
    cases.extend(
        [
            BenchCase(
                case_id="mega_p0003_cat_file_batch_check_5k",
                upstream="p0003",
                subsystem="pack_odb",
                description="cat-file --batch-check over 5k sampled commits",
                build_args=lambda b, d: [b, "-C", str(d), "cat-file", "--batch-check"],
                stdin_path=oids_path,
            ),
            BenchCase(
                case_id="mega_p1006_cat_file_batch_all_unordered",
                upstream="p1006",
                subsystem="pack_odb",
                description="cat-file --batch-check --batch-all-objects --unordered",
                build_args=lambda b, d: [
                    b, "-C", str(d), "cat-file", "--batch-check", "--batch-all-objects", "--unordered",
                ],
                check_stdout_parity=False,
                hash_stdout=False,
            ),
            BenchCase(
                case_id="mega_p1006_cat_sorted",
                upstream="p1006",
                subsystem="pack_odb",
                wave_tag="W14-P6",
                description="cat-file --batch-all-objects --batch-check=%(objectname) (W14-P6 cat-sorted)",
                build_args=lambda b, d: [
                    b, "-C", str(d), "cat-file", "--batch-all-objects", "--batch-check=%(objectname)",
                ],
            ),
            BenchCase(
                case_id="mega_p1450_repo_structure",
                upstream="p1450",
                subsystem="pack_odb",
                wave_tag="W14",
                description="repo structure (W14)",
                build_args=lambda b, d: [b, "-C", str(d), "repo", "structure"],
            ),
            BenchCase(
                case_id="mega_p5313_pack_objects_range_50",
                upstream="p5313",
                subsystem="pack_odb",
                description="pack-objects --stdout --revs -q (HEAD~50..HEAD)",
                build_args=lambda b, d: [b, "-C", str(d), "pack-objects", "--stdout", "--revs", "-q"],
                stdin_bytes=b"HEAD\n^HEAD~50\n",
                check_stdout_parity=False,
                hash_stdout=False,
            ),
            BenchCase(
                case_id="mega_p5315_pack_objects_blob_none",
                upstream="p5315",
                subsystem="pack_odb",
                description="pack-objects --stdout --revs --filter=blob:none -q (HEAD~50..HEAD)",
                build_args=lambda b, d: [
                    b, "-C", str(d), "pack-objects", "--stdout", "--revs", "--filter=blob:none", "-q",
                ],
                stdin_bytes=b"HEAD\n^HEAD~50\n",
                check_stdout_parity=False,
                hash_stdout=False,
            ),
        ]
    )

    if info["largest_idx"] is not None:
        idx_path = info["largest_idx"]
        cases.append(
            BenchCase(
                case_id="mega_p1450_verify_pack_stat",
                upstream="p1450",
                subsystem="pack_odb",
                description=f"verify-pack -s {idx_path.name}",
                build_args=lambda b, d, p=idx_path: [b, "-C", str(d), "verify-pack", "-s", str(p)],
                check_stdout_parity=False,
            )
        )

    if info["has_bitmap"]:
        cases.append(
            BenchCase(
                case_id="mega_p5312_bitmap_rev_list_count",
                upstream="p5312",
                subsystem="pack_odb",
                description="rev-list --use-bitmap-index --count --objects --all",
                build_args=lambda b, d: [
                    b, "-C", str(d), "rev-list", "--use-bitmap-index", "--count", "--objects", "--all",
                ],
            )
        )

    # 5. Refs
    cases.extend(
        [
            BenchCase(
                case_id="mega_p6300_for_each_ref_all",
                upstream="p6300",
                subsystem="refs",
                description="for-each-ref (all refs)",
                build_args=lambda b, d: [b, "-C", str(d), "for-each-ref"],
            ),
            BenchCase(
                case_id="mega_p6300_for_each_ref_tags_top20",
                upstream="p6300",
                subsystem="refs",
                description="for-each-ref --count=20 --sort=-committerdate refs/tags/",
                build_args=lambda b, d: [
                    b, "-C", str(d), "for-each-ref", "--count=20", "--sort=-committerdate", "refs/tags/",
                ],
            ),
        ]
    )

    # 6. Optional materialized worktree cases (88k-file Linux index/status/W11-P4)
    if worktree_dir is not None:
        # Synthesize a deterministic 1-line patch against HEAD:<hot_path> with
        # standard context lines so `apply --cached` works without --unidiff-zero.
        hot_blob = run_setup(
            [git_bin, "-C", str(worktree_dir), "show", f"HEAD:{hot_path}"]
        ).stdout.decode("utf-8", errors="replace").splitlines()
        first_line = hot_blob[0] if hot_blob else ""
        ctx_lines = hot_blob[1:4]
        ctx_count = 1 + len(ctx_lines)
        ctx_body = "".join(f" {ln}\n" for ln in ctx_lines)
        wt_patch = (
            f"diff --git a/{hot_path} b/{hot_path}\n"
            f"--- a/{hot_path}\n"
            f"+++ b/{hot_path}\n"
            f"@@ -1,{ctx_count} +1,{ctx_count} @@\n"
            f"-{first_line}\n"
            f"+{first_line} /* rgit-perf-bench */\n"
            f"{ctx_body}"
        ).encode("utf-8")

        # Each index-mutating trial runs in its own Git directory, built from
        # the worktree's index. The shared index and object store are never
        # written, even by a tool that ignores `GIT_INDEX_FILE`, and the
        # guard below fails the case if the shared index changes anyway.
        shared_index = worktree_dir / ".git" / "index"

        def prep_index_copy(ephemeral: Path) -> Tuple[Path, Dict[str, str]]:
            private = make_private_git_dir(worktree_dir, ephemeral)
            return worktree_dir, {
                "GIT_DIR": str(private),
                "GIT_WORK_TREE": str(worktree_dir),
            }

        def prep_patched_index_copy(ephemeral: Path) -> Tuple[Path, Dict[str, str]]:
            wt, env_map = prep_index_copy(ephemeral)
            run_setup(
                [git_bin, "-C", str(wt), "apply", "--cached"],
                env=env_map,
                stdin_bytes=wt_patch,
            )
            return wt, env_map

        cases.extend(
            [
                BenchCase(
                    case_id="mega_p0002_ls_files_stage",
                    upstream="p0002",
                    subsystem="index_worktree",
                    description="ls-files --stage (full mega-repo worktree index)",
                    build_args=lambda b, _d, wt=worktree_dir: [b, "-C", str(wt), "ls-files", "--stage"],
                ),
                BenchCase(
                    case_id="mega_p0005_status_porcelain",
                    upstream="p0005",
                    subsystem="index_worktree",
                    description="status --porcelain=v1 (mega-repo worktree)",
                    build_args=lambda b, _d, wt=worktree_dir: [b, "-C", str(wt), "status", "--porcelain=v1"],
                ),
                BenchCase(
                    case_id="mega_p0005_status_uno",
                    upstream="p0005",
                    subsystem="index_worktree",
                    description="status --porcelain=v1 -uno (mega-repo worktree)",
                    build_args=lambda b, _d, wt=worktree_dir: [b, "-C", str(wt), "status", "--porcelain=v1", "-uno"],
                ),
                BenchCase(
                    case_id="mega_p3010_ls_files_others",
                    upstream="p3010",
                    subsystem="index_worktree",
                    description="ls-files -o --exclude-standard (mega-repo worktree)",
                    build_args=lambda b, _d, wt=worktree_dir: [
                        b, "-C", str(wt), "ls-files", "-o", "--exclude-standard",
                    ],
                ),
                BenchCase(
                    case_id="mega_p4000_diff_files_raw",
                    upstream="p4000",
                    subsystem="index_worktree",
                    wave_tag="W13",
                    description="diff-files --raw (mega-repo worktree) (W13)",
                    build_args=lambda b, _d, wt=worktree_dir: [
                        b, "-C", str(wt), "diff-files", "--raw",
                    ],
                ),
                BenchCase(
                    case_id="mega_p4000_diff_index_cached",
                    upstream="p4000",
                    subsystem="index_worktree",
                    wave_tag="W13",
                    description="diff-index --cached HEAD (mega-repo worktree) (W13)",
                    build_args=lambda b, _d, wt=worktree_dir: [
                        b, "-C", str(wt), "diff-index", "--cached", "HEAD",
                    ],
                ),
                BenchCase(
                    case_id="mega_p0007_apply_cached_index",
                    upstream="p0007",
                    subsystem="index_worktree",
                    wave_tag="W11-P4",
                    description=f"apply --cached 1-file patch on mega-repo index ({hot_path}) (W11-P4)",
                    build_args=lambda b, _d, wt=worktree_dir: [b, "-C", str(wt), "apply", "--cached"],
                    stdin_bytes=wt_patch,
                    mutating=True,
                    prepare_trial=prep_index_copy,
                    protected_paths=(shared_index,),
                ),
                BenchCase(
                    case_id="mega_p0090_write_tree_after_apply",
                    upstream="p0090",
                    subsystem="index_worktree",
                    wave_tag="W11-P4",
                    description="write-tree after apply --cached on mega-repo index (W11-P4)",
                    build_args=lambda b, _d, wt=worktree_dir: [b, "-C", str(wt), "write-tree"],
                    mutating=True,
                    prepare_trial=prep_patched_index_copy,
                    protected_paths=(shared_index,),
                ),
            ]
        )

    cases.append(BenchCase(
        "mega_p5300_count_objects_verbose", "p5300", "pack_odb",
        "count-objects -v on the upstream bare repository",
        lambda b, d: [b, "count-objects", "-v"], wave_tag="W17-P1",
    ))
    return cases


# ---------------------------------------------------------------------------
# Suite B: Synthetic Clean-Room Mega-Fixtures & `n / 2n / 4n` Scaling Ladders
# ---------------------------------------------------------------------------

def run_synthetic_worktree_group(
    git_bin: str,
    rgit_bin: str,
    prof: Dict[str, Any],
    scratch: Path,
    *,
    samples: int,
    warmup: int,
    timeout: float,
    only_filter: Optional[set[str]],
    completed: set[Tuple[str, str]],
    emit: Callable[[Dict[str, Any]], None],
) -> None:
    """syn-worktree: p0002, p0004, p0005, p0006, p0007, p0008, p0090, p0100, p3010, p3400, p4001, p7102, p7300, p7810..p7822."""
    n_files = int(prof["worktree_files"])
    root = scratch / "syn_worktree"
    repo = root / "repo"
    repo.mkdir(parents=True, exist_ok=True)
    run_setup([git_bin, "init", "-q", "-b", "main", str(repo)])

    # Fast-import commit 1 with n_files across 3-level fanout, plus commit 2 touching 5 files.
    stream: List[bytes] = []
    stream.append(b"commit refs/heads/main\nmark :1\n")
    stream.append(b"committer Perf Bench <perf@example.invalid> 1700000000 +0000\n")
    stream.append(_fi_data(b"base\n"))
    stream.append(b"M 100644 inline .gitignore\n" + _fi_data(b"*.ignored\nbuild/\n"))
    for i in range(n_files):
        leaf = i // 8
        rel = f"p{leaf // 64:02d}/q{leaf % 64:02d}/f{i % 8}.txt"
        body = f"row {i}\nEXPORT_SYMBOL_SYN_{i % 17}\nfn_helper_init_{i}\n".encode()
        stream.append(f"M 100644 inline {rel}\n".encode() + _fi_data(body))

    stream.append(b"commit refs/heads/branch_b\nmark :2\n")
    stream.append(b"committer Perf Bench <perf@example.invalid> 1700000060 +0000\n")
    stream.append(_fi_data(b"branch_b\n") + b"from :1\n")
    for i in range(min(10, n_files)):
        leaf = i // 8
        rel = f"p{leaf // 64:02d}/q{leaf % 64:02d}/f{i % 8}.txt"
        body = f"row {i} branch_b\nEXPORT_SYMBOL_SYN_{i % 17}\n".encode()
        stream.append(f"M 100644 inline {rel}\ndata {len(body)}\n".encode() + body)

    # Create a topic branch for rebase (p3400) with rebase_commits linear commits.
    rebase_n = int(prof["rebase_commits"])
    prev = 1
    for ri in range(rebase_n):
        mk = 3 + ri
        stream.append(f"commit refs/heads/topic\nmark :{mk}\n".encode())
        stream.append(
            f"committer Perf Bench <perf@example.invalid> {1700000120 + ri * 60} +0000\n".encode()
        )
        msg = f"topic commit {ri}\n".encode()
        stream.append(f"data {len(msg)}\n".encode() + msg)
        stream.append(f"from :{prev}\n".encode())
        trel = f"topic/t{ri:03d}.txt"
        tbody = f"topic line {ri}\n".encode()
        stream.append(f"M 100644 inline {trel}\ndata {len(tbody)}\n".encode() + tbody)
        prev = mk

    stream.append(b"done\n")
    run_setup([git_bin, "-C", str(repo), "fast-import", "--quiet"], stdin_bytes=b"".join(stream))
    run_setup([git_bin, "-C", str(repo), "checkout", "-q", "-f", "main"])
    run_setup([git_bin, "-C", str(repo), "gc", "-q"])

    # Add 1 modified, 1 untracked, 1 ignored file for realistic status/clean/ls-files.
    (repo / "p00" / "q00" / "f0.txt").write_text("modified line\n", encoding="utf-8")
    (repo / "untracked_bench.txt").write_text("untracked\n", encoding="utf-8")
    (repo / "temp_bench.ignored").write_text("ignored\n", encoding="utf-8")
    # Refresh stat cache once outside measurement.
    run_setup([git_bin, "-C", str(repo), "status", "--porcelain=v1"])

    # Prepare 1-file patch for apply --index (p0007 / W11-P4) and glob stdin (p0100).
    patch_bytes = (
        b"diff --git a/p00/q00/f1.txt b/p00/q00/f1.txt\n"
        b"--- a/p00/q00/f1.txt\n"
        b"+++ b/p00/q00/f1.txt\n"
        b"@@ -1,3 +1,3 @@\n"
        b"-row 1\n"
        b"+row 1 patched\n"
        b" EXPORT_SYMBOL_SYN_1\n"
        b" fn_helper_init_1\n"
    )
    glob_stdin = "\n".join(
        f"p{(i // 8) // 64:02d}/q{(i // 8) % 64:02d}/f{i % 8}.ignored"
        for i in range(n_files)
    ).encode("utf-8") + b"\n"

    # Unversioned pair of dirs for diff --no-index (p4001).
    no_idx_a = root / "no_index_a"
    no_idx_b = root / "no_index_b"
    no_idx_a.mkdir()
    no_idx_b.mkdir()
    for i in range(min(n_files, 500)):
        (no_idx_a / f"f{i:04d}.txt").write_text(f"a line {i}\n", encoding="utf-8")
        (no_idx_b / f"f{i:04d}.txt").write_text(
            f"{'b' if i % 20 == 0 else 'a'} line {i}\n", encoding="utf-8"
        )

    cases = [
        BenchCase(
            case_id="syn_p0002_ls_files_stage",
            upstream="p0002",
            subsystem="index_worktree",
            description=f"ls-files --stage ({n_files} files)",
            build_args=lambda b, d: [b, "-C", str(d), "ls-files", "--stage"],
        ),
        BenchCase(
            case_id="syn_p0005_status",
            upstream="p0005",
            subsystem="index_worktree",
            description=f"status --porcelain=v1 ({n_files} files)",
            build_args=lambda b, d: [b, "-C", str(d), "status", "--porcelain=v1"],
        ),
        BenchCase(
            case_id="syn_p0005_status_uno",
            upstream="p0005",
            subsystem="index_worktree",
            description=f"status --porcelain=v1 -uno ({n_files} files)",
            build_args=lambda b, d: [b, "-C", str(d), "status", "--porcelain=v1", "-uno"],
        ),
        BenchCase(
            case_id="syn_p0004_status_ignorecase",
            upstream="p0004",
            subsystem="index_worktree",
            description=f"status with core.ignorecase=true ({n_files} files)",
            build_args=lambda b, d: [b, "-C", str(d), "-c", "core.ignorecase=true", "status", "--porcelain=v1"],
        ),
        BenchCase(
            case_id="syn_p0100_check_ignore_glob",
            upstream="p0100",
            subsystem="misc",
            description=f"check-ignore --stdin ({n_files} paths)",
            build_args=lambda b, d: [b, "-C", str(d), "check-ignore", "--stdin"],
            stdin_bytes=glob_stdin,
        ),
        BenchCase(
            case_id="syn_p3010_ls_files_others",
            upstream="p3010",
            subsystem="index_worktree",
            description=f"ls-files -o --exclude-standard ({n_files} files)",
            build_args=lambda b, d: [b, "-C", str(d), "ls-files", "-o", "--exclude-standard"],
        ),
        BenchCase(
            case_id="syn_p7300_clean_dry_run",
            upstream="p7300",
            subsystem="index_worktree",
            description=f"clean -nd ({n_files} tracked files)",
            build_args=lambda b, d: [b, "-C", str(d), "clean", "-nd"],
        ),
        BenchCase(
            case_id="syn_p7810_grep_worktree",
            upstream="p7810",
            subsystem="log_grep",
            description=f"grep -c EXPORT_SYMBOL_SYN_0 ({n_files} files)",
            build_args=lambda b, d: [b, "-C", str(d), "grep", "-c", "EXPORT_SYMBOL_SYN_0"],
        ),
        BenchCase(
            case_id="syn_p7821_grep_fixed",
            upstream="p7821",
            subsystem="log_grep",
            description=f"grep -F -c EXPORT_SYMBOL_SYN_0 ({n_files} files)",
            build_args=lambda b, d: [b, "-C", str(d), "grep", "-F", "-c", "EXPORT_SYMBOL_SYN_0"],
        ),
        BenchCase(
            case_id="syn_p7820_grep_ere",
            upstream="p7820",
            subsystem="log_grep",
            description=f"grep -E -c (EXPORT_SYMBOL|fn_helper)_ ({n_files} files)",
            build_args=lambda b, d: [b, "-C", str(d), "grep", "-E", "-c", "(EXPORT_SYMBOL|fn_helper)_"],
        ),
        BenchCase(
            case_id="syn_p7822_grep_perl",
            upstream="p7822",
            subsystem="log_grep",
            description=f"grep -P -c \\b\\w+_init_\\d+\\b ({n_files} files)",
            build_args=lambda b, d: [b, "-C", str(d), "grep", "-P", "-c", r"\b\w+_init_\d+\b"],
        ),
        BenchCase(
            case_id="syn_p7820_mac_ere",
            upstream="p7820",
            subsystem="log_grep",
            wave_tag="W14",
            description=f"grep -E with \\s/{{16}}/{{40}} ({n_files} files) (W14 mac-ere)",
            build_args=lambda b, d: [
                b, "-C", str(d), "grep", "-E", "-c", r"[0-9a-f]{40}|\s+[a-z_]{16}",
            ],
            expected_rcs=(0, 1),
        ),
        BenchCase(
            case_id="syn_p4001_diff_no_index",
            upstream="p4001",
            subsystem="merge_diff",
            description="diff --no-index --stat across unversioned dirs",
            build_args=lambda b, _d, a=no_idx_a, c=no_idx_b: [
                b, "diff", "--no-index", "--stat", str(a), str(c),
            ],
            expected_rcs=(0, 1),
        ),
        BenchCase(
            case_id="syn_p0007_add_narrow",
            upstream="p0007",
            subsystem="index_worktree",
            wave_tag="W11-P4",
            description=f"add 1 modified file ({n_files}-entry index)",
            build_args=lambda b, d: [b, "-C", str(d), "add", "p00/q00/f0.txt"],
            mutating=True,
            prepare_trial=lambda tmp, s=repo: _copy_repo(s, tmp),
        ),
        BenchCase(
            case_id="syn_p0007_apply_index",
            upstream="p0007",
            subsystem="index_worktree",
            wave_tag="W11-P4",
            description=f"apply --index 1-file patch ({n_files}-entry index)",
            build_args=lambda b, d: [b, "-C", str(d), "apply", "--index"],
            stdin_bytes=patch_bytes,
            mutating=True,
            prepare_trial=lambda tmp, s=repo, g=git_bin: (
                lambda r: (run_setup([g, "-C", str(r), "update-index", "-q", "--refresh"], check=False), r)[1]
            )(_copy_repo(s, tmp)),
        ),
        BenchCase(
            case_id="syn_p0090_write_tree",
            upstream="p0090",
            subsystem="index_worktree",
            wave_tag="W11-P4",
            description=f"write-tree after narrow index edit ({n_files} files)",
            build_args=lambda b, d: [b, "-C", str(d), "write-tree"],
            mutating=True,
            prepare_trial=lambda tmp, s=repo, g=git_bin: (
                lambda r: (run_setup([g, "-C", str(r), "add", "p00/q00/f0.txt"]), r)[1]
            )(_copy_repo(s, tmp)),
        ),
        BenchCase(
            case_id="syn_p0006_checkout_switch",
            upstream="p0006",
            subsystem="index_worktree",
            description=f"checkout -f branch_b ({n_files} files, 10 changed)",
            build_args=lambda b, d: [b, "-C", str(d), "checkout", "-q", "-f", "branch_b"],
            mutating=True,
            prepare_trial=lambda tmp, s=repo: _copy_repo(s, tmp),
        ),
        BenchCase(
            case_id="syn_p7102_reset_hard",
            upstream="p7102",
            subsystem="index_worktree",
            description=f"reset --hard branch_b ({n_files} files)",
            build_args=lambda b, d: [b, "-C", str(d), "reset", "-q", "--hard", "branch_b"],
            mutating=True,
            prepare_trial=lambda tmp, s=repo: _copy_repo(s, tmp),
        ),
        BenchCase(
            case_id="syn_p3400_rebase_linear",
            upstream="p3400",
            subsystem="merge_diff",
            description=f"rebase branch_b on {rebase_n}-commit topic ({n_files} files)",
            build_args=lambda b, d: [b, "-C", str(d), "rebase", "-q", "branch_b", "topic"],
            mutating=True,
            check_stdout_parity=False,
            prepare_trial=lambda tmp, s=repo, g=git_bin: (
                lambda r: (run_setup([g, "-C", str(r), "checkout", "-q", "-f", "topic"]), r)[1]
            )(_copy_repo(s, tmp)),
        ),
        BenchCase(
            case_id="syn_p0008_odb_fsync_add",
            upstream="p0008",
            subsystem="pack_odb",
            description="add -A 200 new loose blobs (default core.fsync)",
            build_args=lambda b, d: [b, "-C", str(d), "add", "bulk_new"],
            mutating=True,
            prepare_trial=lambda tmp, s=repo: _prep_bulk_new(_copy_repo(s, tmp), 200),
        ),
    ]
    cases.append(BenchCase(
        case_id="syn_p1400_reflog_raw", upstream="p1400", subsystem="refs", wave_tag="W15-B",
        description="reflog show --date=raw HEAD",
        build_args=lambda b, d: [b, "-C", str(d), "reflog", "show", "--date=raw", "HEAD"],
    ))
    def prep_ignored(tmp: Path) -> Path:
        trial = _copy_repo(repo, tmp)
        for i in range(n_files):
            if i % 64 == 0:
                directory = trial / "build" / f"package-{i // 64}" / "out"
                directory.mkdir(parents=True)
            (directory / f"module-{i}.js").touch()
        return trial

    ignored_files = min(20000, n_files // 2)

    def prep_clean(tmp: Path) -> Path:
        trial = _copy_repo(repo, tmp)
        with (trial / ".gitignore").open("ab") as rules:
            rules.write(b"target/\n")
        target = trial / "target"
        target.mkdir()
        for i in range(ignored_files):
            (target / str(i)).touch()
        return trial

    def prep_cold_index(tmp: Path) -> Path:
        # Rebuild from stage records so no cache-tree from a previous
        # write-tree (or checkout) can satisfy this invocation.
        trial = tmp / "repo"
        shutil.copytree(repo / ".git", trial / ".git", symlinks=True)
        rows = run_setup([git_bin, "-C", str(trial), "ls-files", "--stage", "-z"]).stdout
        (trial / ".git/index").unlink()
        run_setup([git_bin, "-C", str(trial), "update-index", "-z", "--index-info"], stdin_bytes=rows)
        return trial

    cases.extend([
        BenchCase(
            "syn_p7300_clean_ignored_target", "p7300", "index_worktree",
            f"clean -nd with {ignored_files} ignored files under target/",
            lambda b, d: [b, "clean", "-nd"], wave_tag="W18-P6", prepare_trial=prep_clean,
        ),
        BenchCase(
            "syn_p0002_ls_files", "p0002", "index_worktree", f"ls-files ({n_files} files)",
            lambda b, d: [b, "ls-files"], wave_tag="W18-P8",
        ),
        BenchCase(
            "syn_p0090_write_tree_cold", "p0090", "index_worktree",
            f"write-tree without cache-tree ({n_files} files)",
            lambda b, d: [b, "write-tree"], wave_tag="W18-P8", mutating=True,
            prepare_trial=prep_cold_index,
        ),
    ])

    def prep_attributes(tmp: Path) -> Path:
        trial = tmp / "editor"
        run_setup([git_bin, "clone", "-q", "--no-local", str(repo), str(trial)])
        # An extension-heavy tree with many file types and nested overrides.
        rules = ["*.txt text eol=lf", "*.png binary", "*.ts text", "*.svg text"]
        rules.extend(f"**/generated/*.{i} -diff" for i in range(128))
        (trial / ".gitattributes").write_text("\n".join(rules) + "\n", encoding="utf-8")
        for package in trial.glob("p*"):
            if package.is_dir():
                (package / ".gitattributes").write_bytes(b"q*/f0.txt text eol=lf\n")
        run_setup([git_bin, "-C", str(trial), "add", "-A"])
        run_setup([git_bin, "-C", str(trial), "commit", "-qm", "editor attributes"])
        # Verified checkout requires a local ODB. Keep setup and packing
        # outside the timed checkout, including the new attribute blobs.
        run_setup([git_bin, "-C", str(trial), "repack", "-adq"])
        objects = trial / ".git" / "objects"
        if (objects / "info" / "alternates").exists() or not any((objects / "pack").glob("*.pack")):
            raise RuntimeError("attribute checkout needs self-contained packed objects")
        # Force checkout to materialize every path, including attributes.
        run_setup([git_bin, "-C", str(trial), "read-tree", "--empty"])
        for path in trial.iterdir():
            if path.name == ".git":
                continue
            if path.is_dir():
                shutil.rmtree(path)
            else:
                path.unlink()
        return trial

    def verify_attributes(trial: Path) -> bool:
        return (len(list(trial.glob("p*/q*/f*.txt"))) == n_files
                and run_setup([git_bin, "-C", str(trial), "status", "--porcelain"]).stdout == b"")

    cases.extend([
        BenchCase(
            "syn_p0005_status_ignored_dirs", "p0005", "index_worktree",
            f"status with {n_files} ignored build outputs",
            lambda b, d: [b, "status", "--porcelain=v1", "-uall"],
            wave_tag="W17-P2", prepare_trial=prep_ignored,
        ),
        BenchCase(
            "syn_p0006_vscode_attributes_checkout", "p0006", "index_worktree",
            f"PWR-1197 checkout with nested editor attributes ({n_files} files)",
            lambda b, d: [b, "checkout", "-q", "-f", "HEAD", "--", "."],
            wave_tag="W17-P3", mutating=True, prepare_trial=prep_attributes,
            verify_trial=verify_attributes,
        ),
        BenchCase(
            "syn_p7810_grep_bre_alternation", "p7810", "grep",
            r"BRE grep with \| across tracked files",
            lambda b, d: [b, "grep", "-G", r"EXPORT_SYMBOL_SYN_1$\|fn_helper_init_2$"],
            wave_tag="W17-F1",
        ),
        BenchCase(
            "syn_p4200_log_bre_alternation", "p4200", "history",
            r"log --grep with BRE \| across branches",
            lambda b, d: [b, "log", "--all", "--format=%H", r"--grep=base\|branch_b"],
            wave_tag="W17-F1",
        ),
    ])

    def prep_incremental(tmp: Path) -> Path:
        remote = tmp / "remote.git"
        run_setup([git_bin, "clone", "-q", "--bare", "--no-hardlinks", str(repo), str(remote)])
        # The receiver must not already own the delta.
        sender = tmp / "sender"
        run_setup([git_bin, "clone", "-q", "--no-hardlinks", str(remote), str(sender)])
        (sender / "p00/q00/f0.txt").write_bytes(b"incremental push\n")
        run_setup([git_bin, "-C", str(sender), "commit", "-qam", "one file"])
        return sender

    def verify_incremental(sender: Path) -> bool:
        remote = [git_bin, "-C", str(sender.parent / "remote.git")]
        return (run_setup([*remote, "rev-parse", "main"]).stdout
                == run_setup([git_bin, "-C", str(sender), "rev-parse", "HEAD"]).stdout
                and run_setup([*remote, "fsck", "--connectivity-only"], check=False).returncode == 0)

    cases.append(BenchCase(
        "syn_p5413_push_one_file", "p5413", "transport",
        f"push one modified file in a {n_files}-file tree",
        lambda b, d: [b, "push", "-q", "origin", "HEAD:refs/heads/main"],
        wave_tag="W16-P5", mutating=True, prepare_trial=prep_incremental,
        verify_trial=verify_incremental,
    ))
    flat = root / "flat"
    flat_case = BenchCase(
        case_id="syn_p0002_status_flat_10k", upstream="p0002", subsystem="worktree",
        wave_tag="W15-P7", description="status --porcelain=v1 (10k files in one directory)",
        build_args=lambda b, d: [b, "-C", str(flat), "status", "--porcelain=v1"],
    )
    if _matches_filter(flat_case, only_filter):
        run_setup([git_bin, "init", "-q", "-b", "main", str(flat)])
        for i in range(10000):
            (flat / f"f{i:05d}").write_bytes(b"flat\n")
        run_setup([git_bin, "-C", str(flat), "add", "."])
        run_setup([git_bin, "-C", str(flat), "commit", "-qm", "flat"])
        cases.append(flat_case)

    _run_filtered_cases(
        cases,
        fixture_name="syn-worktree",
        fixture_dir=repo,
        git_bin=git_bin,
        rgit_bin=rgit_bin,
        samples=samples,
        warmup=warmup,
        timeout=timeout,
        scratch=scratch,
        only_filter=only_filter,
        completed=completed,
        emit=emit,
    )

    # Wave 14 `mega-renames`: bulk directory-rename rebase fixture.
    ren_n = int(prof["rename_dir_files"])
    ren_repo = root / "mega_renames"
    ren_repo.mkdir(parents=True, exist_ok=True)
    run_setup([git_bin, "init", "-q", "-b", "main", str(ren_repo)])
    rstream: List[bytes] = [
        b"commit refs/heads/main\nmark :1\n",
        b"committer Perf Bench <perf@example.invalid> 1700000000 +0000\n",
        _fi_data(b"seed rename tree\n"),
    ]
    for i in range(ren_n):
        body = f"module {i}\nunique_payload_token_{i:05d}\nline_a_{i}\nline_b_{i}\n".encode()
        rstream.append(f"M 100644 inline legacy_dir/sub{i // 32:02d}/m{i:04d}.c\n".encode() + _fi_data(body))
    rstream.extend([
        b"commit refs/heads/rename_upstream\nmark :2\n",
        b"committer Perf Bench <perf@example.invalid> 1700000060 +0000\n",
        _fi_data(b"bulk rename legacy_dir -> modern_dir\n"),
        b"from :1\n",
        b"D legacy_dir\n",
    ])
    for i in range(ren_n):
        body = f"module {i}\nunique_payload_token_{i:05d}\nline_a_{i}\nline_b_{i}\n".encode()
        rstream.append(f"M 100644 inline modern_dir/sub{i // 32:02d}/m{i:04d}.c\n".encode() + _fi_data(body))
    prev_m = 1
    for ci in range(3):
        mk = 3 + ci
        rstream.extend([
            f"commit refs/heads/rename_topic\nmark :{mk}\n".encode(),
            f"committer Perf Bench <perf@example.invalid> {1700000120 + ci * 60} +0000\n".encode(),
            _fi_data(f"topic tweak {ci}\n".encode()),
            f"from :{prev_m}\n".encode(),
        ])
        body = f"module {ci}\nunique_payload_token_{ci:05d}\nline_a_{ci}\nline_b_{ci}\n/* edit {ci} */\n".encode()
        rstream.append(f"M 100644 inline legacy_dir/sub00/m{ci:04d}.c\n".encode() + _fi_data(body))
        prev_m = mk
    rstream.append(b"done\n")
    run_setup([git_bin, "-C", str(ren_repo), "fast-import", "--quiet"], stdin_bytes=b"".join(rstream))
    run_setup([git_bin, "-C", str(ren_repo), "checkout", "-q", "-f", "rename_topic"])
    run_setup([git_bin, "-C", str(ren_repo), "gc", "-q"])

    mega_rename_cases = [
        BenchCase(
            case_id="syn_p3400_mega_renames",
            upstream="p3400",
            subsystem="merge_diff",
            wave_tag="W14",
            description=f"rebase across bulk directory rename ({ren_n} files) (W14 mega-renames)",
            build_args=lambda b, d: [b, "-C", str(d), "rebase", "-q", "rename_upstream", "rename_topic"],
            mutating=True,
            check_stdout_parity=False,
            prepare_trial=lambda tmp, s=ren_repo: _copy_repo(s, tmp),
        ),
    ]
    _run_filtered_cases(
        mega_rename_cases,
        fixture_name=f"syn-mega-renames-{ren_n}",
        fixture_dir=ren_repo,
        git_bin=git_bin,
        rgit_bin=rgit_bin,
        samples=samples,
        warmup=warmup,
        timeout=timeout,
        scratch=scratch,
        only_filter=only_filter,
        completed=completed,
        emit=emit,
    )
    shutil.rmtree(root, ignore_errors=True)


def _prep_bulk_new(repo: Path, count: int) -> Path:
    d = repo / "bulk_new"
    d.mkdir(exist_ok=True)
    for i in range(count):
        (d / f"new_{i:04d}.txt").write_bytes(f"bulk payload {i}\n".encode())
    return repo


def run_synthetic_sparse_group(
    git_bin: str,
    rgit_bin: str,
    prof: Dict[str, Any],
    scratch: Path,
    *,
    samples: int,
    warmup: int,
    timeout: float,
    only_filter: Optional[set[str]],
    completed: set[Tuple[str, str]],
    emit: Callable[[Dict[str, Any]], None],
) -> None:
    """syn-sparse: p2000 (n/2n/4n out-of-cone sparse-checkout scaling) + p9210 (scalar)."""
    base_cones = int(prof["sparse_cones"])
    fpc = int(prof["sparse_files_per_cone"])
    root = scratch / "syn_sparse"
    root.mkdir(parents=True, exist_ok=True)

    # Use a separate, full working tree to measure the initial transition.
    # Three times the base size is 300 directories x 100 files on mega.
    directories = 3 * base_cones
    full = root / "full"
    def prep_sparse(tmp: Path) -> Path:
        dest = _copy_repo(full, tmp)
        # Refresh the copied index before measuring, otherwise Git leaves
        # apparently dirty files outside the sparse selection in place.
        run_setup([git_bin, "-C", str(dest), "update-index", "--refresh"])
        return dest

    sparse_cases = []
    for cone, wave in ((True, "W16-P4"), (False, "W16-C")):
        suffix = "sparse_index" if cone else "non_cone"
        patterns = [f"/cone_{i:04d}/f0000.txt" for i in range(directories)]
        args = (["--cone", "--sparse-index", "cone_0000"] if cone
                else ["--no-cone", "--stdin"])

        def verify_sparse(d: Path, cone=cone) -> bool:
            expected = ({f"cone_0000/f{i:04d}.txt" for i in range(fpc)} if cone else
                        {f"cone_{i:04d}/f0000.txt" for i in range(directories)})
            actual = {p.relative_to(d).as_posix() for p in d.glob("cone_*/*.txt")}
            rows = run_setup([git_bin, "-C", str(d), "ls-files", "-t", "--sparse"]).stdout.splitlines()
            return (actual == expected
                    and {os.fsdecode(r[2:]) for r in rows if r.startswith(b"H ")} == expected
                    and any(r.endswith(b"/") for r in rows) == cone)

        sparse_cases.append(BenchCase(
            "syn_p2000_set_" + suffix, "p2000", "index_worktree",
            f"sparse-checkout set {suffix} ({directories * fpc} files, {1 if cone else directories} patterns)",
            lambda b, d, flags=args: [b, "sparse-checkout", "set", *flags],
            wave_tag=wave, mutating=True, prepare_trial=prep_sparse,
            stdin_bytes=None if cone else ("\n".join(patterns) + "\n").encode(),
            verify_trial=verify_sparse,
        ))
    if any(_matches_filter(c, only_filter) for c in sparse_cases):
        run_setup([git_bin, "init", "-q", "-b", "main", str(full)])
        stream = [b"commit refs/heads/main\ncommitter Perf <perf@example.invalid> 1700000000 +0000\n",
                  _fi_data(b"base\n")]
        for i in range(directories):
            for j in range(fpc):
                stream.append(f"M 100644 inline cone_{i:04d}/f{j:04d}.txt\n".encode()
                              + _fi_data(f"{i} {j}\n".encode()))
        run_setup([git_bin, "-C", str(full), "fast-import", "--quiet"], stdin_bytes=b"".join(stream))
        run_setup([git_bin, "-C", str(full), "reset", "--hard", "-q"])
        _run_filtered_cases(
            sparse_cases, fixture_name=f"syn-sparse-set-{directories * fpc}", fixture_dir=full,
            git_bin=git_bin, rgit_bin=rgit_bin, samples=samples, warmup=warmup, timeout=timeout,
            scratch=scratch, only_filter=only_filter, completed=completed, emit=emit,
        )

    for mult in prof["sparse_ladder"]:
        cones = base_cones * int(mult)
        total_files = cones * fpc
        repo = root / f"sparse_{total_files}"
        run_setup([git_bin, "init", "-q", "-b", "main", str(repo)])

        stream: List[bytes] = [
            b"commit refs/heads/main\nmark :1\n",
            b"committer Perf Bench <perf@example.invalid> 1700000000 +0000\n",
            _fi_data(b"sparsebase\n"),
        ]
        for c in range(cones):
            for fi in range(fpc):
                rel = f"cone_{c:04d}/f{fi:04d}.txt"
                body = f"cone {c} file {fi}\n".encode()
                stream.append(f"M 100644 inline {rel}\ndata {len(body)}\n".encode() + body)
        stream.append(b"done\n")
        run_setup([git_bin, "-C", str(repo), "fast-import", "--quiet"], stdin_bytes=b"".join(stream))
        run_setup([git_bin, "-C", str(repo), "sparse-checkout", "init", "--cone", "--sparse-index"])
        run_setup([git_bin, "-C", str(repo), "sparse-checkout", "set", "cone_0000"])
        run_setup([git_bin, "-C", str(repo), "checkout", "-q", "-f", "main"])
        run_setup([git_bin, "-C", str(repo), "status", "--porcelain=v1"])

        cases = [
            BenchCase(
                case_id=f"syn_p2000_sparse_status_n{total_files}",
                upstream="p2000",
                subsystem="index_worktree",
                description=f"sparse cone status --porcelain=v1 ({total_files} total, {fpc} in-cone)",
                scale_group="p2000_sparse_status",
                scale_n=total_files,
                build_args=lambda b, d: [b, "-C", str(d), "status", "--porcelain=v1"],
            ),
            BenchCase(
                case_id=f"syn_p2000_sparse_diff_n{total_files}",
                upstream="p2000",
                subsystem="index_worktree",
                description=f"sparse cone diff --name-only ({total_files} total, {fpc} in-cone)",
                scale_group="p2000_sparse_diff",
                scale_n=total_files,
                build_args=lambda b, d: [b, "-C", str(d), "diff", "--name-only"],
            ),
        ]
        _run_filtered_cases(
            cases,
            fixture_name=f"syn-sparse-{total_files}",
            fixture_dir=repo,
            git_bin=git_bin,
            rgit_bin=rgit_bin,
            samples=samples,
            warmup=warmup,
            timeout=timeout,
            scratch=scratch,
            only_filter=only_filter,
            completed=completed,
            emit=emit,
        )
        shutil.rmtree(repo, ignore_errors=True)

    # p9210: scalar reconfigure (C Git ships standalone `scalar`; rgit uses `rgit scalar`).
    scalar_bin = shutil.which("scalar") or str(Path(git_bin).resolve().parent / "scalar")
    if Path(scalar_bin).is_file():
        scalar_repo = root / "scalar_src"
        run_setup([git_bin, "init", "-q", "-b", "main", str(scalar_repo)])
        (scalar_repo / "README.md").write_text("scalar\n", encoding="utf-8")
        run_setup([git_bin, "-C", str(scalar_repo), "add", "README.md"])
        run_setup([git_bin, "-C", str(scalar_repo), "commit", "-q", "-m", "init"])

        def build_scalar_args(b: str, d: Path, sb: str = scalar_bin, gb: str = git_bin) -> Sequence[str]:
            if b == gb and "rgit" not in Path(b).name:
                return [sb, "reconfigure", str(d)]
            return [b, "scalar", "reconfigure", str(d)]

        scalar_case = [
            BenchCase(
                case_id="syn_p9210_scalar_reconfigure",
                upstream="p9210",
                subsystem="index_worktree",
                description="scalar reconfigure on enlistment",
                build_args=build_scalar_args,
                mutating=True,
                check_stdout_parity=False,
                prepare_trial=lambda tmp, s=scalar_repo: _copy_repo(s, tmp),
            )
        ]
        _run_filtered_cases(
            scalar_case,
            fixture_name="syn-scalar",
            fixture_dir=scalar_repo,
            git_bin=git_bin,
            rgit_bin=rgit_bin,
            samples=samples,
            warmup=warmup,
            timeout=timeout,
            scratch=scratch,
            only_filter=only_filter,
            completed=completed,
            emit=emit,
        )
    shutil.rmtree(root, ignore_errors=True)


# Keep writers in the timed process group so a timeout stops all descendants.
# A failed acquisition must not count as a faster successful transaction.
REF_WRITERS = """
from concurrent.futures import ThreadPoolExecutor
import subprocess, sys, threading
binary, oid = sys.argv[1:]
barrier = threading.Barrier(8)
def writer(i):
    name = f"refs/heads/bench-writer-{i}"
    barrier.wait()
    errors = []
    for step in range(30):
        # Leave a verifiable change even when the binary silently does nothing.
        if step == 0:
            args = ["-d", f"refs/heads/bench-start-{i}", oid]
        else:
            args = [name, oid, "0" * len(oid)] if step % 2 else ["-d", name, oid]
        proc = subprocess.run([binary, "update-ref", *args], capture_output=True)
        if proc.returncode:
            errors.append(proc.stderr[:200])
    return errors
with ThreadPoolExecutor(8) as pool:
    errors = sum(pool.map(writer, range(8)), [])
print(f"{len(errors)}/240 failed", errors[:1], file=sys.stderr)
sys.exit(bool(errors))
"""


def run_synthetic_refs_group(
    git_bin: str,
    rgit_bin: str,
    prof: Dict[str, Any],
    scratch: Path,
    *,
    samples: int,
    warmup: int,
    timeout: float,
    only_filter: Optional[set[str]],
    completed: set[Tuple[str, str]],
    emit: Callable[[Dict[str, Any]], None],
) -> None:
    """syn-refs: p1400, p1401, p1501, p5413, p5516, p5550, p5552, p6300."""
    n_refs = int(prof["refs_count"])
    root = scratch / "syn_refs"
    root.mkdir(parents=True, exist_ok=True)
    repo = root / "files_refs.git"
    _fast_import_dag(git_bin, repo, num_commits=60, num_files=8, merge_every=15, tag_every=20, bare=True)
    head_oid = run_setup([git_bin, "-C", str(repo), "rev-parse", "main"]).stdout.decode().strip()

    # Populate n_refs refs via single update-ref --stdin transaction.
    create_lines = []
    for i in range(n_refs):
        ns = "refs/tags/t" if i % 4 == 0 else ("refs/pull/p" if i % 4 == 1 else "refs/heads/b")
        create_lines.append(f"create {ns}{i:06d} {head_oid}\n")
    run_setup(
        [git_bin, "-C", str(repo), "update-ref", "--stdin"],
        stdin_bytes="".join(create_lines).encode(),
    )
    run_setup([git_bin, "-C", str(repo), "pack-refs", "--all"])

    for backend in ("files", "reftable"):
        many = root / ("wave16_" + backend)
        target = f"refs/heads/b_{n_refs // 2}"
        def prepare_writers(tmp: Path, src=many) -> Path:
            dest = _copy_repo(src, tmp)
            # Self-parity smoke tests may run during a build. Leave the
            # measured medium/mega profiles on each binary's defaults.
            if prof == SCALE_PROFILES["smoke"]:
                for key in ("core.filesRefLockTimeout", "reftable.lockTimeout"):
                    run_setup([git_bin, "-C", str(dest), "config", key, "1000"])
            run_setup([git_bin, "-C", str(dest), "update-ref", "--stdin"], stdin_bytes=b"".join(
                f"create refs/heads/bench-start-{i} {head_oid}\n".encode() for i in range(8)))
            return dest

        def verify_writers(dest: Path) -> bool:
            writers = b"".join(f"{head_oid} refs/heads/bench-writer-{i}\n".encode() for i in range(8))
            return run_setup([git_bin, "-C", str(dest), "show-ref"]).stdout == expected + writers

        ref_cases = [
            BenchCase(
                "syn_p6300_count_" + backend, "p6300", "refs",
                f"for-each-ref --count=100 on {n_refs} {backend} refs",
                lambda b, d: [b, "for-each-ref", "--count=100"], wave_tag="W16-P1",
            ),
            BenchCase(
                "syn_p1400_contention_" + backend, "p1400", "refs",
                f"8 writers x 30 CAS creates/deletes on {n_refs} {backend} refs",
                lambda b, d: [sys.executable, "-c", REF_WRITERS, b, head_oid],
                wave_tag="W16-P1", mutating=True, prepare_trial=prepare_writers,
                verify_trial=verify_writers,
            ),
        ]
        if backend == "reftable":
            batch = min(1000, n_refs)
            parent = run_setup([git_bin, "-C", str(repo), "rev-parse", "main~1"]).stdout.decode().strip()
            updates = b"".join(
                f"update refs/heads/b_{i} {parent} {head_oid}\n".encode() for i in range(batch)
            )
            updated = b"".join(
                f"{parent if i < batch else head_oid} refs/heads/b_{i}\n".encode()
                for i in sorted(range(n_refs), key=str)
            )

            def verify_batch(trial: Path) -> bool:
                return run_setup([git_bin, "-C", str(trial), "show-ref"]).stdout == updated

            ref_cases.extend([
                BenchCase(
                    "syn_p0001_reftable_rev_list_all_count", "p0001", "refs",
                    f"rev-list --all --count ({n_refs} reftable refs)",
                    lambda b, d: [b, "rev-list", "--all", "--count"], wave_tag="W18-P7",
                ),
                BenchCase(
                    "syn_p1400_reftable_batch", "p1400", "refs",
                    f"update-ref --stdin ({batch} CAS updates on {n_refs} reftable refs)",
                    lambda b, d: [b, "update-ref", "--stdin"], wave_tag="W18-P7",
                    stdin_bytes=updates, mutating=True, prepare_trial=lambda tmp: _copy_repo(many, tmp),
                    verify_trial=verify_batch,
                ),
            ])
            ref_cases.append(BenchCase(
                "syn_p1400_reftable_delete", "p1400", "refs",
                f"delete {target} with reflog on {n_refs} reftable refs",
                lambda b, d: [b, "update-ref", "-d", target],
                wave_tag="W16-P1", mutating=True, prepare_trial=lambda tmp: _copy_repo(many, tmp),
                verify_trial=lambda d: (
                    run_setup([git_bin, "-C", str(d), "show-ref"]).stdout
                    == expected.replace(f"{head_oid} {target}\n".encode(), b"")
                    and run_setup([git_bin, "-C", str(d), "reflog", "exists", target],
                                  check=False).returncode == 1),
            ))
        if not any(_matches_filter(c, only_filter) for c in ref_cases):
            continue
        run_setup([git_bin, "init", "-q", "-b", "main", "--ref-format=" + backend, str(many)])
        (many / ".git/objects/info/alternates").write_bytes(os.fsencode((repo / "objects").resolve()) + b"\n")
        run_setup([git_bin, "-C", str(many), "update-ref", "--stdin"], stdin_bytes=b"".join(
            f"create refs/heads/b_{i} {head_oid}\n".encode() for i in range(n_refs)))
        run_setup([git_bin, "-C", str(many), "pack-refs", "--all"])
        expected = run_setup([git_bin, "-C", str(many), "show-ref"]).stdout
        _run_filtered_cases(
            ref_cases, fixture_name=f"syn-{backend}-{n_refs}", fixture_dir=many,
            git_bin=git_bin, rgit_bin=rgit_bin, samples=samples, warmup=warmup, timeout=timeout,
            scratch=scratch, only_filter=only_filter, completed=completed, emit=emit,
        )

    # Build a batch update payload (update 200 refs).
    batch_n = min(200, n_refs // 4)
    parent_oid = run_setup([git_bin, "-C", str(repo), "rev-parse", "main~1"]).stdout.decode().strip()
    upd_payload = "".join(
        f"update refs/heads/b{i:06d} {parent_oid}\n"
        for i in range(n_refs)
        if i % 4 not in (0, 1)
    ).splitlines()[:batch_n]
    upd_bytes = ("\n".join(upd_payload) + "\n").encode()

    # Build a reftable tombstone repo (p1401): create N refs, then delete 90%.
    tomb_repo = root / "reftable_tomb.git"
    shutil.copytree(repo, tomb_repo)
    run_setup([git_bin, "-C", str(tomb_repo), "refs", "migrate", "--ref-format=reftable"])
    del_lines = [
        f"delete refs/heads/b{i:06d}\n"
        for i in range(n_refs)
        if i % 4 not in (0, 1) and (i % 10 != 0)
    ]
    run_setup(
        [git_bin, "-C", str(tomb_repo), "update-ref", "--stdin"],
        stdin_bytes="".join(del_lines).encode(),
    )

    # Local client repo for fetch-tags (p5550), push-delete (p5516), hideRefs/connectivity (p5413/p5552).
    client = root / "client"
    run_setup([git_bin, "clone", "-q", "--no-hardlinks", str(repo), str(client)])
    (client / "push_delta.txt").write_text("delta\n", encoding="utf-8")
    run_setup([git_bin, "-C", str(client), "add", "push_delta.txt"])
    run_setup([git_bin, "-C", str(client), "commit", "-q", "-m", "push delta"])

    del_refspecs = [
        f":refs/heads/b{i:06d}"
        for i in range(n_refs)
        if i % 4 not in (0, 1)
    ][: min(50, batch_n)]

    def prep_push_pair(tmp: Path, hide_refs: bool = False) -> Path:
        rem = tmp / "remote.git"
        cli = tmp / "client"
        shutil.copytree(repo, rem)
        if hide_refs:
            run_setup([git_bin, "-C", str(rem), "config", "transfer.hideRefs", "refs/pull/"])
        shutil.copytree(client, cli)
        run_setup([git_bin, "-C", str(cli), "remote", "set-url", "origin", str(rem)])
        return cli

    cases = [
        BenchCase(
            case_id="syn_p6300_for_each_ref_all",
            upstream="p6300",
            subsystem="refs",
            description=f"for-each-ref ({n_refs} packed refs)",
            build_args=lambda b, d: [b, "-C", str(d), "for-each-ref"],
        ),
        BenchCase(
            case_id="syn_p6300_for_each_ref_prefix",
            upstream="p6300",
            subsystem="refs",
            description=f"for-each-ref refs/tags/ ({n_refs} total refs)",
            build_args=lambda b, d: [b, "-C", str(d), "for-each-ref", "refs/tags/"],
        ),
        BenchCase(
            case_id="syn_p1501_rev_parse_ref",
            upstream="p1501",
            subsystem="dag",
            description=f"rev-parse --verify refs/tags/t000000 ({n_refs} refs)",
            build_args=lambda b, d: [b, "-C", str(d), "rev-parse", "--verify", "refs/tags/t000000"],
        ),
        BenchCase(
            case_id="syn_p1400_update_ref_stdin_files",
            upstream="p1400",
            subsystem="refs",
            description=f"update-ref --stdin ({batch_n} updates on {n_refs}-ref files store)",
            build_args=lambda b, d: [b, "-C", str(d), "update-ref", "--stdin"],
            stdin_bytes=upd_bytes,
            mutating=True,
            prepare_trial=lambda tmp, s=repo: _copy_repo(s, tmp),
        ),
        BenchCase(
            case_id="syn_p5413_connectivity_push",
            upstream="p5413",
            subsystem="transport",
            wave_tag="W16-P5",
            verify_trial=lambda d: run_setup([git_bin, "-C", str(d.parent / "remote.git"),
                                              "rev-parse", "refs/heads/new_inc"], check=False).stdout
            == run_setup([git_bin, "-C", str(d), "rev-parse", "HEAD"]).stdout,
            description=f"push 1 commit to {n_refs}-ref receiver (connectivity check)",
            build_args=lambda b, d: [b, "-C", str(d), "push", "-q", "origin", "HEAD:refs/heads/new_inc"],
            mutating=True,
            check_stdout_parity=False,
            prepare_trial=lambda tmp: prep_push_pair(tmp, hide_refs=False),
        ),
        BenchCase(
            case_id="syn_p5552_push_hidden_refs",
            upstream="p5552",
            subsystem="transport",
            description=f"push to {n_refs}-ref receiver with transfer.hideRefs=refs/pull/",
            build_args=lambda b, d: [b, "-C", str(d), "push", "-q", "origin", "HEAD:refs/heads/new_vis"],
            mutating=True,
            check_stdout_parity=False,
            prepare_trial=lambda tmp: prep_push_pair(tmp, hide_refs=True),
        ),
        BenchCase(
            case_id="syn_p5516_push_delete_refspecs",
            upstream="p5516",
            subsystem="transport",
            description=f"push --atomic delete {len(del_refspecs)} refs",
            build_args=lambda b, d, rs=del_refspecs: [b, "-C", str(d), "push", "-q", "--atomic", "origin", *rs],
            mutating=True,
            check_stdout_parity=False,
            prepare_trial=lambda tmp: prep_push_pair(tmp, hide_refs=False),
        ),
        BenchCase(
            case_id="syn_p5550_fetch_tags",
            upstream="p5550",
            subsystem="transport",
            description=f"fetch origin ({n_refs // 4} tags already present)",
            build_args=lambda b, d: [b, "-C", str(d), "fetch", "-q", "origin"],
            mutating=True,
            check_stdout_parity=False,
            prepare_trial=lambda tmp: prep_push_pair(tmp, hide_refs=False),
        ),
    ]
    _run_filtered_cases(
        cases,
        fixture_name=f"syn-refs-{n_refs}",
        fixture_dir=repo,
        git_bin=git_bin,
        rgit_bin=rgit_bin,
        samples=samples,
        warmup=warmup,
        timeout=timeout,
        scratch=scratch,
        only_filter=only_filter,
        completed=completed,
        emit=emit,
    )

    tomb_cases = [
        BenchCase(
            case_id="syn_p1401_reftable_tombstone_scan",
            upstream="p1401",
            subsystem="refs",
            description=f"for-each-ref refs/heads/ over 90%-tombstone reftable ({n_refs} base)",
            build_args=lambda b, d: [b, "-C", str(d), "for-each-ref", "refs/heads/"],
        ),
        BenchCase(
            case_id="syn_p1400_update_ref_stdin_reftable",
            upstream="p1400",
            subsystem="refs",
            description=f"update-ref --stdin ({batch_n} updates on reftable store)",
            build_args=lambda b, d: [b, "-C", str(d), "update-ref", "--stdin"],
            stdin_bytes=upd_bytes,
            mutating=True,
            prepare_trial=lambda tmp, s=tomb_repo: _copy_repo(s, tmp),
        ),
    ]
    _run_filtered_cases(
        tomb_cases,
        fixture_name=f"syn-reftable-tomb-{n_refs}",
        fixture_dir=tomb_repo,
        git_bin=git_bin,
        rgit_bin=rgit_bin,
        samples=samples,
        warmup=warmup,
        timeout=timeout,
        scratch=scratch,
        only_filter=only_filter,
        completed=completed,
        emit=emit,
    )

    # Wave 14 `W14-P7` (`PWR-1151`): single delete from N packed refs (100k on mega).
    del_n = int(prof["packed_delete_refs"])
    del_repo = root / f"packed_del_{del_n}.git"
    run_setup([git_bin, "init", "-q", "--bare", "-b", "main", str(del_repo)])
    run_setup(
        [git_bin, "-C", str(del_repo), "fast-import", "--quiet"],
        stdin_bytes=(
            b"blob\nmark :1\ndata 4\nval\n"
            b"commit refs/heads/main\ncommitter Perf Bench <perf@example.invalid> 1700000000 +0000\n"
            b"data 2\nc\nM 100644 :1 f\ndone\n"
        ),
    )
    del_head = run_setup([git_bin, "-C", str(del_repo), "rev-parse", "main"]).stdout.decode().strip()
    del_create = "".join(f"create refs/heads/r{i:06d} {del_head}\n" for i in range(del_n)).encode()
    run_setup([git_bin, "-C", str(del_repo), "update-ref", "--stdin"], stdin_bytes=del_create)
    run_setup([git_bin, "-C", str(del_repo), "pack-refs", "--all"])
    target_ref = f"refs/heads/r{del_n // 2:06d}"

    expected_refs = "".join(
        f"{name} {del_head}\n"
        for name in ["refs/heads/main"] + [f"refs/heads/r{i:06d}" for i in range(del_n)]
        if name != target_ref
    ).encode()

    def verify_packed_delete(trial: Path) -> bool:
        refs = run_setup([
            git_bin, "-C", str(trial), "for-each-ref", "--sort=refname",
            "--format=%(refname) %(objectname)",
        ])
        return refs.stdout == expected_refs

    packed_del_cases = [
        BenchCase(
            case_id="syn_p1400_packed_delete",
            upstream="p1400",
            subsystem="refs",
            wave_tag="W14-P7",
            description=f"update-ref -d {target_ref} on {del_n} packed refs (W14-P7 packed-delete)",
            build_args=lambda b, d, ref=target_ref: [b, "-C", str(d), "update-ref", "-d", ref],
            mutating=True,
            prepare_trial=lambda tmp, s=del_repo: _copy_repo(s, tmp),
            verify_trial=verify_packed_delete,
        ),
    ]
    _run_filtered_cases(
        packed_del_cases,
        fixture_name=f"syn-packed-delete-{del_n}",
        fixture_dir=del_repo,
        git_bin=git_bin,
        rgit_bin=rgit_bin,
        samples=samples,
        warmup=warmup,
        timeout=timeout,
        scratch=scratch,
        only_filter=only_filter,
        completed=completed,
        emit=emit,
    )
    shutil.rmtree(root, ignore_errors=True)


class LocalSmartHttpServer:
    """Ephemeral 127.0.0.1 Smart HTTP v2 Git server wrapping `git upload-pack --stateless-rpc`."""

    def __init__(self, git_bin: str, repo_dir: Path) -> None:
        self._git_bin = git_bin
        self._repo_dir = str(repo_dir)
        self._server: Optional[socketserver.TCPServer] = None
        self._thread: Optional[threading.Thread] = None
        self.url: str = ""

    def __enter__(self) -> "LocalSmartHttpServer":
        git_bin = self._git_bin
        repo_dir = self._repo_dir

        class Handler(http.server.BaseHTTPRequestHandler):
            protocol_version = "HTTP/1.1"

            def log_message(self, fmt: str, *args: Any) -> None:
                pass

            def do_GET(self) -> None:
                if "service=git-upload-pack" not in self.path:
                    self.send_error(404)
                    return
                env = isolated_env()
                if "Git-Protocol" in self.headers:
                    env["GIT_PROTOCOL"] = self.headers["Git-Protocol"]
                out = subprocess.check_output(
                    [git_bin, "upload-pack", "--stateless-rpc", "--advertise-refs", repo_dir],
                    env=env,
                )
                body = b"001e# service=git-upload-pack\n0000" + out
                self.send_response(200)
                self.send_header("Content-Type", "application/x-git-upload-pack-advertisement")
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)

            def do_POST(self) -> None:
                length = int(self.headers.get("Content-Length", "0"))
                req_body = self.rfile.read(length)
                if self.headers.get("Content-Encoding") == "gzip":
                    req_body = gzip.decompress(req_body)
                env = isolated_env()
                if "Git-Protocol" in self.headers:
                    env["GIT_PROTOCOL"] = self.headers["Git-Protocol"]
                proc = subprocess.Popen(
                    [git_bin, "upload-pack", "--stateless-rpc", repo_dir],
                    stdin=subprocess.PIPE,
                    stdout=subprocess.PIPE,
                    env=env,
                )
                assert proc.stdin is not None and proc.stdout is not None
                proc.stdin.write(req_body)
                proc.stdin.close()
                self.send_response(200)
                self.send_header("Content-Type", "application/x-git-upload-pack-result")
                self.send_header("Transfer-Encoding", "chunked")
                self.end_headers()
                while True:
                    chunk = proc.stdout.read(256 * 1024)
                    if not chunk:
                        break
                    self.wfile.write(f"{len(chunk):x}\r\n".encode("ascii") + chunk + b"\r\n")
                self.wfile.write(b"0\r\n\r\n")
                proc.stdout.close()
                proc.wait()

        class ThreadedTCPServer(socketserver.ThreadingMixIn, socketserver.TCPServer):
            allow_reuse_address = True
            daemon_threads = True

        self._server = ThreadedTCPServer(("127.0.0.1", 0), Handler)
        port = self._server.server_address[1]
        self.url = f"http://127.0.0.1:{port}/repo.git"
        self._thread = threading.Thread(target=self._server.serve_forever, daemon=True)
        self._thread.start()
        return self

    def __exit__(self, *_exc: Any) -> None:
        if self._server is not None:
            self._server.shutdown()
            self._server.server_close()
            self._server = None


def run_synthetic_packs_group(
    git_bin: str,
    rgit_bin: str,
    prof: Dict[str, Any],
    scratch: Path,
    *,
    samples: int,
    warmup: int,
    timeout: float,
    only_filter: Optional[set[str]],
    completed: set[Tuple[str, str]],
    emit: Callable[[Dict[str, Any]], None],
) -> None:
    """syn-packs: p5302, p5303, p5304, p5310, p5312, p5313, p5314, p5315, p5326, p5332, p5601, p9300."""
    n_packs = int(prof["pack_count"])
    cpp = int(prof["pack_commits_per_pack"])
    root = scratch / "syn_packs"
    root.mkdir(parents=True, exist_ok=True)

    # Single-pack repo for bitmap, index-pack, repack, fast-export/import, clone --reference.
    single = root / "single.git"
    _fast_import_dag(git_bin, single, num_commits=n_packs * cpp, num_files=32, merge_every=12, tag_every=40, bare=True)

    # Raw packfile for index-pack --stdin (p5302) and fast-export dump (p9300).
    raw_pack = root / "sample.pack"
    raw_pack.write_bytes(
        run_setup([git_bin, "-C", str(single), "pack-objects", "--stdout", "--revs", "--all", "-q"]).stdout
    )
    fi_dump = root / "export.fi"
    fi_dump.write_bytes(
        run_setup([git_bin, "-C", str(single), "fast-export", "--all"]).stdout
    )

    # Multi-pack repo (p5303, p5326, p5332): create n_packs incremental packs + MIDX + MIDX bitmap.
    multi = root / "multi.git"
    run_setup([git_bin, "init", "-q", "--bare", "-b", "main", str(multi)])
    base_ts = 1700000000
    prev_oid: Optional[str] = None
    for pi in range(n_packs):
        lines: List[bytes] = []
        for ci in range(cpp):
            seq = pi * cpp + ci
            lines.append(b"commit refs/heads/main\n")
            lines.append(f"committer Perf Bench <perf@example.invalid> {base_ts + seq * 60} +0000\n".encode())
            msg = f"pack {pi} commit {ci}\n".encode()
            lines.append(f"data {len(msg)}\n".encode() + msg)
            if prev_oid and ci == 0:
                lines.append(f"from {prev_oid}\n".encode())
            rel = f"dir{seq % 8}/file{seq % 32}.txt"
            body = f"pack {pi} seq {seq}\n".encode() * 8
            lines.append(f"M 100644 inline {rel}\ndata {len(body)}\n".encode() + body)
        lines.append(b"done\n")
        run_setup([git_bin, "-C", str(multi), "fast-import", "--quiet"], stdin_bytes=b"".join(lines))
        # Incremental repack (-d without -a) turns each batch's loose objects into its own packfile.
        run_setup([git_bin, "-C", str(multi), "repack", "-dq"])
        prev_oid = run_setup([git_bin, "-C", str(multi), "rev-parse", "main"]).stdout.decode().strip()
    run_setup([git_bin, "-C", str(multi), "multi-pack-index", "write", "--bitmap"])

    oids_path = root / "multi_oids.txt"
    oids_path.write_bytes(
        run_setup([git_bin, "-C", str(multi), "rev-list", "--all"]).stdout
    )

    def prep_empty_bare(tmp: Path) -> Path:
        r = tmp / "empty.git"
        run_setup([git_bin, "init", "-q", "--bare", str(r)])
        return r

    cases_single = [
        BenchCase(
            case_id="syn_p5310_bitmap_count_objects",
            upstream="p5310",
            subsystem="pack_odb",
            description="rev-list --use-bitmap-index --count --objects --all",
            build_args=lambda b, d: [
                b, "-C", str(d), "rev-list", "--use-bitmap-index", "--count", "--objects", "--all",
            ],
        ),
        BenchCase(
            case_id="syn_p5313_pack_objects_bitmap",
            upstream="p5313",
            subsystem="pack_odb",
            description="pack-objects --stdout --revs --all --use-bitmap-index -q",
            build_args=lambda b, d: [
                b, "-C", str(d), "pack-objects", "--stdout", "--revs", "--all", "--use-bitmap-index", "-q",
            ],
            check_stdout_parity=False,
            hash_stdout=False,
        ),
        BenchCase(
            case_id="syn_p5315_pack_objects_filter_blob_none",
            upstream="p5315",
            subsystem="pack_odb",
            description="pack-objects --stdout --revs --all --filter=blob:none -q",
            build_args=lambda b, d: [
                b, "-C", str(d), "pack-objects", "--stdout", "--revs", "--all", "--filter=blob:none", "-q",
            ],
            check_stdout_parity=False,
            hash_stdout=False,
        ),
        BenchCase(
            case_id="syn_p5314_repack_adf",
            upstream="p5314",
            subsystem="pack_odb",
            description="repack -adfq (full delta recompute / name-hash)",
            build_args=lambda b, d: [b, "-C", str(d), "repack", "-adfq"],
            mutating=True,
            check_stdout_parity=False,
            prepare_trial=lambda tmp, s=single: _copy_repo(s, tmp),
        ),
        BenchCase(
            case_id="syn_p5302_index_pack_stdin",
            upstream="p5302",
            subsystem="pack_odb",
            description="index-pack --stdin from raw packfile",
            build_args=lambda b, d: [b, "-C", str(d), "index-pack", "--stdin"],
            stdin_path=raw_pack,
            mutating=True,
            check_stdout_parity=False,
            prepare_trial=prep_empty_bare,
        ),
        BenchCase(
            case_id="syn_p5601_clone_reference",
            upstream="p5601",
            subsystem="transport",
            wave_tag="W19-P6",
            description="clone --no-checkout --reference <alt>",
            build_args=lambda b, d, s=single: [
                b, "clone", "-q", "--no-checkout", "--reference", str(s), str(s), str(d / "dst"),
            ],
            mutating=True,
            check_stdout_parity=False,
            prepare_trial=lambda tmp: tmp,
        ),
        BenchCase(
            case_id="syn_p5600_clone_filter_tree0",
            upstream="p5600",
            subsystem="transport",
            wave_tag="W19-A",
            description="clone --no-checkout --filter=tree:0 file://<repo> (W19-A streaming filter)",
            build_args=lambda b, d, s=single: [
                b, "clone", "-q", "--no-checkout", "--filter=tree:0", f"file://{s}", str(d / "dst"),
            ],
            mutating=True,
            check_stdout_parity=False,
            prepare_trial=lambda tmp: tmp,
        ),
        BenchCase(
            case_id="syn_p9300_fast_export",
            upstream="p9300",
            subsystem="transport",
            description="fast-export --all",
            build_args=lambda b, d: [b, "-C", str(d), "fast-export", "--all"],
            check_stdout_parity=False,
        ),
        BenchCase(
            case_id="syn_p9300_fast_import",
            upstream="p9300",
            subsystem="transport",
            description="fast-import --quiet",
            build_args=lambda b, d: [b, "-C", str(d), "fast-import", "--quiet"],
            stdin_path=fi_dump,
            mutating=True,
            check_stdout_parity=False,
            prepare_trial=prep_empty_bare,
        ),
        BenchCase(
            case_id="syn_p1006_cat_sorted",
            upstream="p1006",
            subsystem="pack_odb",
            wave_tag="W14-P6",
            description="cat-file --batch-all-objects --batch-check=%(objectname) (W14-P6 cat-sorted)",
            build_args=lambda b, d: [
                b, "-C", str(d), "cat-file", "--batch-all-objects", "--batch-check=%(objectname)",
            ],
        ),
        BenchCase(
            case_id="syn_p1450_repo_structure",
            upstream="p1450",
            subsystem="pack_odb",
            wave_tag="W14",
            description="repo structure (W14)",
            build_args=lambda b, d: [b, "-C", str(d), "repo", "structure"],
        ),
    ]
    with LocalSmartHttpServer(git_bin, single) as http_srv:
        cases_single.extend(
            [
                BenchCase(
                    case_id="syn_p5600_clone_http_no_checkout",
                    upstream="p5600",
                    subsystem="transport",
                    wave_tag="W19-P1",
                    description="clone --no-checkout over Smart HTTP v2 (download + parallel pack indexing)",
                    build_args=lambda b, d, u=http_srv.url: [
                        b, "clone", "-q", "--no-checkout", u, str(d / "dst"),
                    ],
                    mutating=True,
                    check_stdout_parity=False,
                    prepare_trial=lambda tmp: tmp,
                ),
                BenchCase(
                    case_id="syn_p5600_clone_http_checkout",
                    upstream="p5600",
                    subsystem="transport",
                    wave_tag="W19-P1",
                    description="full clone + initial checkout over Smart HTTP v2 (W19-P1 shootout)",
                    build_args=lambda b, d, u=http_srv.url: [
                        b, "clone", "-q", u, str(d / "dst"),
                    ],
                    mutating=True,
                    check_stdout_parity=False,
                    prepare_trial=lambda tmp: tmp,
                ),
            ]
        )
        _run_filtered_cases(
            cases_single,
            fixture_name="syn-packs-single",
            fixture_dir=single,
            git_bin=git_bin,
            rgit_bin=rgit_bin,
            samples=samples,
            warmup=warmup,
            timeout=timeout,
            scratch=scratch,
            only_filter=only_filter,
            completed=completed,
            emit=emit,
        )

    cases_multi = [
        BenchCase(
            "syn_p5300_count_objects_verbose", "p5300", "pack_odb",
            f"count-objects -v across {n_packs} packs with MIDX",
            lambda b, d: [b, "count-objects", "-v"], wave_tag="W17-P1",
        ),
        BenchCase(
            case_id="syn_p5303_many_packs_cat_file",
            upstream="p5303",
            subsystem="pack_odb",
            description=f"cat-file --batch-check across {n_packs} packs + MIDX",
            build_args=lambda b, d: [b, "-C", str(d), "cat-file", "--batch-check"],
            stdin_path=oids_path,
        ),
        BenchCase(
            case_id="syn_p5326_midx_bitmap_count",
            upstream="p5326",
            subsystem="pack_odb",
            description=f"rev-list --use-bitmap-index --count --objects --all ({n_packs} packs MIDX)",
            build_args=lambda b, d: [
                b, "-C", str(d), "rev-list", "--use-bitmap-index", "--count", "--objects", "--all",
            ],
        ),
        BenchCase(
            case_id="syn_p5326_midx_write_bitmap",
            upstream="p5326",
            subsystem="pack_odb",
            description=f"multi-pack-index write --bitmap ({n_packs} packs)",
            build_args=lambda b, d: [b, "-C", str(d), "multi-pack-index", "write", "--bitmap"],
            mutating=True,
            check_stdout_parity=False,
            prepare_trial=lambda tmp, s=multi: _copy_repo(s, tmp),
        ),
        BenchCase(
            case_id="syn_p5332_multi_pack_reuse",
            upstream="p5332",
            subsystem="pack_odb",
            description=f"pack-objects --stdout --revs --all --use-bitmap-index ({n_packs} packs MIDX)",
            build_args=lambda b, d: [
                b, "-C", str(d), "-c", "pack.allowPackReuse=multi",
                "pack-objects", "--stdout", "--revs", "--all", "--use-bitmap-index", "-q",
            ],
            check_stdout_parity=False,
            hash_stdout=False,
        ),
    ]
    _run_filtered_cases(
        cases_multi,
        fixture_name=f"syn-packs-multi-{n_packs}",
        fixture_dir=multi,
        git_bin=git_bin,
        rgit_bin=rgit_bin,
        samples=samples,
        warmup=warmup,
        timeout=timeout,
        scratch=scratch,
        only_filter=only_filter,
        completed=completed,
        emit=emit,
    )

    # Wave 14 `W14-F` (`PWR-1158`): `cat-file --batch-check --unordered` stdin mode with alternates.
    alt_repo = root / "alt_client.git"
    run_setup([git_bin, "init", "-q", "--bare", "-b", "main", str(alt_repo)])
    (alt_repo / "objects" / "info" / "alternates").write_text(
        str((single / "objects").resolve()) + "\n", encoding="utf-8"
    )
    run_setup(
        [git_bin, "-C", str(alt_repo), "fast-import", "--quiet"],
        stdin_bytes=(
            b"blob\nmark :1\ndata 10\nlocal_alt\n"
            b"commit refs/heads/main\ncommitter Perf Bench <perf@example.invalid> 1700000999 +0000\n"
            b"data 6\nlocal\nM 100644 :1 local.txt\ndone\n"
        ),
    )
    alt_oids_path = root / "alt_batch_oids.txt"
    alt_oids_raw = (
        run_setup([git_bin, "-C", str(alt_repo), "rev-parse", "main"]).stdout
        + run_setup([git_bin, "-C", str(single), "rev-list", "-n", "200", "main"]).stdout
    )
    alt_oids_path.write_bytes(alt_oids_raw)
    alt_cases = [
        BenchCase(
            case_id="syn_p1006_alternate_batch",
            upstream="p1006",
            subsystem="pack_odb",
            wave_tag="W14-F",
            description="cat-file --batch-check --unordered stdin over alternates (W14-F alternate-batch)",
            build_args=lambda b, d: [b, "-C", str(d), "cat-file", "--batch-check", "--unordered"],
            stdin_path=alt_oids_path,
        ),
    ]
    _run_filtered_cases(
        alt_cases,
        fixture_name="syn-alternate-batch",
        fixture_dir=alt_repo,
        git_bin=git_bin,
        rgit_bin=rgit_bin,
        samples=samples,
        warmup=warmup,
        timeout=timeout,
        scratch=scratch,
        only_filter=only_filter,
        completed=completed,
        emit=emit,
    )
    shutil.rmtree(root, ignore_errors=True)


def run_synthetic_dag_ladder(
    git_bin: str,
    rgit_bin: str,
    prof: Dict[str, Any],
    scratch: Path,
    *,
    samples: int,
    warmup: int,
    timeout: float,
    only_filter: Optional[set[str]],
    completed: set[Tuple[str, str]],
    emit: Callable[[Dict[str, Any]], None],
) -> None:
    """syn-dag-scaling: controlled n / 2n / 4n commit-graph scaling ladder."""
    root = scratch / "syn_dag_ladder"
    root.mkdir(parents=True, exist_ok=True)

    for n_commits in prof["dag_ladder"]:
        repo = root / f"dag_{n_commits}.git"
        meta = _fast_import_dag(
            git_bin,
            repo,
            num_commits=int(n_commits),
            num_files=24,
            merge_every=15,
            tag_every=max(20, int(n_commits) // 10),
            bare=True,
        )
        p1, p2 = meta["p1"], meta["p2"]
        hot_path = meta["hot_path"]
        cases: List[BenchCase] = [
            BenchCase(
                case_id=f"syn_p0001_first_parent_n{n_commits}",
                upstream="p0001",
                subsystem="dag",
                description=f"rev-list --first-parent HEAD~20..HEAD (N={n_commits})",
                scale_group="p0001_first_parent_20",
                scale_n=int(n_commits),
                build_args=lambda b, d: [b, "-C", str(d), "rev-list", "--first-parent", "HEAD~20..HEAD"],
            ),
            BenchCase(
                case_id=f"syn_p1500_date_order_20_n{n_commits}",
                upstream="p1500",
                subsystem="dag",
                wave_tag="W11-P2",
                description=f"log --date-order -n 20 --oneline (N={n_commits})",
                scale_group="p1500_date_order_20",
                scale_n=int(n_commits),
                build_args=lambda b, d: [b, "-C", str(d), "log", "--date-order", "-n", "20", "--oneline"],
            ),
            BenchCase(
                case_id=f"syn_p6100_describe_n{n_commits}",
                upstream="p6100",
                subsystem="dag",
                description=f"describe --tags HEAD (N={n_commits})",
                scale_group="p6100_describe",
                scale_n=int(n_commits),
                build_args=lambda b, d: [b, "-C", str(d), "describe", "--tags", "HEAD"],
            ),
            BenchCase(
                case_id=f"syn_p8020_log_path_10_n{n_commits}",
                upstream="p8020",
                subsystem="log_grep",
                wave_tag="W11-P3",
                description=f"log -n 10 --oneline -- {hot_path} (N={n_commits})",
                scale_group="p8020_log_path_10",
                scale_n=int(n_commits),
                build_args=lambda b, d, p=hot_path: [b, "-C", str(d), "log", "-n", "10", "--oneline", "--", p],
            ),
            BenchCase(
                case_id=f"syn_p8020_last_modified_n{n_commits}",
                upstream="p8020",
                subsystem="log_grep",
                description=f"last-modified HEAD (N={n_commits})",
                scale_group="p8020_last_modified",
                scale_n=int(n_commits),
                build_args=lambda b, d: [b, "-C", str(d), "last-modified", "HEAD"],
            ),
            BenchCase(
                case_id=f"syn_p8020_go_two_n{n_commits}",
                upstream="p8020",
                subsystem="log_grep",
                wave_tag="W14",
                description=f"rev-list -10 HEAD -- {hot_path} d00/f0000.c (N={n_commits}) (W14 go-two)",
                scale_group="p8020_go_two",
                scale_n=int(n_commits),
                build_args=lambda b, d, p=hot_path: [
                    b, "-C", str(d), "rev-list", "-10", "HEAD", "--", p, "d00/f0000.c",
                ],
            ),
            BenchCase(
                case_id=f"syn_p8020_zig_last_n{n_commits}",
                upstream="p8020",
                subsystem="log_grep",
                wave_tag="W14",
                description=f"last-modified -z -t --max-depth=0 HEAD -- d00/ (N={n_commits}) (W14 zig-last)",
                scale_group="p8020_zig_last",
                scale_n=int(n_commits),
                build_args=lambda b, d: [
                    b, "-C", str(d), "last-modified", "-z", "-t", "--max-depth=0", "HEAD", "--", "d00/",
                ],
            ),
        ]
        if p1 and p2:
            cases.append(
                BenchCase(
                    case_id=f"syn_p6010_merge_base_n{n_commits}",
                    upstream="p6010",
                    subsystem="dag",
                    wave_tag="W11-P1",
                    description=f"merge-base P1 P2 (N={n_commits})",
                    scale_group="p6010_merge_base",
                    scale_n=int(n_commits),
                    build_args=lambda b, d, a=p1, c=p2: [b, "-C", str(d), "merge-base", a, c],
                )
            )
        _run_filtered_cases(
            cases,
            fixture_name=f"syn-dag-n{n_commits}",
            fixture_dir=repo,
            git_bin=git_bin,
            rgit_bin=rgit_bin,
            samples=samples,
            warmup=warmup,
            timeout=timeout,
            scratch=scratch,
            only_filter=only_filter,
            completed=completed,
            emit=emit,
        )
        shutil.rmtree(repo, ignore_errors=True)
    shutil.rmtree(root, ignore_errors=True)


# Reuse older fixtures without changing historical tracker membership.
WAVE15 = {
    "mega_p4211_line_full": "W15-P2",
    "syn_p5326_midx_write_bitmap": "W15-P3",
    "mega_p1450_repo_structure": "W15-P6",
    "mega_p6011_all_tags": "W15-E",
    "mega_p6011_merge_base_independent": "W15-E",
}


def _matches_filter(case: BenchCase, only_filter: Optional[set[str]]) -> bool:
    if not only_filter:
        return True
    tokens = {case.upstream.lower(), case.case_id.lower(), case.subsystem.lower()}
    if case.wave_tag:
        wt = case.wave_tag.lower()
        tokens.add(wt)
        if "-" in wt:
            tokens.add(wt.split("-", 1)[0])
    if case.case_id == "syn_p0006_vscode_attributes_checkout":
        tokens.add("pwr-1197")
    if case.case_id in WAVE15:
        tokens.update(("w15", WAVE15[case.case_id].lower()))
    cid_norm = case.case_id.lower().replace("_", "-")
    for want in only_filter:
        want_norm = want.replace("_", "-")
        if want in tokens or want_norm in tokens or want_norm in cid_norm:
            return True
    return False


def _run_filtered_cases(
    cases: Sequence[BenchCase],
    *,
    fixture_name: str,
    fixture_dir: Path,
    git_bin: str,
    rgit_bin: str,
    samples: int,
    warmup: int,
    timeout: float,
    scratch: Path,
    only_filter: Optional[set[str]],
    completed: set[Tuple[str, str]],
    emit: Callable[[Dict[str, Any]], None],
) -> None:
    for case in cases:
        if not _matches_filter(case, only_filter):
            continue
        if (fixture_name, case.case_id) in completed:
            continue
        row = run_bench_case(
            case,
            fixture_name=fixture_name,
            fixture_dir=fixture_dir,
            git_bin=git_bin,
            rgit_bin=rgit_bin,
            samples=samples,
            warmup=warmup,
            timeout=timeout,
            scratch_root=scratch,
        )
        emit(row)


# ---------------------------------------------------------------------------
# Aggregation & Scorecard Generation (`perf-matrix-scorecard.{json,md}`)
# ---------------------------------------------------------------------------

def compute_scaling_ladders(rows: Sequence[Dict[str, Any]]) -> List[Dict[str, Any]]:
    by_group: Dict[str, List[Dict[str, Any]]] = defaultdict(list)
    for row in rows:
        if row.get("scale_group") and row.get("scale_n") is not None and row.get("status") == "ok":
            by_group[row["scale_group"]].append(row)

    ladders: List[Dict[str, Any]] = []
    for group, items in sorted(by_group.items()):
        items.sort(key=lambda r: int(r["scale_n"]))
        if len(items) < 2:
            continue
        pts = [
            {
                "n": int(it["scale_n"]),
                "rgit_ms": it["rgit"]["wall_ms"],
                "git_ms": it["git"]["wall_ms"],
                "wall_ratio": it["wall_ratio"],
            }
            for it in items
        ]
        # Compute 2n/n and 4n/2n growth factors for rgit and git.
        rgit_g1 = (
            round(pts[1]["rgit_ms"] / pts[0]["rgit_ms"], 2)
            if pts[0]["rgit_ms"] and pts[0]["rgit_ms"] > 0
            else None
        )
        rgit_g2 = (
            round(pts[2]["rgit_ms"] / pts[1]["rgit_ms"], 2)
            if len(pts) >= 3 and pts[1]["rgit_ms"] and pts[1]["rgit_ms"] > 0
            else None
        )
        git_g1 = (
            round(pts[1]["git_ms"] / pts[0]["git_ms"], 2)
            if pts[0]["git_ms"] and pts[0]["git_ms"] > 0
            else None
        )
        git_g2 = (
            round(pts[2]["git_ms"] / pts[1]["git_ms"], 2)
            if len(pts) >= 3 and pts[1]["git_ms"] and pts[1]["git_ms"] > 0
            else None
        )
        cliff = bool(
            (rgit_g2 is not None and rgit_g2 >= 2.5)
            or (rgit_g1 is not None and rgit_g1 >= 3.0)
        )
        ladders.append(
            {
                "scale_group": group,
                "upstream": items[0]["upstream"],
                "points": pts,
                "rgit_2n_over_n": rgit_g1,
                "rgit_4n_over_2n": rgit_g2,
                "git_2n_over_n": git_g1,
                "git_4n_over_2n": git_g2,
                "cliff_flagged": cliff,
            }
        )
    return ladders


def aggregate_results(input_dir: Path, out_dir: Optional[Path] = None) -> Dict[str, Any]:
    out_dir = out_dir or input_dir
    out_dir.mkdir(parents=True, exist_ok=True)
    jsonl_files = sorted(input_dir.glob("perf_shard_*.jsonl"))
    meta_files = sorted(input_dir.glob("perf_shard_*_meta.json"))
    metas = [json.loads(p.read_text(encoding="utf-8")) for p in meta_files]

    dedup: Dict[Tuple[str, str], Dict[str, Any]] = {}
    for p in jsonl_files:
        for line in p.read_text(encoding="utf-8").splitlines():
            s = line.strip()
            if not s:
                continue
            row = json.loads(s)
            key = (row["fixture"], row["case_id"])
            if key not in dedup or row.get("ts", "") >= dedup[key].get("ts", ""):
                dedup[key] = row

    rows = sorted(dedup.values(), key=lambda r: (r["upstream"], r["fixture"], r["case_id"]))
    ok_rows = [r for r in rows if r["status"] == "ok" and r["wall_ratio"] is not None]
    rgit_wins = [r for r in ok_rows if r["wall_ratio"] <= 1.0]
    slowdowns = sorted(ok_rows, key=lambda r: r["wall_ratio"], reverse=True)
    wins_sorted = sorted(rgit_wins, key=lambda r: r["wall_ratio"])
    wave11_rows = [r for r in rows if (r.get("wave_tag") or "").startswith("W11")]
    wave13_rows = [r for r in rows if (r.get("wave_tag") or "").startswith("W13")]
    wave14_rows = [r for r in rows if (r.get("wave_tag") or "").startswith("W14")]
    wave16_rows = [r for r in rows if (r.get("wave_tag") or "").startswith("W16")]
    wave19_rows = [r for r in rows if (r.get("wave_tag") or "").startswith("W19")]
    wave18_rows = [r for r in rows if (r.get("wave_tag") or "").startswith("W18")]
    wave17_rows = [r for r in rows if (r.get("wave_tag") or "").startswith("W17")]
    wave15_rows = [r for r in rows if r["case_id"] in WAVE15 or (r.get("wave_tag") or "").startswith("W15")]
    errors = [r for r in rows if r["status"] != "ok" or r["parity"] in ("rc_mismatch", "stdout_mismatch")]
    ladders = compute_scaling_ladders(rows)

    ratios = [r["wall_ratio"] for r in ok_rows if r["wall_ratio"] and r["wall_ratio"] > 0]
    geom_mean = (
        round(
            pow(
                float(
                    __import__("math").exp(
                        sum(__import__("math").log(x) for x in ratios) / len(ratios)
                    )
                ),
                1.0,
            ),
            3,
        )
        if ratios
        else None
    )

    summary = {
        "generated_at": utc_now(),
        "shards": len(metas),
        "total_cases": len(rows),
        "ok_cases": len(ok_rows),
        "rgit_faster_or_equal": len(rgit_wins),
        "errors_or_mismatches": len(errors),
        "geomean_wall_ratio_rgit_over_git": geom_mean,
        "metas": metas,
        "wave11": wave11_rows,
        "wave13": wave13_rows,
        "wave14": wave14_rows,
        "wave15": wave15_rows,
        "wave19": wave19_rows,
        "wave16": wave16_rows,
        "wave17": wave17_rows,
        "wave18": wave18_rows,
        "scaling_ladders": ladders,
        "rows": rows,
    }

    (out_dir / "perf-matrix-scorecard.json").write_text(
        json.dumps(summary, indent=2) + "\n", encoding="utf-8"
    )

    md: List[str] = [
        "# Upstream Performance Matrix Scorecard (`rgit` vs `git`)",
        "",
        f"- **Generated:** `{summary['generated_at']}`",
        f"- **Total cases:** `{len(rows)}` (`{len(ok_rows)}` OK, `{len(rgit_wins)}` where `rgit <= git`, `{len(errors)}` errors/parity mismatches)",
        f"- **Geometric mean wall ratio (`rgit / git`):** `{geom_mean}×`" if geom_mean is not None else "- **Geometric mean wall ratio:** `n/a`",
        "",
    ]

    for heading, wrows in (
        ("Wave 11 Tracker (`W11-P1`–`W11-P4`)", wave11_rows),
        ("Wave 13 Tracker (`W13`)", wave13_rows),
        ("Wave 14 Tracker (`W14`)", wave14_rows),
        ("Wave 15 Tracker (`W15`)", wave15_rows),
        ("Wave 16 Tracker (`W16`)", wave16_rows),
        ("Wave 19 Tracker (`W19`)", wave19_rows),
        ("Wave 18 Tracker (`W18`)", wave18_rows),
        ("Wave 17 Tracker (`W17`)", wave17_rows),
    ):
        if wrows:
            md += [
                f"## {heading}",
                "",
                "| Wave | `pXXXX` | Case | `rgit` ms (RSS) | `git` ms (RSS) | `rgit/git` | Parity |",
                "| --- | --- | --- | ---: | ---: | ---: | --- |",
            ]
            for r in wrows:
                md.append(_format_md_row(r, include_wave=True))
            md.append("")

    if slowdowns:
        md += [
            "## Top Slowdowns (`rgit / git` Wall Ratio Descending)",
            "",
            "| `pXXXX` | Fixture | Case | `rgit` ms (RSS) | `git` ms (RSS) | `rgit/git` | Parity |",
            "| --- | --- | --- | ---: | ---: | ---: | --- |",
        ]
        for r in slowdowns[:20]:
            md.append(_format_md_row(r, include_wave=False))
        md.append("")

    if wins_sorted:
        md += [
            "## `rgit` Wins (`rgit <= git`)",
            "",
            "| `pXXXX` | Fixture | Case | `rgit` ms (RSS) | `git` ms (RSS) | `rgit/git` | Parity |",
            "| --- | --- | --- | ---: | ---: | ---: | --- |",
        ]
        for r in wins_sorted[:20]:
            md.append(_format_md_row(r, include_wave=False))
        md.append("")

    if ladders:
        md += [
            "## `n / 2n / 4n` Scaling Ladders",
            "",
            "| Group | `pXXXX` | Sizes | `rgit` `2n/n` | `rgit` `4n/2n` | `git` `2n/n` | `git` `4n/2n` | Cliff? |",
            "| --- | --- | --- | ---: | ---: | ---: | ---: | --- |",
        ]
        for lad in ladders:
            sizes = " / ".join(str(p["n"]) for p in lad["points"])
            flag = "CLIFF" if lad["cliff_flagged"] else "ok"
            md.append(
                f"| `{lad['scale_group']}` | `{lad['upstream']}` | {sizes} | "
                f"{lad['rgit_2n_over_n']}× | {lad['rgit_4n_over_2n']}× | "
                f"{lad['git_2n_over_n']}× | {lad['git_4n_over_2n']}× | {flag} |"
            )
        md.append("")

    if errors:
        md += [
            "## Errors & Output Parity Mismatches",
            "",
            "| `pXXXX` | Fixture | Case | Status | Parity | `rgit` rc | `git` rc | Detail |",
            "| --- | --- | --- | --- | --- | ---: | ---: | --- |",
        ]
        for r in errors:
            detail = (r["rgit"].get("stderr_excerpt") or r["git"].get("stderr_excerpt") or "").replace("\n", " ")[:120]
            md.append(
                f"| `{r['upstream']}` | `{r['fixture']}` | `{r['case_id']}` | `{r['status']}` | "
                f"`{r['parity']}` | {r['rgit']['rc']} | {r['git']['rc']} | `{detail}` |"
            )
        md.append("")

    (out_dir / "perf-matrix-scorecard.md").write_text("\n".join(md) + "\n", encoding="utf-8")
    return summary


def _format_md_row(r: Dict[str, Any], *, include_wave: bool) -> str:
    rm = r["rgit"]["wall_ms"]
    gm = r["git"]["wall_ms"]
    rr = r["rgit"]["peak_rss_mib"]
    gr = r["git"]["peak_rss_mib"]
    ratio = f"{r['wall_ratio']:.2f}×" if r["wall_ratio"] is not None else "n/a"
    r_txt = f"{rm:.1f} ms ({rr:.1f} MiB)" if (rm is not None and rr is not None) else f"{rm}"
    g_txt = f"{gm:.1f} ms ({gr:.1f} MiB)" if (gm is not None and gr is not None) else f"{gm}"
    if include_wave:
        return (
            f"| `{r.get('wave_tag') or ''}` | `{r['upstream']}` | `{r['case_id']}` | "
            f"{r_txt} | {g_txt} | **{ratio}** | `{r['parity']}` |"
        )
    return (
        f"| `{r['upstream']}` | `{r['fixture']}` | `{r['case_id']}` | "
        f"{r_txt} | {g_txt} | **{ratio}** | `{r['parity']}` |"
    )


def verify_git_version(git_bin: str, allow_any_git: bool) -> str:
    ver = run_setup([git_bin, "--version"]).stdout.decode("utf-8", "replace").strip()
    if not allow_any_git and not re.search(r"git version 2\.56\.1\b", ver):
        raise SystemExit(
            f"Refusing non-2.56.1 oracle ({ver!r}); install ppa:git-core/ppa git 2.56.1 "
            "or pass --allow-any-git for local non-Boat testing."
        )
    return ver


def main(argv: Optional[Sequence[str]] = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--aggregate-dir", type=Path, help="Aggregate perf_shard_*.jsonl in this directory and exit")
    parser.add_argument("--linux-repo", type=Path, help="Path to bare or worktree mega-repo (e.g. /home/user/linux.git)")
    parser.add_argument("--worktree-dir", type=Path, help="Optional existing checkout worktree for --linux-repo")
    parser.add_argument("--materialize-worktree", action="store_true", help="Clone --shared checkout of --linux-repo for worktree/index benchmarks")
    parser.add_argument("--synthetic-suite", action="store_true", help="Run clean-room synthetic mega-fixtures & n/2n/4n scaling ladders")
    parser.add_argument("--scale", choices=tuple(SCALE_PROFILES), default="medium", help="Synthetic fixture scale profile")
    parser.add_argument("--rgit", default="target/release/rgit", help="Path to rgit binary")
    parser.add_argument("--git", default="git", help="Path to C Git binary")
    parser.add_argument("--allow-any-git", action="store_true", help="Allow Git versions other than 2.56.1")
    parser.add_argument("--samples", type=int, default=3, help="Measured trials per case")
    parser.add_argument("--warmup", type=int, default=1, help="Warmup primers for read-only cases")
    parser.add_argument("--quick", action="store_true", help="Shorthand for --samples 1 --warmup 0")
    parser.add_argument("--cmd-timeout", type=float, default=120.0, help="Per-command timeout in seconds")
    parser.add_argument("--only", help="Comma-separated filter of pXXXX IDs, Wave tags (W11-P1), subsystems, or case substrings")
    parser.add_argument("--shard", type=int, default=0, help="0-indexed shard number")
    parser.add_argument("--num-shards", type=int, default=1, help="Total Boat shards")
    parser.add_argument("--resume", action="store_true", help="Skip cases already recorded in perf_shard_<K>.jsonl")
    parser.add_argument("--out-dir", type=Path, default=Path(".local/perf-matrix/run"), help="Output directory for JSONL & scorecard")
    parser.add_argument("--work-dir", type=Path, help="Scratch directory for ephemeral fixtures")
    args = parser.parse_args(argv)

    if args.aggregate_dir is not None:
        summary = aggregate_results(args.aggregate_dir)
        print(
            f"Aggregated {summary['total_cases']} cases "
            f"({summary['rgit_faster_or_equal']}/{summary['ok_cases']} rgit<=git, "
            f"geomean={summary['geomean_wall_ratio_rgit_over_git']}x) -> "
            f"{args.aggregate_dir / 'perf-matrix-scorecard.md'}"
        )
        return 0

    if not args.linux_repo and not args.synthetic_suite:
        parser.error("Specify at least one of --linux-repo or --synthetic-suite (or --aggregate-dir)")
    if not (0 <= args.shard < args.num_shards):
        parser.error("--shard must satisfy 0 <= shard < num-shards")

    git_bin = shutil.which(args.git) or args.git
    # Trials change cwd. which() can return a relative path for an existing
    # executable such as the default target/release/rgit.
    rgit_bin = str(Path(shutil.which(args.rgit) or args.rgit).absolute())
    if not Path(rgit_bin).is_file():
        raise SystemExit(f"rgit binary not found: {rgit_bin}")

    git_ver = verify_git_version(git_bin, args.allow_any_git)
    rgit_ver = run_setup([rgit_bin, "--version"]).stdout.decode("utf-8", "replace").strip()

    samples = 1 if args.quick else max(1, args.samples)
    warmup = 0 if args.quick else max(0, args.warmup)
    only_filter = (
        {tok.strip().lower() for tok in args.only.split(",") if tok.strip()}
        if args.only
        else None
    )

    args.out_dir.mkdir(parents=True, exist_ok=True)
    jsonl_path = args.out_dir / f"perf_shard_{args.shard}.jsonl"
    meta_path = args.out_dir / f"perf_shard_{args.shard}_meta.json"

    completed: set[Tuple[str, str]] = set()
    if args.resume and jsonl_path.exists():
        for line in jsonl_path.read_text(encoding="utf-8").splitlines():
            s = line.strip()
            if s:
                row = json.loads(s)
                completed.add((row["fixture"], row["case_id"]))
    elif not args.resume and jsonl_path.exists():
        jsonl_path.unlink()

    def emit(row: Dict[str, Any]) -> None:
        with jsonl_path.open("a", encoding="utf-8") as fh:
            fh.write(json.dumps(row) + "\n")
        ratio = f"{row['wall_ratio']:.2f}x" if row["wall_ratio"] is not None else row["status"]
        rm = row["rgit"]["wall_ms"]
        gm = row["git"]["wall_ms"]
        print(
            f"[{row['upstream']}] {row['case_id']:42} rgit={rm}ms  git={gm}ms  ratio={ratio}  parity={row['parity']}",
            flush=True,
        )

    scratch_ctx = (
        tempfile.TemporaryDirectory(prefix="rgit-perf-matrix-", dir=str(args.work_dir))
        if args.work_dir
        else tempfile.TemporaryDirectory(prefix="rgit-perf-matrix-")
    )
    if args.work_dir:
        args.work_dir.mkdir(parents=True, exist_ok=True)

    started = utc_now()
    t0 = time.monotonic()
    with scratch_ctx as scratch_str:
        scratch = Path(scratch_str)

        # Build ordered work units so `--shard K --num-shards M` cleanly distributes load.
        work_units: List[Tuple[str, Callable[[], None]]] = []

        if args.linux_repo is not None:
            linux_repo = args.linux_repo.resolve()
            info = discover_mega_repo(git_bin, linux_repo, scratch, only_filter)
            wt_dir = args.worktree_dir.resolve() if args.worktree_dir else None
            if wt_dir is None and args.materialize_worktree:
                wt_dir = scratch / "mega_worktree"
                run_setup([git_bin, "clone", "-q", "--shared", str(linux_repo), str(wt_dir)])
                run_setup([git_bin, "-C", str(wt_dir), "status", "--porcelain=v1"])
            mega_cases = build_mega_repo_cases(info, worktree_dir=wt_dir, git_bin=git_bin)
            for idx, mc in enumerate(mega_cases):
                if idx % args.num_shards == args.shard:
                    work_units.append(
                        (
                            mc.case_id,
                            lambda c=mc, d=linux_repo: _run_filtered_cases(
                                [c],
                                fixture_name=f"mega:{d.name}",
                                fixture_dir=d,
                                git_bin=git_bin,
                                rgit_bin=rgit_bin,
                                samples=samples,
                                warmup=warmup,
                                timeout=args.cmd_timeout,
                                scratch=scratch,
                                only_filter=only_filter,
                                completed=completed,
                                emit=emit,
                            ),
                        )
                    )

        if args.synthetic_suite:
            prof = SCALE_PROFILES[args.scale]
            syn_groups: List[Tuple[str, Callable[[], None]]] = [
                (
                    "syn-dag-ladder",
                    lambda: run_synthetic_dag_ladder(
                        git_bin, rgit_bin, prof, scratch,
                        samples=samples, warmup=warmup, timeout=args.cmd_timeout,
                        only_filter=only_filter, completed=completed, emit=emit,
                    ),
                ),
                (
                    "syn-worktree",
                    lambda: run_synthetic_worktree_group(
                        git_bin, rgit_bin, prof, scratch,
                        samples=samples, warmup=warmup, timeout=args.cmd_timeout,
                        only_filter=only_filter, completed=completed, emit=emit,
                    ),
                ),
                (
                    "syn-sparse",
                    lambda: run_synthetic_sparse_group(
                        git_bin, rgit_bin, prof, scratch,
                        samples=samples, warmup=warmup, timeout=args.cmd_timeout,
                        only_filter=only_filter, completed=completed, emit=emit,
                    ),
                ),
                (
                    "syn-refs",
                    lambda: run_synthetic_refs_group(
                        git_bin, rgit_bin, prof, scratch,
                        samples=samples, warmup=warmup, timeout=args.cmd_timeout,
                        only_filter=only_filter, completed=completed, emit=emit,
                    ),
                ),
                (
                    "syn-packs",
                    lambda: run_synthetic_packs_group(
                        git_bin, rgit_bin, prof, scratch,
                        samples=samples, warmup=warmup, timeout=args.cmd_timeout,
                        only_filter=only_filter, completed=completed, emit=emit,
                    ),
                ),
            ]
            for idx, (gname, fn) in enumerate(syn_groups):
                if idx % args.num_shards == args.shard:
                    work_units.append((gname, fn))

        for _, unit_fn in work_units:
            unit_fn()

    meta = {
        "shard": args.shard,
        "num_shards": args.num_shards,
        "started_at": started,
        "finished_at": utc_now(),
        "elapsed_sec": round(time.monotonic() - t0, 2),
        "platform": platform.platform(),
        "git_version": git_ver,
        "rgit_version": rgit_ver,
        "scale": args.scale if args.synthetic_suite else None,
        "linux_repo": str(args.linux_repo) if args.linux_repo else None,
        "samples": samples,
        "warmup": warmup,
    }
    meta_path.write_text(json.dumps(meta, indent=2) + "\n", encoding="utf-8")

    # Auto-aggregate when running single-shard for instant scorecard output.
    if args.num_shards == 1:
        summary = aggregate_results(args.out_dir)
        print(
            f"\nScorecard written -> {args.out_dir / 'perf-matrix-scorecard.md'} "
            f"({summary['rgit_faster_or_equal']}/{summary['ok_cases']} rgit<=git, "
            f"geomean={summary['geomean_wall_ratio_rgit_over_git']}x)"
        )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
