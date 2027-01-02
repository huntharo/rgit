#!/usr/bin/env python3
"""Report LOC and commit churn for clean Git checkouts using metadata and loccount."""

import argparse
from collections import Counter, defaultdict
from datetime import datetime, timezone
import hashlib
import json
import os
from pathlib import Path
import re
import stat
import subprocess
import sys
import tempfile
import unittest

BUCKETS = (
    "Product Core",
    "Compat/Out-of-Scope",
    "Tests & Oracles",
    "Docs",
    "Build/CI/i18n",
    "Extras/Vendored",
)
PRODUCT, COMPAT_OUT_OF_SCOPE, TESTS, DOCS, BUILD, EXTRAS = BUCKETS
WINDOWS = (7, 30, 90, 180, 365)
LOC_BIN = Path.home() / ".local/bin/loccount"
DEFAULT_REPOS = tuple(Path.home() / "github" / name for name in ("rgit", "gitoxide", "git"))

# C Git porting/compat layers, duplicate Rust experiment, legacy VCS bridges,
# and explicitly refused/out-of-scope transports, daemons, mail/web/GUI tools.
GIT_COMPAT_OUT_OF_SCOPE_ROOTS = frozenset({
    b"compat",
    b"compiler-tricks",
    b"block-sha1",
    b"sha1",
    b"sha256",
    b"src",
    b"perl",
})
GIT_COMPAT_OUT_OF_SCOPE_PATHS = frozenset({
    # Legacy VCS importers/exporters (SVN, CVS, Perforce, Arch, Quilt)
    b"git-cvsserver.perl",
    b"git-cvsimport.perl",
    b"git-cvsexportcommit.perl",
    b"git-svn.perl",
    b"git-p4.py",
    b"git-archimport.perl",
    b"git-quiltimport.sh",
    # Remote helpers and legacy dumb HTTP (explicitly refused in rgit)
    b"transport-helper.c",
    b"builtin/remote-ext.c",
    b"builtin/remote-fd.c",
    b"http-fetch.c",
    b"http-push.c",
    b"http-walker.c",
    b"walker.c",
    b"walker.h",
    # Standalone servers and restricted login shell (rgit implements http-backend and scalar)
    b"daemon.c",
    b"shell.c",
    # Mail, web, GUI tool launchers, deprecated/refused commands
    b"git-send-email.perl",
    b"imap-send.c",
    b"git-instaweb.sh",
    b"git-web--browse.sh",
    b"git-filter-branch.sh",
    b"git-mergetool.sh",
    b"git-mergetool--lib.sh",
    b"git-difftool--helper.sh",
    b"builtin/difftool.c",
    b"builtin/pack-redundant.c",
    # Legacy shell i18n/setup shims, hash-backend glue, and build/resource data
    b"git-sh-setup.sh",
    b"git-sh-i18n.sh",
    b"sh-i18n--envsubst.c",
    b"gettext.c",
    b"gettext.h",
    b"sha1dc_git.c",
    b"sha1dc_git.h",
    b"git.rc.in",
    b"unimplemented.sh",
    b"command-list.txt",
})

# C Git t/ tests and fixtures for out-of-scope / legacy tools (clean-room path rules only).
GIT_OUT_OF_SCOPE_TEST_PATHS = frozenset({
    b"t/lib-cvs.sh",
    b"t/lib-gettext.sh",
    b"t/lib-git-daemon.sh",
    b"t/lib-git-p4.sh",
    b"t/lib-git-svn.sh",
    b"t/lib-gitweb.sh",
    b"t/lib-perl.sh",
    b"t/interop/i5500-git-daemon.sh",
    b"t/t0200-gettext-basic.sh",
    b"t/t0201-gettext-fallbacks.sh",
    b"t/t0202-gettext-perl.sh",
    b"t/t0203-gettext-setlocale-sanity.sh",
    b"t/t0204-gettext-reencode-sanity.sh",
    b"t/t5323-pack-redundant.sh",
    b"t/t5540-http-push-webdav.sh",
    b"t/t5550-http-fetch-dumb.sh",
    b"t/t5570-git-daemon.sh",
    b"t/t5801-remote-helpers.sh",
    b"t/t5802-connect-helper.sh",
    b"t/t5814-proto-disable-ext.sh",
    b"t/t7003-filter-branch.sh",
    b"t/t7008-filter-branch-null-sha1.sh",
    b"t/t7609-mergetool--lib.sh",
    b"t/t7610-mergetool.sh",
    b"t/t7800-difftool.sh",
    b"t/t9001-send-email.sh",
    b"t/t9200-git-cvsexportcommit.sh",
    b"t/t9850-shell.sh",
    b"t/t9901-git-web--browse.sh",
    b"t/t9902-completion.sh",
    b"t/t9903-bash-prompt.sh",
})
GIT_OUT_OF_SCOPE_TEST_PREFIXES = (
    b"t/git-svn/",
    b"t/t5801/",
    b"t/t91",
    b"t/t94",
    b"t/t95",
    b"t/t96",
    b"t/t97",
    b"t/t980",
    b"t/t981",
    b"t/t982",
    b"t/t983",
)


