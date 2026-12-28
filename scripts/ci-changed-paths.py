#!/usr/bin/env python3
"""Decide whether an expensive CI gate must run and what platform scopes it needs.

Pull request runs check out GitHub's synthetic merge commit, whose first parent
is the base branch tip the PR was merged against. The PR's effective change set
is therefore exactly `git diff HEAD^1 HEAD`. Verified fast-forward `push` runs
on `main` compare `before..after` from `$GITHUB_EVENT_PATH`. Any unexpected
history shape and any Git failure fail safe: every gate runs in full.

Gates:
  rust-tests  Compute per-platform scopes (`linux_scope`, `macos_scope`,
              `windows_scope`) plus `extra_cli_modules`, `macos_shards`,
              `macos_shard_count`, `windows_shards`, and `windows_shard_count`:
              - `schedule`, `workflow_dispatch`, `ci:full` PR label, unknown
                events, or unverifiable diffs run `full` on all three platforms
                (Linux 1 lane, macOS 2 shards, Windows 4 balanced shards);
              - docs-and-skills-only pull requests (`docs/**`, `.agents/skills/**`,
                or top-level `*.md`) skip all three platforms (`run=false`, all
                scopes `skip`);
              - shared build/CI/fsx-core changes (`Cargo.toml`, `Cargo.lock`,
                `rust-toolchain*`, `.cargo/**`, `.github/workflows/ci.yml`,
                `scripts/ci-changed-paths.py`, `scripts/run-ci-shard.py`,
                `crates/rgit-core/src/fsx/mod.rs`,
                `crates/rgit-core/src/fsx/portable.rs`) run `full` on all three
                platforms;
              - ordinary portable PRs and verified fast-forward portable `main`
                pushes use Linux as the full workhorse (`linux_scope=full`),
                run a focused 1-lane native suite on macOS
                (`macos_scope=native`), and run 2 balanced native shards on
                Windows (`windows_scope=native`), including any directly
                edited `cli_suite` modules;
              - macOS-native changes (`crates/rgit-fs-macos/**`,
                `crates/rgit-core/src/fsx/unix.rs`,
                `crates/rgit-core/src/fsmonitor.rs`) escalate `macos_scope=full`
                (2 shards); PRs confined to `crates/rgit-fs-macos/**` (and/or
                macOS-only tests) run `linux_scope=targeted` and skip Windows;
              - Windows-native changes (`crates/rgit-fs-win/**`,
                `crates/rgit-core/src/fsx/windows.rs`,
                `crates/rgit-core/src/fsmonitor.rs`) escalate
                `windows_scope=full` (4 balanced shards); PRs confined to
                `crates/rgit-fs-win/**` run `linux_scope=targeted` and skip
                macOS;
              - PRs confined to standalone `crates/rgit-cli/tests/<mod>.rs`
                files (not `cli_suite.rs` or shared support harnesses) narrow
                Linux to `targeted` (lib/bins/doc + `core_suite` + edited CLI
                modules) while keeping `native` macOS/Windows (+ edited modules).
  style       Skip `Format and Clippy` on docs-and-skills-only pull requests
              (`docs/**`, `.agents/skills/**`, or top-level `*.md`). Any
              non-documentation path (including
              `Cargo.*`, `crates/**`, `scripts/**`, `.github/**`, `formal/**`,
              `rust-toolchain*`, `deny.toml`, `about.toml`, `licenses/**`,
              `THIRD_PARTY_LICENSES`, `.cargo/**`), `ci:full`, `push`,
              `schedule`, `workflow_dispatch`, or any unverifiable diff runs in
              full.
  formal-spec Run Lean specification build and requirement traceability audit
              when a pull request touches `formal/**`, `crates/**`,
              `scripts/**`, `docs/decisions/**`, or
              `.github/workflows/formal-spec.yml`. Non-matching docs-only PRs
              skip the Lean/Lake build and succeed immediately. `ci:full`,
              `push`, `schedule`, `workflow_dispatch`, and unverifiable diffs
              always run in full.
  anneal      Classify pull requests and verified fast-forward `push` runs on
              `main`:
              - full: a change to Anneal infrastructure (`formal/anneal/**`,
                `.cargo/**`, the workflow, the workspace manifest or lockfile,
                the toolchain file, this script), the kernel manifest or crate
                root (`src/lib.rs`), a verified kernel source whose dependents
                carry no mutant, or any Anneal-input change on a `push` to
                `main`;
              - scoped (pull requests only): only verified kernel sources
                (request.json `compilation.source_files`) changed.
                `cargo anneal verify` still checks every root;
                `check_mutations.py` runs only the mutants in the changed
                sources and the verified sources that import them;
              - skipped: nothing that feeds Anneal changed (for example kernel
                tests, an unverified kernel module, `rgit-core`, `rgit-cli`, or
                docs).
              Unverifiable push diffs, `ci:full`, `schedule`, and
              `workflow_dispatch` always run in full.

Writes gate outputs to `$GITHUB_OUTPUT` and explains the decision in
`$GITHUB_STEP_SUMMARY`.
"""

