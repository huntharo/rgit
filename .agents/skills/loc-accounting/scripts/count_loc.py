#!/usr/bin/env python3
"""Count and compare rgit, gitoxide, and C Git SLOC with ignored .local/ accounting."""

import argparse
from collections import Counter, defaultdict
from datetime import datetime, timezone
import hashlib
import importlib.util
import json
import os
from pathlib import Path
import sys
import unittest

SCRIPT_PATH = Path(__file__).resolve()
REPO_ROOT = SCRIPT_PATH.parents[4]
LOC_REPORT_PATH = REPO_ROOT / "scripts" / "loc-report.py"
CACHE_SCHEMA_VERSION = 3


def _load_loc_report():
    sys.dont_write_bytecode = True
    spec = importlib.util.spec_from_file_location("rgit_loc_report", LOC_REPORT_PATH)
    if spec is None or spec.loader is None:
        raise RuntimeError(f"unable to load {LOC_REPORT_PATH}")
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


LR = _load_loc_report()


def script_fingerprint():
    digest = hashlib.sha256()
    digest.update(f"v{CACHE_SCHEMA_VERSION}\0".encode())
    for path in (LOC_REPORT_PATH, SCRIPT_PATH):
        digest.update(path.read_bytes())
        digest.update(b"\0")
    return digest.hexdigest()[:16]


def parse_loccount_with_lang(output):
    for row in output.split(b"\n"):
        if row:
            path, lang, sloc, _ = row.rsplit(b":", 3)
            yield path.removeprefix(b"./"), os.fsdecode(lang), int(sloc)


def classify_rgit_area(path):
    parts = path.split(b"/")
    if len(parts) >= 3 and parts[0] == b"crates":
        crate = os.fsdecode(parts[1])
        kind = "src" if parts[2] == b"src" else "tests_other"
        return crate, kind
    if parts[0] == b"formal":
        return "formal", "tests_other"
    return None, None


def count_loc_detailed(repo, loccount, paths, skipped, profile):
    bucket_files = Counter()
    bucket_sloc = Counter()
    lang_files = Counter()
    lang_sloc = Counter()
    crate_stats = defaultdict(lambda: {"src": 0, "tests_other": 0, "files": 0})
    inline_test_sloc = 0
    src_test_file_sloc = 0
    src_test_files = 0
    seen = set()
    diagnostics = []
    cfg_test_files = LR.discover_rust_cfg_test_files(repo, paths, profile)

    if paths:
        args = ["./" + os.fsdecode(path) for path in sorted(paths)]
        result = LR.run(
            repo,
            loccount,
            "-k",
            "-i",
            "--no-duplicates",
            "--no-gitmodules",
            *args,
            capture_stderr=True,
        )
        diagnostics = result.stderr.splitlines()
        for path, lang, lines in parse_loccount_with_lang(result.stdout):
            if path not in paths or path in seen:
                raise ValueError(f"unexpected loccount path {os.fsdecode(path)!r}")
            seen.add(path)
            is_cfg_test_file = path in cfg_test_files
            label = LR.TESTS if is_cfg_test_file else LR.bucket(path, profile)
            bucket_files[label] += 1
            lang_files[lang] += 1
            lang_sloc[lang] += lines

            prod_lines = lines
            inline_lines = 0
            if label == LR.PRODUCT and profile in {"rgit", "gitoxide"} and path.endswith(b".rs"):
                text = (repo / os.fsdecode(path)).read_text(encoding="utf-8", errors="replace")
                prod_lines, inline_lines = LR.split_rust_product_test_sloc(text, lines)
                bucket_sloc[LR.PRODUCT] += prod_lines
                bucket_sloc[LR.TESTS] += inline_lines
                inline_test_sloc += inline_lines
            else:
                bucket_sloc[label] += lines
                if label == LR.TESTS and profile in {"rgit", "gitoxide"}:
                    parts = path.lower().split(b"/")
                    in_prod_src = (
                        is_cfg_test_file
                        or (profile == "rgit" and len(parts) > 3 and parts[0] == b"crates" and parts[2] == b"src")
                        or (
                            profile == "gitoxide"
                            and parts[0] != b"gix-testtools"
                            and (
                                parts[0] == b"src"
                                or (
                                    (parts[0].startswith(b"gix-") or parts[0] in {b"gix", b"gitoxide-core"})
                                    and len(parts) > 2
                                    and parts[1] == b"src"
                                )
                            )
                        )
                    )
                    if in_prod_src:
                        src_test_file_sloc += lines
                        src_test_files += 1

            if profile == "rgit":
                area, kind = classify_rgit_area(path)
                if area is not None:
                    crate_stats[area]["files"] += 1
                    if kind == "src" and label == LR.PRODUCT:
                        crate_stats[area]["src"] += prod_lines
                        crate_stats[area]["tests_other"] += inline_lines
                    else:
                        crate_stats[area]["tests_other"] += lines

    skipped["no loccount row"].extend(sorted(paths - seen))
    src_test_breakdown = {
        "inline_cfg_test_sloc": inline_test_sloc,
        "src_test_file_sloc": src_test_file_sloc,
        "src_test_files": src_test_files,
    }
    return bucket_files, bucket_sloc, lang_files, lang_sloc, dict(crate_stats), src_test_breakdown, diagnostics