def is_git_out_of_scope_test(lower_path):
    return (
        lower_path in GIT_OUT_OF_SCOPE_TEST_PATHS
        or lower_path.startswith(GIT_OUT_OF_SCOPE_TEST_PREFIXES)
    )


def is_lockfile(path):
    name = path.rsplit(b"/", 1)[-1].lower()
    return name.endswith(b".lock") or name in {
        b"package-lock.json", b"npm-shrinkwrap.json", b"cargo-lock.json", b"bun.lockb",
    }


def bucket(path, profile):
    lower = path.lower()
    parts = lower.split(b"/")
    root, name = parts[0], parts[-1]
    dirs = set(parts[:-1])
    if dirs & {b"vendor", b"vendored", b"third_party"} or (
        profile == "git" and (
            root in {b"git-gui", b"gitk-git", b"gitweb", b"contrib", b"subprojects",
                     b"sha1dc", b"ewah", b"xdiff"}
            or lower.startswith((
                b"compat/nedmalloc/", b"compat/regex/", b"compat/poll/",
                b"perl/fromcpan/", b"templates/hooks/",
            ))
        )
    ):
        return EXTRAS
    if profile == "git" and root == b"t" and is_git_out_of_scope_test(lower):
        return COMPAT_OUT_OF_SCOPE
    if dirs & {b"test", b"tests", b"fixtures", b"testdata", b"benches", b"fuzz", b"oss-fuzz",
               b"formal", b"oracles"} or root in {b"t", b"gix-testtools"} or any(
        d.endswith(b"_corpus") for d in dirs
    ) or (profile in {"rgit", "gitoxide"} and name == b"tests.rs"):
        return TESTS
    if dirs & {b"documentation", b"doc", b"docs", b"man", b"manpages"} or name.endswith(
        (b".md", b".adoc", b".rst")
    ) or name in {b"copying", b"install", b"lgpl-2.1", b"license", b"license-mit",
                  b"license-apache", b"notice"}:
        return DOCS
    if dirs & {b".github", b".cargo", b".config", b".agents", b".devcontainer", b".gov",
               b".zed", b"ci", b"po", b"locale", b"locales", b"i18n", b"l10n", b"xtask",
               b"scripts"} or name.endswith((b".po", b".pot", b".cmake", b".mak", b".m4")) or (
        name in {b"build.rs", b"makefile", b"meson.build", b"meson_options.txt",
                 b"justfile", b"cmakelists.txt", b"configure.ac", b".gitmodules", b".gitignore",
                 b".gitattributes", b".mailmap", b".clang-format", b".editorconfig"}
        or name.endswith((b".toml", b".yaml", b".yml"))
        or (profile == "git" and (
            root in {b"tools", b"bin-wrappers"}
            or name.startswith((b"git-build-options", b"git-version-", b"config.mak."))
            or name in {b".b4-config", b".b4-cover-template", b".tsan-suppressions",
                        b"version-def.h.in"}
        ))
    ):
        return BUILD
    if dirs & {b"examples", b"etc"}:
        return EXTRAS
    if profile == "git" and (
        root in GIT_COMPAT_OUT_OF_SCOPE_ROOTS
        or path.lower() in GIT_COMPAT_OUT_OF_SCOPE_PATHS
    ):
        return COMPAT_OUT_OF_SCOPE
    if profile == "gitoxide":
        if root == b"src" or ((root.startswith(b"gix-") or root in {b"gix", b"gitoxide-core"})
                              and len(parts) > 2 and parts[1] == b"src"):
            return PRODUCT
        return EXTRAS
    if profile == "rgit" and not (root == b"crates" and len(parts) > 3 and parts[2] == b"src"):
        return EXTRAS
    return PRODUCT


def run(repo, *args, capture_stderr=False):
    result = subprocess.run(args, cwd=repo, stdout=subprocess.PIPE,
                            stderr=subprocess.PIPE if capture_stderr else None, check=False)
    if result.returncode:
        message = f"{args[0]} exited {result.returncode}"
        if result.stderr:
            message += f" ({os.fsdecode(result.stderr.splitlines()[0])})"
        raise ValueError(message)
    return result


def git(repo, *args):
    return run(repo, "git", "--no-optional-locks", "-c", "core.fsmonitor=false", *args).stdout


def index_tree(index, algorithm):
    """Rebuild the tree ID using staged mode, path and object ID metadata."""
    root = {}
    for path, (mode, oid) in index.items():
        *parents, name = path.split(b"/")
        node = root
        for directory in parents:
            node = node.setdefault(directory, {})
        node[name] = (mode, oid)

    def digest(node):
        def sort_name(item):
            name, value = item
            return name + b"/" if isinstance(value, dict) else name

        entries = []
        for name, value in sorted(node.items(), key=sort_name):
            mode, oid = (b"40000", digest(value)) if isinstance(value, dict) else value
            entries.append(mode + b" " + name + b"\0" + oid)
        data = b"".join(entries)
        return hashlib.new(algorithm, b"tree " + str(len(data)).encode() + b"\0" + data).digest()

    return digest(root).hex()


