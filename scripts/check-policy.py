#!/usr/bin/env python3
"""Check the workspace's dependency and runtime execution policy (Python 3.11+)."""

import argparse
import os
from pathlib import Path
import re
import tomllib

ROOT = Path(__file__).resolve().parents[1]
FFI_BOUNDARIES = ("rgit-fs-win", "rgit-fs-macos")
CRATES = ("rgit-kernel", "rgit-core", "rgit-cli", *FFI_BOUNDARIES)
GIT_EXTENSION_LAUNCHER = Path("crates/rgit-cli/src/external_git.rs")
SSH_LAUNCHER = Path("crates/rgit-cli/src/external_ssh.rs")
# Crates whose integration tests compile into one binary (PWR-536).
TEST_SUITES = {"rgit-cli": "cli_suite", "rgit-core": "core_suite"}
DEPENDENCIES = {"dependencies", "dev-dependencies", "build-dependencies"}
TOKEN = re.compile(
    r'(?P<skip>\s+|//[^\n]*|(?:b|c)?"(?:[^"\\]|\\.)*"|'
    r"""b?'(?:[^'\\\n]|\\(?:u\{[0-9a-fA-F_]+\}|x[0-9a-fA-F]{2}|.))')"""
    r'|(?P<comment>/\*)|(?P<raw>(?:br|cr|r)(?P<hashes>\#*)")'
    r'|(?P<word>(?:r\#)?\w+|::|.)',
    re.DOTALL,
)


def load(path):
    with path.open("rb") as stream:
        return tomllib.load(stream)


def dependency_tables(manifest):
    yield manifest
    yield manifest.get("workspace", {})
    yield from manifest.get("target", {}).values()


def gix(name):
    return name == "gix" or name.startswith("gix-")


def check_dependencies(errors):
    packages = load(ROOT / "Cargo.lock")["package"]
    for package in packages:
        for name in [package["name"], *package.get("dependencies", [])]:
            if gix(name.split()[0]):
                errors.append(f"Cargo.lock: {package['name']} lists {name}")

    for directory, dirs, files in os.walk(ROOT):
        dirs[:] = sorted(set(dirs) - {".git", "target"})
        if "Cargo.toml" not in files:
            continue
        path = Path(directory) / "Cargo.toml"
        label = path.relative_to(ROOT)
        manifest = load(path)
        kernel = label.as_posix() == "crates/rgit-kernel/Cargo.toml"
        for table in dependency_tables(manifest):
            for key in DEPENDENCIES:
                for alias, spec in table.get(key, {}).items():
                    name = spec.get("package", alias) if isinstance(spec, dict) else alias
                    if gix(alias) or gix(name):
                        errors.append(f"{label}: forbidden dependency {alias} ({name})")
                    if kernel:
                        errors.append(f"{label}: kernel has dependency {alias}")
        for key in ("patch", "replace"):
            tables = manifest.get(key, {})
            if key == "patch":
                names = (name for registry in tables.values() for name in registry)
            else:
                names = iter(tables)
            for name in names:
                if gix(name.split(":")[0]):
                    errors.append(f"{label}: forbidden {key} for {name}")
    return packages


def rust_tokens(source):
    """Recognize Rust delimiters and words, ignoring comments and literal contents."""
    pos = 0
    while pos < len(source):
        token = TOKEN.match(source, pos)
        pos = token.end()
        if token["comment"]:
            depth = 1
            while depth:
                marker = re.search(r"/\*|\*/", source[pos:])
                if marker is None:
                    raise ValueError("unterminated Rust block comment")
                depth += 1 if marker[0] == "/*" else -1
                pos += marker.end()
        elif token["raw"]:
            end = '"' + token["hashes"]
            pos = source.index(end, pos) + len(end)
        elif token["word"]:
            yield token["word"].removeprefix("r#"), token.start()
        elif token["skip"].strip() and not token["skip"].startswith("//"):
            yield "<literal>", token.start()


