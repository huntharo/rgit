#!/usr/bin/env python3
"""Interleave the upstream matrix and daily cases on disposable full Linux clones.

See docs/benchmarks/README.md for the three invocations and output schema.
"""

import argparse
import hashlib
import json
import os
import platform
import re
import shlex
import shutil
import statistics
import sys
import tempfile
import time
from dataclasses import replace
from pathlib import Path

import bench_upstream_perf_matrix as matrix

PAIR = matrix.run_bench_case
MEASURE = matrix.measure_command
TOOLS = ("git", "rgit")
HOT = {
    "gitoxide": "Cargo.toml",
    "git": "Makefile",
    "go": "src/runtime/proc.go",
    "vscode": "package.json",
    "rust": "Cargo.lock",
    "linux": "init/main.c",
}


def git(repo, *args, **kw):
    return matrix.run_setup(["git", "-C", str(repo), *map(str, args)], **kw).stdout


def digest(data):
    return hashlib.sha256(data).hexdigest()


def measure(argv, **kw):
    # A direct fork inherits the Python driver's high-water RSS before exec.
    # Have GNU time wait4 the actual command from a small, constant parent.
    with tempfile.NamedTemporaryFile() as rss:
        obs = MEASURE(["/usr/bin/time", "-q", "-f", "%M", "-o", rss.name, *argv], **kw)
        value = rss.read().strip()
        if not obs["timed_out"]:
            obs["peak_rss_mib"] = round(int(value) / 1024, 3)
        return obs


def state(case, path):
    """Canonical state as read by the reference implementation, outside timing."""
    name = case.case_id
    if "bundle" in name:
        return git(path, "bundle", "list-heads", "range.bundle")
    if "clone" in name:
        return git(path / ("result" if name.startswith("mega") else "dst"), "rev-parse", "HEAD")
    if "push" in name:
        path = path.parent / "remote.git"
    if name in ("fetch", "push"):
        git(path, "cat-file", "-e", "refs/heads/ledger:ledger-new.txt")
    if "scalar" in name:
        return git(path, "config", "--local", "--list")
    if "commit_graph" in name:
        git(path, "commit-graph", "verify")
        return (path / "objects/info/commit-graph").read_bytes()
    if "midx" in name:
        git(path, "multi-pack-index", "verify")
    if "index_pack" in name or "repack" in name:
        return git(path, "cat-file", "--batch-all-objects", "--batch-check")
    if any(k in name for k in ("push", "fetch", "ref", "p1400", "import", "midx")):
        return git(path, "for-each-ref", "--format=%(refname) %(objectname)")
    return git(path, "rev-parse", "HEAD") + git(path, "ls-files", "-s", "-t") + git(path, "status", "--porcelain")