def clean_index(repo, head):
    tree, algorithm = git(repo, "rev-parse", f"{head}^{{tree}}", "--show-object-format").decode().split()
    index = {}
    for record in git(repo, "ls-files", "-v", "--stage", "-z").split(b"\0"):
        if not record:
            continue
        header, path = record.split(b"\t", 1)
        flag, mode, oid, stage = header.split()
        if flag != b"H" or stage != b"0":
            raise ValueError(f"index cannot be verified clean at {os.fsdecode(path)!r}")
        index[path] = (mode, bytes.fromhex(oid.decode()))
    if index_tree(index, algorithm) != tree:
        raise ValueError("index differs from HEAD (staged changes)")
    dirty = git(repo, "ls-files", "--modified", "--deleted", "-z")
    if dirty:
        path = os.fsdecode(dirty.split(b"\0", 1)[0])
        raise ValueError(f"tracked worktree files differ from the index, including {path!r}")
    return index


def countable_paths(repo, index):
    paths = set()
    skipped = defaultdict(list)
    directory = {repo: True}

    def real_parent(path):
        if path not in directory:
            directory[path] = real_parent(path.parent) and stat.S_ISDIR(path.lstat().st_mode)
        return directory[path]

    for path, (mode, _) in index.items():
        local = repo / os.fsdecode(path)
        if mode == b"160000":
            skipped["gitlink"].append(path)
        elif mode == b"120000":
            skipped["symlink"].append(path)
        elif mode not in {b"100644", b"100755"}:
            skipped["non-regular mode"].append(path)
        elif is_lockfile(path):
            skipped["lockfile"].append(path)
        elif b"\n" in path or b"\r" in path:
            skipped["line break in path"].append(path)
        elif real_parent(local.parent) and stat.S_ISREG(local.lstat().st_mode):
            paths.add(path)
        else:
            skipped["non-regular worktree path"].append(path)
    return paths, skipped


def parse_loccount(output):
    for row in output.split(b"\n"):
        if row:
            path, _, sloc, _ = row.rsplit(b":", 3)
            yield path.removeprefix(b"./"), int(sloc)


def _is_cfg_test_attr(attr_body):
    compact = re.sub(r"\s+", "", attr_body)
    if compact == "cfg(test)":
        return True
    if compact.startswith("cfg(all(") and compact.endswith("))"):
        inner = compact[len("cfg(all("):-2]
        # Split top-level comma-separated predicates inside cfg(all(...)).
        depth = 0
        start = 0
        for idx, ch in enumerate(inner):
            if ch == "(":
                depth += 1
            elif ch == ")":
                depth -= 1
            elif ch == "," and depth == 0:
                if inner[start:idx] == "test":
                    return True
                start = idx + 1
        return inner[start:] == "test"
    return False


def _scan_rust_tokens(text):
    """Yield (line, kind, payload) skipping Rust comments, strings, and char literals."""
    length = len(text)
    i = 0
    line = 0
    while i < length:
        ch = text[i]
        if ch == "\n":
            line += 1
            i += 1
            continue
        if ch == "/" and i + 1 < length and text[i + 1] == "/":
            nl = text.find("\n", i + 2)
            if nl == -1:
                break
            i = nl + 1
            line += 1
            continue
        if ch == "/" and i + 1 < length and text[i + 1] == "*":
            depth = 1
            i += 2
            while i < length and depth > 0:
                if text[i] == "\n":
                    line += 1
                    i += 1
                elif text[i] == "/" and i + 1 < length and text[i + 1] == "*":
                    depth += 1
                    i += 2
                elif text[i] == "*" and i + 1 < length and text[i + 1] == "/":
                    depth -= 1
                    i += 2
                else:
                    i += 1
            continue
        if ch in ("r", "b", "c") and (i == 0 or not (text[i - 1].isalnum() or text[i - 1] == "_")):
            j = i + 1 if ch in ("b", "c") and i + 1 < length and text[i + 1] == "r" else i
            if text[j] == "r":
                k = j + 1
                while k < length and text[k] == "#":
                    k += 1
                if k < length and text[k] == '"':
                    closing = '"' + ("#" * (k - (j + 1)))
                    end_pos = text.find(closing, k + 1)
                    if end_pos == -1:
                        break
                    line += text[k + 1:end_pos].count("\n")
                    i = end_pos + len(closing)
                    continue
        if ch == '"' or (
            ch in ("b", "c")
            and i + 1 < length
            and text[i + 1] == '"'
            and (i == 0 or not (text[i - 1].isalnum() or text[i - 1] == "_"))
        ):
            i += 1 if ch == '"' else 2
            while i < length:
                c2 = text[i]
                if c2 == "\\":
                    if i + 1 < length and text[i + 1] == "\n":
                        line += 1
                    i += 2
                elif c2 == '"':
                    i += 1
                    break
                else:
                    if c2 == "\n":
                        line += 1
                    i += 1
            continue
        if ch == "'" or (
            ch == "b"
            and i + 1 < length
            and text[i + 1] == "'"
            and (i == 0 or not (text[i - 1].isalnum() or text[i - 1] == "_"))
        ):
            q = i + 1 if ch == "b" else i
            if q + 2 < length and text[q + 1] == "\\":
                q_end = q + 3
                while q_end < length and text[q_end] not in ("'", "\n"):
                    q_end += 1
                if q_end < length and text[q_end] == "'":
                    i = q_end + 1
                    continue
            elif q + 2 < length and text[q + 2] == "'" and text[q + 1] != "\n":
                i = q + 3
                continue
            i += 1
            continue
        if ch == "#" and i + 1 < length and text[i + 1] in ("[", "!"):
            is_inner = text[i + 1] == "!"
            if is_inner and not (i + 2 < length and text[i + 2] == "["):
                i += 1
                continue
            attr_line = line
            j = i + (3 if is_inner else 2)
            bracket = 1
            while j < length and bracket > 0:
                if text[j] == "[":
                    bracket += 1
                elif text[j] == "]":
                    bracket -= 1
                elif text[j] == "\n":
                    line += 1
                j += 1
            body = text[i + (3 if is_inner else 2):j - 1]
            if _is_cfg_test_attr(body):
                yield (attr_line, "INNER_CFG_TEST" if is_inner else "CFG_TEST", j)
            i = j
            continue
        if ch in ("{", "}", ";"):
            yield (line, ch, i)
        i += 1