def detect_profile(index):
    if b"docs/compatibility.md" in index and b"crates/rgit-core/Cargo.toml" in index:
        return "rgit"
    if b"gix/Cargo.toml" in index and b"gitoxide-core/Cargo.toml" in index:
        return "gitoxide"
    if b"GIT-VERSION-GEN" in index and b"git.c" in index:
        return "git"
    return "generic"


def resolve_main_checkout(repo):
    common = Path(
        os.fsdecode(LR.git(repo, "rev-parse", "--path-format=absolute", "--git-common-dir").rstrip(b"\n"))
    ).resolve()
    if common.name == ".git":
        return common.parent
    return Path(os.fsdecode(LR.git(repo, "rev-parse", "--show-toplevel").rstrip(b"\n"))).resolve()


def cache_path(output_dir, repo_name, head):
    safe_name = "".join(ch if ch.isalnum() or ch in "-_." else "_" for ch in repo_name)
    return output_dir / "cache" / f"{safe_name}-{head[:12]}.json"


def load_cached(path, expected_head, expected_fp, expected_version):
    if not path.is_file():
        return None
    try:
        data = json.loads(path.read_text(encoding="utf-8"))
    except (OSError, ValueError):
        return None
    if (
        data.get("cache_schema") == CACHE_SCHEMA_VERSION
        and data.get("script_fingerprint") == expected_fp
        and data.get("loccount") == expected_version
        and data.get("commit") == expected_head
    ):
        return data
    return None