import argparse
import importlib.util
import json
import os
from pathlib import Path
import re
import subprocess
import sys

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

FULL_PLATFORM_PREFIXES = (
    ".cargo/",
)
FULL_PLATFORM_FILES = (
    ".github/workflows/ci.yml",
    "Cargo.toml",
    "Cargo.lock",
    "rust-toolchain",
    "rust-toolchain.toml",
    "scripts/ci-changed-paths.py",
    "scripts/run-ci-shard.py",
    "crates/rgit-core/src/fsx/mod.rs",
    "crates/rgit-core/src/fsx/portable.rs",
)
MACOS_FULL_PREFIXES = (
    "crates/rgit-fs-macos/",
)
MACOS_FULL_FILES = (
    "crates/rgit-core/src/fsx/unix.rs",
    "crates/rgit-core/src/fsmonitor.rs",
)
WINDOWS_FULL_PREFIXES = (
    "crates/rgit-fs-win/",
)
WINDOWS_FULL_FILES = (
    "crates/rgit-core/src/fsx/windows.rs",
    "crates/rgit-core/src/fsmonitor.rs",
)
CLI_TESTS_PREFIX = "crates/rgit-cli/tests/"
CLI_SUPPORT_ROOTS = {
    "cli_suite",
    "fs_hardening_support",
    "lifecycle_support",
    "support",
    "wave6_support",
}
FORMAL_SPEC_PREFIXES = (
    "formal/",
    "crates/",
    "scripts/",
    "docs/decisions/",
)
FORMAL_SPEC_FILES = (
    ".github/workflows/formal-spec.yml",
)
ZERO_SHA = "0" * 40


def is_docs_only(path):
    return (
        path.startswith("docs/")
        or path.startswith(".agents/skills/")
        or ("/" not in path and path.endswith(".md"))
    )


def cli_test_module_for_path(path):
    """Return the top-level `cli_suite` module name for a standalone test file, or None."""
    if not path.startswith(CLI_TESTS_PREFIX) or not path.endswith(".rs"):
        return None
    rel = path.removeprefix(CLI_TESTS_PREFIX)
    parts = Path(rel).parts
    if not parts:
        return None
    # `tests/cli_suite/<mod>.rs` declares `mod <mod>;` in `cli_suite.rs`.
    if parts[0] == "cli_suite" and len(parts) == 2:
        mod = Path(parts[1]).stem
        return None if mod in CLI_SUPPORT_ROOTS else mod
    # Top-level `tests/<mod>.rs` or `tests/<mod>/...`.
    mod = Path(parts[0]).stem
    if mod in CLI_SUPPORT_ROOTS:
        return None
    return mod


def is_macos_only_test_path(path):
    mod = cli_test_module_for_path(path)
    return bool(mod and (mod.startswith("apfs_") or mod.startswith("cow_")))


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


def full_rust_plan(reason):
    return {
        "run": True,
        "linux_scope": "full",
        "macos_scope": "full",
        "windows_scope": "full",
        "extra_cli_modules": [],
        "reason": reason,
    }