def rust_cfg_test_line_mask(text):
    """Return a per-line boolean mask of Rust #[cfg(test)] items."""
    lines = text.splitlines()
    n = len(lines)
    if "cfg(" not in text or "test" not in text:
        return [False] * n
    events = list(_scan_rust_tokens(text))
    if any(kind == "INNER_CFG_TEST" for _, kind, _ in events):
        return [True] * n
    mask = [False] * n
    idx = 0
    ev_len = len(events)
    while idx < ev_len:
        ev_line, tok, _ = events[idx]
        if tok != "CFG_TEST":
            idx += 1
            continue
        depth = 0
        saw_brace = False
        end_line = ev_line
        j = idx + 1
        while j < ev_len:
            l2, t2, _ = events[j]
            if t2 == "CFG_TEST" and not saw_brace and depth == 0:
                j += 1
                continue
            if t2 == "{":
                depth += 1
                saw_brace = True
            elif t2 == "}":
                depth -= 1
                if saw_brace and depth == 0:
                    end_line = l2
                    j += 1
                    break
            elif t2 == ";" and depth == 0 and not saw_brace:
                end_line = l2
                j += 1
                break
            j += 1
        else:
            idx += 1
            continue
        for ln in range(ev_line, min(end_line + 1, n)):
            mask[ln] = True
        idx = j
    return mask


def _resolve_rust_mod_candidates(parent_path, mod_name):
    stem = parent_path.stem
    parent = parent_path.parent
    if stem in {"lib", "main", "mod"}:
        return (parent / f"{mod_name}.rs", parent / mod_name / "mod.rs")
    return (parent / stem / f"{mod_name}.rs", parent / stem / mod_name / "mod.rs")


_MOD_DECL_RE = re.compile(r"^\s*(?:pub(?:\([^)]*\))?\s+)?mod\s+([A-Za-z_][A-Za-z0-9_]*)\s*;")


def discover_rust_cfg_test_files(repo, paths, profile):
    """Find standalone Rust source files in PRODUCT gated by #[cfg(test)] / #![cfg(test)]."""
    if profile not in {"rgit", "gitoxide"}:
        return set()
    prod_rs = {
        path for path in paths
        if path.endswith(b".rs") and bucket(path, profile) == PRODUCT
    }
    if not prod_rs:
        return set()
    test_only = set()
    queue = []
    for path in sorted(prod_rs):
        local = repo / os.fsdecode(path)
        try:
            text = local.read_text(encoding="utf-8", errors="replace")
        except OSError:
            continue
        if "cfg(" not in text or "test" not in text:
            continue
        lines = text.splitlines()
        events = list(_scan_rust_tokens(text))
        if any(kind == "INNER_CFG_TEST" for _, kind, _ in events):
            test_only.add(path)
            queue.append(path)
            continue
        for idx, (ev_line, kind, _) in enumerate(events):
            if kind != "CFG_TEST":
                continue
            # Look for an immediate `mod <name>;` declaration following #[cfg(test)].
            next_semi = None
            for l2, k2, _ in events[idx + 1:]:
                if k2 == "CFG_TEST":
                    continue
                if k2 == ";":
                    next_semi = l2
                break
            if next_semi is None or next_semi - ev_line > 6:
                continue
            snippet = "\n".join(lines[ev_line + 1:next_semi + 1])
            # Strip intervening outer attributes and comments.
            cleaned = re.sub(r"//.*", "", snippet)
            cleaned = re.sub(r"#\[[^\]]*\]", "", cleaned)
            match = _MOD_DECL_RE.match(cleaned)
            if not match:
                continue
            for cand in _resolve_rust_mod_candidates(Path(os.fsdecode(path)), match.group(1)):
                cand_b = os.fsencode(cand.as_posix())
                if cand_b in prod_rs and cand_b not in test_only:
                    test_only.add(cand_b)
                    queue.append(cand_b)

    # Transitively include submodules declared inside test-only module files.
    while queue:
        cur = queue.pop()
        local = repo / os.fsdecode(cur)
        try:
            text = local.read_text(encoding="utf-8", errors="replace")
        except OSError:
            continue
        for match in re.finditer(r"(?m)^\s*(?:pub(?:\([^)]*\))?\s+)?mod\s+([A-Za-z_][A-Za-z0-9_]*)\s*;", text):
            for cand in _resolve_rust_mod_candidates(Path(os.fsdecode(cur)), match.group(1)):
                cand_b = os.fsencode(cand.as_posix())
                if cand_b in prod_rs and cand_b not in test_only:
                    test_only.add(cand_b)
                    queue.append(cand_b)
    return test_only