def measure_repo(repo, loccount, loccount_version, list_skipped, cache_dir, use_cache, fp):
    root = Path(os.fsdecode(LR.git(repo, "rev-parse", "--show-toplevel").rstrip(b"\n"))).resolve()
    if repo != root:
        raise ValueError(f"use checkout root {root}")
    head, shallow = LR.git(repo, "rev-parse", "HEAD", "--is-shallow-repository").decode().split()
    if shallow == "true":
        raise ValueError("complete history is required for velocity")
    index = LR.clean_index(repo, head)

    cpath = cache_path(cache_dir, repo.name, head) if cache_dir is not None else None
    if use_cache and cpath is not None and not list_skipped:
        cached = load_cached(cpath, head, fp, loccount_version)
        if cached is not None:
            cached["from_cache"] = True
            cached["checkout"] = str(repo)
            return cached

    paths, skipped = LR.countable_paths(repo, index)
    profile = detect_profile(index)
    (
        bucket_files,
        bucket_sloc,
        lang_files,
        lang_sloc,
        crate_stats,
        src_test_breakdown,
        diagnostics,
    ) = count_loc_detailed(repo, loccount, paths, skipped, profile)
    commit_time = LR.git(
        repo,
        "log",
        "--numstat",
        "--no-walk",
        "--format=%ct",
        "-1",
        "--no-ext-diff",
        "--no-textconv",
        head,
    )
    end = int(commit_time.split(b"\n", 1)[0])
    commits, added, deleted = LR.velocity(repo, head, end, profile)
    if head != LR.git(repo, "rev-parse", "HEAD").decode().strip() or LR.clean_index(repo, head) != index:
        raise ValueError("checkout changed during measurement")

    reasons = sorted(skipped.keys() | {"gitlink", "symlink", "lockfile"})
    product_sloc = bucket_sloc[LR.PRODUCT]
    tests_sloc = bucket_sloc[LR.TESTS]
    ratio = round(tests_sloc / product_sloc, 3) if product_sloc else None

    result = {
        "cache_schema": CACHE_SCHEMA_VERSION,
        "script_fingerprint": fp,
        "loccount": loccount_version,
        "repository": repo.name,
        "checkout": str(repo),
        "commit": head,
        "commit_short": head[:7],
        "commit_time": datetime.fromtimestamp(end, timezone.utc).isoformat(),
        "profile": profile,
        "tracked_entries": len(index),
        "loccount_inputs": len(paths),
        "from_cache": False,
        "buckets": {
            label: {"files": bucket_files[label], "sloc": bucket_sloc[label]} for label in LR.BUCKETS
        },
        "total": {"files": bucket_files.total(), "sloc": bucket_sloc.total()},
        "test_to_product_ratio": ratio,
        "src_test_breakdown": src_test_breakdown,
        "languages": [
            {"language": lang, "files": lang_files[lang], "sloc": sloc}
            for lang, sloc in sorted(lang_sloc.items(), key=lambda kv: (-kv[1], kv[0]))
        ],
        "crates": {
            area: {
                "files": stats["files"],
                "src": stats["src"],
                "tests_other": stats["tests_other"],
                "total": stats["src"] + stats["tests_other"],
            }
            for area, stats in sorted(crate_stats.items())
        },
        "skipped": {reason: len(skipped[reason]) for reason in reasons},
        "skipped_paths": {
            reason: [os.fsdecode(path) for path in sorted(skipped[reason])]
            for reason in reasons
            if list_skipped or reason in {"gitlink", "lockfile"}
        },
        "diagnostics": len(diagnostics),
        "velocity": [
            {
                "days": days,
                "commits": commits[days],
                "product_added": added[days, LR.PRODUCT],
                "product_deleted": deleted[days, LR.PRODUCT],
                "product_net": added[days, LR.PRODUCT] - deleted[days, LR.PRODUCT],
                "tests_net": added[days, LR.TESTS] - deleted[days, LR.TESTS],
            }
            for days in LR.WINDOWS
        ],
    }

    if cpath is not None and not list_skipped:
        cpath.parent.mkdir(parents=True, exist_ok=True)
        cpath.write_text(json.dumps(result, indent=2) + "\n", encoding="utf-8")
    return result


def load_previous_by_repo(history_path):
    """Return the most recent history entry per repository, plus previous different commit."""
    latest = {}
    prev_diff = {}
    if not history_path.is_file():
        return latest, prev_diff
    for line in history_path.read_text(encoding="utf-8").splitlines():
        if not line.strip():
            continue
        try:
            entry = json.loads(line)
        except ValueError:
            continue
        repo = entry.get("repository")
        commit = entry.get("commit")
        if not repo or not commit:
            continue
        if repo in latest and latest[repo].get("commit") != commit:
            prev_diff[repo] = latest[repo]
        latest[repo] = entry
    return latest, prev_diff


def compute_delta(current, previous):
    if previous is None or previous.get("commit") == current.get("commit"):
        return None
    cur_b = current["buckets"]
    prev_b = previous["buckets"]
    return {
        "previous_commit": previous["commit"],
        "previous_commit_short": previous["commit"][:7],
        "product_delta": cur_b[LR.PRODUCT]["sloc"] - prev_b[LR.PRODUCT]["sloc"],
        "tests_delta": cur_b[LR.TESTS]["sloc"] - prev_b[LR.TESTS]["sloc"],
        "total_delta": current["total"]["sloc"] - previous["total"]["sloc"],
    }