def decide_rust_tests(paths, event="pull_request", full_requested=False, existing_modules=None):
    """Return the per-platform plan dict for `rust-tests`."""
    if full_requested:
        return full_rust_plan("`ci:full` requested full cross-platform test matrices")
    if event not in {"pull_request", "push"}:
        return full_rust_plan(f"`{event or 'local'}` events always run full cross-platform matrices")
    if not paths:
        return full_rust_plan("no changed paths were reported, so all platforms run in full")

    code = [path for path in paths if not is_docs_only(path)]
    if not code:
        if event == "pull_request":
            return {
                "run": False,
                "linux_scope": "skip",
                "macos_scope": "skip",
                "windows_scope": "skip",
                "extra_cli_modules": [],
                "reason": f"all {len(paths)} changed paths are documentation or agent skills (`docs/**`, `.agents/skills/**`, or top-level `*.md`)",
            }
        return {
            "run": True,
            "linux_scope": "full",
            "macos_scope": "native",
            "windows_scope": "native",
            "extra_cli_modules": [],
            "reason": "documentation push to main runs full Linux and native macOS/Windows gates",
        }

    full_triggers = [
        path for path in code
        if path in FULL_PLATFORM_FILES or path.startswith(FULL_PLATFORM_PREFIXES)
    ]
    if full_triggers:
        return full_rust_plan(f"`{full_triggers[0]}` changes shared build, CI, or fsx core inputs")

    macos_triggered = any(
        path in MACOS_FULL_FILES or path.startswith(MACOS_FULL_PREFIXES)
        for path in code
    )
    windows_triggered = any(
        path in WINDOWS_FULL_FILES or path.startswith(WINDOWS_FULL_PREFIXES)
        for path in code
    )

    edited_cli_modules = sorted({
        mod for path in code
        if (mod := cli_test_module_for_path(path)) is not None
        and (existing_modules is None or mod in existing_modules)
    })

    # Pull-request-only narrowing for platform-exclusive FFI crates and standalone CLI tests.
    if event == "pull_request":
        if all(path.startswith(MACOS_FULL_PREFIXES) or is_macos_only_test_path(path) for path in code):
            return {
                "run": True,
                "linux_scope": "targeted",
                "macos_scope": "full",
                "windows_scope": "skip",
                "extra_cli_modules": edited_cli_modules,
                "reason": "changes are confined to macOS/APFS code; running full macOS (2 shards), targeted Linux, and skipping Windows",
            }
        if all(path.startswith(WINDOWS_FULL_PREFIXES) for path in code):
            return {
                "run": True,
                "linux_scope": "targeted",
                "macos_scope": "skip",
                "windows_scope": "full",
                "extra_cli_modules": [],
                "reason": "changes are confined to `crates/rgit-fs-win/`; running full Windows (4 shards), targeted Linux, and skipping macOS",
            }
        all_standalone_cli_tests = all(cli_test_module_for_path(path) is not None for path in code)
        if all_standalone_cli_tests and edited_cli_modules:
            # Verify no edited standalone test file was deleted without being in existing_modules.
            expected_mods = {cli_test_module_for_path(path) for path in code}
            if existing_modules is None or expected_mods <= set(existing_modules):
                return {
                    "run": True,
                    "linux_scope": "targeted",
                    "macos_scope": "native",
                    "windows_scope": "native",
                    "extra_cli_modules": edited_cli_modules,
                    "reason": (
                        f"changes are confined to standalone CLI test module(s) "
                        f"{', '.join(f'`{m}`' for m in edited_cli_modules)}; running targeted Linux "
                        "and native macOS/Windows suites"
                    ),
                }

    macos_scope = "full" if macos_triggered else "native"
    windows_scope = "full" if windows_triggered else "native"
    return {
        "run": True,
        "linux_scope": "full",
        "macos_scope": macos_scope,
        "windows_scope": windows_scope,
        "extra_cli_modules": edited_cli_modules,
        "reason": (
            f"{len(code)} of {len(paths)} changed paths are code; "
            f"linux=full, macos={macos_scope}, windows={windows_scope}"
        ),
    }