def _count_rust_sloc_by_mask(text, mask):
    """Count non-blank non-comment Rust SLOC split by per-line mask, matching loccount."""
    prod_sloc = 0
    test_sloc = 0
    n_lines = len(mask)
    depth = 0
    i = 0
    length = len(text)
    line = 0
    has_code = False

    def finish_line():
        nonlocal prod_sloc, test_sloc, has_code
        if has_code:
            if line < n_lines and mask[line]:
                test_sloc += 1
            else:
                prod_sloc += 1
            has_code = False

    while i < length:
        ch = text[i]
        if ch == "\n":
            finish_line()
            line += 1
            i += 1
            continue
        if depth > 0:
            if ch == "/" and i + 1 < length and text[i + 1] == "*":
                depth += 1
                i += 2
            elif ch == "*" and i + 1 < length and text[i + 1] == "/":
                depth -= 1
                i += 2
            else:
                i += 1
            continue
        if ch in (" ", "\t", "\r"):
            i += 1
            continue
        if ch == "/" and i + 1 < length and text[i + 1] == "/":
            nl = text.find("\n", i + 2)
            if nl == -1:
                break
            i = nl
            continue
        if ch == "/" and i + 1 < length and text[i + 1] == "*":
            depth = 1
            i += 2
            continue
        # Raw string literal: track newlines without counting blank lines inside it.
        if ch in ("r", "b", "c") and (i == 0 or not (text[i - 1].isalnum() or text[i - 1] == "_")):
            j = i + 1 if ch in ("b", "c") and i + 1 < length and text[i + 1] == "r" else i
            if text[j] == "r":
                k = j + 1
                while k < length and text[k] == "#":
                    k += 1
                if k < length and text[k] == '"':
                    has_code = True
                    closing = '"' + ("#" * (k - (j + 1)))
                    end_pos = text.find(closing, k + 1)
                    if end_pos == -1:
                        end_pos = length
                    pos = k + 1
                    while pos < end_pos:
                        c2 = text[pos]
                        if c2 == "\n":
                            finish_line()
                            line += 1
                        elif c2 not in (" ", "\t", "\r"):
                            has_code = True
                        pos += 1
                    if end_pos < length:
                        has_code = True
                        i = end_pos + len(closing)
                    else:
                        i = length
                    continue
        if ch == '"' or (
            ch in ("b", "c")
            and i + 1 < length
            and text[i + 1] == '"'
            and (i == 0 or not (text[i - 1].isalnum() or text[i - 1] == "_"))
        ):
            has_code = True
            i += 1 if ch == '"' else 2
            while i < length:
                c2 = text[i]
                if c2 == "\\":
                    if i + 1 < length and text[i + 1] == "\n":
                        finish_line()
                        line += 1
                    else:
                        has_code = True
                    i += 2
                elif c2 == '"':
                    has_code = True
                    i += 1
                    break
                elif c2 == "\n":
                    finish_line()
                    line += 1
                    i += 1
                else:
                    if c2 not in (" ", "\t", "\r"):
                        has_code = True
                    i += 1
            continue
        has_code = True
        i += 1
    finish_line()
    return prod_sloc, test_sloc


def split_rust_product_test_sloc(text, total_sloc):
    """Split a Rust file's loccount SLOC into (product_sloc, inline_test_sloc)."""
    mask = rust_cfg_test_line_mask(text)
    if not any(mask):
        return total_sloc, 0
    if all(mask):
        return 0, total_sloc
    prod_cnt, test_cnt = _count_rust_sloc_by_mask(text, mask)
    measured = prod_cnt + test_cnt
    if measured == 0:
        return total_sloc, 0
    if measured == total_sloc:
        return prod_cnt, test_cnt
    test_adj = min(total_sloc, max(0, round(total_sloc * test_cnt / measured)))
    return total_sloc - test_adj, test_adj