def render_markdown(snapshot):
    lines = [
        f"# Repository LOC Accounting ({snapshot['generated_at']})",
        "",
        f"`{snapshot['loccount']}` (`-k -i --no-duplicates --no-gitmodules`, clean-room Git metadata)",
        "",
    ]

    reports = snapshot["reports"]
    rgit_report = next((r for r in reports if r["profile"] == "rgit"), None)

    if len(reports) > 1:
        lines.append("## Comparison Summary")
        lines.append("")
        lines.append("| Repo | Commit | Product Core | Compat/Out-of-Scope | Tests & Oracles | Total SLOC | Test:Product | rgit Product % |")
        lines.append("| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: |")
        rgit_prod = rgit_report["buckets"][LR.PRODUCT]["sloc"] if rgit_report else None
        for r in reports:
            prod = r["buckets"][LR.PRODUCT]["sloc"]
            compat = r["buckets"].get(LR.COMPAT_OUT_OF_SCOPE, {}).get("sloc", 0)
            tests = r["buckets"][LR.TESTS]["sloc"]
            total = r["total"]["sloc"]
            ratio = f"{r['test_to_product_ratio']:.2f}x" if r["test_to_product_ratio"] is not None else "—"
            pct = f"{(rgit_prod / prod) * 100:.1f}%" if (rgit_prod is not None and prod) else "—"
            lines.append(
                f"| **{r['repository']}** | `{r['commit_short']}` | {prod:,} | {compat:,} | {tests:,} | {total:,} | {ratio} | {pct} |"
            )
        lines.append("")

    for r in reports:
        cache_tag = " *(cached)*" if r.get("from_cache") else ""
        lines.append(f"## {r['repository']}{cache_tag}")
        lines.append("")
        lines.append(f"- Commit: `{r['commit']}` ({r['commit_time']})")
        lines.append(
            f"- Checkout: `{r['checkout']}` · `{r['profile']}` rules · "
            f"{r['tracked_entries']:,} tracked entries ({r['loccount_inputs']:,} loccount inputs)"
        )
        delta = r.get("delta")
        if delta:
            lines.append(
                f"- Delta vs `{delta['previous_commit_short']}`: "
                f"Product Core `{delta['product_delta']:+,}`, "
                f"Tests & Oracles `{delta['tests_delta']:+,}`, "
                f"Total `{delta['total_delta']:+,}`"
            )
        lines.append("")
        lines.append("| Bucket | Counted files | SLOC |")
        lines.append("| --- | ---: | ---: |")
        for label in LR.BUCKETS:
            b = r["buckets"][label]
            lines.append(f"| {label} | {b['files']:,} | {b['sloc']:,} |")
        lines.append(f"| **Total** | **{r['total']['files']:,}** | **{r['total']['sloc']:,}** |")
        lines.append("")

        if r["profile"] == "rgit" and r["crates"]:
            lines.append("### Crate / Area Breakdown (`rgit`)")
            lines.append("")
            lines.append("| Crate / Area | Files | `src` (prod) SLOC | `tests` / other SLOC | Total |")
            lines.append("| --- | ---: | ---: | ---: | ---: |")
            for area, stats in sorted(r["crates"].items(), key=lambda kv: (-kv[1]["total"], kv[0])):
                lines.append(
                    f"| `{area}` | {stats['files']:,} | {stats['src']:,} | "
                    f"{stats['tests_other']:,} | {stats['total']:,} |"
                )
            lines.append("")

        stb = r.get("src_test_breakdown") or {}
        if stb.get("inline_cfg_test_sloc") or stb.get("src_test_file_sloc"):
            lines.append(
                f"- **Reclassified from `src/` to `Tests & Oracles`:** "
                f"inline `#[cfg(test)]` `{stb.get('inline_cfg_test_sloc', 0):,}` SLOC · "
                f"standalone `src/` test/corpus files `{stb.get('src_test_file_sloc', 0):,}` SLOC "
                f"({stb.get('src_test_files', 0):,} files)"
            )

        if r["languages"]:
            top_langs = r["languages"][:10]
            lang_summary = " · ".join(f"{item['language']} `{item['sloc']:,}`" for item in top_langs)
            if len(r["languages"]) > 10:
                rest = sum(item["sloc"] for item in r["languages"][10:])
                lang_summary += f" · other `{rest:,}`"
            lines.append(f"- **Languages:** {lang_summary}")

        for reason, count in sorted(r["skipped"].items()):
            lines.append(f"- {reason}: {count:,}")
            for path in r["skipped_paths"].get(reason, []):
                lines.append(f"  - `{path}`")
        if r["diagnostics"]:
            lines.append(f"- loccount diagnostic lines: {r['diagnostics']:,}")

        lines.append("")
        lines.append("| Days | Non-merge commits | Commits/day | Product + | Product − | Product net | Product net/day | Tests net |")
        lines.append("| ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |")
        for v in r["velocity"]:
            days = v["days"]
            net = v["product_net"]
            lines.append(
                f"| {days} | {v['commits']:,} | {v['commits'] / days:.1f} | "
                f"{v['product_added']:,} | {v['product_deleted']:,} | {net:+,} | "
                f"{net / days:+.1f} | {v['tests_net']:+,} |"
            )
        lines.append("")

    return "\n".join(lines)


