#!/usr/bin/env python3
"""Decide whether an expensive CI gate must run for the current event.

Pull request runs check out GitHub's synthetic merge commit, whose first parent
is the base branch tip the PR was merged against. The PR's effective change set
is therefore exactly `git diff HEAD^1 HEAD`. Any unexpected history shape and
any Git failure fail safe: the gate runs in full.

Gates:
  rust-tests  Skip only when every changed path is documentation (`docs/**` or
              a top-level `*.md`). No Rust test reads those files. Only pull
              requests are classified; every other event runs the tests.
  anneal      Classify pull requests and pushes to `main`:
              - full: a change to Anneal infrastructure (`formal/anneal/**`,
                `.cargo/**`, the workflow, the workspace manifest or lockfile,
                the toolchain file, this script), the kernel manifest or crate
                root (`src/lib.rs`), or a verified kernel source whose
                dependents carry no mutant;
              - scoped: only verified kernel sources (request.json
                `compilation.source_files`) changed. `cargo anneal verify`
                still checks every root; `check_mutations.py` runs only the
                mutants in the changed sources and the verified sources that
                import them;
              - skipped: nothing that feeds Anneal changed (for example kernel
                tests or an unverified kernel module).
              `schedule` and `workflow_dispatch` always run in full.

Writes `run=true|false` to `$GITHUB_OUTPUT` (and, for `anneal`,
`mutation_sources=` with comma-separated kernel sources, empty for a full
sweep), and explains the decision in `$GITHUB_STEP_SUMMARY`.
"""

import argparse
import importlib.util
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import tempfile

ROOT = Path(__file__).resolve().parents[1]
KERNEL = "crates/rgit-kernel/"
ANNEAL_PREFIXES = (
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
    KERNEL + "Cargo.toml",
    KERNEL + "build.rs",
)
# The crate root defines the shared error and buffer helpers every module uses.
KERNEL_ROOT = "src/lib.rs"
ZERO = "0" * 40


def is_docs_only(path):
    return path.startswith("docs/") or ("/" not in path and path.endswith(".md"))


class Kernel:
    """Verified kernel sources, their mutants and who imports whom."""

    def __init__(self, sources, mutation_sources, imports):
        self.sources = set(sources)
        self.mutation_sources = set(mutation_sources)
        # imports[a] = verified sources that `a` refers to.
        self.imports = imports

    @classmethod
    def load(cls, root=ROOT):
        anneal = root / "formal" / "anneal"
        request = json.loads((anneal / "request.json").read_text(encoding="utf-8"))
        sources = request["compilation"]["source_files"]
        spec = importlib.util.spec_from_file_location("check_mutations", anneal / "check_mutations.py")
        module = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(module)
        mutation_sources = {source for source, _, _, _ in module.MUTATIONS}
        modules = {Path(source).stem: source for source in sources if source != KERNEL_ROOT}
        imports = {}
        for source in sources:
            text = (root / KERNEL / source).read_text(encoding="utf-8")
            text = re.sub(r"//[^\n]*", "", text)
            # Over-approximate: any `name::` path or a name inside `use crate::...;`.
            words = set(re.findall(r"\b(\w+)::", text))
            for statement in re.findall(r"\buse\s+crate::[^;]*;", text, re.S):
                words.update(re.findall(r"\w+", statement))
            imports[source] = {modules[word] for word in words if word in modules} - {source}
        return cls(sources, mutation_sources, imports)

    def dependents(self, source):
        """`source` and every verified source that imports it, transitively."""
        closure = {source}
        changed = True
        while changed:
            changed = False
            for importer, targets in self.imports.items():
                if importer not in closure and targets & closure:
                    closure.add(importer)
                    changed = True
        return closure


def decide(gate, paths, kernel=None):
    """Return (run, reason, mutation_sources) for a list of changed paths.

    `mutation_sources` is empty for a full sweep and for a skipped gate.
    """
    if not paths:
        return True, "no changed paths were reported, so the gate runs in full", []
    if gate == "rust-tests":
        code = [path for path in paths if not is_docs_only(path)]
        if code:
            return True, f"{len(code)} of {len(paths)} changed paths are not documentation", []
        return False, f"all {len(paths)} changed paths are documentation (`docs/**` or top-level `*.md`)", []
    kernel = kernel or Kernel.load()
    full = [path for path in paths if path in ANNEAL_FILES or path.startswith(ANNEAL_PREFIXES)]
    if full:
        return True, f"`{full[0]}` changes Anneal inputs, so every mutant runs", []
    verified = sorted(
        path.removeprefix(KERNEL) for path in paths
        if path.startswith(KERNEL) and path.removeprefix(KERNEL) in kernel.sources
    )
    if not verified:
        return False, f"none of the {len(paths)} changed paths feed Anneal", []
    if KERNEL_ROOT in verified:
        return True, f"`{KERNEL}{KERNEL_ROOT}` is the kernel crate root, so every mutant runs", []
    selected = set()
    for source in verified:
        mutants = kernel.dependents(source) & kernel.mutation_sources
        if not mutants:
            return True, (f"no mutant covers `{KERNEL}{source}` or the verified sources that import it, "
                          "so every mutant runs"), []
        selected |= mutants
    selected = sorted(selected)
    return True, (f"{len(verified)} verified kernel sources changed; `cargo anneal verify` checks every root "
                  f"and the mutants in {', '.join(f'`{source}`' for source in selected)} run"), selected