def loc(repo, loccount, paths, skipped, profile):
    counts = Counter()
    sloc = Counter()
    seen = set()
    diagnostics = []
    cfg_test_files = discover_rust_cfg_test_files(repo, paths, profile)
    if paths:
        # One invocation keeps content deduplication global across buckets.
        args = ["./" + os.fsdecode(path) for path in sorted(paths)]
        result = run(repo, loccount, "-k", "-i", "--no-duplicates", "--no-gitmodules",
                     *args, capture_stderr=True)
        diagnostics = result.stderr.splitlines()
        for path, lines in parse_loccount(result.stdout):
            if path not in paths or path in seen:
                raise ValueError(f"unexpected loccount path {os.fsdecode(path)!r}")
            seen.add(path)
            label = TESTS if path in cfg_test_files else bucket(path, profile)
            counts[label] += 1
            if label == PRODUCT and profile in {"rgit", "gitoxide"} and path.endswith(b".rs"):
                text = (repo / os.fsdecode(path)).read_text(encoding="utf-8", errors="replace")
                prod_lines, inline_test_lines = split_rust_product_test_sloc(text, lines)
                sloc[PRODUCT] += prod_lines
                sloc[TESTS] += inline_test_lines
            else:
                sloc[label] += lines
    skipped["no loccount row"].extend(sorted(paths - seen))
    return counts, sloc, diagnostics


def velocity(repo, head, end, profile):
    cutoffs = {days: end - days * 86400 for days in WINDOWS}
    # Use committer time and walk through skewed dates. Disable rename
    # detection so each numstat row has exactly one path.
    since = datetime.fromtimestamp(min(cutoffs.values()), timezone.utc).isoformat()
    log = git(repo, "log", "--numstat", "-z", "--no-merges", "--no-renames", "--no-ext-diff",
              "--no-textconv", "--ignore-submodules=all", "--format=%x00commit %ct",
              f"--since-as-filter={since}", head)
    commits = Counter()
    added = Counter()
    deleted = Counter()
    active = []
    for row in log.split(b"\0"):
        if not row:
            continue
        if row.startswith(b"commit "):
            stamp = int(row[len(b"commit "):])
            active = [days for days, cutoff in cutoffs.items() if cutoff < stamp <= end]
            commits.update(active)
            continue
        ins, outs, path = row.removeprefix(b"\n").split(b"\t", 2)
        if ins == b"-" or outs == b"-" or is_lockfile(path):
            continue
        label = bucket(path, profile)
        for days in active:
            added[days, label] += int(ins)
            deleted[days, label] += int(outs)
    return commits, added, deleted


def report(repo, loccount, list_skipped, output_format):
    root = Path(os.fsdecode(git(repo, "rev-parse", "--show-toplevel").rstrip(b"\n"))).resolve()
    if repo != root:
        raise ValueError(f"use checkout root {root}")
    head, shallow = git(repo, "rev-parse", "HEAD", "--is-shallow-repository").decode().split()
    if shallow == "true":
        raise ValueError("complete history is required for velocity")
    index = clean_index(repo, head)
    paths, skipped = countable_paths(repo, index)
    profile = "generic"
    if b"docs/compatibility.md" in index and b"crates/rgit-core/Cargo.toml" in index:
        profile = "rgit"
    elif b"gix/Cargo.toml" in index and b"gitoxide-core/Cargo.toml" in index:
        profile = "gitoxide"
    elif b"GIT-VERSION-GEN" in index and b"git.c" in index:
        profile = "git"
    counts, sloc, diagnostics = loc(repo, loccount, paths, skipped, profile)
    commit_time = git(repo, "log", "--numstat", "--no-walk", "--format=%ct", "-1",
                      "--no-ext-diff", "--no-textconv", head)
    end = int(commit_time.split(b"\n", 1)[0])
    commits, added, deleted = velocity(repo, head, end, profile)
    if head != git(repo, "rev-parse", "HEAD").decode().strip() or clean_index(repo, head) != index:
        raise ValueError("checkout changed during measurement")

    if output_format == "json":
        reasons = sorted(skipped.keys() | {"gitlink", "symlink", "lockfile"})
        return {
            "repository": repo.name,
            "commit": head,
            "commit_time": datetime.fromtimestamp(end, timezone.utc).isoformat(),
            "profile": profile,
            "tracked_entries": len(index),
            "loccount_inputs": len(paths),
            "buckets": {
                label: {"files": counts[label], "sloc": sloc[label]} for label in BUCKETS
            },
            "total": {"files": counts.total(), "sloc": sloc.total()},
            "skipped": {reason: len(skipped[reason]) for reason in reasons},
            "skipped_paths": {
                reason: [os.fsdecode(path) for path in sorted(skipped[reason])]
                for reason in reasons if list_skipped or reason in {"gitlink", "lockfile"}
            },
            "diagnostics": len(diagnostics),
            "velocity": [
                {"days": days, "commits": commits[days],
                 "product_added": added[days, PRODUCT], "product_deleted": deleted[days, PRODUCT],
                 "tests_net": added[days, TESTS] - deleted[days, TESTS]}
                for days in WINDOWS
            ],
        }

    print(f"## {repo.name}\n")
    print(f"{head} ({datetime.fromtimestamp(end, timezone.utc).isoformat()})")
    print(f"{profile} rules. {len(index):,} index entries, {len(paths):,} inputs to loccount.\n")
    print("| Bucket | Counted files | SLOC |\n| --- | ---: | ---: |")
    for label in BUCKETS:
        print(f"| {label} | {counts[label]:,} | {sloc[label]:,} |")
    print(f"| Total | {counts.total():,} | {sloc.total():,} |\n")
    for reason in sorted(skipped.keys() | {"gitlink", "symlink", "lockfile"}):
        rows = skipped[reason]
        print(f"- {reason}: {len(rows):,}")
        if list_skipped or reason in {"gitlink", "lockfile"}:
            for path in sorted(rows):
                print(f"  - {os.fsdecode(path)!r}")
    if diagnostics:
        print(f"- loccount diagnostic lines: {len(diagnostics):,}")

    print("\n| Days | Non-merge commits | Commits/day | Product + | Product − | "
          "Product net | Product net/day | Tests net |")
    print("| ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |")
    for days in WINDOWS:
        plus, minus = added[days, PRODUCT], deleted[days, PRODUCT]
        tests_net = added[days, TESTS] - deleted[days, TESTS]
        print(f"| {days} | {commits[days]:,} | {commits[days] / days:.1f} | {plus:,} | "
              f"{minus:,} | {plus - minus:+,} | {(plus - minus) / days:+.1f} | {tests_net:+,} |")
    print()