def end_group(words, start):
    closer = {"(": ")", "[": "]", "{": "}"}
    stack = [closer[words[start]]]
    for i in range(start + 1, len(words)):
        if words[i] == stack[-1]:
            stack.pop()
            if not stack:
                return i
        elif words[i] in closer:
            stack.append(closer[words[i]])
    raise ValueError("unterminated Rust token group")


def requires_test(predicate):
    if predicate == ["test"]:
        return True
    if predicate[:2] != ["all", "("]:
        return False
    i = 2
    while i < len(predicate) - 1:
        start = i
        while predicate[i] not in {",", ")"}:
            i = end_group(predicate, i) + 1 if predicate[i] == "(" else i + 1
        if requires_test(predicate[start:i]):
            return True
        i += 1
    return False


def test_modules(words):
    """Only trust inline modules with a cfg predicate that requires test."""
    for i in range(len(words) - 6):
        if words[i:i + 4] != ["#", "[", "cfg", "("]:
            continue
        end = end_group(words, i + 1)
        if not requires_test(words[i + 4:end - 1]):
            continue
        start = end + 1
        while words[start:start + 2] == ["#", "["]:
            start = end_group(words, start + 1) + 1
        if words[start:start + 1] == ["mod"] and words[start + 2:start + 3] == ["{"]:
            yield start + 2, end_group(words, start + 2)


def check_source(path, boundary, errors):
    source = path.read_text(encoding="utf-8")
    try:
        tokens = list(rust_tokens(source))
        words = [word for word, _ in tokens]
        test_spans = list(test_modules(words))
        ssh_launcher = path.relative_to(ROOT) == SSH_LAUNCHER
        git_launcher = path.relative_to(ROOT) == GIT_EXTENSION_LAUNCHER
        for i, word in enumerate(words):
            if word == "unsafe" and not boundary:
                message = "unsafe Rust outside an audited filesystem boundary"
            elif (ssh_launcher or git_launcher) and words[i:i + 2] == ["Command", "as"]:
                message = "launcher must not alias the audited process constructor"
            elif (
                words[i:i + 3] == ["Command", "::", "new"]
                or words[i:i + 3] == ["process", "::", "Command"]
                or (words[i:i + 3] == ["process", "::", "{"]
                    and "Command" in words[i + 3:end_group(words, i + 2)])
            ) and not any(start < i < end for start, end in test_spans):
                if ssh_launcher:
                    if words[i:i + 3] != ["Command", "::", "new"]:
                        continue
                    if words[i + 3:i + 11] == ["(", "ssh_program", "(", "&", "program", ")", "?", ")"]:
                        continue
                    message = "SSH launcher must use its audited executable check"
                elif git_launcher:
                    if words[i:i + 3] != ["Command", "::", "new"]:
                        continue
                    if words[i + 3:i + 10] == ["(", "checked_program", "(", "program", ")", "?", ")"]:
                        continue
                    message = "Git extension launcher must use its audited executable check"
                else:
                    message = "process Command in runtime source"
            else:
                continue
            line = source.count("\n", 0, tokens[i][1]) + 1
            errors.append(f"{path.relative_to(ROOT)}:{line}: {message}")
    except (ValueError, IndexError) as error:
        errors.append(f"{path.relative_to(ROOT)}: unable to scan Rust tokens ({error})")


SUITE_MOD = re.compile(r"^mod (\w+);$", re.MULTILINE)
EXACT_FILTER = re.compile(r"""["']--exact["']\s*[,)]?\s*(?:\.arg\(\s*)?["']([^"']+)["']""")


