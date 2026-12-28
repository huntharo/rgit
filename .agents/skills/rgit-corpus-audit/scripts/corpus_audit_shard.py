#!/usr/bin/env python3
"""
rgit Real-World Multi-Repo Corpus Differential Audit — Shard Runner.

Compares release `rgit` against `git version 2.56.1` (ppa:git-core/ppa) across
read/storage checks, commit replay (`apply --index` + `commit`), and 2-parent
`merge-tree --write-tree` checks.

Features:
- Strict `git version 2.56.1` enforcement (refuses stock Ubuntu 2.43.0).
- Deterministic LPT bin-packing shard assignment balanced by `size_mb_est`.
- Per-sandbox concurrency (`--workers`, default 2 for Boat `small` 2 vCPU).
- Immediate per-repo cleanup after audit so 79 GB sandbox disk never fills.
- Append-only JSONL output with `--resume` support for seamless Boat TTL rolls.
"""

from __future__ import annotations

import argparse
import concurrent.futures
import hashlib
import json
import os
import platform
import re
import shutil
import socket
import subprocess
import sys
import tarfile
import tempfile
import threading
import time
import uuid
from datetime import datetime, timezone
from pathlib import Path
from typing import Any, Dict, List, Optional, Tuple

sys.path.insert(0, str(Path(__file__).resolve().parent))
from cli_diff_fuzz import fuzz_repo_cli  # noqa: E402

HEX40_RE = re.compile(r"\b[0-9a-f]{40}\b")
HEX64_RE = re.compile(r"\b[0-9a-f]{64}\b")
HEX_SHORT_RE = re.compile(r"\b[0-9a-f]{7,12}\b")
TMP_PATH_RE = re.compile(r"/tmp/[^\s:'\"]+")

BASE_ENV_OVERRIDES = {
    "GIT_TERMINAL_PROMPT": "0",
    "LC_ALL": "C",
    "GIT_PAGER": "cat",
    "PAGER": "cat",
    "NO_COLOR": "1",
    "GIT_CONFIG_NOSYSTEM": "1",
}


def utc_now() -> str:
    return datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")


def make_env(extra: Optional[Dict[str, str]] = None) -> Dict[str, str]:
    env = os.environ.copy()
    env.update(BASE_ENV_OVERRIDES)
    if extra:
        env.update(extra)
    return env


def run_cmd(
    argv: List[str],
    cwd: Optional[Path] = None,
    stdin_bytes: Optional[bytes] = None,
    env: Optional[Dict[str, str]] = None,
    timeout: int = 300,
) -> Tuple[int, bytes, bytes, float, bool]:
    """Run a command capturing raw bytes. Returns (rc, stdout, stderr, elapsed_s, timed_out)."""
    t0 = time.monotonic()
    try:
        proc = subprocess.run(
            argv,
            cwd=str(cwd) if cwd else None,
            input=stdin_bytes,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            env=make_env(env),
            timeout=timeout,
            check=False,
        )
        return proc.returncode, proc.stdout, proc.stderr, time.monotonic() - t0, False
    except subprocess.TimeoutExpired as exc:
        out = exc.stdout if isinstance(exc.stdout, bytes) else b""
        err = exc.stderr if isinstance(exc.stderr, bytes) else b""
        return -9, out, err + b"\n<TIMEOUT>", time.monotonic() - t0, True


def excerpt(data: bytes, limit: int = 600) -> str:
    text = data.decode("utf-8", errors="replace")
    if len(text) > limit:
        return text[:limit] + f"... <+{len(text) - limit} chars>"
    return text


def normalize_signature(check: str, reason: str, detail: bytes = b"") -> str:
    """Create a cluster-friendly normalized signature for deduplication."""
    first_line = ""
    if detail:
        for line in detail.decode("utf-8", errors="replace").splitlines():
            s = line.strip()
            if s:
                first_line = s
                break
    raw = f"{reason} | {first_line}" if first_line else reason
    raw = TMP_PATH_RE.sub("<TMP>", raw)
    raw = HEX64_RE.sub("<OID64>", raw)
    raw = HEX40_RE.sub("<OID>", raw)
    raw = re.sub(r"line \d+", "line <N>", raw)
    raw = re.sub(r"at offset \d+", "at offset <N>", raw)
    if len(raw) > 180:
        raw = raw[:180]
    return f"{check}::{raw}"


def assign_shards(repos: List[Dict[str, Any]], num_shards: int) -> List[List[Dict[str, Any]]]:
    """Deterministic LPT (Longest-Processing-Time-First) bin packing by size_mb_est."""
    if num_shards < 1:
        raise ValueError("num_shards must be >= 1")
    buckets: List[List[Dict[str, Any]]] = [[] for _ in range(num_shards)]
    loads = [0 for _ in range(num_shards)]
    ordered = sorted(repos, key=lambda r: (-int(r.get("size_mb_est", 100)), r["slug"]))
    for repo in ordered:
        # Pick shard with smallest current load (tie-break by lowest shard index)
        idx = min(range(num_shards), key=lambda i: (loads[i], i))
        buckets[idx].append(repo)
        loads[idx] += int(repo.get("size_mb_est", 100))
    return buckets


def verify_toolchains(git_bin: str, rgit_bin: str, allow_any_git: bool) -> Tuple[str, str]:
    rc_g, out_g, err_g, _, _ = run_cmd([git_bin, "--version"], timeout=30)
    if rc_g != 0:
        raise RuntimeError(f"Failed to run {git_bin} --version: {excerpt(err_g)}")
    git_ver = out_g.decode("utf-8", errors="replace").strip()
    if not allow_any_git and not git_ver.startswith("git version 2.56.1"):
        raise RuntimeError(
            f"Refusing to run against {git_ver!r}. "
            "This audit requires `git version 2.56.1` (ppa:git-core/ppa), NEVER stock Ubuntu 2.43.0."
        )

    rc_r, out_r, err_r, _, _ = run_cmd([rgit_bin, "--version"], timeout=30)
    if rc_r != 0:
        raise RuntimeError(f"Failed to run {rgit_bin} --version: {excerpt(err_r)}")
    rgit_ver = out_r.decode("utf-8", errors="replace").strip()
    return git_ver, rgit_ver


def inspect_tar_semantics(tar_path: Path) -> Tuple[Optional[List[Tuple[Any, ...]]], Optional[str]]:
    """Extract normalized tar entries (name, type, size, mode, linkname, content_sha256)."""
    entries: List[Tuple[Any, ...]] = []
    try:
        with tarfile.open(tar_path, "r:") as tf:
            for member in tf.getmembers():
                content_hash = ""
                if member.isfile():
                    fobj = tf.extractfile(member)
                    h = hashlib.sha256()
                    if fobj is not None:
                        while True:
                            chunk = fobj.read(65536)
                            if not chunk:
                                break
                            h.update(chunk)
                    content_hash = h.hexdigest()
                entries.append(
                    (
                        member.name,
                        member.type,
                        member.size,
                        member.mode & 0o777,
                        member.linkname,
                        content_hash,
                    )
                )
        entries.sort(key=lambda e: e[0])
        return entries, None
    except Exception as exc:
        return None, str(exc)


def pick_hot_text_file(git_bin: str, repo_dir: Path, timeout: int) -> Optional[str]:
    """Pick a frequently modified, existing, small non-binary file at HEAD for blame."""
    rc, out, _, _, _ = run_cmd(
        [git_bin, "log", "-n", "200", "--name-only", "--pretty=format:"],
        cwd=repo_dir,
        timeout=timeout,
    )
    if rc != 0:
        return None
    counts: Dict[str, int] = {}
    for line in out.decode("utf-8", errors="replace").splitlines():
        p = line.strip()
        if not p:
            continue
        counts[p] = counts.get(p, 0) + 1
    for path, _ in sorted(counts.items(), key=lambda kv: (-kv[1], kv[0])):
        full = repo_dir / path
        if not full.is_file() or full.is_symlink():
            continue
        try:
            st = full.stat()
            if st.st_size == 0 or st.st_size > 200_000:
                continue
            with full.open("rb") as fh:
                sample = fh.read(8000)
            if b"\x00" in sample:
                continue
            return path
        except OSError:
            continue
    return None


READ_CHECK_NAMES = frozenset(
    {
        "fsck",
        "rev_list_all_count",
        "log_format",
        "log_name_status",
        "diff_summary",
        "diff_stat",
        "status_porcelain_v2",
        "blame_hot_file",
        "describe",
        "archive_tar",
        "commit_graph_verify",
        "verify_existing_packs",
        "pack_objects_verify",
        "pack_objects_revs",
        "cli_diff_fuzz",
    }
)

WORKTREE_READ_CHECKS = frozenset({"status_porcelain_v2", "blame_hot_file", "cli_diff_fuzz"})