def interleaved(case, **opts):
    """Use the upstream harness for one Git/rgit pair at a time, including setup and checks."""
    hashes = []
    original = case
    command = case.description

    def args(binary, path):
        nonlocal command
        argv = original.build_args(binary, path)
        if binary == opts["git_bin"] and original.upstream != "oss":
            tokens = list(map(str, argv[1:]))
            if tokens[:2] == ["-C", str(path)]:
                del tokens[:2]
            if len(tokens) <= 30 and tokens[:1] != ["-c"]:
                command = shlex.join(tokens).replace(str(opts["scratch_root"]), "$SCRATCH")
                command = re.sub(r"\$SCRATCH/pm-[^ /]+", "$TRIAL", command)
                if "scalar" in case.case_id:
                    command = "scalar " + command
        return argv

    def verify(path):
        if original.verify_trial and not original.verify_trial(path):
            return False
        try:
            if private:
                data = git(path, "ls-files", "-s", env=private)
            else:
                data = state(original, path)
            hashes.append(digest(data))
            return True
        except (OSError, RuntimeError) as exc:
            print("state check failed", exc, flush=True)
            return False

    private = {}

    def prepare(tmp):
        prepared = original.prepare_trial(tmp)
        if isinstance(prepared, tuple):
            private.update(prepared[1])
        return prepared

    check_state = case.mutating and "merge_tree" not in case.case_id
    case = replace(
        case,
        build_args=args,
        hash_stdout=True,
        check_stdout_parity=True,
        prepare_trial=prepare if case.prepare_trial else None,
        verify_trial=verify if check_state else case.verify_trial,
    )
    opts.update(samples=1, warmup=0)
    print(matrix.utc_now(), case.case_id, flush=True)
    trials = []
    # Prime the full pack inputs directly before expensive whole-repo scans.
    prime_files = case.case_id in ("fsck", "commit_graph")
    if prime_files:
        for pack in (opts["fixture_dir"] / ".git/objects/pack").glob("*.pack"):
            with pack.open("rb") as stream:
                while stream.read(1024 * 1024):
                    pass
    while True:
        hashes.clear()
        row = PAIR(case, **opts)
        if len(hashes) == 2:
            for key, sha in zip(TOOLS, hashes):
                row[key]["state_sha256"] = sha
        trials.append(row)
        slow = max(row[t]["wall_ms"] for t in TOOLS)
        if row["status"] != "ok":
            break
        if len(trials) == 1:
            count = 1 if slow > 30000 else 3 if slow >= 1000 else 5
        if len(trials) >= count + (0 if prime_files else 1):
            break

    measured = trials if prime_files else (trials[1:] or trials)
    result = row.copy()
    result["command"] = command
    for tool in TOOLS:
        result[tool] = row[tool].copy()
        for metric in ("wall_ms", "peak_rss_mib", "cpu_ms"):
            result[tool][metric] = statistics.median(r[tool][metric] for r in measured)
        result[tool]["samples_wall_ms"] = [r[tool]["wall_ms"] for r in measured]
    result["samples"] = {
        t: [
            [r[t]["wall_ms"], r[t]["peak_rss_mib"], r[t]["rc"], r[t]["stdout_sha256"], r[t].get("state_sha256")]
            for r in measured
        ]
        for t in TOOLS
    }
    if row["status"] == "ok":
        for metric, key in (("wall_ms", "wall_ratio"), ("peak_rss_mib", "rss_ratio"), ("cpu_ms", "cpu_ratio")):
            result[key] = result["rgit"][metric] / result["git"][metric] if result["git"][metric] else None
        if any(r["parity"] != "exact" for r in trials):
            result["parity"] = "output differs"
        elif check_state:
            result["parity"] = (
                "state"
                if all(r["git"]["state_sha256"] == r["rgit"]["state_sha256"] for r in trials)
                else "state differs"
            )
    return result


def settle_index(repo):
    # Avoid measuring Git's racy-clean fallback for files just checked out.
    # Only use on the dedicated, unmodified fixture, before introducing edits.
    index = repo / ".git/index"
    time.sleep(max(0, int(index.stat().st_mtime) + 1.05 - time.time()))
    index.touch()
    if git(repo, "status", "--porcelain"):
        raise RuntimeError(f"Expected a clean checkout: {repo}")