def check_test_suites(errors):
    """Each crate in TEST_SUITES builds one integration-test binary.

    `autotests = false` stops Cargo from finding `tests/*.rs` on its own, so a
    test file that the suite root does not declare would never compile or
    run. Tests that re-run the suite binary must filter on the module path, or
    the child matches no test and passes vacuously.
    """
    for crate, suite in TEST_SUITES.items():
        directory = ROOT / "crates" / crate
        manifest = load(directory / "Cargo.toml")
        label = f"crates/{crate}/Cargo.toml"
        if manifest.get("package", {}).get("autotests") is not False:
            errors.append(f"{label}: must set autotests = false")
        expected = [{"name": suite, "path": f"tests/{suite}.rs"}]
        if manifest.get("test") != expected:
            errors.append(f"{label}: must declare exactly one [[test]] {suite} at tests/{suite}.rs")
        tests = directory / "tests"
        root = tests / f"{suite}.rs"
        if not root.is_file():
            errors.append(f"Missing test suite root {root.relative_to(ROOT)}")
            continue
        declared = SUITE_MOD.findall(root.read_text(encoding="utf-8"))
        if len(declared) != len(set(declared)):
            errors.append(f"{root.relative_to(ROOT)}: duplicate test module declaration")
        files = sorted(path.stem for path in tests.glob("*.rs") if path != root)
        for stem in files:
            if stem not in declared:
                errors.append(f"crates/{crate}/tests/{stem}.rs: not declared as `mod {stem};` in {suite}.rs")
        for path in sorted(tests.rglob("*.rs")):
            if path == root:
                continue
            # The top-level module that contains this file, e.g. `wave21_audit`
            # for tests/wave21_audit.rs or `support` for tests/support/tar.rs.
            module = Path(path.relative_to(tests).parts[0]).stem
            source = path.read_text(encoding="utf-8")
            for match in EXACT_FILTER.finditer(source):
                if not match[1].startswith(f"{module}::"):
                    line = source.count("\n", 0, match.start()) + 1
                    errors.append(
                        f"{path.relative_to(ROOT)}:{line}: `--exact {match[1]}` must name "
                        f"`{module}::...` inside the {suite} binary"
                    )


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--summary", type=Path, default=os.environ.get("GITHUB_STEP_SUMMARY"))
    args = parser.parse_args()
    errors = []
    packages = check_dependencies(errors)
    check_test_suites(errors)
    for crate in CRATES:
        src = ROOT / "crates" / crate / "src"
        boundary = crate in FFI_BOUNDARIES
        if not src.is_dir():
            errors.append(f"Missing runtime source directory {src.relative_to(ROOT)}")
        for path in sorted(src.rglob("*.rs")):
            check_source(path, boundary, errors)

    for crate in FFI_BOUNDARIES:
        manifest = load(ROOT / "crates" / crate / "Cargo.toml")
        lints = manifest.get("lints", {})
        for provider, rules in (
            ("rust", ("unsafe_op_in_unsafe_fn",)),
            ("clippy", ("undocumented_unsafe_blocks", "unwrap_used", "expect_used")),
        ):
            for rule in rules:
                if lints.get(provider, {}).get(rule) != "deny":
                    errors.append(f"{crate} must deny {provider}::{rule}")

    workspace = sum("source" not in package for package in packages)
    status = "Failed" if errors else "Passed"
    lines = [
        "## Workspace policy",
        "",
        f"{status}. Cargo.lock contains {len(packages)} packages "
        f"({workspace} workspace, {len(packages) - workspace} external).",
        "",
    ]
    if not errors:
        lines.append("Zero gix dependencies, zero kernel dependencies, no unsafe outside the audited filesystem boundaries, "
                     "runtime process creation restricted to the audited CLI launchers, and every integration "
                     "test file declared in its crate's single test suite.")
    else:
        lines.extend(f"- {error}" for error in sorted(set(errors)))
    summary = "\n".join(lines) + "\n"
    print(summary, end="")
    if args.summary:
        with args.summary.open("a", encoding="utf-8") as stream:
            stream.write(summary + "\n")
    return int(bool(errors))


if __name__ == "__main__":
    raise SystemExit(main())