class SelfTest(unittest.TestCase):
    def test_buckets_are_exclusive(self):
        cases = [
            ("git", b"builtin/add.c", PRODUCT),
            ("git", b"builtin/bugreport.c", PRODUCT),
            ("git", b"http-backend.c", PRODUCT),
            ("git", b"scalar.c", PRODUCT),
            ("git", b"compat/mingw.c", COMPAT_OUT_OF_SCOPE),
            ("git", b"compat/regex/regex.c", EXTRAS),
            ("git", b"perl/Git/SVN.pm", COMPAT_OUT_OF_SCOPE),
            ("git", b"perl/fromcpan/Error.pm", EXTRAS),
            ("git", b"git-svn.perl", COMPAT_OUT_OF_SCOPE),
            ("git", b"git-send-email.perl", COMPAT_OUT_OF_SCOPE),
            ("git", b"transport-helper.c", COMPAT_OUT_OF_SCOPE),
            ("git", b"http-push.c", COMPAT_OUT_OF_SCOPE),
            ("git", b"src/loose.rs", COMPAT_OUT_OF_SCOPE),
            ("git", b"t/helper/test-run.c", TESTS),
            ("git", b"t/t5561-http-backend.sh", TESTS),
            ("git", b"t/t9002-column.sh", TESTS),
            ("git", b"t/t9210-scalar.sh", TESTS),
            ("git", b"t/t9904-url-parse.sh", TESTS),
            ("git", b"t/t9001-send-email.sh", COMPAT_OUT_OF_SCOPE),
            ("git", b"t/t9100-git-svn-basic.sh", COMPAT_OUT_OF_SCOPE),
            ("git", b"t/t9110/dump", COMPAT_OUT_OF_SCOPE),
            ("git", b"t/lib-git-svn.sh", COMPAT_OUT_OF_SCOPE),
            ("git", b"t/t9800-git-p4-basic.sh", COMPAT_OUT_OF_SCOPE),
            ("git", b"t/t9902-completion.sh", COMPAT_OUT_OF_SCOPE),
            ("git", b"t/t5550-http-fetch-dumb.sh", COMPAT_OUT_OF_SCOPE),
            ("git", b"Documentation/git.txt", DOCS),
            ("git", b"po/de.po", BUILD),
            ("git", b"contrib/tests/README.md", EXTRAS),
            ("gitoxide", b"gix-ref/src/store.rs", PRODUCT),
            ("gitoxide", b"gix-ref/src/store/tests.rs", TESTS),
            ("gitoxide", b"gix-ref/tests/fixtures/README.md", TESTS),
            ("gitoxide", b"gix-testtools/src/lib.rs", TESTS),
            ("gitoxide", b"gix-ref/Cargo.toml", BUILD),
            ("gitoxide", b"gix/examples/demo.rs", EXTRAS),
            ("rgit", b"crates/rgit-core/src/write/lock.rs", PRODUCT),
            ("rgit", b"crates/rgit-core/src/pathspec/tests.rs", TESTS),
            ("rgit", b"crates/rgit-core/src/diff_options/funcname_corpus/rust.txt", TESTS),
            ("rgit", b"formal/spec/RgitSpec/PathSafety.lean", TESTS),
            ("rgit", b"scripts/loc-report.py", BUILD),
        ]
        for profile, path, expected in cases:
            with self.subTest(profile=profile, path=path):
                self.assertEqual([label for label in BUCKETS if bucket(path, profile) == label],
                                 [expected])
        self.assertTrue(is_lockfile(b"crates/demo/Cargo.lock"))
        self.assertTrue(is_lockfile(b"demo/package-lock.json"))
        self.assertFalse(is_lockfile(b"crates/rgit-core/src/write/lock.rs"))

    def test_rust_cfg_test_split(self):
        sample = (
            "pub fn add(a: i32, b: i32) -> i32 {\n"
            "    let _s = r#\" } not a close \"#;\n"
            "    /* nested /* } */ comment */\n"
            "    a + b\n"
            "}\n"
            "\n"
            "#[cfg(any(test, feature = \"failpoints\"))]\n"
            "pub fn failpoint_hook() {}\n"
            "\n"
            "#[cfg(test)]\n"
            "mod tests {\n"
            "    use super::*;\n"
            "    #[test]\n"
            "    fn works() {\n"
            "        assert_eq!(add(1, 2), 3);\n"
            "    }\n"
            "}\n"
            "\n"
            "#[cfg(all(test, unix))]\n"
            "fn unix_helper() {}\n"
        )
        prod, inline = split_rust_product_test_sloc(sample, 16)
        self.assertEqual((prod, inline), (6, 10))
        self.assertEqual(split_rust_product_test_sloc("#![cfg(test)]\nfn only_test() {}\n", 2), (0, 2))

    def test_discover_rust_cfg_test_files(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            src = root / "crates/rgit-core/src/m"
            (src / "sim").mkdir(parents=True)
            (src / "mod.rs").write_text("#[cfg(test)]\nmod sim;\nmod prod;\n", encoding="utf-8")
            (src / "prod.rs").write_text("pub fn ok() {}\n", encoding="utf-8")
            (src / "sim/mod.rs").write_text("mod helper;\n", encoding="utf-8")
            (src / "sim/helper.rs").write_text("pub fn run() {}\n", encoding="utf-8")
            paths = {
                b"crates/rgit-core/src/m/mod.rs",
                b"crates/rgit-core/src/m/prod.rs",
                b"crates/rgit-core/src/m/sim/mod.rs",
                b"crates/rgit-core/src/m/sim/helper.rs",
            }
            found = discover_rust_cfg_test_files(root, paths, "rgit")
            self.assertEqual(found, {
                b"crates/rgit-core/src/m/sim/mod.rs",
                b"crates/rgit-core/src/m/sim/helper.rs",
            })

    def test_loccount_colons(self):
        output = b"./src/a:b:c.rs:Rust:21:13\n./docs/note.md:Markdown:4:0\n"
        self.assertEqual(list(parse_loccount(output)),
                         [(b"src/a:b:c.rs", 21), (b"docs/note.md", 4)])

    def test_empty_git_tree(self):
        self.assertEqual(index_tree({}, "sha1"), "4b825dc642cb6eb9a060e54bf8d69288fbee4904")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--repo", action="append", type=Path, metavar="CHECKOUT",
                        help="checkout root (repeatable, defaults to ~/github/{rgit,gitoxide,git})")
    parser.add_argument("--rgit", type=Path, metavar="CHECKOUT",
                        help="report on one rgit checkout without defaulting to other repositories")
    parser.add_argument("--format", choices=("markdown", "json"), default="markdown")
    parser.add_argument("--list-skipped", action="store_true", help="print every skipped path")
    parser.add_argument("--self-test", action="store_true", help="run unit tests without Git or loccount")
    args = parser.parse_args()
    if args.self_test:
        return 0 if unittest.main(argv=[sys.argv[0]], exit=False).result.wasSuccessful() else 1

    repos = []
    if args.rgit is not None and args.repo:
        parser.error("--rgit and --repo are mutually exclusive")
    inputs = [args.rgit] if args.rgit is not None else args.repo or DEFAULT_REPOS
    for path in inputs:
        repo = path.expanduser().resolve()
        if not repo.is_dir():
            print(f"Skipping missing checkout {repo}", file=sys.stderr)
        elif repo not in repos:
            repos.append(repo)
    if not repos:
        if args.format == "json":
            print(json.dumps({"status": "skipped", "reason": "no checkout found"}))
        return int(args.rgit is not None)

    loccount = str(LOC_BIN) if LOC_BIN.is_file() else "loccount"
    try:
        version = run(None, loccount, "-V").stdout.decode().strip()
        if version != "loccount 2.29":
            raise ValueError(f"expected loccount 2.29, found {version}")
    except FileNotFoundError:
        if args.format == "json":
            print(json.dumps({"status": "skipped", "reason": "loccount 2.29 is unavailable"}))
            return 0
        print("loccount 2.29 is unavailable", file=sys.stderr)
        return 1
    except (OSError, ValueError) as error:
        print(error, file=sys.stderr)
        return 1
    if args.format == "markdown":
        print(f"{version} (-k -i --no-duplicates --no-gitmodules)\n")
    reports = []
    failed = False
    for repo in repos:
        try:
            result = report(repo, loccount, args.list_skipped, args.format)
            if args.format == "json":
                reports.append(result)
        except (OSError, ValueError) as error:
            print(f"{repo}: {error}", file=sys.stderr)
            failed = True
    if args.format == "json" and not failed:
        print(json.dumps({"status": "ok", "loccount": version, "reports": reports}, indent=2))
    return int(failed)


if __name__ == "__main__":
    sys.exit(main())