def daily(root, name, out, binary, maintenance):
    repo = root / name
    hot = HOT[name]
    head = git(repo, "rev-parse", "HEAD").decode().strip()
    merge = git(repo, "rev-list", "--min-parents=2", "--max-parents=2", "-1", "HEAD").decode().strip()
    if not merge or git(repo, "rev-parse", "--is-shallow-repository") != b"false\n":
        raise ValueError(f"Expected full history with a two-parent merge in {repo}")
    git(repo, "ls-files", "--error-unmatch", hot)
    meta = dict(
        head=head,
        merge=merge,
        hot=hot,
        url=git(repo, "remote", "get-url", "origin").decode().strip(),
        commits=int(git(repo, "rev-list", "--count", "HEAD")),
        files=git(repo, "ls-files", "-z").count(b"\0"),
        pack_bytes=sum(f.stat().st_size for f in (repo / ".git/objects/pack").glob("*.pack")),
        refs_sha256=digest(git(repo, "show-ref")),
    )
    metadata = out / f"{name}.json"
    if metadata.exists() and json.loads(metadata.read_text()) != meta:
        raise ValueError(f"Fixture changed since the first run: {repo}")
    metadata.write_text(json.dumps(meta))
    log = out / f"{name}.jsonl"
    category = "maintenance" if maintenance else "daily"
    if log.exists() and any(json.loads(line)["subsystem"] == category for line in log.read_text().splitlines()):
        raise ValueError(f"Use a fresh output directory for {name} {category}")
    with tempfile.TemporaryDirectory() as scratch:
        tmp = Path(scratch)

        def run(key, command, cwd=repo, prep=None, **kw):
            case = matrix.BenchCase(
                key,
                "oss",
                category,
                command,
                lambda b, d: [b, *shlex.split(command)],
                mutating=bool(prep),
                prepare_trial=prep,
                **kw,
            )
            row = interleaved(
                case,
                fixture_name=name,
                fixture_dir=cwd,
                git_bin="/usr/bin/git",
                rgit_bin=binary,
                scratch_root=tmp,
                timeout=2400,
            )
            print(name, key, row["wall_ratio"], row["status"], row["parity"], flush=True)
            with log.open("a") as f:
                print(json.dumps(row), file=f)

        def clone(d, bare=False):
            git(repo, "clone", "-ql", *(["--bare"] if bare else []), repo, d)
            return d

        def edit(d):
            with (d / hot).open("ab") as f:
                f.write(b"\nledger\n")
            (d / "ledger-new.txt").write_text("new\n")
            return d

        if maintenance:

            def graph(d):
                clone(d, True)
                (d / "objects/info/commit-graph").unlink(missing_ok=True)
                return d

            def transfer(d, push):
                sender = clone(d / "sender", True)
                receiver = clone(d / "remote.git", True)
                git(sender, "read-tree", head)
                blob = git(sender, "hash-object", "-w", "--stdin", stdin_bytes=b"new\n").strip().decode()
                git(sender, "update-index", "--add", "--cacheinfo", f"100644,{blob},ledger-new.txt")
                tree = git(sender, "write-tree").strip().decode()
                tip = git(sender, "commit-tree", tree, "-p", head, "-m", "ledger").strip().decode()
                git(sender, "update-ref", "refs/heads/ledger", tip)
                return sender if push else receiver

            for op, peer in (("fetch", "sender"), ("push", "remote.git")):
                run(
                    op,
                    f"{op} -q ../{peer} refs/heads/ledger:refs/heads/ledger",
                    prep=lambda d: transfer(d, op == "push"),
                )
            run("objects", "count-objects -v")
            run("batch", "cat-file --batch-check", stdin_bytes=git(repo, "rev-list", "-10000", "HEAD"))
            run("export", "fast-export HEAD~100..HEAD")
            run(
                "bundle",
                "bundle create range.bundle HEAD~100..HEAD",
                prep=lambda d: clone(d, True),
                verify_trial=lambda d: matrix.run_setup(
                    ["git", "bundle", "verify", "range.bundle"], cwd=d, check=False
                ).returncode
                == 0,
            )
            run("cherry", "cherry v6.1 v6.2" if name == "linux" else "cherry HEAD~100 HEAD")
            run("commit_graph", "commit-graph write --reachable --changed-paths", prep=graph)
            run("fsck", "fsck --strict --no-dangling")
            return

        settle_index(repo)
        for key, cmd in [
            ("status", "status --porcelain=v1"),
            ("uno", "status -uno"),
            ("diff", "diff --stat"),
            ("files", "ls-files"),
            ("log", "log -n 50 --oneline"),
            ("path", f"log -n 50 --oneline -- {hot}"),
            ("follow", f"log --follow -n 20 --oneline -- {hot}"),
            ("show", "show --stat HEAD"),
            ("combined", f"show --cc {merge}"),
            ("blame", f"blame {hot}"),
            ("fixed", "grep -F TODO"),
            ("regex", "grep -E 'TODO|FIXME'"),
            ("branches", "branch -a"),
            ("tags", "tag --sort=-v:refname"),
            ("refs", "for-each-ref"),
            ("count", "rev-list --count HEAD"),
            ("first", "rev-list --first-parent HEAD~50..HEAD"),
            ("base", f"merge-base {merge}^1 {merge}^2"),
        ]:
            run(key, cmd)
        run(
            "merge_tree",
            f"merge-tree --write-tree {merge}^1 {merge}^2",
            prep=lambda d: clone(d, True),
            expected_rcs=(0, 1),
        )
        dirty = clone(tmp / "dirty")
        settle_index(dirty)

        # Preserve the clean stat cache and restore private metadata before
        # each trial. Share object storage files with the pristine template.
        def copy(src, dst):
            return os.link(src, dst) if "/objects/" in src else shutil.copy2(src, dst)

        clean = tmp / "clean"
        shutil.copytree(dirty / ".git", clean, copy_function=copy)

        def fresh(_):
            shutil.rmtree(dirty / ".git")
            shutil.copytree(clean, dirty / ".git", copy_function=copy)
            return dirty

        def staged(d):
            git(fresh(d), "add", "-A")
            return dirty

        edit(dirty)
        run("dirty", "status --porcelain=v1", dirty)
        run("modified", "diff --stat", dirty)
        git(dirty, "add", "-A")
        run("cached", "diff --cached --stat", dirty)
        run("add", "add -A", prep=fresh)
        run("commit", "commit -qm ledger", prep=staged)
        checkout = clone(tmp / "checkout")

        def restore(_):
            git(checkout, "checkout", "-qf", "--detach", head)
            settle_index(checkout)
            return checkout

        run("checkout", "checkout -q --detach HEAD~1", prep=restore)


