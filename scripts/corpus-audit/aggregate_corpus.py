#!/usr/bin/env python3
"""
rgit Real-World Multi-Repo Corpus Differential Audit — Aggregator.

Reads shard JSONL outputs (`shard_*_results.jsonl`, `shard_*_bugs.jsonl`,
`shard_*_meta.json`), deduplicates bugs into root-cause clusters by
`(check, signature)`, and emits:
  - `corpus-summary.json`
  - `corpus-summary.md`
"""

from __future__ import annotations

import argparse
import json
import sys
from collections import defaultdict
from datetime import datetime, timezone
from pathlib import Path
from typing import Any, Dict, List


def utc_now() -> str:
    return datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")


def load_jsonl(paths: List[Path]) -> List[Dict[str, Any]]:
    rows: List[Dict[str, Any]] = []
    for p in sorted(paths):
        for line in p.read_text(encoding="utf-8").splitlines():
            s = line.strip()
            if not s:
                continue
            rows.append(json.loads(s))
    return rows


def aggregate(input_dir: Path, out_dir: Path) -> Dict[str, Any]:
    meta_files = sorted(input_dir.glob("shard_*_meta.json"))
    result_files = sorted(input_dir.glob("shard_*_results.jsonl"))
    bug_files = sorted(input_dir.glob("shard_*_bugs.jsonl"))

    metas = [json.loads(p.read_text(encoding="utf-8")) for p in meta_files]
    raw_results = load_jsonl(result_files)
    raw_bugs = load_jsonl(bug_files)

    # Deduplicate repo results by slug (latest timestamp wins if resumed/re-run)
    by_repo: Dict[str, Dict[str, Any]] = {}
    for r in raw_results:
        slug = r["repo"]
        if slug not in by_repo or r.get("ts", "") >= by_repo[slug].get("ts", ""):
            by_repo[slug] = r
    results = sorted(by_repo.values(), key=lambda r: r["repo"])

    # Totals
    status_counts: Dict[str, int] = defaultdict(int)
    cat_stats: Dict[str, Dict[str, int]] = defaultdict(lambda: defaultdict(int))
    check_stats: Dict[str, Dict[str, int]] = defaultdict(lambda: defaultdict(int))
    total_replays_attempted = 0
    total_replays_passed = 0
    total_replays_failed = 0
    total_replays_noncanon = 0
    total_merges_sampled = 0
    total_merges_passed = 0
    total_merges_failed = 0
    total_wall_sec = 0.0

    for r in results:
        st = r.get("status", "unknown")
        cat = r.get("category", "uncategorized")
        status_counts[st] += 1
        cat_stats[cat]["repos"] += 1
        cat_stats[cat][st] += 1
        cat_stats[cat]["bugs"] += int(r.get("bug_count", 0))
        total_wall_sec += float(r.get("total_sec", 0.0))

        for cname, cdata in (r.get("checks") or {}).items():
            cst = cdata.get("status", "unknown")
            check_stats[cname][cst] += 1
            if cname == "commit_replay":
                total_replays_attempted += int(cdata.get("attempted", 0))
                total_replays_passed += int(cdata.get("passed", 0))
                total_replays_failed += int(cdata.get("failed", 0))
                total_replays_noncanon += int(cdata.get("git_parity_noncanonical", 0))
            elif cname == "merge_tree":
                total_merges_sampled += int(cdata.get("sampled", 0))
                total_merges_passed += int(cdata.get("passed", 0))
                total_merges_failed += int(cdata.get("failed", 0))

    # Filter bugs to only the winning run for each repo (avoiding stale/double-counted
    # bugs when a shard is re-run or resumed and appends to shard_*_bugs.jsonl).
    active_bugs: List[Dict[str, Any]] = []
    seen_legacy: set = set()
    for b in raw_bugs:
        slug = b.get("repo", "")
        win = by_repo.get(slug)
        if win is not None:
            if int(win.get("bug_count", 0)) == 0:
                continue
            win_run_id = win.get("run_id")
            if win_run_id:
                if b.get("run_id") != win_run_id:
                    continue
            else:
                legacy_key = (slug, b.get("check", ""), b.get("sub_id", ""), b.get("signature", ""))
                if legacy_key in seen_legacy:
                    continue
                seen_legacy.add(legacy_key)
        active_bugs.append(b)

    # Cluster bugs by (check, signature)
    clusters_map: Dict[str, Dict[str, Any]] = {}
    for b in active_bugs:
        sig = b.get("signature") or f"{b.get('check', 'unknown')}::{b.get('reason', 'unknown')}"
        if sig not in clusters_map:
            clusters_map[sig] = {
                "signature": sig,
                "check": b.get("check", "unknown"),
                "reason": b.get("reason", "unknown"),
                "count": 0,
                "repos": set(),
                "categories": set(),
                "examples": [],
            }
        c = clusters_map[sig]
        c["count"] += 1
        c["repos"].add(b.get("repo", ""))
        c["categories"].add(b.get("category", ""))
        if len(c["examples"]) < 3:
            c["examples"].append(
                {
                    "repo": b.get("repo", ""),
                    "sub_id": b.get("sub_id", ""),
                    "rgit_rc": b.get("rgit_rc"),
                    "git_rc": b.get("git_rc"),
                    "repro_cmd": b.get("repro_cmd", ""),
                    "rgit_stderr_excerpt": b.get("rgit_stderr_excerpt", ""),
                    "rgit_stdout_excerpt": b.get("rgit_stdout_excerpt", ""),
                    "git_stdout_excerpt": b.get("git_stdout_excerpt", ""),
                }
            )

    clusters: List[Dict[str, Any]] = []
    for c in clusters_map.values():
        clusters.append(
            {
                "signature": c["signature"],
                "check": c["check"],
                "reason": c["reason"],
                "occurrences": c["count"],
                "affected_repo_count": len(c["repos"]),
                "affected_repos": sorted(c["repos"]),
                "categories": sorted(c["categories"]),
                "examples": c["examples"],
            }
        )
    clusters.sort(key=lambda c: (-c["affected_repo_count"], -c["occurrences"], c["signature"]))

    git_versions = sorted({m.get("git_version", "") for m in metas if m.get("git_version")})
    rgit_versions = sorted({m.get("rgit_version", "") for m in metas if m.get("rgit_version")})

    summary = {
        "generated_at": utc_now(),
        "shards_collected": len(metas),
        "git_versions": git_versions,
        "rgit_versions": rgit_versions,
        "totals": {
            "repos_audited": len(results),
            "pass": status_counts["pass"],
            "fail": status_counts["fail"],
            "clone_error": status_counts["clone_error"],
            "timeout": status_counts["timeout"],
            "raw_bug_events": len(active_bugs),
            "unique_bug_clusters": len(clusters),
            "cumulative_repo_sec": round(total_wall_sec, 1),
            "commit_replays_attempted": total_replays_attempted,
            "commit_replays_passed": total_replays_passed,
            "commit_replays_failed": total_replays_failed,
            "commit_replays_git_parity_noncanonical": total_replays_noncanon,
            "merge_tree_sampled": total_merges_sampled,
            "merge_tree_passed": total_merges_passed,
            "merge_tree_failed": total_merges_failed,
        },
        "by_category": {k: dict(v) for k, v in sorted(cat_stats.items())},
        "by_check": {k: dict(v) for k, v in sorted(check_stats.items())},
        "bug_clusters": clusters,
        "non_pass_repos": [
            {"repo": r["repo"], "category": r["category"], "status": r["status"], "bug_count": r.get("bug_count", 0)}
            for r in results
            if r.get("status") != "pass"
        ],
    }

    out_dir.mkdir(parents=True, exist_ok=True)
    (out_dir / "corpus-summary.json").write_text(json.dumps(summary, indent=2) + "\n", encoding="utf-8")
    (out_dir / "corpus-summary.md").write_text(render_markdown(summary), encoding="utf-8")
    return summary