def decide(gate, paths, kernel=None):
    """Return (run, reason, mutation_sources) for a list of changed paths.

    `mutation_sources` is empty for a full sweep and for a skipped gate.
    """
    if not paths:
        return True, "no changed paths were reported, so the gate runs in full", []
    if gate == "rust-tests":
        plan = decide_rust_tests(paths, event="pull_request")
        return plan["run"], plan["reason"], []
    if gate == "style":
        code = [path for path in paths if not is_docs_only(path)]
        if not code:
            return False, f"all {len(paths)} changed paths are documentation or agent skills (`docs/**`, `.agents/skills/**`, or top-level `*.md`)", []
        return True, f"`{code[0]}` requires format, dependency audit, and Clippy checks", []
    if gate == "formal-spec":
        triggers = [
            path for path in paths
            if path in FORMAL_SPEC_FILES or path.startswith(FORMAL_SPEC_PREFIXES)
        ]
        if not triggers:
            return False, f"none of the {len(paths)} changed paths affect formal specification or traceability", []
        return True, f"`{triggers[0]}` affects Lean specification or requirement traceability", []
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


def load_event_payload():
    event_path = os.environ.get("GITHUB_EVENT_PATH", "").strip()
    if not event_path:
        return {}
    try:
        return json.loads(Path(event_path).read_text(encoding="utf-8"))
    except (OSError, ValueError):
        return {}


def has_full_label(payload):
    override = os.environ.get("CI_FULL_LABEL", "").strip().lower()
    if override in {"1", "true", "yes"}:
        return True
    labels = payload.get("pull_request", {}).get("labels", [])
    if not isinstance(labels, list):
        return False
    return any(isinstance(item, dict) and item.get("name") == "ci:full" for item in labels)


def push_paths(payload):
    before = str(payload.get("before", "")).strip()
    after = str(payload.get("after", "")).strip()
    if not before or before == ZERO_SHA or not after or after == ZERO_SHA:
        raise ValueError("missing push before/after commit SHAs")
    head = git("rev-parse", "HEAD").decode("ascii").strip()
    if head != after:
        raise ValueError(f"HEAD {head} does not match push after {after}")
    git("merge-base", "--is-ancestor", before, "HEAD")
    return diff_paths(before)


def declared_cli_modules(root=ROOT):
    suite = root / "crates" / "rgit-cli" / "tests" / "cli_suite.rs"
    if not suite.is_file():
        return None
    return set(re.findall(r"^mod (\w+);$", suite.read_text(encoding="utf-8"), re.MULTILINE))


def classify(gate):
    event = os.environ.get("GITHUB_EVENT_NAME", "")
    if gate == "rust-tests":
        payload = load_event_payload()
        if has_full_label(payload):
            plan = full_rust_plan("PR has `ci:full` label")
            return True, plan["reason"], [], [], plan
        if event == "pull_request":
            collect = pull_request_paths
        elif event == "push":
            collect = lambda: push_paths(payload)
        else:
            plan = full_rust_plan(f"`{event or 'local'}` events always run full cross-platform matrices")
            return True, plan["reason"], [], [], plan
        try:
            paths = collect()
        except (OSError, ValueError, subprocess.CalledProcessError) as error:
            plan = full_rust_plan(f"changed paths could not be determined ({error}), so all platforms run in full")
            return True, plan["reason"], [], [], plan
        plan = decide_rust_tests(
            paths,
            event=event,
            full_requested=False,
            existing_modules=declared_cli_modules(),
        )
        return plan["run"], plan["reason"], paths, [], plan

    if event == "pull_request":
        payload = load_event_payload()
        if has_full_label(payload):
            return True, "PR has `ci:full` label, so the gate runs in full", [], [], None
        collect = pull_request_paths
    elif gate == "anneal" and event == "push":
        payload = load_event_payload()
        collect = lambda: push_paths(payload)
    else:
        return True, f"`{event or 'local'}` events always run the full gate", [], [], None
    try:
        paths = collect()
    except (OSError, ValueError, subprocess.CalledProcessError) as error:
        return True, f"changed paths could not be determined ({error}), so the gate runs in full", [], [], None
    run, reason, sources = decide(gate, paths)
    if gate == "anneal" and event == "push" and run and sources:
        return True, f"{reason} (push to main runs every mutant in full)", paths, [], None
    return run, reason, paths, sources, None