def audit_repo(
    repo: Dict[str, Any],
    git_bin: str,
    rgit_bin: str,
    work_dir: Path,
    replay_commits: int,
    replay_windows: int,
    merge_samples: int,
    fuzz_cli_cases: int,
    fuzz_seed: int,
    cmd_timeout: int,
    keep_failed_repos: bool,
    local_bare: Optional[Path] = None,
    window_shard: int = 0,
    window_shards: int = 1,
    window_refs: Optional[List[str]] = None,
    window_workers: int = 1,
    only_checks: Optional[set] = None,
    skip_read_checks: bool = False,
    windows_checkpoint_path: Optional[Path] = None,
    completed_windows: Optional[Dict[str, Dict[str, Any]]] = None,
    checkpoint_lock: Optional[threading.Lock] = None,
    streaming_bugs_path: Optional[Path] = None,
) -> Tuple[Dict[str, Any], List[Dict[str, Any]]]:
    slug = repo["slug"]
    report_slug = f"{slug}#w{window_shard:02d}/{window_shards:02d}" if window_shards > 1 else slug
    category = repo["category"]
    safe_name = report_slug.replace("/", "__").replace("#", "__")
    repo_dir = work_dir / safe_name
    aux_dir = work_dir / f"{safe_name}.__aux"

    if repo_dir.exists():
        shutil.rmtree(repo_dir, ignore_errors=True)
    if aux_dir.exists():
        shutil.rmtree(aux_dir, ignore_errors=True)
    aux_dir.mkdir(parents=True, exist_ok=True)

    t_repo_start = time.monotonic()
    run_id = uuid.uuid4().hex[:12]
    checks: Dict[str, Dict[str, Any]] = {}
    bugs: List[Dict[str, Any]] = []
    bugs_lock = threading.Lock()
    clone_sec = 0.0

    def want_check(name: str) -> bool:
        if only_checks and name not in only_checks:
            return False
        if skip_read_checks and name in READ_CHECK_NAMES:
            return False
        return True

    def record_bug(
        check: str,
        reason: str,
        rgit_rc: int,
        git_rc: int,
        rgit_out: bytes = b"",
        git_out: bytes = b"",
        rgit_err: bytes = b"",
        git_err: bytes = b"",
        sub_id: str = "",
        repro_cmd: str = "",
    ) -> Dict[str, Any]:
        sig = normalize_signature(check, reason, rgit_err or rgit_out or git_err)
        evt = {
            "run_id": run_id,
            "repo": report_slug,
            "category": category,
            "check": check,
            "sub_id": sub_id,
            "reason": reason,
            "signature": sig,
            "rgit_rc": rgit_rc,
            "git_rc": git_rc,
            "rgit_stdout_excerpt": excerpt(rgit_out),
            "git_stdout_excerpt": excerpt(git_out),
            "rgit_stderr_excerpt": excerpt(rgit_err),
            "git_stderr_excerpt": excerpt(git_err),
            "repro_cmd": repro_cmd,
            "ts": utc_now(),
        }
        with bugs_lock:
            bugs.append(evt)
        if streaming_bugs_path is not None:
            lock = checkpoint_lock or bugs_lock
            with lock:
                with streaming_bugs_path.open("a", encoding="utf-8") as bf:
                    bf.write(json.dumps(evt) + "\n")
                    bf.flush()
        return evt

    def compare_exact(check_name: str, args: List[str], rc_only: bool = False) -> None:
        g_rc, g_out, g_err, g_t, g_to = run_cmd([git_bin, *args], cwd=repo_dir, timeout=cmd_timeout)
        r_rc, r_out, r_err, r_t, r_to = run_cmd([rgit_bin, *args], cwd=repo_dir, timeout=cmd_timeout)
        status = "pass"
        if g_to or r_to:
            status = "timeout"
            if r_to and not g_to:
                record_bug(
                    check_name,
                    "rgit_timeout",
                    r_rc,
                    g_rc,
                    r_out,
                    g_out,
                    r_err,
                    g_err,
                    repro_cmd=f"rgit {' '.join(args)}",
                )
        elif (g_rc == 0) != (r_rc == 0) if rc_only else (g_rc != r_rc or g_out != r_out):
            status = "fail"
            reason = "exit_code_mismatch" if g_rc != r_rc else "stdout_mismatch"
            record_bug(
                check_name,
                reason,
                r_rc,
                g_rc,
                r_out,
                g_out,
                r_err,
                g_err,
                repro_cmd=f"rgit {' '.join(args)}",
            )
        checks[check_name] = {
            "status": status,
            "git_sec": round(g_t, 3),
            "rgit_sec": round(r_t, 3),
            "git_rc": g_rc,
            "rgit_rc": r_rc,
        }

    try:
        # 1. Clone repo with git 2.56.1 (use --shared --no-checkout when backed by a pre-cloned local bare repo)
        if local_bare is not None:
            clone_cmd = [git_bin, "clone", "--shared", "--no-checkout", "--quiet", str(local_bare), str(repo_dir)]
        else:
            clone_cmd = [git_bin, "clone", "--no-hardlinks", "--quiet", repo["url"], str(repo_dir)]
        rc_c, _, err_c, clone_sec, to_c = run_cmd(
            clone_cmd,
            timeout=max(cmd_timeout * 2, 600),
        )
        if rc_c != 0 or to_c:
            return (
                {
                    "run_id": run_id,
                    "repo": report_slug,
                    "category": category,
                    "language": repo.get("language", ""),
                    "size_mb_est": repo.get("size_mb_est", 0),
                    "status": "timeout" if to_c else "clone_error",
                    "clone_sec": round(clone_sec, 3),
                    "total_sec": round(time.monotonic() - t_repo_start, 3),
                    "error": excerpt(err_c),
                    "checks": {},
                    "bug_count": 0,
                    "ts": utc_now(),
                },
                [],
            )

        if local_bare is not None and any(want_check(c) for c in WORKTREE_READ_CHECKS):
            run_cmd([git_bin, "checkout", "--force", "HEAD"], cwd=repo_dir, timeout=max(cmd_timeout, 600))

        # ---- READ / STORAGE CHECKS ----
        # 1) fsck
        if want_check("fsck"):
            compare_exact("fsck", ["fsck", "--full"], rc_only=True)

        # 2) rev-list --all --count
        if want_check("rev_list_all_count"):
            compare_exact("rev_list_all_count", ["rev-list", "--all", "--count"])

        # 3) log (format + name-status)
        if want_check("log_format"):
            compare_exact(
                "log_format",
                [
                    "log",
                    "-n",
                    "50",
                    "--format=%H%x09%P%x09%an%x09%ae%x09%at%x09%cn%x09%ce%x09%ct%x09%s",
                ],
            )
        if want_check("log_name_status"):
            compare_exact("log_name_status", ["log", "-n", "20", "--name-status", "--no-color"])

        # 4) diff --summary & --stat
        if want_check("diff_summary") or want_check("diff_stat"):
            rc_rev, out_rev, _, _, _ = run_cmd(
                [git_bin, "rev-list", "-n", "21", "HEAD"], cwd=repo_dir, timeout=60
            )
            rev_lines = [ln.strip() for ln in out_rev.decode("ascii", errors="ignore").splitlines() if ln.strip()]
            if rc_rev == 0 and len(rev_lines) >= 2:
                base_rev = rev_lines[-1]
                if want_check("diff_summary"):
                    compare_exact("diff_summary", ["diff", "--summary", "--no-color", base_rev, "HEAD"])
                if want_check("diff_stat"):
                    compare_exact("diff_stat", ["diff", "--stat", "--no-color", base_rev, "HEAD"])
            else:
                if want_check("diff_summary"):
                    checks["diff_summary"] = {"status": "skip", "reason": "fewer_than_2_commits"}
                if want_check("diff_stat"):
                    checks["diff_stat"] = {"status": "skip", "reason": "fewer_than_2_commits"}

        # 5) status --porcelain=v2
        if want_check("status_porcelain_v2"):
            compare_exact("status_porcelain_v2", ["status", "--porcelain=v2", "--branch"])

        # 6) blame on sample hot text file
        if want_check("blame_hot_file"):
            hot_file = pick_hot_text_file(git_bin, repo_dir, timeout=60)
            if hot_file:
                compare_exact("blame_hot_file", ["blame", "--porcelain", "HEAD", "--", hot_file])
                checks["blame_hot_file"]["file"] = hot_file
            else:
                checks["blame_hot_file"] = {"status": "skip", "reason": "no_eligible_text_file"}

        # 7) describe
        if want_check("describe"):
            compare_exact("describe", ["describe", "--always", "--tags", "--long"])

        # 8) archive --format=tar (tests export-ignore / export-subst)
        if want_check("archive_tar"):
            git_tar = aux_dir / "git.tar"
            rgit_tar = aux_dir / "rgit.tar"
            g_rc, _, g_err, g_t, g_to = run_cmd(
                [git_bin, "archive", "--format=tar", "-o", str(git_tar), "HEAD"],
                cwd=repo_dir,
                timeout=cmd_timeout,
            )
            r_rc, _, r_err, r_t, r_to = run_cmd(
                [rgit_bin, "archive", "--format=tar", "-o", str(rgit_tar), "HEAD"],
                cwd=repo_dir,
                timeout=cmd_timeout,
            )
            if g_to or r_to:
                checks["archive_tar"] = {"status": "timeout", "git_sec": round(g_t, 3), "rgit_sec": round(r_t, 3)}
                if r_to and not g_to:
                    record_bug("archive_tar", "rgit_timeout", r_rc, g_rc, b"", b"", r_err, g_err, repro_cmd="rgit archive --format=tar HEAD")
            elif g_rc != r_rc:
                checks["archive_tar"] = {"status": "fail", "git_rc": g_rc, "rgit_rc": r_rc, "git_sec": round(g_t, 3), "rgit_sec": round(r_t, 3)}
                record_bug("archive_tar", "exit_code_mismatch", r_rc, g_rc, b"", b"", r_err, g_err, repro_cmd="rgit archive --format=tar HEAD")
            elif g_rc == 0:
                g_entries, g_parse_err = inspect_tar_semantics(git_tar)
                r_entries, r_parse_err = inspect_tar_semantics(rgit_tar)
                if g_parse_err or r_parse_err:
                    checks["archive_tar"] = {"status": "fail", "git_sec": round(g_t, 3), "rgit_sec": round(r_t, 3)}
                    record_bug(
                        "archive_tar",
                        "tar_parse_error",
                        r_rc,
                        g_rc,
                        (r_parse_err or "").encode(),
                        (g_parse_err or "").encode(),
                        repro_cmd="rgit archive --format=tar HEAD",
                    )
                elif g_entries != r_entries:
                    g_map = {e[0]: e for e in (g_entries or [])}
                    r_map = {e[0]: e for e in (r_entries or [])}
                    only_g = sorted(set(g_map) - set(r_map))[:5]
                    only_r = sorted(set(r_map) - set(g_map))[:5]
                    diff_entries = [k for k in sorted(set(g_map) & set(r_map)) if g_map[k] != r_map[k]][:5]
                    summary_msg = f"only_git={only_g} only_rgit={only_r} modified={diff_entries}"
                    checks["archive_tar"] = {"status": "fail", "git_sec": round(g_t, 3), "rgit_sec": round(r_t, 3)}
                    record_bug(
                        "archive_tar",
                        "tar_content_mismatch",
                        r_rc,
                        g_rc,
                        summary_msg.encode(),
                        b"",
                        repro_cmd="rgit archive --format=tar HEAD",
                    )
                else:
                    checks["archive_tar"] = {
                        "status": "pass",
                        "entries": len(g_entries or []),
                        "git_sec": round(g_t, 3),
                        "rgit_sec": round(r_t, 3),
                    }
            else:
                checks["archive_tar"] = {"status": "pass", "git_rc": g_rc, "rgit_rc": r_rc}
            for tf in (git_tar, rgit_tar):
                if tf.exists():
                    tf.unlink()

        # 9) commit-graph verify (generate via git 2.56.1 if absent)
        if want_check("commit_graph_verify"):
            cg_single = repo_dir / ".git" / "objects" / "info" / "commit-graph"
            cg_chain = repo_dir / ".git" / "objects" / "info" / "commit-graphs" / "commit-graph-chain"
            if not cg_single.exists() and not cg_chain.exists():
                run_cmd(
                    [git_bin, "commit-graph", "write", "--reachable", "--changed-paths"],
                    cwd=repo_dir,
                    timeout=cmd_timeout,
                )
            compare_exact("commit_graph_verify", ["commit-graph", "verify"], rc_only=True)

        # 10a) verify-pack on the repo's real existing full packs (side-by-side vs git 2.56.1)
        if want_check("verify_existing_packs"):
            pack_dir = (local_bare / "objects" / "pack") if local_bare is not None else (repo_dir / ".git" / "objects" / "pack")
            pack_idxs = sorted(pack_dir.glob("*.idx"))
            if pack_idxs:
                vp_pass = 0
                vp_fail = 0
                vp_timeout = 0
                vp_git_sec = 0.0
                vp_rgit_sec = 0.0
                for idx in pack_idxs:
                    g_rc, g_out, g_err, g_t, g_to = run_cmd(
                        [git_bin, "verify-pack", "-s", str(idx)], cwd=repo_dir, timeout=cmd_timeout
                    )
                    r_rc, r_out, r_err, r_t, r_to = run_cmd(
                        [rgit_bin, "verify-pack", "-s", str(idx)], cwd=repo_dir, timeout=cmd_timeout
                    )
                    vp_git_sec += g_t
                    vp_rgit_sec += r_t
                    if g_to or r_to:
                        if r_to and not g_to:
                            vp_fail += 1
                            record_bug(
                                "verify_existing_packs",
                                "rgit_timeout",
                                r_rc,
                                g_rc,
                                r_out,
                                g_out,
                                r_err,
                                g_err,
                                sub_id=idx.name,
                                repro_cmd=f"rgit verify-pack -s .git/objects/pack/{idx.name}",
                            )
                        else:
                            vp_timeout += 1
                    elif (g_rc == 0) != (r_rc == 0):
                        vp_fail += 1
                        record_bug(
                            "verify_existing_packs",
                            "exit_code_mismatch",
                            r_rc,
                            g_rc,
                            r_out,
                            g_out,
                            r_err,
                            g_err,
                            sub_id=idx.name,
                            repro_cmd=f"rgit verify-pack -s .git/objects/pack/{idx.name}",
                        )
                    else:
                        vp_pass += 1
                checks["verify_existing_packs"] = {
                    "status": "fail" if vp_fail > 0 else ("timeout" if vp_timeout > 0 and vp_pass == 0 else "pass"),
                    "packs": len(pack_idxs),
                    "passed": vp_pass,
                    "failed": vp_fail,
                    "timed_out": vp_timeout,
                    "git_sec": round(vp_git_sec, 3),
                    "rgit_sec": round(vp_rgit_sec, 3),
                }
            else:
                checks["verify_existing_packs"] = {"status": "skip", "reason": "no_existing_packs"}

        # 10b) pack-objects + verify-pack (bounded to objects from 200 recent commits)
        if want_check("pack_objects_verify"):
            t_pack0 = time.monotonic()
            rc_objs, objs_out, _, _, _ = run_cmd(
                [git_bin, "rev-list", "--objects", "-n", "200", "HEAD"], cwd=repo_dir, timeout=60
            )
            obj_oids = b"\n".join(
                line.split(None, 1)[0] for line in objs_out.splitlines() if line.strip()
            )
            if rc_objs == 0 and obj_oids:
                pack_prefix = aux_dir / "rgit-test-pack"
                r_rc, r_out, r_err, r_t, r_to = run_cmd(
                    [rgit_bin, "pack-objects", str(pack_prefix)],
                    cwd=repo_dir,
                    stdin_bytes=obj_oids + b"\n",
                    timeout=cmd_timeout,
                )
                if r_to or r_rc != 0:
                    checks["pack_objects_verify"] = {"status": "timeout" if r_to else "fail", "rgit_sec": round(r_t, 3)}
                    record_bug(
                        "pack_objects_verify",
                        "pack_objects_failed" if not r_to else "rgit_timeout",
                        r_rc,
                        0,
                        r_out,
                        b"",
                        r_err,
                        b"",
                        repro_cmd="git rev-list --objects -n 200 HEAD | awk '{print $1}' | rgit pack-objects /tmp/p",
                    )
                else:
                    idx_files = sorted(aux_dir.glob("rgit-test-pack-*.idx"))
                    if not idx_files:
                        checks["pack_objects_verify"] = {"status": "fail"}
                        record_bug("pack_objects_verify", "no_idx_emitted", r_rc, 0, r_out, b"", r_err, b"")
                    else:
                        idx = idx_files[0]
                        gv_rc, gv_out, gv_err, _, _ = run_cmd([git_bin, "verify-pack", "-v", str(idx)], cwd=repo_dir, timeout=cmd_timeout)
                        rv_rc, rv_out, rv_err, _, _ = run_cmd([rgit_bin, "verify-pack", "-v", str(idx)], cwd=repo_dir, timeout=cmd_timeout)
                        if gv_rc != 0 or rv_rc != 0:
                            checks["pack_objects_verify"] = {"status": "fail", "git_rc": gv_rc, "rgit_rc": rv_rc}
                            record_bug(
                                "pack_objects_verify",
                                "verify_pack_failed",
                                rv_rc,
                                gv_rc,
                                rv_out,
                                gv_out,
                                rv_err,
                                gv_err,
                                repro_cmd=f"git verify-pack -v {idx.name} && rgit verify-pack -v {idx.name}",
                            )
                        else:
                            checks["pack_objects_verify"] = {
                                "status": "pass",
                                "elapsed_sec": round(time.monotonic() - t_pack0, 3),
                            }
                for f in aux_dir.glob("rgit-test-pack-*"):
                    f.unlink(missing_ok=True)
            else:
                checks["pack_objects_verify"] = {"status": "skip", "reason": "no_commits"}

        # 10c) Full-repo pack-objects --revs side-by-side vs git 2.56.1 (never hides full-repo pack limits/perf)
        if want_check("pack_objects_revs"):
            g_pack_prefix = aux_dir / "git-revs-pack"
            r_pack_prefix = aux_dir / "rgit-revs-pack"
            g_rc, g_out, g_err, g_t, g_to = run_cmd(
                [git_bin, "pack-objects", "--revs", "-q", str(g_pack_prefix)],
                cwd=repo_dir,
                stdin_bytes=b"HEAD\n",
                timeout=cmd_timeout,
            )
            r_rc, r_out, r_err, r_t, r_to = run_cmd(
                [rgit_bin, "pack-objects", "--revs", "-q", str(r_pack_prefix)],
                cwd=repo_dir,
                stdin_bytes=b"HEAD\n",
                timeout=cmd_timeout,
            )
            if g_to or r_to:
                pr_status = "timeout"
                if r_to and not g_to:
                    pr_status = "fail"
                    record_bug(
                        "pack_objects_revs",
                        "rgit_timeout",
                        r_rc,
                        g_rc,
                        r_out,
                        g_out,
                        r_err,
                        g_err,
                        repro_cmd="printf 'HEAD\\n' | rgit pack-objects --revs -q /tmp/p",
                    )
                checks["pack_objects_revs"] = {
                    "status": pr_status,
                    "git_sec": round(g_t, 3),
                    "rgit_sec": round(r_t, 3),
                    "git_rc": g_rc,
                    "rgit_rc": r_rc,
                }
            elif (g_rc == 0) != (r_rc == 0):
                checks["pack_objects_revs"] = {
                    "status": "fail",
                    "git_sec": round(g_t, 3),
                    "rgit_sec": round(r_t, 3),
                    "git_rc": g_rc,
                    "rgit_rc": r_rc,
                }
                record_bug(
                    "pack_objects_revs",
                    "exit_code_mismatch",
                    r_rc,
                    g_rc,
                    r_out,
                    g_out,
                    r_err,
                    g_err,
                    repro_cmd="printf 'HEAD\\n' | rgit pack-objects --revs -q /tmp/p",
                )
            elif r_rc == 0:
                g_idxs = sorted(aux_dir.glob("git-revs-pack-*.idx"))
                r_idxs = sorted(aux_dir.glob("rgit-revs-pack-*.idx"))
                if not r_idxs:
                    checks["pack_objects_revs"] = {"status": "fail", "git_sec": round(g_t, 3), "rgit_sec": round(r_t, 3)}
                    record_bug("pack_objects_revs", "no_idx_emitted", r_rc, g_rc, r_out, g_out, r_err, g_err)
                else:
                    r_idx = r_idxs[0]
                    gv_rc, gv_out, gv_err, _, gv_to = run_cmd([git_bin, "verify-pack", "-s", str(r_idx)], cwd=repo_dir, timeout=cmd_timeout)
                    rv_rc, rv_out, rv_err, _, rv_to = run_cmd([rgit_bin, "verify-pack", "-s", str(r_idx)], cwd=repo_dir, timeout=cmd_timeout)
                    if gv_to or rv_to:
                        pr_status = "fail" if (rv_to and not gv_to) else "timeout"
                        if rv_to and not gv_to:
                            record_bug("pack_objects_revs", "verify_pack_rgit_timeout", rv_rc, gv_rc, rv_out, gv_out, rv_err, gv_err)
                        checks["pack_objects_revs"] = {"status": pr_status, "git_sec": round(g_t, 3), "rgit_sec": round(r_t, 3)}
                    elif gv_rc != 0 or rv_rc != 0:
                        checks["pack_objects_revs"] = {"status": "fail", "git_sec": round(g_t, 3), "rgit_sec": round(r_t, 3), "git_rc": gv_rc, "rgit_rc": rv_rc}
                        record_bug(
                            "pack_objects_revs",
                            "verify_pack_failed",
                            rv_rc,
                            gv_rc,
                            rv_out,
                            gv_out,
                            rv_err,
                            gv_err,
                            repro_cmd=f"git verify-pack -s {r_idx.name} && rgit verify-pack -s {r_idx.name}",
                        )
                    elif g_idxs:
                        gsi_rc, gsi_out, gsi_err, _, gsi_to = run_cmd(
                            [git_bin, "show-index"],
                            cwd=repo_dir,
                            stdin_bytes=g_idxs[0].read_bytes(),
                            timeout=cmd_timeout,
                        )
                        rsi_rc, rsi_out, rsi_err, _, rsi_to = run_cmd(
                            [git_bin, "show-index"],
                            cwd=repo_dir,
                            stdin_bytes=r_idx.read_bytes(),
                            timeout=cmd_timeout,
                        )
                        if gsi_to or rsi_to:
                            checks["pack_objects_revs"] = {"status": "timeout", "git_sec": round(g_t, 3), "rgit_sec": round(r_t, 3)}
                        elif gsi_rc != 0 or rsi_rc != 0:
                            checks["pack_objects_revs"] = {"status": "fail", "git_sec": round(g_t, 3), "rgit_sec": round(r_t, 3), "git_rc": gsi_rc, "rgit_rc": rsi_rc}
                            record_bug(
                                "pack_objects_revs",
                                "show_index_failed",
                                rsi_rc,
                                gsi_rc,
                                rsi_out,
                                gsi_out,
                                rsi_err,
                                gsi_err,
                                repro_cmd="printf 'HEAD\\n' | rgit pack-objects --revs -q /tmp/p",
                            )
                        else:
                            g_oids = {
                                parts[1]
                                for ln in gsi_out.decode("ascii", errors="ignore").splitlines()
                                for parts in (ln.split(),)
                                if len(parts) >= 2
                            }
                            r_oids = {
                                parts[1]
                                for ln in rsi_out.decode("ascii", errors="ignore").splitlines()
                                for parts in (ln.split(),)
                                if len(parts) >= 2
                            }
                            if g_oids != r_oids:
                                only_g = sorted(g_oids - r_oids)[:5]
                                only_r = sorted(r_oids - g_oids)[:5]
                                summary_msg = (
                                    f"git_objects={len(g_oids)} rgit_objects={len(r_oids)} "
                                    f"missing_from_rgit={only_g} extra_in_rgit={only_r}"
                                )
                                checks["pack_objects_revs"] = {
                                    "status": "fail",
                                    "git_sec": round(g_t, 3),
                                    "rgit_sec": round(r_t, 3),
                                    "git_objects": len(g_oids),
                                    "rgit_objects": len(r_oids),
                                }
                                record_bug(
                                    "pack_objects_revs",
                                    "packed_object_set_mismatch",
                                    r_rc,
                                    g_rc,
                                    summary_msg.encode(),
                                    b"",
                                    repro_cmd="printf 'HEAD\\n' | rgit pack-objects --revs -q /tmp/p",
                                )
                            else:
                                checks["pack_objects_revs"] = {
                                    "status": "pass",
                                    "git_sec": round(g_t, 3),
                                    "rgit_sec": round(r_t, 3),
                                    "objects": len(r_oids),
                                }
                    else:
                        checks["pack_objects_revs"] = {
                            "status": "pass",
                            "git_sec": round(g_t, 3),
                            "rgit_sec": round(r_t, 3),
                        }
            else:
                checks["pack_objects_revs"] = {"status": "pass", "git_rc": g_rc, "rgit_rc": r_rc}
            for f in list(aux_dir.glob("git-revs-pack-*")) + list(aux_dir.glob("rgit-revs-pack-*")):
                f.unlink(missing_ok=True)

        # 10d) Seeded CLI differential argument fuzzer (read-only valid/invalid/adversarial args)
        if want_check("cli_diff_fuzz"):
            if fuzz_cli_cases > 0:
                repo_salt = int(hashlib.sha256(slug.encode("utf-8")).hexdigest()[:8], 16)
                fuzz_stats, fuzz_bugs = fuzz_repo_cli(
                    git_bin=git_bin,
                    rgit_bin=rgit_bin,
                    repo_dir=repo_dir,
                    seed=(fuzz_seed ^ repo_salt),
                    max_cases=fuzz_cli_cases,
                )
                checks["cli_diff_fuzz"] = fuzz_stats
                for fb in fuzz_bugs:
                    record_bug(
                        "cli_diff_fuzz",
                        f"{fb['kind']}:{fb['reason']}",
                        fb["rgit_rc"],
                        fb["git_rc"],
                        fb["rgit_out"],
                        fb["git_out"],
                        fb["rgit_err"],
                        fb["git_err"],
                        sub_id=fb["argv"][0] if fb["argv"] else "",
                        repro_cmd=fb["repro_cmd"],
                    )
            else:
                checks["cli_diff_fuzz"] = {"status": "skip", "reason": "disabled"}

        # ---- WRITE / MERGE CHECKS ----
        # 11) merge-tree --write-tree on up to N real 2-parent merges
        if want_check("merge_tree"):
            t_mt0 = time.monotonic()
            rc_m, out_m, _, _, _ = run_cmd(
                [git_bin, "rev-list", "--merges", "--min-parents=2", "--max-parents=2", "-n", str(merge_samples), "HEAD"],
                cwd=repo_dir,
                timeout=120,
            )
            merges = [ln.strip() for ln in out_m.decode("ascii", errors="ignore").splitlines() if ln.strip()]
            if window_shards > 1:
                merges = [m for i, m in enumerate(merges) if i % window_shards == window_shard]
            mt_pass = 0
            mt_fail = 0
            mt_timeout = 0
            for m_oid in merges:
                rc_p, out_p, _, _, _ = run_cmd([git_bin, "rev-list", "--parents", "-n", "1", m_oid], cwd=repo_dir, timeout=30)
                parts = out_p.decode("ascii", errors="ignore").strip().split()
                if rc_p != 0 or len(parts) != 3:
                    continue
                p1, p2 = parts[1], parts[2]
                g_rc, g_out, g_err, _, g_to = run_cmd(
                    [git_bin, "merge-tree", "--write-tree", "--no-messages", p1, p2],
                    cwd=repo_dir,
                    timeout=cmd_timeout,
                )
                r_rc, r_out, r_err, _, r_to = run_cmd(
                    [rgit_bin, "merge-tree", "--write-tree", "--no-messages", p1, p2],
                    cwd=repo_dir,
                    timeout=cmd_timeout,
                )
                g_tree = g_out.splitlines()[0].strip() if g_out.splitlines() else b""
                r_tree = r_out.splitlines()[0].strip() if r_out.splitlines() else b""
                if g_to or r_to:
                    if r_to and not g_to:
                        mt_fail += 1
                        record_bug(
                            "merge_tree",
                            "rgit_timeout",
                            r_rc,
                            g_rc,
                            r_out,
                            g_out,
                            r_err,
                            g_err,
                            sub_id=m_oid,
                            repro_cmd=f"rgit merge-tree --write-tree --no-messages {p1} {p2}",
                        )
                    else:
                        mt_timeout += 1
                elif g_rc != r_rc or g_tree != r_tree:
                    mt_fail += 1
                    reason = "exit_code_mismatch" if g_rc != r_rc else "tree_oid_mismatch"
                    record_bug(
                        "merge_tree",
                        reason,
                        r_rc,
                        g_rc,
                        r_out,
                        g_out,
                        r_err,
                        g_err,
                        sub_id=m_oid,
                        repro_cmd=f"rgit merge-tree --write-tree --no-messages {p1} {p2}",
                    )
                else:
                    mt_pass += 1
            if not merges:
                mt_status = "skip"
            elif mt_fail > 0:
                mt_status = "fail"
            elif mt_timeout > 0 and mt_pass == 0:
                mt_status = "timeout"
            else:
                mt_status = "pass"
            checks["merge_tree"] = {
                "status": mt_status,
                "sampled": len(merges),
                "passed": mt_pass,
                "failed": mt_fail,
                "timed_out": mt_timeout,
                "elapsed_sec": round(time.monotonic() - t_mt0, 3),
            }

        # 11b) Criss-cross merges (2-parent merges with >= 2 merge-bases)
        if want_check("crisscross_merge") and (window_shards == 1 or window_shard == 0):
            t_cc0 = time.monotonic()
            rc_cc_list, out_cc_list, _, _, _ = run_cmd(
                [git_bin, "rev-list", "--merges", "--min-parents=2", "--max-parents=2", "-n", "200", "HEAD"],
                cwd=repo_dir,
                timeout=60,
            )
            cc_candidates = [ln.strip() for ln in out_cc_list.decode("ascii", errors="ignore").splitlines() if ln.strip()]
            cc_sampled = 0
            cc_pass = 0
            cc_fail = 0
            cc_timeout = 0
            for m_oid in cc_candidates:
                if cc_sampled >= 5:
                    break
                rc_p, out_p, _, _, _ = run_cmd([git_bin, "rev-list", "--parents", "-n", "1", m_oid], cwd=repo_dir, timeout=30)
                parts = out_p.decode("ascii", errors="ignore").strip().split()
                if rc_p != 0 or len(parts) != 3:
                    continue
                p1, p2 = parts[1], parts[2]
                mb_rc, mb_out, _, _, _ = run_cmd([git_bin, "merge-base", "--all", p1, p2], cwd=repo_dir, timeout=30)
                bases = [ln.strip() for ln in mb_out.decode("ascii", errors="ignore").splitlines() if ln.strip()]
                if mb_rc != 0 or len(bases) < 2:
                    continue
                cc_sampled += 1
                rmb_rc, rmb_out, rmb_err, _, rmb_to = run_cmd([rgit_bin, "merge-base", "--all", p1, p2], cwd=repo_dir, timeout=cmd_timeout)
                if rmb_to or rmb_rc != mb_rc or rmb_out != mb_out:
                    cc_fail += 1
                    record_bug(
                        "crisscross_merge",
                        "merge_base_all_mismatch" if not rmb_to else "rgit_timeout",
                        rmb_rc,
                        mb_rc,
                        rmb_out,
                        mb_out,
                        rmb_err,
                        b"",
                        sub_id=m_oid,
                        repro_cmd=f"rgit merge-base --all {p1} {p2}",
                    )
                    continue
                g_rc, g_out, g_err, _, g_to = run_cmd([git_bin, "merge-tree", "--write-tree", "--no-messages", p1, p2], cwd=repo_dir, timeout=cmd_timeout)
                r_rc, r_out, r_err, _, r_to = run_cmd([rgit_bin, "merge-tree", "--write-tree", "--no-messages", p1, p2], cwd=repo_dir, timeout=cmd_timeout)
                g_tree = g_out.splitlines()[0].strip() if g_out.splitlines() else b""
                r_tree = r_out.splitlines()[0].strip() if r_out.splitlines() else b""
                if g_to or r_to:
                    if r_to and not g_to:
                        cc_fail += 1
                        record_bug("crisscross_merge", "rgit_timeout", r_rc, g_rc, r_out, g_out, r_err, g_err, sub_id=m_oid, repro_cmd=f"rgit merge-tree --write-tree --no-messages {p1} {p2}")
                    else:
                        cc_timeout += 1
                elif g_rc != r_rc or g_tree != r_tree:
                    cc_fail += 1
                    record_bug("crisscross_merge", "exit_code_mismatch" if g_rc != r_rc else "tree_oid_mismatch", r_rc, g_rc, r_out, g_out, r_err, g_err, sub_id=m_oid, repro_cmd=f"rgit merge-tree --write-tree --no-messages {p1} {p2}")
                else:
                    cc_pass += 1
            if cc_sampled == 0:
                cc_status = "skip"
            elif cc_fail > 0:
                cc_status = "fail"
            elif cc_timeout > 0 and cc_pass == 0:
                cc_status = "timeout"
            else:
                cc_status = "pass"
            checks["crisscross_merge"] = {
                "status": cc_status,
                "sampled": cc_sampled,
                "passed": cc_pass,
                "failed": cc_fail,
                "timed_out": cc_timeout,
                "elapsed_sec": round(time.monotonic() - t_cc0, 3),
            }

        # 11c) Octopus merges (>= 3 parents): show --cc and log -m --stat parity
        if want_check("octopus_merge") and (window_shards == 1 or window_shard == 0):
            t_oct0 = time.monotonic()
            rc_oct, out_oct, _, _, _ = run_cmd(
                [git_bin, "rev-list", "--merges", "--min-parents=3", "-n", "5", "HEAD"],
                cwd=repo_dir,
                timeout=60,
            )
            oct_oids = [ln.strip() for ln in out_oct.decode("ascii", errors="ignore").splitlines() if ln.strip()]
            oct_pass = 0
            oct_fail = 0
            oct_timeout = 0
            for o_oid in oct_oids:
                ok_this = True
                timed_out_this = False
                for sub_args in (
                    ["show", "--cc", "--no-color", "--format=%H %P", o_oid],
                    ["log", "-n", "1", "-m", "--stat", "--no-color", "--format=%H", o_oid],
                ):
                    g_rc, g_out, g_err, _, g_to = run_cmd([git_bin, *sub_args], cwd=repo_dir, timeout=cmd_timeout)
                    r_rc, r_out, r_err, _, r_to = run_cmd([rgit_bin, *sub_args], cwd=repo_dir, timeout=cmd_timeout)
                    if g_to or r_to:
                        if r_to and not g_to:
                            ok_this = False
                            record_bug("octopus_merge", "rgit_timeout", r_rc, g_rc, r_out, g_out, r_err, g_err, sub_id=o_oid, repro_cmd=f"rgit {' '.join(sub_args)}")
                        else:
                            timed_out_this = True
                    elif g_rc != r_rc or g_out != r_out:
                        ok_this = False
                        record_bug("octopus_merge", "exit_code_mismatch" if g_rc != r_rc else "stdout_mismatch", r_rc, g_rc, r_out, g_out, r_err, g_err, sub_id=o_oid, repro_cmd=f"rgit {' '.join(sub_args)}")
                if not ok_this:
                    oct_fail += 1
                elif timed_out_this:
                    oct_timeout += 1
                else:
                    oct_pass += 1
            if not oct_oids:
                oct_status = "skip"
            elif oct_fail > 0:
                oct_status = "fail"
            elif oct_timeout > 0 and oct_pass == 0:
                oct_status = "timeout"
            else:
                oct_status = "pass"
            checks["octopus_merge"] = {
                "status": oct_status,
                "sampled": len(oct_oids),
                "passed": oct_pass,
                "failed": oct_fail,
                "timed_out": oct_timeout,
                "elapsed_sec": round(time.monotonic() - t_oct0, 3),
            }

        # 12) Stratified multi-starting-point forward commit replay (`rgit apply --index` + `rgit commit`)
        if want_check("commit_replay"):
            t_rep0 = time.monotonic()
            rc_orig, out_orig, _, _, _ = run_cmd([git_bin, "rev-parse", "HEAD"], cwd=repo_dir, timeout=30)
            orig_head = out_orig.decode("ascii", errors="ignore").strip() if rc_orig == 0 and out_orig.strip() else "HEAD"

            if window_refs:
                all_window_specs: List[Tuple[str, str, int]] = [(ref, ref, 0) for ref in window_refs]
            else:
                rc_cnt, out_cnt, _, _, _ = run_cmd([git_bin, "rev-list", "--no-merges", "--count", orig_head], cwd=repo_dir, timeout=120)
                total_nonmerge = int(out_cnt.decode("ascii", errors="ignore").strip() or "0") if rc_cnt == 0 else 0
                if replay_windows <= 1 or total_nonmerge <= replay_commits * 2:
                    skip_offsets = [0]
                else:
                    step = max(replay_commits, (total_nonmerge - replay_commits) // replay_windows)
                    skip_offsets = sorted({min(i * step, max(0, total_nonmerge - replay_commits)) for i in range(replay_windows)})
                all_window_specs = [(f"skip={off}", orig_head, off) for off in skip_offsets]

            my_window_specs = [
                spec for idx, spec in enumerate(all_window_specs) if idx % window_shards == window_shard
            ]

            rep_attempted = 0
            rep_pass = 0
            rep_fail = 0
            rep_git_parity_noncanon = 0
            rep_git_also_failed = 0
            resumed_win_count = 0

            prior_map = completed_windows or {}
            pending_windows: List[Tuple[int, str, str, int]] = []
            for win_idx, (win_id, base_ref, skip_off) in enumerate(my_window_specs):
                if win_id in prior_map:
                    prev = prior_map[win_id]
                    rep_attempted += int(prev.get("attempted", 0))
                    rep_pass += int(prev.get("passed", 0))
                    rep_fail += int(prev.get("failed", 0))
                    rep_git_parity_noncanon += int(prev.get("git_parity_noncanonical", 0))
                    rep_git_also_failed += int(prev.get("git_also_failed", 0))
                    for old_evt in prev.get("bug_events") or []:
                        replayed_evt = dict(old_evt)
                        replayed_evt["run_id"] = run_id
                        with bugs_lock:
                            bugs.append(replayed_evt)
                        if streaming_bugs_path is not None:
                            lock = checkpoint_lock or bugs_lock
                            with lock:
                                with streaming_bugs_path.open("a", encoding="utf-8") as bf:
                                    bf.write(json.dumps(replayed_evt) + "\n")
                                    bf.flush()
                    resumed_win_count += 1
                else:
                    pending_windows.append((win_idx, win_id, base_ref, skip_off))

            def run_replay_window(win_idx: int, win_id: str, base_ref: str, skip_off: int, separate_clone: bool) -> Dict[str, Any]:
                t_w0 = time.monotonic()
                w_attempted = 0
                w_pass = 0
                w_fail = 0
                w_noncanon = 0
                w_git_also_failed = 0
                w_bug_events: List[Dict[str, Any]] = []
                w_repo_dir = repo_dir
                created_clone = False
                try:
                    if separate_clone and local_bare is not None:
                        w_repo_dir = work_dir / f"{safe_name}.__w{win_idx:03d}"
                        if w_repo_dir.exists():
                            shutil.rmtree(w_repo_dir, ignore_errors=True)
                        c_rc, _, c_err, _, c_to = run_cmd(
                            [git_bin, "clone", "--shared", "--no-checkout", "--quiet", str(local_bare), str(w_repo_dir)],
                            timeout=max(cmd_timeout, 300),
                        )
                        if c_rc != 0 or c_to:
                            record_bug(
                                "commit_replay_window_clone",
                                "window_clone_timeout" if c_to else "window_clone_failed",
                                c_rc,
                                0,
                                b"",
                                b"",
                                c_err,
                                b"",
                                sub_id=win_id,
                                repro_cmd=f"git clone --shared --no-checkout {local_bare} {w_repo_dir}",
                            )
                            return {
                                "window_id": win_id,
                                "attempted": 0,
                                "passed": 0,
                                "failed": 1,
                                "git_parity_noncanonical": 0,
                                "git_also_failed": 0,
                                "elapsed_sec": round(time.monotonic() - t_w0, 3),
                            }
                        created_clone = True

                    # Fast topological slice without `--reverse` in rev-list (avoids full-history walk),
                    # then reverse in Python for forward `(parent -> child)` chronological replay.
                    # Always query `base_ref` (captured orig_head or epoch tag) because previous windows mutate detached `HEAD`.
                    rev_list_cmd = [
                        git_bin,
                        "rev-list",
                        "--topo-order",
                        "--no-merges",
                    ]
                    if skip_off > 0:
                        rev_list_cmd.append(f"--skip={skip_off}")
                    rev_list_cmd.extend(
                        [
                            f"--max-count={replay_commits + 20}",
                            "--format=%H %P|%T",
                            base_ref,
                        ]
                    )
                    rc_rlist, out_rlist, _, _, _ = run_cmd(rev_list_cmd, cwd=w_repo_dir, timeout=180)
                    window_commits: List[Tuple[str, str, str]] = []
                    if rc_rlist == 0:
                        for line in out_rlist.decode("ascii", errors="ignore").splitlines():
                            if line.startswith("commit ") or "|" not in line:
                                continue
                            left, tree_oid = line.split("|", 1)
                            parts = left.strip().split()
                            if len(parts) == 2:
                                window_commits.append((parts[0], parts[1], tree_oid.strip()))
                    window_commits = window_commits[:replay_commits]
                    window_commits.reverse()
                    w_attempted = len(window_commits)

                    current_head = ""
                    for c_oid, p_oid, expected_tree in window_commits:
                        if current_head != p_oid:
                            run_cmd([git_bin, "checkout", "--detach", "--force", p_oid], cwd=w_repo_dir, timeout=cmd_timeout)
                            run_cmd([git_bin, "clean", "-fdx", "-q"], cwd=w_repo_dir, timeout=cmd_timeout)
                            current_head = p_oid

                        rc_d, patch_bytes, _, _, _ = run_cmd(
                            [git_bin, "diff", "--binary", "--full-index", p_oid, c_oid], cwd=w_repo_dir, timeout=cmd_timeout
                        )
                        if rc_d != 0:
                            current_head = ""
                            continue

                        rc_meta, meta_out, _, _, _ = run_cmd(
                            [git_bin, "show", "-s", "--date=raw", "--format=%an%x00%ae%x00%ad%x00%cn%x00%ce%x00%cd%x00%B", c_oid],
                            cwd=w_repo_dir,
                            timeout=30,
                        )
                        meta_parts = meta_out.split(b"\x00", 6)
                        if rc_meta != 0 or len(meta_parts) < 7:
                            current_head = ""
                            continue
                        commit_env = {
                            "GIT_AUTHOR_NAME": meta_parts[0].decode("utf-8", errors="replace") or "Author",
                            "GIT_AUTHOR_EMAIL": meta_parts[1].decode("utf-8", errors="replace") or "a@example.com",
                            "GIT_AUTHOR_DATE": meta_parts[2].decode("ascii", errors="ignore").strip() or "1700000000 +0000",
                            "GIT_COMMITTER_NAME": meta_parts[3].decode("utf-8", errors="replace") or "Committer",
                            "GIT_COMMITTER_EMAIL": meta_parts[4].decode("utf-8", errors="replace") or "c@example.com",
                            "GIT_COMMITTER_DATE": meta_parts[5].decode("ascii", errors="ignore").strip() or "1700000000 +0000",
                        }
                        commit_msg = meta_parts[6] if meta_parts[6].strip() else b"replay commit\n"

                        if patch_bytes:
                            ra_rc, ra_out, ra_err, _, ra_to = run_cmd(
                                [rgit_bin, "apply", "--index"],
                                cwd=w_repo_dir,
                                stdin_bytes=patch_bytes,
                                timeout=cmd_timeout,
                            )
                        else:
                            ra_rc, ra_out, ra_err, ra_to = 0, b"", b"", False

                        if ra_to or ra_rc != 0:
                            run_cmd([git_bin, "reset", "--hard", p_oid], cwd=w_repo_dir, timeout=cmd_timeout)
                            run_cmd([git_bin, "clean", "-fdx", "-q"], cwd=w_repo_dir, timeout=cmd_timeout)
                            ga_rc, ga_out, ga_err, _, _ = run_cmd(
                                [git_bin, "apply", "--index"],
                                cwd=w_repo_dir,
                                stdin_bytes=patch_bytes,
                                timeout=cmd_timeout,
                            )
                            if ga_rc == 0:
                                w_fail += 1
                                w_bug_events.append(
                                    record_bug(
                                        "commit_replay_apply",
                                        "rgit_apply_failed_git_succeeded" if not ra_to else "rgit_timeout",
                                        ra_rc,
                                        ga_rc,
                                        ra_out,
                                        ga_out,
                                        ra_err,
                                        ga_err,
                                        sub_id=c_oid,
                                        repro_cmd=f"git checkout -f {p_oid} && git diff --binary --full-index {p_oid} {c_oid} | rgit apply --index",
                                    )
                                )
                            else:
                                w_git_also_failed += 1
                            run_cmd([git_bin, "checkout", "--detach", "--force", c_oid], cwd=w_repo_dir, timeout=cmd_timeout)
                            run_cmd([git_bin, "clean", "-fdx", "-q"], cwd=w_repo_dir, timeout=cmd_timeout)
                            current_head = c_oid
                            continue

                        rc_rc, rc_out, rc_err, _, rc_to = run_cmd(
                            [rgit_bin, "commit", "--allow-empty", "-F", "-"],
                            cwd=w_repo_dir,
                            stdin_bytes=commit_msg,
                            env=commit_env,
                            timeout=cmd_timeout,
                        )
                        if rc_to or rc_rc != 0:
                            w_fail += 1
                            w_bug_events.append(
                                record_bug(
                                    "commit_replay_commit",
                                    "rgit_commit_failed" if not rc_to else "rgit_timeout",
                                    rc_rc,
                                    0,
                                    rc_out,
                                    b"",
                                    rc_err,
                                    b"",
                                    sub_id=c_oid,
                                    repro_cmd=f"rgit commit --allow-empty (replaying {c_oid})",
                                )
                            )
                            run_cmd([git_bin, "checkout", "--detach", "--force", c_oid], cwd=w_repo_dir, timeout=cmd_timeout)
                            run_cmd([git_bin, "clean", "-fdx", "-q"], cwd=w_repo_dir, timeout=cmd_timeout)
                            current_head = c_oid
                            continue

                        act_rc, act_out, act_err, _, act_to = run_cmd([git_bin, "rev-parse", "HEAD^{tree}"], cwd=w_repo_dir, timeout=30)
                        actual_tree = act_out.decode("ascii", errors="ignore").strip() if act_rc == 0 and not act_to else ""
                        if actual_tree and actual_tree == expected_tree:
                            w_pass += 1
                            current_head = c_oid
                        else:
                            diff_raw_out = b""
                            if actual_tree:
                                _, diff_raw_out, _, _, _ = run_cmd(
                                    [git_bin, "diff-tree", "-r", "--raw", expected_tree, actual_tree], cwd=w_repo_dir, timeout=60
                                )
                            run_cmd([git_bin, "reset", "--hard", p_oid], cwd=w_repo_dir, timeout=cmd_timeout)
                            run_cmd([git_bin, "clean", "-fdx", "-q"], cwd=w_repo_dir, timeout=cmd_timeout)
                            if patch_bytes:
                                ga_rc, _, _, _, _ = run_cmd(
                                    [git_bin, "apply", "--index"],
                                    cwd=w_repo_dir,
                                    stdin_bytes=patch_bytes,
                                    timeout=cmd_timeout,
                                )
                            else:
                                ga_rc = 0
                            gt_rc, gt_out, _, _, _ = run_cmd([git_bin, "write-tree"], cwd=w_repo_dir, timeout=60)
                            git_tree = gt_out.decode("ascii", errors="ignore").strip() if ga_rc == 0 and gt_rc == 0 else ""

                            if actual_tree and git_tree and git_tree == actual_tree:
                                w_noncanon += 1
                                w_pass += 1
                            else:
                                w_fail += 1
                                w_bug_events.append(
                                    record_bug(
                                        "commit_replay_tree",
                                        "head_tree_rev_parse_failed" if not actual_tree else "tree_mismatch_vs_git",
                                        act_rc,
                                        0,
                                        f"rgit_tree={actual_tree}\ndiff-tree:\n".encode() + diff_raw_out,
                                        f"expected_tree={expected_tree} git_apply_tree={git_tree}".encode(),
                                        rgit_err=act_err,
                                        repro_cmd=f"git checkout -f {p_oid} && git diff --binary --full-index {p_oid} {c_oid} | rgit apply --index && rgit commit",
                                        sub_id=c_oid,
                                    )
                                )
                            run_cmd([git_bin, "checkout", "--detach", "--force", c_oid], cwd=w_repo_dir, timeout=cmd_timeout)
                            run_cmd([git_bin, "clean", "-fdx", "-q"], cwd=w_repo_dir, timeout=cmd_timeout)
                            current_head = c_oid

                    # End-of-window integrity checkpoint (status parity after cumulative rgit commits)
                    if window_commits:
                        gs_rc, gs_out, _, _, gs_to = run_cmd([git_bin, "status", "--porcelain=v2"], cwd=w_repo_dir, timeout=60)
                        rs_rc, rs_out, rs_err, _, rs_to = run_cmd([rgit_bin, "status", "--porcelain=v2"], cwd=w_repo_dir, timeout=60)
                        if not gs_to and (rs_to or gs_rc != rs_rc or gs_out != rs_out):
                            w_fail += 1
                            w_bug_events.append(
                                record_bug(
                                    "commit_replay_checkpoint",
                                    "rgit_timeout" if rs_to else ("exit_code_mismatch" if gs_rc != rs_rc else "status_mismatch"),
                                    rs_rc,
                                    gs_rc,
                                    rs_out,
                                    gs_out,
                                    rs_err,
                                    b"",
                                    sub_id=win_id,
                                    repro_cmd="rgit status --porcelain=v2",
                                )
                            )

                    w_summary = {
                        "run_id": run_id,
                        "repo": report_slug,
                        "window_id": win_id,
                        "attempted": w_attempted,
                        "passed": w_pass,
                        "failed": w_fail,
                        "bugs": len(w_bug_events),
                        "bug_events": w_bug_events,
                        "git_parity_noncanonical": w_noncanon,
                        "git_also_failed": w_git_also_failed,
                        "elapsed_sec": round(time.monotonic() - t_w0, 3),
                        "ts": utc_now(),
                    }
                    if windows_checkpoint_path is not None:
                        lock = checkpoint_lock or bugs_lock
                        with lock:
                            with windows_checkpoint_path.open("a", encoding="utf-8") as wf:
                                wf.write(json.dumps(w_summary) + "\n")
                                wf.flush()
                    return w_summary
                finally:
                    if created_clone and w_repo_dir.exists():
                        shutil.rmtree(w_repo_dir, ignore_errors=True)

            use_parallel_windows = local_bare is not None and window_workers > 1 and len(pending_windows) > 1
            if use_parallel_windows:
                with concurrent.futures.ThreadPoolExecutor(max_workers=window_workers) as wpool:
                    wfuts = [
                        wpool.submit(run_replay_window, wi, wid, bref, soff, True)
                        for wi, wid, bref, soff in pending_windows
                    ]
                    for wf in concurrent.futures.as_completed(wfuts):
                        ws = wf.result()
                        rep_attempted += ws["attempted"]
                        rep_pass += ws["passed"]
                        rep_fail += ws["failed"]
                        rep_git_parity_noncanon += ws["git_parity_noncanonical"]
                        rep_git_also_failed += ws["git_also_failed"]
            else:
                for wi, wid, bref, soff in pending_windows:
                    ws = run_replay_window(wi, wid, bref, soff, False)
                    rep_attempted += ws["attempted"]
                    rep_pass += ws["passed"]
                    rep_fail += ws["failed"]
                    rep_git_parity_noncanon += ws["git_parity_noncanonical"]
                    rep_git_also_failed += ws["git_also_failed"]

            checks["commit_replay"] = {
                "status": "fail" if rep_fail > 0 else ("skip" if rep_attempted == 0 else "pass"),
                "windows": len(my_window_specs),
                "windows_resumed": resumed_win_count,
                "attempted": rep_attempted,
                "passed": rep_pass,
                "failed": rep_fail,
                "git_parity_noncanonical": rep_git_parity_noncanon,
                "git_also_failed": rep_git_also_failed,
                "elapsed_sec": round(time.monotonic() - t_rep0, 3),
            }

        overall_status = "fail" if bugs else "pass"
        return (
            {
                "run_id": run_id,
                "repo": report_slug,
                "category": category,
                "language": repo.get("language", ""),
                "size_mb_est": repo.get("size_mb_est", 0),
                "status": overall_status,
                "clone_sec": round(clone_sec, 3),
                "total_sec": round(time.monotonic() - t_repo_start, 3),
                "checks": checks,
                "bug_count": len(bugs),
                "ts": utc_now(),
            },
            bugs,
        )
    finally:
        if aux_dir.exists():
            shutil.rmtree(aux_dir, ignore_errors=True)
        if repo_dir.exists() and not (keep_failed_repos and bugs):
            shutil.rmtree(repo_dir, ignore_errors=True)


def main() -> int:
    parser = argparse.ArgumentParser(description="Run one shard of the rgit real-world corpus differential audit.")
    parser.add_argument(
        "--manifest",
        type=Path,
        default=Path(".agents/skills/rgit-corpus-audit/scripts/corpus_manifest.json"),
    )
    parser.add_argument("--shard", type=int, default=0, help="0-indexed shard ID")
    parser.add_argument("--num-shards", type=int, default=1, help="Total number of shards (1..10)")
    parser.add_argument("--workers", type=int, default=2, help="Parallel repos per sandbox (default 2)")
    parser.add_argument("--rgit", default=os.environ.get("RGIT_BIN", "/usr/local/bin/rgit"))
    parser.add_argument("--git", default=os.environ.get("GIT_BIN", "git"))
    parser.add_argument("--out-dir", type=Path, default=Path("/tmp/corpus-audit-out"))
    parser.add_argument("--work-dir", type=Path, default=Path("/tmp/corpus-audit-work"))
    parser.add_argument("--smoke-only", action="store_true", help="Only run repos marked smoke=true")
    parser.add_argument("--repos", default="", help="Optional comma-separated subset of repo slugs")
    parser.add_argument("--replay-commits", type=int, default=None, help="Non-merge commits to replay per window (default 50, --deep 150)")
    parser.add_argument("--replay-windows", type=int, default=None, help="Stratified historical starting points per repo (default 1, --deep 4)")
    parser.add_argument("--merge-samples", type=int, default=None, help="Recent 2-parent merges to test per repo (default 15, --deep 40)")
    parser.add_argument("--fuzz-cli-cases", type=int, default=None, help="Seeded CLI differential fuzz cases per repo (default 40, --deep 120, 0=off)")
    parser.add_argument("--fuzz-seed", type=int, default=42, help="Base seed for CLI differential fuzzer")
    parser.add_argument("--deep", action="store_true", help="Enable deep mode (4 replay windows x 150 commits, 40 merges, 120 CLI fuzz cases)")
    parser.add_argument("--local-bare", type=Path, default=None, help="Audit a pre-cloned local bare repo via `git clone --shared --no-checkout`")
    parser.add_argument("--repo-slug", default="", help="Display slug when using --local-bare (default: bare dir name)")
    parser.add_argument("--window-shard", type=int, default=0, help="0-indexed intra-repo window shard ID (for single mega-repo fan-out)")
    parser.add_argument("--window-shards", type=int, default=1, help="Total intra-repo window shards (splits replay windows & merges across sandboxes)")
    parser.add_argument("--window-refs", default="", help="Optional comma-separated epoch tags/refs to slice replay windows from instead of --skip offsets")
    parser.add_argument("--only-checks", default="", help="Optional comma-separated subset of check names to run (e.g. commit_replay,merge_tree)")
    parser.add_argument("--skip-read-checks", action="store_true", help="Skip read/storage/pack/archive/fuzzer checks (run only merges + commit replay)")
    parser.add_argument("--cmd-timeout", type=int, default=300, help="Per-command timeout in seconds")
    parser.add_argument("--resume", action="store_true", help="Skip repos/windows already checkpointed in shard JSONL")
    parser.add_argument("--keep-failed-repos", action="store_true", help="Keep repo dir on disk when bugs are found")
    parser.add_argument("--print-shards", action="store_true", help="Print shard assignment and exit")
    parser.add_argument("--allow-any-git-version", action="store_true", help="Local dry-run escape hatch only")
    args = parser.parse_args()

    if args.replay_commits is None:
        args.replay_commits = 150 if args.deep else 50
    if args.replay_windows is None:
        args.replay_windows = 4 if args.deep else 1
    if args.merge_samples is None:
        args.merge_samples = 40 if args.deep else 15
    if args.fuzz_cli_cases is None:
        args.fuzz_cli_cases = 120 if args.deep else 40

    if args.window_shards < 1 or args.window_shard < 0 or args.window_shard >= args.window_shards:
        print(f"ERROR: --window-shard {args.window_shard} out of range for --window-shards {args.window_shards}", file=sys.stderr)
        return 2

    window_refs = [r.strip() for r in args.window_refs.split(",") if r.strip()] if args.window_refs else None
    only_checks = {c.strip() for c in args.only_checks.split(",") if c.strip()} if args.only_checks else None

    if args.local_bare is not None:
        if not args.local_bare.exists():
            print(f"ERROR: --local-bare path not found: {args.local_bare}", file=sys.stderr)
            return 2
        slug = args.repo_slug.strip() or args.local_bare.name.removesuffix(".git")
        repos = [
            {
                "slug": slug,
                "url": str(args.local_bare),
                "category": "mega_repo",
                "language": "C",
                "size_mb_est": 0,
            }
        ]
        shards = [repos]
        effective_shard = args.window_shard if args.window_shards > 1 else args.shard
        effective_num_shards = args.window_shards if args.window_shards > 1 else args.num_shards
        assigned_repos = repos
    else:
        if not args.manifest.exists():
            print(f"ERROR: manifest not found: {args.manifest}", file=sys.stderr)
            return 2
        manifest = json.loads(args.manifest.read_text(encoding="utf-8"))
        repos = manifest["repos"]

        if args.smoke_only:
            repos = [r for r in repos if r.get("smoke")]
        if args.repos:
            wanted = {s.strip() for s in args.repos.split(",") if s.strip()}
            repos = [r for r in repos if r["slug"] in wanted]

        if args.shard < 0 or args.shard >= args.num_shards:
            print(f"ERROR: --shard {args.shard} out of range for --num-shards {args.num_shards}", file=sys.stderr)
            return 2

        shards = assign_shards(repos, args.num_shards)
        effective_shard = args.shard
        effective_num_shards = args.num_shards
        assigned_repos = shards[args.shard]

    if args.print_shards:
        for idx, bucket in enumerate(shards):
            total_mb = sum(int(r.get("size_mb_est", 0)) for r in bucket)
            print(f"Shard {idx:02d}: {len(bucket):2d} repos, ~{total_mb:5d} MB  ({', '.join(r['slug'] for r in bucket)})")
        return 0

    git_ver, rgit_ver = verify_toolchains(args.git, args.rgit, args.allow_any_git_version)

    args.out_dir.mkdir(parents=True, exist_ok=True)
    args.work_dir.mkdir(parents=True, exist_ok=True)

    results_path = args.out_dir / f"shard_{effective_shard:02d}_results.jsonl"
    bugs_path = args.out_dir / f"shard_{effective_shard:02d}_bugs.jsonl"
    windows_path = args.out_dir / f"shard_{effective_shard:02d}_windows.jsonl"
    meta_path = args.out_dir / f"shard_{effective_shard:02d}_meta.json"

    completed_slugs = set()
    if args.resume and results_path.exists():
        for line in results_path.read_text(encoding="utf-8").splitlines():
            if not line.strip():
                continue
            try:
                completed_slugs.add(json.loads(line)["repo"])
            except Exception:
                pass

    completed_windows_by_repo: Dict[str, Dict[str, Dict[str, Any]]] = {}
    if args.resume and windows_path.exists():
        for line in windows_path.read_text(encoding="utf-8").splitlines():
            if not line.strip():
                continue
            try:
                rec = json.loads(line)
                completed_windows_by_repo.setdefault(rec["repo"], {})[rec["window_id"]] = rec
            except Exception:
                pass

    def repo_report_slug(r: Dict[str, Any]) -> str:
        s = r["slug"]
        return f"{s}#w{args.window_shard:02d}/{args.window_shards:02d}" if args.window_shards > 1 else s

    my_repos = [r for r in assigned_repos if repo_report_slug(r) not in completed_slugs]
    meta = {
        "shard": effective_shard,
        "num_shards": effective_num_shards,
        "window_shard": args.window_shard,
        "window_shards": args.window_shards,
        "local_bare": str(args.local_bare) if args.local_bare else None,
        "workers": args.workers,
        "git_version": git_ver,
        "rgit_version": rgit_ver,
        "hostname": socket.gethostname(),
        "platform": platform.platform(),
        "deep_mode": args.deep,
        "replay_commits": args.replay_commits,
        "replay_windows": args.replay_windows,
        "merge_samples": args.merge_samples,
        "fuzz_cli_cases": args.fuzz_cli_cases,
        "fuzz_seed": args.fuzz_seed,
        "skip_read_checks": args.skip_read_checks,
        "only_checks": sorted(only_checks) if only_checks else None,
        "assigned_repos": len(assigned_repos),
        "skipped_resumed": len(completed_slugs),
        "started_at": utc_now(),
        "finished_at": None,
    }
    meta_path.write_text(json.dumps(meta, indent=2) + "\n", encoding="utf-8")

    print(
        f"[shard {effective_shard:02d}/{effective_num_shards}] git={git_ver!r} rgit={rgit_ver!r} "
        f"repos={len(my_repos)} (resumed={len(completed_slugs)}) workers={args.workers}",
        flush=True,
    )

    write_lock = threading.Lock()
    done_count = 0
    total_bugs = 0

    def run_one(repo_entry: Dict[str, Any]) -> None:
        nonlocal done_count, total_bugs
        r_slug = repo_report_slug(repo_entry)
        res, repo_bugs = audit_repo(
            repo=repo_entry,
            git_bin=args.git,
            rgit_bin=args.rgit,
            work_dir=args.work_dir,
            replay_commits=args.replay_commits,
            replay_windows=args.replay_windows,
            merge_samples=args.merge_samples,
            fuzz_cli_cases=args.fuzz_cli_cases,
            fuzz_seed=args.fuzz_seed,
            cmd_timeout=args.cmd_timeout,
            keep_failed_repos=args.keep_failed_repos,
            local_bare=args.local_bare,
            window_shard=args.window_shard,
            window_shards=args.window_shards,
            window_refs=window_refs,
            window_workers=args.workers if args.local_bare is not None else 1,
            only_checks=only_checks,
            skip_read_checks=args.skip_read_checks,
            windows_checkpoint_path=windows_path,
            completed_windows=completed_windows_by_repo.get(r_slug),
            checkpoint_lock=write_lock,
            streaming_bugs_path=bugs_path,
        )
        with write_lock:
            with results_path.open("a", encoding="utf-8") as rf:
                rf.write(json.dumps(res) + "\n")
                rf.flush()
            done_count += 1
            total_bugs += res["bug_count"]
            print(
                f"[shard {effective_shard:02d}] ({done_count}/{len(my_repos)}) {res['repo']} "
                f"status={res['status']} bugs={res['bug_count']} time={res['total_sec']}s",
                flush=True,
            )

    repo_pool_workers = 1 if args.local_bare is not None else args.workers
    with concurrent.futures.ThreadPoolExecutor(max_workers=repo_pool_workers) as pool:
        futs = [pool.submit(run_one, r) for r in my_repos]
        for f in concurrent.futures.as_completed(futs):
            f.result()

    meta["finished_at"] = utc_now()
    meta["total_bugs"] = total_bugs
    meta_path.write_text(json.dumps(meta, indent=2) + "\n", encoding="utf-8")
    print(f"[shard {effective_shard:02d}] DONE. repos={done_count} bugs={total_bugs}", flush=True)
    return 0


if __name__ == "__main__":
    sys.exit(main())