def append_history(history_path, reports, latest_by_repo, generated_at):
    history_path.parent.mkdir(parents=True, exist_ok=True)
    new_lines = []
    for r in reports:
        prev = latest_by_repo.get(r["repository"])
        if prev is not None and prev.get("commit") == r["commit"]:
            continue
        record = {
            "generated_at": generated_at,
            "repository": r["repository"],
            "profile": r["profile"],
            "commit": r["commit"],
            "commit_time": r["commit_time"],
            "loccount": r["loccount"],
            "buckets": r["buckets"],
            "total": r["total"],
            "test_to_product_ratio": r["test_to_product_ratio"],
        }
        new_lines.append(json.dumps(record, separators=(",", ":")))
    if new_lines:
        with history_path.open("a", encoding="utf-8") as stream:
            for line in new_lines:
                stream.write(line + "\n")


class SelfTest(unittest.TestCase):
    def test_parse_loccount_with_lang_colons(self):
        out = b"./crates/rgit-core/src/a:b.rs:Rust:42:10\n./formal/spec/X.lean:Lean:19:0\n"
        self.assertEqual(
            list(parse_loccount_with_lang(out)),
            [(b"crates/rgit-core/src/a:b.rs", "Rust", 42), (b"formal/spec/X.lean", "Lean", 19)],
        )

    def test_classify_rgit_area(self):
        self.assertEqual(classify_rgit_area(b"crates/rgit-core/src/lib.rs"), ("rgit-core", "src"))
        self.assertEqual(classify_rgit_area(b"crates/rgit-cli/tests/g1_local.rs"), ("rgit-cli", "tests_other"))
        self.assertEqual(classify_rgit_area(b"formal/spec/RgitSpec.lean"), ("formal", "tests_other"))
        self.assertEqual(classify_rgit_area(b"docs/compatibility.md"), (None, None))

    def test_compute_delta(self):
        prev = {
            "commit": "1111111abcdef",
            "buckets": {LR.PRODUCT: {"sloc": 100}, LR.TESTS: {"sloc": 50}},
            "total": {"sloc": 200},
        }
        cur = {
            "commit": "2222222abcdef",
            "buckets": {LR.PRODUCT: {"sloc": 140}, LR.TESTS: {"sloc": 75}},
            "total": {"sloc": 270},
        }
        delta = compute_delta(cur, prev)
        self.assertEqual(delta["product_delta"], 40)
        self.assertEqual(delta["tests_delta"], 25)
        self.assertEqual(delta["total_delta"], 70)
        self.assertIsNone(compute_delta(cur, cur))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--repo",
        action="append",
        type=Path,
        metavar="CHECKOUT",
        help="checkout root (repeatable; defaults to ~/github/{rgit,gitoxide,git})",
    )
    parser.add_argument(
        "--rgit-only",
        action="store_true",
        help="count only the current rgit checkout without defaulting to gitoxide/git",
    )
    parser.add_argument("--format", choices=("markdown", "json"), default="markdown")
    parser.add_argument(
        "--output-dir",
        type=Path,
        help="directory for ignored latest.md, latest.json, history.jsonl, and cache/ (defaults to <main-checkout>/.local/loc-accounting)",
    )
    parser.add_argument("--no-write", action="store_true", help="do not write snapshot/history/cache files")
    parser.add_argument("--no-cache", action="store_true", help="ignore cached per-commit results")
    parser.add_argument("--list-skipped", action="store_true", help="list every skipped path")
    parser.add_argument("--self-test", action="store_true", help="run unit tests without Git or loccount")
    args = parser.parse_args()

    if args.self_test:
        return 0 if unittest.main(argv=[sys.argv[0]], exit=False).result.wasSuccessful() else 1

    if args.rgit_only and args.repo:
        parser.error("--rgit-only and --repo are mutually exclusive")

    cwd_root = Path(os.fsdecode(LR.git(Path.cwd(), "rev-parse", "--show-toplevel").rstrip(b"\n"))).resolve()
    main_checkout = resolve_main_checkout(cwd_root)
    output_dir = None if args.no_write else (args.output_dir.expanduser().resolve() if args.output_dir else main_checkout / ".local" / "loc-accounting")

    if args.rgit_only:
        inputs = [cwd_root]
    elif args.repo:
        inputs = args.repo
    else:
        inputs = [cwd_root, *[p for p in LR.DEFAULT_REPOS if p.expanduser().resolve() != cwd_root]]

    repos = []
    for path in inputs:
        repo = path.expanduser().resolve()
        if not repo.is_dir():
            print(f"Skipping missing checkout {repo}", file=sys.stderr)
        elif repo not in repos:
            repos.append(repo)

    if not repos:
        print("no checkout found", file=sys.stderr)
        return 1

    loccount = str(LR.LOC_BIN) if LR.LOC_BIN.is_file() else "loccount"
    try:
        version = LR.run(None, loccount, "-V").stdout.decode().strip()
        if version != "loccount 2.29":
            raise ValueError(f"expected loccount 2.29, found {version}")
    except (FileNotFoundError, OSError, ValueError) as error:
        print(f"loccount error: {error}", file=sys.stderr)
        return 1

    fp = script_fingerprint()
    history_path = output_dir / "history.jsonl" if output_dir is not None else None
    latest_by_repo, prev_diff_by_repo = (
        load_previous_by_repo(history_path) if history_path is not None else ({}, {})
    )

    reports = []
    failed = False
    for repo in repos:
        try:
            res = measure_repo(
                repo,
                loccount,
                version,
                args.list_skipped,
                output_dir,
                not args.no_cache,
                fp,
            )
            prev = latest_by_repo.get(res["repository"])
            if prev is not None and prev.get("commit") == res["commit"]:
                prev = prev_diff_by_repo.get(res["repository"])
            res["delta"] = compute_delta(res, prev)
            reports.append(res)
        except (OSError, ValueError) as error:
            print(f"{repo}: {error}", file=sys.stderr)
            failed = True

    if failed:
        return 1

    generated_at = datetime.now(timezone.utc).replace(microsecond=0).isoformat()
    snapshot = {
        "status": "ok",
        "generated_at": generated_at,
        "loccount": version,
        "output_dir": str(output_dir) if output_dir is not None else None,
        "reports": reports,
    }

    md = render_markdown(snapshot)
    if output_dir is not None:
        output_dir.mkdir(parents=True, exist_ok=True)
        (output_dir / "latest.md").write_text(md + "\n", encoding="utf-8")
        (output_dir / "latest.json").write_text(json.dumps(snapshot, indent=2) + "\n", encoding="utf-8")
        append_history(history_path, reports, latest_by_repo, generated_at)

    if args.format == "json":
        print(json.dumps(snapshot, indent=2))
    else:
        print(md)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