def summarize(rows):
    passed = [r for r in rows if r["status"] == "ok"]
    verified = [r for r in passed if r["parity"] in ("exact", "state")]

    def means(rs):
        if not rs:
            return {}
        ratio = statistics.geometric_mean(r["ratio"] for r in rs)
        rss = statistics.geometric_mean(r["rgit_rss_mib"] / r["git_rss_mib"] for r in rs)
        return dict(
            total=len(rs),
            wins=sum(r["ratio"] < 1 for r in rs),
            ratio=ratio,
            speedup=1 / ratio,
            rss_ratio=rss,
            rss_wins=sum(r["rgit_rss_mib"] < r["git_rss_mib"] for r in rs),
        )

    return dict(attempted=len(rows), **means(passed), verified=means(verified))


def snapshot(root, sha, binary):
    def version(*cmd):
        return matrix.run_setup(list(cmd)).stdout.decode().strip()

    host = dict(
        cpu=next(
            s.split(":")[1].strip()
            for s in Path("/proc/cpuinfo").read_text().splitlines()
            if s.startswith("model name")
        ),
        vcpus=os.cpu_count(),
        ram_kib=int(Path("/proc/meminfo").read_text().split()[1]),
        kernel=platform.release(),
        os=platform.freedesktop_os_release()["PRETTY_NAME"],
        arch=platform.machine(),
        python=platform.python_version(),
        git_package=version("dpkg-query", "-W", "-f=${Version}", "git"),
    )
    repos = {name: json.loads((root / f"{name}.json").read_text()) for name in HOT}
    cases = []
    files = [(root / f"{name}.jsonl", None) for name in HOT]
    files.extend((root / scale / "perf_shard_0.jsonl", scale) for scale in ("linux", "medium", "wave18"))
    for path, scale in files:
        for line in path.read_text().splitlines():
            row = json.loads(line)
            hashes = []
            for pairs in row["samples"].values():
                for sample in pairs:
                    for i in (3, 4):
                        if sample[i] is not None:
                            if sample[i] not in hashes:
                                hashes.append(sample[i])
                            sample[i] = hashes.index(sample[i])
            ratio = row["wall_ratio"]
            case = dict(
                repo=row["fixture"],
                category=scale or row["subsystem"],
                id=row["case_id"],
                command=row["command"],
                timestamp_utc=row["ts"],
                status=row["status"],
                parity=row["parity"],
                ratio=ratio,
                speedup=1 / ratio if ratio else None,
                sha256=hashes,
                samples=row["samples"],
            )
            for t in TOOLS:
                case[t + "_ms"] = row[t]["wall_ms"]
                case[t + "_rss_mib"] = row[t]["peak_rss_mib"]
                if row["status"] != "ok" or row["parity"] not in ("state", "exact"):
                    case[t + "_stderr"] = row[t]["stderr_excerpt"]
                    case[t + "_stdout_bytes"] = row[t]["stdout_bytes"]
            cases.append(case)
    groups = {key: [key] for key in ("daily", "maintenance", "linux", "medium", "wave18")}
    groups.update(
        oss=["daily", "maintenance"], synthetic=["medium", "wave18"], matrix=["linux", "medium", "wave18"]
    )
    summary = {k: summarize([r for r in cases if r["category"] in v]) for k, v in groups.items()}
    meta = dict(
        rgit_sha=sha,
        rgit_version=version(binary, "--version"),
        git_version=version("git", "--version"),
        rgit_sha256=digest(Path(binary).read_bytes()),
        git_sha256=digest(Path("/usr/bin/git").read_bytes()),
        rustc=version("rustc", "--version"),
        timestamp_utc=(root / "start").read_text().strip(),
        host=host,
        repos=repos,
        summary=summary,
    )
    print(json.dumps(meta, indent=2)[:-2] + ',\n  "cases": [')
    print(",\n".join("    " + json.dumps(r, separators=(",", ":")) for r in cases))
    print("  ]\n}")


