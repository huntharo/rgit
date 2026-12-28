#!/usr/bin/env python3
"""
Seeded CLI Differential Argument Fuzzer for `rgit` vs `git version 2.56.1`.

Exercises read-only `rgit` subcommands against a real Git repository using both:
  1. Valid / tricky boundary arguments (reversed ranges, zero counts, edge abbrev
     lengths, valid SHAs/tags, pathspecs with `--`, empty-result queries) —
     verifying `rgit` does NOT reject valid parameters that `git 2.56.1` accepts
     and matches stdout + exit code.
  2. Invalid / adversarial arguments (bogus SHAs, negative counts/offsets,
     64-bit integer overflows, unknown/conflicting flags, empty strings, huge
     `HEAD~N`, malformed formats) — verifying `rgit`:
       - NEVER crashes, panics (`rc == 101`, `panicked at`), or dies by signal (`rc < 0`);
       - NEVER hangs (strict per-case timeout) or spews runaway output (strict
         streaming byte cap so it cannot fill a disk with error logs);
       - Exits non-zero cleanly when `git 2.56.1` exits non-zero.

Can run standalone against any local Git repo or be imported by `corpus_audit_shard.py`.
"""

from __future__ import annotations

import argparse
import json
import os
import random
import shlex
import subprocess
import sys
import threading
import time
from pathlib import Path
from typing import Any, Dict, List, Optional, Tuple

BASE_ENV_OVERRIDES = {
    "GIT_TERMINAL_PROMPT": "0",
    "LC_ALL": "C",
    "GIT_PAGER": "cat",
    "PAGER": "cat",
    "NO_COLOR": "1",
    "GIT_CONFIG_NOSYSTEM": "1",
}

DEFAULT_MAX_OUTPUT_BYTES = 2 * 1024 * 1024  # 2 MiB hard cap per stream
DEFAULT_CASE_TIMEOUT = 15  # seconds


def _make_env() -> Dict[str, str]:
    env = os.environ.copy()
    env.update(BASE_ENV_OVERRIDES)
    return env


def run_bounded(
    argv: List[str],
    cwd: Path,
    timeout: int = DEFAULT_CASE_TIMEOUT,
    max_output_bytes: int = DEFAULT_MAX_OUTPUT_BYTES,
) -> Dict[str, Any]:
    """Run a command with strict timeout and streaming byte cap on stdout & stderr."""
    t0 = time.monotonic()
    proc = subprocess.Popen(
        argv,
        cwd=str(cwd),
        stdin=subprocess.DEVNULL,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        env=_make_env(),
    )

    out_buf = bytearray()
    err_buf = bytearray()
    overflowed = {"stdout": False, "stderr": False}
    overflow_event = threading.Event()

    def _drain(stream, buf: bytearray, key: str) -> None:
        try:
            while True:
                chunk = stream.read(16384)
                if not chunk:
                    break
                if len(buf) < max_output_bytes:
                    take = max_output_bytes - len(buf)
                    buf.extend(chunk[:take])
                    if len(chunk) > take:
                        overflowed[key] = True
                        overflow_event.set()
                        break
                else:
                    overflowed[key] = True
                    overflow_event.set()
                    break
        except Exception:
            pass
        finally:
            try:
                stream.close()
            except Exception:
                pass

    t_out = threading.Thread(target=_drain, args=(proc.stdout, out_buf, "stdout"), daemon=True)
    t_err = threading.Thread(target=_drain, args=(proc.stderr, err_buf, "stderr"), daemon=True)
    t_out.start()
    t_err.start()

    timed_out = False
    deadline = t0 + timeout
    while proc.poll() is None:
        if overflow_event.is_set():
            proc.kill()
            break
        remaining = deadline - time.monotonic()
        if remaining <= 0:
            timed_out = True
            proc.kill()
            break
        time.sleep(min(0.05, remaining))

    try:
        proc.wait(timeout=5)
    except subprocess.TimeoutExpired:
        proc.kill()
        proc.wait()

    t_out.join(timeout=2)
    t_err.join(timeout=2)

    return {
        "rc": proc.returncode if proc.returncode is not None else -9,
        "stdout": bytes(out_buf),
        "stderr": bytes(err_buf),
        "elapsed_sec": round(time.monotonic() - t0, 3),
        "timed_out": timed_out,
        "stdout_overflow": overflowed["stdout"],
        "stderr_overflow": overflowed["stderr"],
    }