def render_markdown(s: Dict[str, Any]) -> str:
    t = s["totals"]
    lines: List[str] = []
    lines.append("# rgit Real-World Multi-Repo Corpus Differential Audit Summary")
    lines.append("")
    lines.append(f"- **Generated:** `{s['generated_at']}`")
    lines.append(f"- **Shards collected:** `{s['shards_collected']}`")
    lines.append(f"- **rgit:** `{', '.join(s['rgit_versions']) or 'unknown'}`")
    lines.append(f"- **Oracle:** `{', '.join(s['git_versions']) or 'unknown'}`")
    lines.append("")
    lines.append("## Executive Scorecard")
    lines.append("")
    lines.append("| Metric | Value |")
    lines.append("| --- | ---: |")
    lines.append(f"| Repos audited | {t['repos_audited']} |")
    lines.append(f"| Repos PASS | {t['pass']} |")
    lines.append(f"| Repos FAIL | {t['fail']} |")
    lines.append(f"| Clone errors / Timeouts | {t['clone_error']} / {t['timeout']} |")
    lines.append(f"| Raw bug events | {t['raw_bug_events']} |")
    lines.append(f"| Deduplicated bug clusters | {t['unique_bug_clusters']} |")
    lines.append(
        f"| Commit replays (pass / attempted / fail) | "
        f"{t['commit_replays_passed']} / {t['commit_replays_attempted']} / {t['commit_replays_failed']} |"
    )
    lines.append(
        f"| 2-parent merge-tree (pass / sampled / fail) | "
        f"{t['merge_tree_passed']} / {t['merge_tree_sampled']} / {t['merge_tree_failed']} |"
    )
    lines.append(f"| Cumulative repo-seconds | {t['cumulative_repo_sec']}s |")
    lines.append("")

    lines.append("## Breakdown by Category")
    lines.append("")
    lines.append("| Category | Repos | Pass | Fail | Clone Err | Timeout | Bug Events |")
    lines.append("| --- | ---: | ---: | ---: | ---: | ---: | ---: |")
    for cat, st in s["by_category"].items():
        lines.append(
            f"| `{cat}` | {st.get('repos', 0)} | {st.get('pass', 0)} | {st.get('fail', 0)} | "
            f"{st.get('clone_error', 0)} | {st.get('timeout', 0)} | {st.get('bugs', 0)} |"
        )
    lines.append("")

    lines.append("## Breakdown by Check")
    lines.append("")
    lines.append("| Check | Pass | Fail | Skip | Timeout |")
    lines.append("| --- | ---: | ---: | ---: | ---: |")
    for chk, st in s["by_check"].items():
        lines.append(
            f"| `{chk}` | {st.get('pass', 0)} | {st.get('fail', 0)} | "
            f"{st.get('skip', 0)} | {st.get('timeout', 0)} |"
        )
    lines.append("")

    lines.append("## Deduplicated Bug Clusters")
    lines.append("")
    if not s["bug_clusters"]:
        lines.append("Zero divergences detected across all audited repositories.")
        lines.append("")
    else:
        for idx, c in enumerate(s["bug_clusters"], 1):
            lines.append(f"### Cluster {idx}: `{c['signature']}`")
            lines.append("")
            lines.append(
                f"- **Check:** `{c['check']}` | **Reason:** `{c['reason']}` | "
                f"**Affected repos:** {c['affected_repo_count']} | **Occurrences:** {c['occurrences']}"
            )
            lines.append(f"- **Categories:** {', '.join(f'`{x}`' for x in c['categories'])}")
            lines.append(f"- **Repos:** {', '.join(f'`{x}`' for x in c['affected_repos'][:10])}")
            for ex in c["examples"]:
                sub = f" ({ex['sub_id'][:12]})" if ex.get("sub_id") else ""
                lines.append(f"- **Example (`{ex['repo']}`{sub}):** `rgit_rc={ex['rgit_rc']}`, `git_rc={ex['git_rc']}`")
                if ex.get("repro_cmd"):
                    lines.append(f"  - Repro: `{ex['repro_cmd']}`")
                if ex.get("rgit_stderr_excerpt"):
                    lines.append(f"  - `rgit stderr`: `{ex['rgit_stderr_excerpt'][:200]}`")
            lines.append("")

    if s["non_pass_repos"]:
        lines.append("## Non-Pass Repositories")
        lines.append("")
        lines.append("| Repo | Category | Status | Bugs |")
        lines.append("| --- | --- | --- | ---: |")
        for r in s["non_pass_repos"]:
            lines.append(f"| `{r['repo']}` | `{r['category']}` | `{r['status']}` | {r['bug_count']} |")
        lines.append("")

    return "\n".join(lines)


def main() -> int:
    parser = argparse.ArgumentParser(description="Aggregate rgit corpus audit shard outputs.")
    parser.add_argument("--input-dir", type=Path, required=True, help="Directory containing shard_* files")
    parser.add_argument("--out-dir", type=Path, default=None, help="Output directory (defaults to --input-dir)")
    args = parser.parse_args()

    out_dir = args.out_dir or args.input_dir
    summary = aggregate(args.input_dir, out_dir)
    t = summary["totals"]
    print(
        f"Aggregated {t['repos_audited']} repos ({t['pass']} pass, {t['fail']} fail, "
        f"{t['clone_error']} clone_err, {t['timeout']} timeout) -> "
        f"{t['unique_bug_clusters']} unique bug clusters ({t['raw_bug_events']} raw events). "
        f"Wrote {out_dir / 'corpus-summary.md'} and {out_dir / 'corpus-summary.json'}."
    )
    return 0


if __name__ == "__main__":
    sys.exit(main())