def clone_shootout(repo: Path, out: Path, binary: str, git_bin: str = "/usr/bin/git") -> dict:
    """Run a reproducible full-clone + first-checkout head-to-head shootout on `repo`."""
    repo = repo.resolve()
    out.mkdir(exist_ok=True, parents=True)
    pack_dir = repo / ("objects/pack" if (repo / "objects/pack").is_dir() else ".git/objects/pack")
    packs = sorted(pack_dir.glob("*.pack"))
    if not packs:
        raise ValueError(f"Expected at least one packfile in {pack_dir}")
    pack = max(packs, key=lambda p: p.stat().st_size)

    def prep_bare(tmp: Path) -> Path:
        bare = tmp / "bare.git"
        matrix.run_setup([git_bin, "init", "-q", "--bare", str(bare)])
        return bare

    rows = []
    with tempfile.TemporaryDirectory() as scratch, matrix.LocalSmartHttpServer(git_bin, repo) as srv:
        tmp = Path(scratch)
        cases = [
            matrix.BenchCase(
                case_id="shootout_index_pack",
                upstream="p5302",
                subsystem="clone_shootout",
                wave_tag="W19-P1",
                description="index-pack --stdin (pack indexing phase)",
                build_args=lambda b, d: [b, "-C", str(d), "index-pack", "--stdin"],
                stdin_path=pack,
                mutating=True,
                prepare_trial=prep_bare,
            ),
            matrix.BenchCase(
                case_id="shootout_clone_http_no_checkout",
                upstream="p5600",
                subsystem="clone_shootout",
                wave_tag="W19-P1",
                description="clone --no-checkout over Smart HTTP v2 (download + pack indexing)",
                build_args=lambda b, d, u=srv.url: [b, "clone", "-q", "--no-checkout", u, str(d / "dst")],
                mutating=True,
                prepare_trial=lambda d: d,
            ),
            matrix.BenchCase(
                case_id="shootout_clone_http_checkout",
                upstream="p5600",
                subsystem="clone_shootout",
                wave_tag="W19-P1",
                description="clone over Smart HTTP v2 (download + pack indexing + initial checkout)",
                build_args=lambda b, d, u=srv.url: [b, "clone", "-q", u, str(d / "dst")],
                mutating=True,
                prepare_trial=lambda d: d,
            ),
            matrix.BenchCase(
                case_id="shootout_clone_reference",
                upstream="p5601",
                subsystem="clone_shootout",
                wave_tag="W19-P6",
                description="clone --no-checkout --reference <repo> <repo>",
                build_args=lambda b, d, s=repo: [
                    b, "clone", "-q", "--no-checkout", "--reference", str(s), str(s), str(d / "dst"),
                ],
                mutating=True,
                prepare_trial=lambda d: d,
            ),
            matrix.BenchCase(
                case_id="shootout_clone_filter_tree0",
                upstream="p5600",
                subsystem="clone_shootout",
                wave_tag="W19-A",
                description="clone --no-checkout --filter=tree:0 file://<repo>",
                build_args=lambda b, d, s=repo: [
                    b, "clone", "-q", "--no-checkout", "--filter=tree:0", f"file://{s}", str(d / "dst"),
                ],
                mutating=True,
                prepare_trial=lambda d: d,
            ),
        ]
        log = out / "clone_shootout.jsonl"
        if log.exists():
            log.unlink()
        for case in cases:
            row = interleaved(
                case,
                fixture_name=repo.name,
                fixture_dir=repo,
                git_bin=git_bin,
                rgit_bin=binary,
                scratch_root=tmp,
                timeout=1200,
            )
            rows.append(row)
            with log.open("a") as f:
                print(json.dumps(row), file=f)
            print(
                f"{case.case_id:34s} rgit={row['rgit']['wall_ms']:8.1f}ms ({row['rgit']['peak_rss_mib']:5.1f} MiB)  "
                f"git={row['git']['wall_ms']:8.1f}ms ({row['git']['peak_rss_mib']:5.1f} MiB)  "
                f"ratio={row['wall_ratio']:.2f}x  parity={row['parity']}",
                flush=True,
            )

    by_id = {r["case_id"]: r for r in rows}
    summary = {"repo": repo.name, "cases": rows}
    if "shootout_clone_http_checkout" in by_id and "shootout_clone_http_no_checkout" in by_id:
        co = by_id["shootout_clone_http_checkout"]
        noco = by_id["shootout_clone_http_no_checkout"]
        git_co_ms = max(0.0, co["git"]["wall_ms"] - noco["git"]["wall_ms"])
        rgit_co_ms = max(0.0, co["rgit"]["wall_ms"] - noco["rgit"]["wall_ms"])
        summary["derived_initial_checkout_ms"] = {
            "git": round(git_co_ms, 3),
            "rgit": round(rgit_co_ms, 3),
            "ratio": round(rgit_co_ms / git_co_ms, 3) if git_co_ms > 0 else None,
        }
        print(
            f"derived_initial_checkout_delta     rgit={rgit_co_ms:8.1f}ms  git={git_co_ms:8.1f}ms",
            flush=True,
        )
    (out / "clone_shootout_summary.json").write_text(json.dumps(summary, indent=2) + "\n")
    return summary