def _discover_repo_context(git_bin: str, repo_dir: Path) -> Dict[str, Any]:
    """Gather real SHAs, a tracked file, and a ref name from the target repo."""
    ctx: Dict[str, Any] = {
        "head": "HEAD",
        "parent": None,
        "older": None,
        "sample_file": None,
        "sample_tag": None,
    }
    r = run_bounded([git_bin, "rev-list", "-n", "10", "HEAD"], repo_dir, timeout=15)
    if r["rc"] == 0:
        oids = [ln.strip() for ln in r["stdout"].decode("ascii", errors="ignore").splitlines() if ln.strip()]
        if oids:
            ctx["head"] = oids[0]
        if len(oids) >= 2:
            ctx["parent"] = oids[1]
        if len(oids) >= 5:
            ctx["older"] = oids[4]
        elif len(oids) >= 2:
            ctx["older"] = oids[-1]

    r_f = run_bounded([git_bin, "ls-files"], repo_dir, timeout=15)
    if r_f["rc"] == 0:
        for line in r_f["stdout"].decode("utf-8", errors="ignore").splitlines():
            p = line.strip()
            if p and (repo_dir / p).is_file() and not (repo_dir / p).is_symlink():
                try:
                    if 0 < (repo_dir / p).stat().st_size <= 64_000:
                        ctx["sample_file"] = p
                        break
                except OSError:
                    pass

    r_t = run_bounded([git_bin, "tag", "-l"], repo_dir, timeout=15)
    if r_t["rc"] == 0:
        tags = [ln.strip() for ln in r_t["stdout"].decode("utf-8", errors="ignore").splitlines() if ln.strip()]
        if tags:
            ctx["sample_tag"] = tags[0]
    return ctx