def git(*args):
    return subprocess.run(
        ["git", *args], check=True, capture_output=True
    ).stdout


def diff_paths(base):
    output = git("diff", "--name-only", "--no-renames", "-z", base, "HEAD")
    return [
        entry.decode("utf-8", "surrogateescape")
        for entry in output.split(b"\0")
        if entry
    ]


def pull_request_paths():
    parents = git("rev-list", "--parents", "-n", "1", "HEAD").split()
    if len(parents) != 3:
        raise ValueError("HEAD is not the pull request merge commit")
    return diff_paths("HEAD^1")


def push_paths():
    """Diff a push to `main` against the commit it replaced.

    Uses the event's `before` commit only when the push is a fast-forward that
    the shallow checkout contains; anything else raises, so the gate runs.
    """
    event_path = os.environ.get("GITHUB_EVENT_PATH")
    if not event_path:
        raise ValueError("GITHUB_EVENT_PATH is not set")
    with open(event_path, encoding="utf-8") as handle:
        event = json.load(handle)
    before = event.get("before") or ""
    if event.get("forced") or not re.fullmatch(r"[0-9a-f]{40}", before) or before == ZERO:
        raise ValueError("the push is forced, creates the branch or has no previous commit")
    head = git("rev-parse", "HEAD").decode().strip()
    if event.get("after") and event["after"] != head:
        raise ValueError("HEAD is not the pushed commit")
    parent = git("rev-parse", "--verify", "--quiet", "HEAD^1^{commit}").decode().strip()
    if before != parent:
        raise ValueError("the push contains more than one commit")
    return diff_paths(before)


def classify(gate):
    event = os.environ.get("GITHUB_EVENT_NAME", "")
    if event == "pull_request":
        collect = pull_request_paths
    elif event == "push" and gate == "anneal":
        collect = push_paths
    else:
        return True, f"`{event or 'local'}` events always run the full gate", [], []
    try:
        paths = collect()
    except (OSError, ValueError, subprocess.CalledProcessError) as error:
        return True, f"changed paths could not be determined ({error}), so the gate runs in full", [], []
    run, reason, sources = decide(gate, paths)
    return run, reason, paths, sources


def append(variable, text):
    target = os.environ.get(variable)
    if target:
        with open(target, "a", encoding="utf-8") as handle:
            handle.write(text)