if __name__ == "__main__":
    if sys.argv[1:2] == ["clone-shootout"]:
        sp = argparse.ArgumentParser()
        sp.add_argument("--repo", type=Path, required=True)
        sp.add_argument("--out", type=Path, required=True)
        sp.add_argument("--rgit", type=Path, required=True)
        sp.add_argument("--git", default="/usr/bin/git")
        sargs = sp.parse_args(sys.argv[2:])
        matrix.measure_command = measure
        clone_shootout(sargs.repo, sargs.out, str(sargs.rgit.resolve()), sargs.git)
        sys.exit(0)
    if sys.argv[1:2] == ["snapshot"]:
        if len(sys.argv) != 5:
            sys.exit("usage: bench_oss_ledger.py snapshot RESULTS SHA RGIT")
        snapshot(Path(sys.argv[2]), sys.argv[3], sys.argv[4])
        sys.exit(0)
    matrix.measure_command = measure
    if sys.argv[1:2] == ["matrix"]:
        if any(flag.split("=")[0] in {"--quick", "--warmup", "--samples"} for flag in sys.argv[2:]):
            sys.exit("The ledger uses adaptive samples and fixed warmup.")
        matrix.run_bench_case = interleaved
        sys.exit(matrix.main(sys.argv[2:]))
    parser = argparse.ArgumentParser()
    parser.add_argument("--root", type=Path, required=True)
    parser.add_argument("--out", type=Path, required=True)
    parser.add_argument("--rgit", type=Path, required=True)
    parser.add_argument("--maintenance", action="store_true")
    parser.add_argument("repos", nargs="+", choices=list(HOT))
    args = parser.parse_args()
    args.out.mkdir(exist_ok=True, parents=True)
    for name in args.repos:
        daily(args.root.resolve(), name, args.out, str(args.rgit.resolve()), args.maintenance)
