#!/usr/bin/env python3
"""Decide whether an expensive CI gate must run for the current event.

Pull request runs check out GitHub's synthetic merge commit, whose first parent
is the base branch tip the PR was merged against. The PR's effective change set
is therefore exactly `git diff HEAD^1 HEAD`. Any other event, any unexpected
history shape and any Git failure fail safe: the gate runs.

Gates:
  rust-tests  Skip only when every changed path is documentation (`docs/**` or
              a top-level `*.md`). No Rust test reads those files.
  anneal      Run only when a path that feeds `cargo anneal verify` or
              `formal/anneal/check_mutations.py` changed.

The decision is written to `$GITHUB_OUTPUT` as `run=true|false` and explained
in `$GITHUB_STEP_SUMMARY`.
"""

import argparse
import os
import subprocess
import sys

ANNEAL_PREFIXES = (
    "crates/rgit-kernel/",
    "formal/anneal/",
    ".cargo/",
)
ANNEAL_FILES = (
    ".github/workflows/anneal.yml",
    "Cargo.toml",
    "Cargo.lock",
    "rust-toolchain",
    "rust-toolchain.toml",
    "scripts/ci-changed-paths.py",
)


def is_docs_only(path):
    return path.startswith("docs/") or ("/" not in path and path.endswith(".md"))


def feeds_anneal(path):
    return path in ANNEAL_FILES or path.startswith(ANNEAL_PREFIXES)


def decide(gate, paths):
    """Return (run, reason) for a non-empty list of changed repository paths."""
    if not paths:
        return True, "the pull request reports no changed paths, so the gate runs"
    if gate == "rust-tests":
        code = [path for path in paths if not is_docs_only(path)]
        if code:
            return True, f"{len(code)} of {len(paths)} changed paths are not documentation"
        return False, f"all {len(paths)} changed paths are documentation (`docs/**` or top-level `*.md`)"
    matched = [path for path in paths if feeds_anneal(path)]
    if matched:
        return True, f"{len(matched)} changed paths feed Anneal, starting with `{matched[0]}`"
    return False, f"none of the {len(paths)} changed paths feed Anneal"


def git(*args):
    return subprocess.run(
        ["git", *args], check=True, capture_output=True
    ).stdout


def pull_request_paths():
    parents = git("rev-list", "--parents", "-n", "1", "HEAD").split()
    if len(parents) != 3:
        raise ValueError("HEAD is not the pull request merge commit")
    output = git("diff", "--name-only", "--no-renames", "-z", "HEAD^1", "HEAD")
    return [
        entry.decode("utf-8", "surrogateescape")
        for entry in output.split(b"\0")
        if entry
    ]


def classify(gate):
    event = os.environ.get("GITHUB_EVENT_NAME", "")
    if event != "pull_request":
        return True, f"`{event or 'local'}` events always run the full gate", []
    try:
        paths = pull_request_paths()
    except (OSError, ValueError, subprocess.CalledProcessError) as error:
        return True, f"changed paths could not be determined ({error}), so the gate runs", []
    run, reason = decide(gate, paths)
    return run, reason, paths


def append(variable, text):
    target = os.environ.get(variable)
    if target:
        with open(target, "a", encoding="utf-8") as handle:
            handle.write(text)


def self_test():
    cases = [
        ("rust-tests", [], True),
        ("rust-tests", ["docs/compatibility.md"], False),
        ("rust-tests", ["README.md", "docs/decisions/0001-x.md"], False),
        ("rust-tests", ["docs/notes.txt", "AGENTS.md"], False),
        ("rust-tests", ["crates/rgit-cli/README.md"], True),
        ("rust-tests", ["docs/a.md", "crates/rgit-core/src/lib.rs"], True),
        ("rust-tests", [".github/workflows/ci.yml"], True),
        ("rust-tests", ["formal/spec/README.md"], True),
        ("anneal", [], True),
        ("anneal", ["docs/a.md"], False),
        ("anneal", ["crates/rgit-core/src/lib.rs"], False),
        ("anneal", [".github/workflows/ci.yml"], False),
        ("anneal", ["crates/rgit-kernel/src/dag.rs"], True),
        ("anneal", ["crates/rgit-kernel-extra/src/lib.rs"], False),
        ("anneal", ["formal/anneal/Proof.lean"], True),
        ("anneal", [".github/workflows/anneal.yml"], True),
        ("anneal", ["Cargo.toml"], True),
        ("anneal", ["crates/rgit-core/Cargo.toml"], False),
        ("anneal", ["Cargo.lock"], True),
        ("anneal", ["rust-toolchain.toml"], True),
        ("anneal", [".cargo/config.toml"], True),
        ("anneal", ["scripts/ci-changed-paths.py"], True),
    ]
    failures = 0
    for gate, paths, expected in cases:
        actual, _ = decide(gate, paths)
        if actual != expected:
            failures += 1
            print(f"FAIL {gate} {paths}: expected {expected}, got {actual}", file=sys.stderr)
    if failures:
        return 1
    print(f"ci-changed-paths self-test: {len(cases)} cases passed")
    return 0


def main():
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("gate", nargs="?", choices=["rust-tests", "anneal"])
    parser.add_argument("--self-test", action="store_true")
    args = parser.parse_args()
    if args.self_test:
        return self_test()
    if not args.gate:
        parser.error("a gate is required unless --self-test is given")
    run, reason, paths = classify(args.gate)
    verdict = "runs" if run else "skipped"
    print(f"{args.gate}: {verdict}; {reason}")
    for path in paths[:50]:
        print(f"  {path}")
    append("GITHUB_OUTPUT", f"run={'true' if run else 'false'}\n")
    append("GITHUB_STEP_SUMMARY", f"### `{args.gate}` gate {verdict}\n\n{reason[0].upper()}{reason[1:]}.\n\n")
    return 0


if __name__ == "__main__":
    sys.exit(main())