def shards_for_scope(scope, full_count, native_count=1):
    if scope == "full":
        return list(range(1, full_count + 1))
    if scope == "native":
        return list(range(1, native_count + 1))
    return []


def append(variable, text):
    target = os.environ.get(variable)
    if target:
        with open(target, "a", encoding="utf-8") as handle:
            handle.write(text)


def self_test():
    kernel = Kernel.load()
    existing_cli = declared_cli_modules()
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
        ("style", [], full),
        ("style", ["docs/compatibility.md"], skip),
        ("style", ["README.md", "docs/decisions/0001-x.md"], skip),
        ("style", ["docs/notes.txt", "AGENTS.md"], skip),
        ("style", ["crates/rgit-cli/README.md"], full),
        ("style", ["docs/a.md", "crates/rgit-core/src/lib.rs"], full),
        ("style", ["Cargo.toml"], full),
        ("style", ["Cargo.lock"], full),
        ("style", ["rust-toolchain.toml"], full),
        ("style", ["deny.toml"], full),
        ("style", ["about.toml"], full),
        ("style", ["licenses/about.hbs"], full),
        ("style", ["THIRD_PARTY_LICENSES"], full),
        ("style", ["scripts/check-policy.py"], full),
        ("style", [".github/workflows/ci.yml"], full),
        ("style", ["formal/spec/README.md"], full),
        ("formal-spec", [], full),
        ("formal-spec", ["README.md", "docs/compatibility.md", "docs/ci.md", "AGENTS.md"], skip),
        ("formal-spec", ["Cargo.toml", "deny.toml"], skip),
        ("formal-spec", [".github/workflows/ci.yml"], skip),
        ("formal-spec", ["docs/decisions/0003-local-write-lifecycle.md"], full),
        ("formal-spec", ["formal/spec/requirements.json"], full),
        ("formal-spec", ["formal/anneal/request.json"], full),
        ("formal-spec", ["crates/rgit-core/src/lib.rs"], full),
        ("formal-spec", ["scripts/ci-changed-paths.py"], full),
        ("formal-spec", [".github/workflows/formal-spec.yml"], full),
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
                 "src/pack/delta.rs", "src/pack/plan.rs",
                 "src/resolve_undo.rs", "src/tree.rs", "src/write_plan.rs"])),
        # Nested pack sources have mutants too; the planner imports delta helpers.
        ("anneal", [KERNEL + "src/pack/delta.rs"],
         (True, ["src/pack/delta.rs", "src/pack/plan.rs"])),
        ("anneal", [KERNEL + "src/pack/plan.rs"], (True, ["src/pack/plan.rs"])),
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

    # Platform scoping matrix for rust-tests.
    rust_scope_cases = [
        # Portable PR: full Linux, 1-lane native macOS & Windows.
        ("pull_request", False, ["crates/rgit-core/src/blame.rs"], ("full", "native", "native", [])),
        # Portable verified push to main: same scoped cross-platform plan.
        ("push", False, ["crates/rgit-core/src/blame.rs", "crates/rgit-cli/tests/diff.rs"],
         ("full", "native", "native", ["diff"])),
        # Docs-only PR skips everything; docs-only main push still keeps gates green.
        ("pull_request", False, ["docs/ci.md", "README.md"], ("skip", "skip", "skip", [])),
        ("push", False, ["docs/ci.md"], ("full", "native", "native", [])),
        # ci:full, schedule, workflow_dispatch run full everywhere.
        ("pull_request", True, ["crates/rgit-core/src/blame.rs"], ("full", "full", "full", [])),
        ("schedule", False, ["crates/rgit-core/src/blame.rs"], ("full", "full", "full", [])),
        ("workflow_dispatch", False, ["docs/ci.md"], ("full", "full", "full", [])),
        # Shared build/CI/fsx-core changes run full everywhere.
        ("pull_request", False, ["Cargo.lock"], ("full", "full", "full", [])),
        ("pull_request", False, [".github/workflows/ci.yml"], ("full", "full", "full", [])),
        ("pull_request", False, ["scripts/run-ci-shard.py"], ("full", "full", "full", [])),
        ("pull_request", False, ["crates/rgit-core/src/fsx/mod.rs"], ("full", "full", "full", [])),
        # macOS-only FFI crate or APFS test PR runs full macOS, targeted Linux, skips Windows.
        ("pull_request", False, ["crates/rgit-fs-macos/src/clone.rs", "docs/ci.md"],
         ("targeted", "full", "skip", [])),
        ("pull_request", False, ["crates/rgit-cli/tests/apfs_generation_cache.rs"],
         ("targeted", "full", "skip", ["apfs_generation_cache"])),
        # Mixed macOS + core change escalates macOS to full, keeps Linux full & Windows native.
        ("pull_request", False, ["crates/rgit-fs-macos/src/clone.rs", "crates/rgit-core/src/diff.rs"],
         ("full", "full", "native", [])),
        # unix fsx escalates macOS to full.
        ("pull_request", False, ["crates/rgit-core/src/fsx/unix.rs"], ("full", "full", "native", [])),
        # Windows-only FFI crate PR runs full Windows, targeted Linux, skips macOS.
        ("pull_request", False, ["crates/rgit-fs-win/src/reparse.rs"], ("targeted", "skip", "full", [])),
        # windows fsx escalates Windows to full.
        ("pull_request", False, ["crates/rgit-core/src/fsx/windows.rs"], ("full", "native", "full", [])),
        # fsmonitor touches both macOS and Windows.
        ("pull_request", False, ["crates/rgit-core/src/fsmonitor.rs"], ("full", "full", "full", [])),
        # Standalone CLI test-only PR narrows Linux to targeted + edited module.
        ("pull_request", False, ["crates/rgit-cli/tests/diff.rs", "crates/rgit-cli/tests/cli_suite/pack_transfer_perf.rs"],
         ("targeted", "native", "native", ["diff", "pack_transfer_perf"])),
        # Editing shared CLI test harness or cli_suite.rs runs full Linux.
        ("pull_request", False, ["crates/rgit-cli/tests/support/mod.rs"], ("full", "native", "native", [])),
        ("pull_request", False, ["crates/rgit-cli/tests/cli_suite.rs"], ("full", "native", "native", [])),
        # Deleting/renaming a non-existent CLI test module falls back to full Linux.
        ("pull_request", False, ["crates/rgit-cli/tests/deleted_module_does_not_exist.rs"],
         ("full", "native", "native", [])),
        # Agent skills (including their offline audit scripts) skip Rust/Clippy/Formal/Anneal gates on PRs.
        ("pull_request", False, [".agents/skills/rgit-corpus-audit/SKILL.md",
                                 ".agents/skills/rgit-corpus-audit/scripts/corpus_audit_shard.py"],
         ("skip", "skip", "skip", [])),
    ]
    for event, full_req, paths, expected in rust_scope_cases:
        plan = decide_rust_tests(paths, event=event, full_requested=full_req, existing_modules=existing_cli)
        actual = (plan["linux_scope"], plan["macos_scope"], plan["windows_scope"], plan["extra_cli_modules"])
        if actual != expected:
            failures += 1
            print(f"FAIL rust-scope {event} full={full_req} {paths}: expected {expected}, got {actual}", file=sys.stderr)

    for event in ("schedule", "workflow_dispatch", ""):
        os.environ["GITHUB_EVENT_NAME"] = event
        for gate in ("rust-tests", "style", "formal-spec", "anneal"):
            run, _, _, sources, plan = classify(gate)
            if (run, sources) != full:
                failures += 1
                print(f"FAIL {gate} `{event}` event: expected a full run", file=sys.stderr)
            if gate == "rust-tests" and (plan["linux_scope"], plan["macos_scope"], plan["windows_scope"]) != ("full", "full", "full"):
                failures += 1
                print(f"FAIL rust-tests `{event}` event: expected full on all platforms, got {plan}", file=sys.stderr)
    os.environ["GITHUB_EVENT_NAME"] = "push"
    os.environ.pop("GITHUB_EVENT_PATH", None)
    for gate in ("style", "formal-spec", "anneal"):
        run, _, _, sources, _ = classify(gate)
        if (run, sources) != full:
            failures += 1
            print(f"FAIL {gate} `push` event (no payload): expected a full run", file=sys.stderr)
    # Verified fast-forward `push` to main skips Anneal when no Anneal inputs changed,
    # and upgrades scoped kernel changes to a full sweep.
    orig_push_paths = globals()["push_paths"]
    try:
        globals()["push_paths"] = lambda _payload: ["crates/rgit-core/src/blame.rs", "docs/ci.md"]
        run, _, _, sources, _ = classify("anneal")
        if (run, sources) != skip:
            failures += 1
            print(f"FAIL anneal non-kernel `push` event: expected skip, got {(run, sources)}", file=sys.stderr)
        globals()["push_paths"] = lambda _payload: ["crates/rgit-kernel/src/merge.rs"]
        run, _, _, sources, _ = classify("anneal")
        if (run, sources) != full:
            failures += 1
            print(f"FAIL anneal kernel `push` event: expected full sweep, got {(run, sources)}", file=sys.stderr)
    finally:
        globals()["push_paths"] = orig_push_paths
    os.environ["GITHUB_EVENT_NAME"] = "pull_request"
    os.environ["CI_FULL_LABEL"] = "true"
    try:
        for gate in ("rust-tests", "style", "formal-spec", "anneal"):
            run, _, _, sources, _ = classify(gate)
            if (run, sources) != full:
                failures += 1
                print(f"FAIL {gate} `ci:full` override: expected a full run", file=sys.stderr)
    finally:
        os.environ.pop("CI_FULL_LABEL", None)

    # Shard lists match scopes.
    assert shards_for_scope("skip", 2) == []
    assert shards_for_scope("native", 2, native_count=1) == [1]
    assert shards_for_scope("full", 2) == [1, 2]
    assert shards_for_scope("native", 4, native_count=2) == [1, 2]
    assert shards_for_scope("full", 4) == [1, 2, 3, 4]

    # Every mutation source must be a verified source, or scoping would drop it.
    if not kernel.mutation_sources <= kernel.sources:
        failures += 1
        print("FAIL check_mutations.py mutates an unverified source", file=sys.stderr)
    if failures:
        return 1
    total_cases = len(cases) + len(fallback_cases) + len(rust_scope_cases) + 21
    print(f"ci-changed-paths self-test: {total_cases} cases passed")
    return 0