def build_fuzz_cases(ctx: Dict[str, Any], seed: int, max_cases: int) -> List[Tuple[str, List[str]]]:
    """Build deterministic (kind, argv) fuzz cases covering valid edge cases and adversarial inputs."""
    head = ctx["head"]
    parent = ctx["parent"] or "HEAD"
    older = ctx["older"] or parent
    sfile = ctx["sample_file"]
    stag = ctx["sample_tag"]

    bogus_sha = "deadbeefdeadbeefdeadbeefdeadbeefdeadbeef"
    zero_sha = "0000000000000000000000000000000000000000"
    short_bogus = "1234567"

    # 1. Valid / tricky boundary cases (must NOT be rejected when git 2.56.1 accepts them)
    valid_cases: List[Tuple[str, List[str]]] = [
        ("valid_boundary", ["rev-parse", "--verify", "HEAD"]),
        ("valid_boundary", ["rev-parse", "--verify", "HEAD~0"]),
        ("valid_boundary", ["rev-parse", "--verify", f"{head}^0"]),
        ("valid_boundary", ["rev-parse", "--short=4", "HEAD"]),
        ("valid_boundary", ["rev-parse", "--short=40", "HEAD"]),
        ("valid_boundary", ["rev-list", "--max-count=0", "HEAD"]),
        ("valid_boundary", ["rev-list", "-n", "1", "HEAD"]),
        ("valid_boundary", ["rev-list", "--count", f"{head}..{older}"]),  # reversed range -> 0
        ("valid_boundary", ["rev-list", "--count", f"{older}..{head}"]),
        ("valid_boundary", ["log", "-n", "0", "--oneline"]),
        ("valid_boundary", ["log", "-n", "3", "--format=%H %s", f"{head}..{head}"]),
        ("valid_boundary", ["diff", "--stat", "--no-color", head, head]),
        ("valid_boundary", ["diff", "--name-only", older, head]),
        ("valid_boundary", ["diff", "--name-only", head, older]),  # reversed diff
        ("valid_boundary", ["diff", "--quiet", head, head]),
        ("valid_boundary", ["status", "--porcelain=v2", "--untracked-files=no"]),
        ("valid_boundary", ["status", "--porcelain=v1", "--", "nonexistent-path-xyz-12345"]),
        ("valid_boundary", ["ls-tree", "--name-only", "HEAD"]),
        ("valid_boundary", ["ls-tree", "--abbrev=7", "HEAD"]),
        ("valid_boundary", ["ls-files", "--", "nonexistent-path-xyz-12345"]),
        ("valid_boundary", ["for-each-ref", "--count=0"]),
        ("valid_boundary", ["for-each-ref", "--count=5", "--format=%(refname) %(objectname)"]),
        ("valid_boundary", ["show-ref", "--heads"]),
        ("valid_boundary", ["cat-file", "-t", head]),
        ("valid_boundary", ["cat-file", "-s", head]),
        ("valid_boundary", ["merge-base", head, older]),
        ("valid_boundary", ["merge-base", older, head]),
        ("valid_boundary", ["merge-base", "--is-ancestor", older, head]),
        ("valid_boundary", ["merge-base", "--is-ancestor", head, older]),
        ("valid_boundary", ["describe", "--always", "--abbrev=4", head]),
        ("valid_boundary", ["describe", "--always", "--abbrev=40", head]),
        ("valid_boundary", ["show", "--no-patch", "--format=%H", head]),
    ]
    if sfile:
        valid_cases.extend([
            ("valid_boundary", ["log", "-n", "2", "--oneline", "--", sfile]),
            ("valid_boundary", ["blame", "--porcelain", "-L", "1,1", "HEAD", "--", sfile]),
            ("valid_boundary", ["ls-tree", "HEAD", "--", sfile]),
        ])
    if stag:
        valid_cases.append(("valid_boundary", ["rev-parse", "--verify", f"refs/tags/{stag}^{{commit}}"]))

    # 2. Invalid / adversarial cases (must fail closed cleanly, no crash/panic/hang/log-flood)
    invalid_cases: List[Tuple[str, List[str]]] = [
        ("invalid_sha", ["rev-parse", "--verify", bogus_sha]),
        ("invalid_sha", ["rev-parse", "--verify", zero_sha]),
        ("invalid_sha", ["rev-parse", "--verify", "zzzzzzzz"]),
        ("invalid_sha", ["cat-file", "-t", bogus_sha]),
        ("invalid_sha", ["cat-file", "-p", zero_sha]),
        ("invalid_sha", ["show", bogus_sha]),
        ("invalid_sha", ["log", "-n", "1", bogus_sha]),
        ("invalid_sha", ["diff", bogus_sha, head]),
        ("invalid_sha", ["diff", head, zero_sha]),
        ("invalid_sha", ["ls-tree", bogus_sha]),
        ("invalid_sha", ["merge-base", bogus_sha, head]),
        ("invalid_sha", ["merge-tree", "--write-tree", bogus_sha, head]),
        ("invalid_sha", ["describe", bogus_sha]),
        ("invalid_sha", ["archive", "--format=tar", bogus_sha]),
        ("negative_num", ["log", "-n", "-1"]),
        ("negative_num", ["log", "--max-count=-5"]),
        ("negative_num", ["log", "--skip=-3"]),
        ("negative_num", ["rev-list", "-n", "-1", "HEAD"]),
        ("negative_num", ["rev-list", "--skip=-10", "HEAD"]),
        ("negative_num", ["rev-parse", "--short=-1", "HEAD"]),
        ("negative_num", ["describe", "--always", "--abbrev=-1"]),
        ("negative_num", ["for-each-ref", "--count=-1"]),
        ("overflow_num", ["log", "-n", "99999999999999999999999999"]),
        ("overflow_num", ["rev-list", "--skip=99999999999999999999999999", "HEAD"]),
        ("overflow_num", ["rev-parse", "--short=9999999", "HEAD"]),
        ("overflow_num", ["rev-parse", "--verify", "HEAD~999999999"]),
        ("overflow_num", ["describe", "--always", "--abbrev=999999"]),
        ("unknown_flag", ["log", "--definitely-not-a-real-flag"]),
        ("unknown_flag", ["diff", "--not-a-flag", head]),
        ("unknown_flag", ["status", "--porcelain=v99"]),
        ("unknown_flag", ["status", "--long", "-z"]),
        ("unknown_flag", ["rev-list", "--totally-bogus-opt", "HEAD"]),
        ("unknown_flag", ["for-each-ref", "--sort=not-a-valid-sort-key"]),
        ("unknown_flag", ["describe", "--not-a-flag"]),
        ("unknown_flag", ["blame", "--not-a-flag", "HEAD"]),
        ("unknown_flag", ["archive", "--format=not-a-format", "HEAD"]),
        ("unknown_flag", ["cat-file", "-t", "-s", head]),
        ("unknown_flag", ["commit-graph", "verify", "--not-a-flag"]),
        ("unknown_flag", ["verify-pack", "/nonexistent/path/to/pack-0000.idx"]),
        ("weird_args", ["rev-parse", "--verify", ""]),
        ("weird_args", ["log", "-n", "abc"]),
        ("weird_args", ["log", "--date=not-a-real-date-format", "-n", "1"]),
        ("weird_args", ["diff", f"{short_bogus}..{bogus_sha}"]),
        ("weird_args", ["merge-tree", "--write-tree", head]),  # missing second arg
        ("weird_args", ["cat-file", "bogustype", head]),
        ("weird_args", ["ls-tree", "HEAD", "--", "../outside-repo-escape"]),
        ("weird_args", ["blame", "HEAD", "--", "nonexistent-file-xyz-9999"]),
        ("weird_args", ["show", f"HEAD:nonexistent-file-xyz-9999"]),
    ]
    if sfile:
        invalid_cases.extend([
            ("negative_num", ["blame", "-L", "-5,1", "HEAD", "--", sfile]),
            ("weird_args", ["blame", "-L", "999999,999999", "HEAD", "--", sfile]),
            ("weird_args", ["blame", "-L", "5,1", "HEAD", "--", sfile]),  # backwards line range
        ])

    # 3. Deterministic randomized mutations (flag permutations, arg swaps, garbage tokens)
    rng = random.Random(seed)
    mut_cmds = ["log", "rev-list", "diff", "status", "rev-parse", "ls-tree", "show", "describe", "cat-file"]
    mut_tokens = [
        "-n", "-1", "0", "99999999999999999999", "--", "", "-", "---",
        "--bogus", "--abbrev=-2", "--skip=-1", bogus_sha, zero_sha,
        "HEAD~999999", f"{head}..{older}", f"{older}..{head}", "..", "...",
        "HEAD^99", "--format=%(", "--format=%%", "nonexistent/path",
    ]
    random_cases: List[Tuple[str, List[str]]] = []
    for _ in range(max(0, max_cases)):
        cmd = rng.choice(mut_cmds)
        k = rng.randint(1, 4)
        argv = [cmd] + [rng.choice(mut_tokens) for _ in range(k)]
        random_cases.append(("random_fuzz", argv))

    # Combine: always include a balanced slice of valid_cases + invalid_cases + random_cases
    rng.shuffle(valid_cases)
    rng.shuffle(invalid_cases)
    if max_cases <= 0:
        return []
    n_valid = min(len(valid_cases), max(1, max_cases // 3))
    n_invalid = min(len(invalid_cases), max(1, max_cases // 2))
    n_rand = max(0, max_cases - n_valid - n_invalid)
    return valid_cases[:n_valid] + invalid_cases[:n_invalid] + random_cases[:n_rand]


def _is_crash_or_panic(res: Dict[str, Any]) -> Optional[str]:
    if res["rc"] < 0 and not res["timed_out"] and not res["stdout_overflow"] and not res["stderr_overflow"]:
        return f"killed_by_signal_{-res['rc']}"
    if res["rc"] == 101:
        return "rust_panic_exit_101"
    stderr_lower = res["stderr"].lower()
    if b"panicked at" in stderr_lower or b"stack backtrace:" in stderr_lower:
        return "rust_panic_in_stderr"
    return None


def fuzz_repo_cli(
    git_bin: str,
    rgit_bin: str,
    repo_dir: Path,
    seed: int = 42,
    max_cases: int = 40,
    timeout: int = DEFAULT_CASE_TIMEOUT,
    max_output_bytes: int = DEFAULT_MAX_OUTPUT_BYTES,
) -> Tuple[Dict[str, Any], List[Dict[str, Any]]]:
    """Run seeded CLI differential fuzzing against `repo_dir`. Returns (stats, bugs)."""
    t0 = time.monotonic()
    ctx = _discover_repo_context(git_bin, repo_dir)
    cases = build_fuzz_cases(ctx, seed=seed, max_cases=max_cases)

    passed = 0
    failed = 0
    timed_out = 0
    bugs: List[Dict[str, Any]] = []

    for kind, argv in cases:
        g = run_bounded([git_bin, *argv], repo_dir, timeout=timeout, max_output_bytes=max_output_bytes)
        r = run_bounded([rgit_bin, *argv], repo_dir, timeout=timeout, max_output_bytes=max_output_bytes)

        repro = "rgit " + " ".join(shlex.quote(a) for a in argv)
        crash = _is_crash_or_panic(r)
        bug_reason: Optional[str] = None

        if crash:
            bug_reason = crash
        elif (r["stdout_overflow"] or r["stderr_overflow"]) and not (g["stdout_overflow"] or g["stderr_overflow"]):
            bug_reason = "rgit_runaway_output"
        elif r["timed_out"] and not g["timed_out"]:
            bug_reason = "rgit_timeout"
        elif g["timed_out"] or g["stdout_overflow"] or g["stderr_overflow"]:
            timed_out += 1
            continue
        elif g["rc"] == 0:
            # Valid command that C Git accepted: rgit must accept and match stdout
            if r["rc"] != 0:
                bug_reason = "rgit_rejected_valid_args"
            elif r["stdout"] != g["stdout"]:
                bug_reason = "valid_args_stdout_mismatch"
        else:
            # Invalid/error command in C Git: rgit must fail closed (non-zero) cleanly
            if r["rc"] == 0:
                bug_reason = "rgit_accepted_invalid_args"

        if bug_reason:
            failed += 1
            bugs.append(
                {
                    "kind": kind,
                    "argv": argv,
                    "reason": bug_reason,
                    "rgit_rc": r["rc"],
                    "git_rc": g["rc"],
                    "rgit_out": r["stdout"][:600],
                    "git_out": g["stdout"][:600],
                    "rgit_err": r["stderr"][:600],
                    "git_err": g["stderr"][:600],
                    "repro_cmd": repro,
                }
            )
        else:
            passed += 1

    stats = {
        "status": "skip" if not cases else ("fail" if failed > 0 else ("timeout" if timed_out > 0 and passed == 0 else "pass")),
        "seed": seed,
        "cases": len(cases),
        "passed": passed,
        "failed": failed,
        "timed_out": timed_out,
        "elapsed_sec": round(time.monotonic() - t0, 3),
    }
    return stats, bugs


def main() -> int:
    parser = argparse.ArgumentParser(description="Seeded CLI differential argument fuzzer (rgit vs git 2.56.1).")
    parser.add_argument("--repo", type=Path, required=True, help="Path to a Git repository")
    parser.add_argument("--rgit", default=os.environ.get("RGIT_BIN", "/usr/local/bin/rgit"))
    parser.add_argument("--git", default=os.environ.get("GIT_BIN", "git"))
    parser.add_argument("--seed", type=int, default=42)
    parser.add_argument("--cases", type=int, default=60)
    parser.add_argument("--timeout", type=int, default=DEFAULT_CASE_TIMEOUT)
    parser.add_argument("--max-output-bytes", type=int, default=DEFAULT_MAX_OUTPUT_BYTES)
    parser.add_argument("--json", action="store_true", help="Emit JSON summary")
    args = parser.parse_args()

    stats, bugs = fuzz_repo_cli(
        git_bin=args.git,
        rgit_bin=args.rgit,
        repo_dir=args.repo,
        seed=args.seed,
        max_cases=args.cases,
        timeout=args.timeout,
        max_output_bytes=args.max_output_bytes,
    )
    if args.json:
        printable_bugs = [
            {
                **{k: v for k, v in b.items() if not isinstance(v, bytes)},
                "rgit_out": b["rgit_out"].decode("utf-8", errors="replace"),
                "git_out": b["git_out"].decode("utf-8", errors="replace"),
                "rgit_err": b["rgit_err"].decode("utf-8", errors="replace"),
                "git_err": b["git_err"].decode("utf-8", errors="replace"),
            }
            for b in bugs
        ]
        print(json.dumps({"stats": stats, "bugs": printable_bugs}, indent=2))
    else:
        print(
            f"CLI diff fuzz (seed={stats['seed']}): {stats['passed']}/{stats['cases']} passed, "
            f"{stats['failed']} failed, {stats['timed_out']} timed_out ({stats['elapsed_sec']}s)"
        )
        for b in bugs:
            print(f"  FAIL [{b['kind']}] {b['reason']} (rgit={b['rgit_rc']} git={b['git_rc']}): {b['repro_cmd']}")
    return 0 if stats["failed"] == 0 else 1


if __name__ == "__main__":
    sys.exit(main())