def self_test():
    kernel = Kernel.load()
    full, skip = (True, []), (False, [])
    cases = [
        ("rust-tests", [], full),
        ("rust-tests", ["docs/compatibility.md"], skip),
        ("rust-tests", ["README.md", "docs/decisions/0001-x.md"], skip),
        ("rust-tests", ["docs/notes.txt", "AGENTS.md"], skip),
        ("rust-tests", ["crates/rgit-cli/README.md"], full),
        ("rust-tests", ["docs/a.md", "crates/rgit-core/src/lib.rs"], full),
        ("rust-tests", [".github/workflows/ci.yml"], full),
        ("rust-tests", ["formal/spec/README.md"], full),
        ("anneal", [], full),
        ("anneal", ["docs/a.md"], skip),
        ("anneal", ["crates/rgit-core/src/lib.rs"], skip),
        ("anneal", [".github/workflows/ci.yml"], skip),
        ("anneal", ["crates/rgit-kernel-extra/src/lib.rs"], skip),
        ("anneal", ["crates/rgit-kernel/tests/merge.rs"], skip),
        ("anneal", ["crates/rgit-kernel/src/other.rs"], skip),
        ("anneal", ["crates/rgit-kernel/README.md"], skip),
        ("anneal", ["crates/rgit-kernel/src/merge.rs"], (True, ["src/merge.rs"])),
        ("anneal", ["crates/rgit-kernel/src/dag.rs"], (True, ["src/dag.rs"])),
        ("anneal", ["crates/rgit-kernel/src/merge.rs", "crates/rgit-kernel/src/pack.rs",
                    "crates/rgit-kernel/tests/kernel.rs", "docs/a.md"],
         (True, ["src/merge.rs", "src/pack.rs"])),
        # `ssh_argv` imports `transport`, so a transport change re-runs both.
        ("anneal", ["crates/rgit-kernel/src/transport.rs"], (True, ["src/ssh_argv.rs", "src/transport.rs"])),
        # Verified sources select their own mutants and those of their importers.
        ("anneal", [KERNEL + "src/oid.rs"],
         (True, ["src/commit_graph.rs", "src/index.rs", "src/merge.rs", "src/oid.rs",
                 "src/resolve_undo.rs", "src/tree.rs", "src/write_plan.rs"])),
        ("anneal", [KERNEL + "src/path.rs"],
         (True, ["src/index.rs", "src/path.rs", "src/tree.rs", "src/write_plan.rs"])),
        ("anneal", [KERNEL + "src/merge.rs", KERNEL + "src/path.rs"],
         (True, ["src/index.rs", "src/merge.rs", "src/path.rs", "src/tree.rs", "src/write_plan.rs"])),
        ("anneal", [KERNEL + "src/refname.rs"], (True, ["src/refname.rs", "src/write_plan.rs"])),
        ("anneal", ["crates/rgit-kernel/src/lib.rs"], full),
        ("anneal", ["crates/rgit-kernel/src/merge.rs", "crates/rgit-kernel/src/lib.rs"], full),
        ("anneal", ["crates/rgit-kernel/Cargo.toml"], full),
        ("anneal", ["formal/anneal/Proof.lean"], full),
        ("anneal", ["formal/anneal/request.json", "crates/rgit-kernel/src/merge.rs"], full),
        ("anneal", [".github/workflows/anneal.yml"], full),
        ("anneal", ["Cargo.toml"], full),
        ("anneal", ["crates/rgit-core/Cargo.toml"], skip),
        ("anneal", ["Cargo.lock"], full),
        ("anneal", ["rust-toolchain.toml"], full),
        ("anneal", [".cargo/config.toml"], full),
        ("anneal", ["scripts/ci-changed-paths.py"], full),
    ]
    # A verified source with no mutant and no covered importers forces a full run.
    uncovered, covered = "src/uncovered.rs", "src/covered.rs"
    synthetic = Kernel({uncovered, covered}, {covered}, {})
    fallback_cases = [
        ("anneal", [KERNEL + uncovered], full),
        ("anneal", [KERNEL + covered, KERNEL + uncovered], full),
    ]
    failures = 0
    for test_kernel, test_cases in ((kernel, cases), (synthetic, fallback_cases)):
        for gate, paths, expected in test_cases:
            run, _, sources = decide(gate, paths, test_kernel)
            if (run, sources) != expected:
                failures += 1
                print(f"FAIL {gate} {paths}: expected {expected}, got {(run, sources)}", file=sys.stderr)
    for gate in ("rust-tests", "anneal"):
        for event in ("schedule", "workflow_dispatch", ""):
            os.environ["GITHUB_EVENT_NAME"] = event
            run, _, _, sources = classify(gate)
            if (run, sources) != full:
                failures += 1
                print(f"FAIL {gate} `{event}` event: expected a full run", file=sys.stderr)
            cases.append((gate, event, full))
    # Pushes that cannot be diffed safely run in full.
    os.environ["GITHUB_EVENT_NAME"] = "push"
    with tempfile.TemporaryDirectory() as temporary:
        for payload in ({"forced": True, "before": "1" * 40}, {"before": ZERO}, {"before": "short"}, None):
            event_path = Path(temporary) / "event.json"
            if payload is None:
                os.environ.pop("GITHUB_EVENT_PATH", None)
            else:
                event_path.write_text(json.dumps(payload), encoding="utf-8")
                os.environ["GITHUB_EVENT_PATH"] = str(event_path)
            run, _, _, sources = classify("anneal")
            if (run, sources) != full:
                failures += 1
                print(f"FAIL anneal push {payload}: expected a full run", file=sys.stderr)
            cases.append(("anneal", payload, full))
    # Every mutation source must be a verified source, or scoping would drop it.
    if not kernel.mutation_sources <= kernel.sources:
        failures += 1
        print("FAIL check_mutations.py mutates an unverified source", file=sys.stderr)
    if failures:
        return 1
    print(f"ci-changed-paths self-test: {len(cases) + len(fallback_cases)} cases passed")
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
    run, reason, paths, sources = classify(args.gate)
    verdict = ("runs scoped" if sources else "runs") if run else "skipped"
    print(f"{args.gate}: {verdict}; {reason}")
    for path in paths[:50]:
        print(f"  {path}")
    output = f"run={'true' if run else 'false'}\n"
    if args.gate == "anneal":
        output += f"mutation_sources={','.join(sources)}\n"
    append("GITHUB_OUTPUT", output)
    append("GITHUB_STEP_SUMMARY", f"### `{args.gate}` gate {verdict}\n\n{reason[0].upper()}{reason[1:]}.\n\n")
    return 0


if __name__ == "__main__":
    sys.exit(main())