def main():
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("gate", nargs="?", choices=["rust-tests", "style", "formal-spec", "anneal"])
    parser.add_argument("--self-test", action="store_true")
    args = parser.parse_args()
    if args.self_test:
        return self_test()
    if not args.gate:
        parser.error("a gate is required unless --self-test is given")
    run, reason, paths, sources, plan = classify(args.gate)
    verdict = ("runs scoped" if sources else "runs") if run else "skipped"
    print(f"{args.gate}: {verdict}; {reason}")
    for path in paths[:50]:
        print(f"  {path}")
    output = f"run={'true' if run else 'false'}\n"
    if args.gate == "anneal":
        output += f"mutation_sources={','.join(sources)}\n"
    elif plan is not None:
        mac_shards = shards_for_scope(plan["macos_scope"], 2, native_count=1)
        win_shards = shards_for_scope(plan["windows_scope"], 4, native_count=2)
        output += f"linux_scope={plan['linux_scope']}\n"
        output += f"macos_scope={plan['macos_scope']}\n"
        output += f"windows_scope={plan['windows_scope']}\n"
        output += f"extra_cli_modules={','.join(plan['extra_cli_modules'])}\n"
        output += f"macos_shards={json.dumps(mac_shards)}\n"
        output += f"macos_shard_count={len(mac_shards)}\n"
        output += f"windows_shards={json.dumps(win_shards)}\n"
        output += f"windows_shard_count={len(win_shards)}\n"
    append("GITHUB_OUTPUT", output)
    append("GITHUB_STEP_SUMMARY", f"### `{args.gate}` gate {verdict}\n\n{reason[0].upper()}{reason[1:]}.\n\n")
    return 0


if __name__ == "__main__":
    sys.exit(main())
