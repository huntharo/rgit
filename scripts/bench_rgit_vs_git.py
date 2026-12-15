#!/usr/bin/env python3
"""Compare Git implementations on isolated, reproducible local fixtures."""

import argparse
import bench_commands as commands
import hashlib
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import platform
import re
import shutil
import ssl
import statistics
import subprocess
import tempfile
import threading
import time
from urllib.parse import urlsplit

ROOT = Path(__file__).resolve().parents[1]
TLS_FIXTURES = ROOT / "crates/rgit-cli/tests/transport_fixtures"
OPERATIONS = ("status", "diff", "log", "rev-list", "blame", "repack", "gc",
              "clone", "partial-clone", "bundle-single", "bundle-range")
PACK_OPERATIONS = ("pack-bitmap", "pack-walk")
WORKTREE_OPERATIONS = ("worktree-add", "reshare")


def executable(name):
    path = shutil.which(name)
    if path is None:
        raise argparse.ArgumentTypeError(f"executable not found: {name}")
    return str(Path(path).absolute())


def isolated_env(root):
    env = {key: value for key, value in os.environ.items()
           if not key.startswith(("GIT_", "RGIT_"))}
    env.update(GIT_CONFIG_NOSYSTEM="1", GIT_CONFIG_GLOBAL=os.devnull,
               GIT_TERMINAL_PROMPT="0", GIT_OPTIONAL_LOCKS="0", LC_ALL="C",
               GIT_AUTHOR_NAME="Benchmark", GIT_AUTHOR_EMAIL="bench@example.invalid",
               GIT_COMMITTER_NAME="Benchmark", GIT_COMMITTER_EMAIL="bench@example.invalid",
               GIT_AUTHOR_DATE="2026-01-01T00:00:00Z",
               GIT_COMMITTER_DATE="2026-01-01T00:00:00Z",
               GIT_SSL_CAINFO=str(root / "ca.pem"),
               RGIT_HTTP_CA_DER=str(TLS_FIXTURES / "test-ca.der"),
               RGIT_TRANSPORT_TELEMETRY="1")
    return env


def git(args, env, cwd=None):
    return commands.check_output([args[0], *map(str, args[1:])], env=env, cwd=cwd)


def measure(argv, env, stdout=subprocess.DEVNULL):
    with tempfile.TemporaryFile() as diagnostics:
        started = time.perf_counter()
        with commands.process(argv, env=env, stdout=stdout, stderr=diagnostics,
                              stdin=subprocess.DEVNULL) as child:
            usage = commands.wait_usage(child)
            elapsed = time.perf_counter() - started
        diagnostics.seek(0)
        stderr = diagnostics.read().decode("utf-8", "replace")
    if child.returncode:
        raise RuntimeError(f"{Path(argv[0]).name} exited {child.returncode}: {stderr.strip()}")
    scale = 1 if platform.system() == "Darwin" else 1024
    tls_init = re.search(r"^rgit-transport tls_inits=(\d+)$", stderr, re.MULTILINE)
    return {"seconds": elapsed, "cpu_seconds": None if usage is None else usage.ru_utime + usage.ru_stime,
            "user_seconds": None if usage is None else usage.ru_utime, "system_seconds": None if usage is None else usage.ru_stime,
            "peak_rss_mib": None if usage is None else usage.ru_maxrss * scale / (1024 ** 2),
            "tls_inits": int(tls_init[1]) if tls_init else None}


def pem(label, der):
    import base64
    body = base64.encodebytes(der).decode("ascii")
    return f"-----BEGIN {label}-----\n{body}-----END {label}-----\n"


class Counters:
    def __init__(self):
        self.lock = threading.Lock()
        self.reset()

    def reset(self):
        with self.lock:
            self.range_requests = 0
            self.full_requests = 0
            self.handshakes = 0
            self.body_bytes = 0
            self.started = None
            self.finished = None

    def begin(self, partial):
        with self.lock:
            if self.started is None:
                self.started = time.perf_counter()
            if partial:
                self.range_requests += 1
            else:
                self.full_requests += 1

    def end(self, count):
        with self.lock:
            self.body_bytes += count
            self.finished = time.perf_counter()

    def snapshot(self):
        with self.lock:
            duration = self.finished - self.started if self.finished else 0.0
            return {"range_requests": self.range_requests, "full_gets": self.full_requests,
                    "tls_handshakes": self.handshakes, "bundle_bytes": self.body_bytes,
                    "bundle_mb_per_second": self.body_bytes / duration / 1e6 if duration else None}


class LocalServer(ThreadingHTTPServer):
    daemon_threads = True

    def get_request(self):
        sock, address = super().get_request()
        if self.tls:
            sock.settimeout(30)
            try:
                sock = self.tls.wrap_socket(sock, server_side=True)
                with self.telemetry.lock:
                    self.telemetry.handshakes += 1
            except OSError:
                sock.close()
                raise
        return sock, address


class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *_args):
        pass

    def do_HEAD(self):
        self.serve_bundle()

    def do_GET(self):
        if self.path == "/snapshot.bundle":
            self.serve_bundle()
        else:
            self.smart_git()

    def do_POST(self):
        self.smart_git()

    def serve_bundle(self):
        server = self.server
        if self.path != "/snapshot.bundle" or not server.bundle:
            self.send_error(404)
            return
        size = server.bundle.stat().st_size
        start, end = 0, size - 1
        header = self.headers.get("Range") if server.allow_ranges else None
        if header:
            match = re.fullmatch(r"bytes=(\d+)-(\d+)", header)
            if not match or not 0 <= int(match[1]) <= int(match[2]) < size:
                self.send_error(416)
                return
            start, end = map(int, match.groups())
        self.send_response(206 if header else 200)
        self.send_header("Content-Length", str(end - start + 1))
        self.send_header("ETag", server.etag)
        if server.allow_ranges:
            self.send_header("Accept-Ranges", "bytes")
        if header:
            self.send_header("Content-Range", f"bytes {start}-{end}/{size}")
        self.end_headers()
        if self.command == "HEAD":
            return
        server.telemetry.begin(bool(header))
        count = 0
        try:
            if server.latency:
                time.sleep(server.latency)
            with server.bundle.open("rb") as contents:
                contents.seek(start)
                while count < end - start + 1:
                    data = contents.read(min(65536, end - start + 1 - count))
                    self.wfile.write(data)
                    count += len(data)
                    if server.stream_bytes_per_second:
                        time.sleep(len(data) / server.stream_bytes_per_second)
        finally:
            server.telemetry.end(count)

    def smart_git(self):
        url = urlsplit(self.path)
        if not url.path.startswith("/origin.git/"):
            self.send_error(404)
            return
        length = int(self.headers.get("Content-Length", 0))
        env = dict(self.server.env, GIT_PROJECT_ROOT=str(self.server.root),
                   GIT_HTTP_EXPORT_ALL="1", REQUEST_METHOD=self.command,
                   PATH_INFO=url.path, QUERY_STRING=url.query,
                   CONTENT_TYPE=self.headers.get("Content-Type", ""),
                   CONTENT_LENGTH=str(length), HTTP_GIT_PROTOCOL=self.headers.get("Git-Protocol", ""))
        data = self.rfile.read(length) if length else b""
        try:
            response = commands.run([self.server.git, "http-backend"], input=data, env=env,
                                    check=True, capture_output=True).stdout
        except commands.Timeout as error:
            self.server.command_timeout = error
            self.send_error(504)
            return
        raw, sep, body = response.partition(b"\r\n\r\n")
        if not sep:
            self.send_error(502)
            return
        headers = [line.decode("ascii").split(": ", 1) for line in raw.split(b"\r\n")]
        status = next((int(value[:3]) for key, value in headers if key == "Status"), 200)
        self.send_response(status)
        for key, value in headers:
            if key.lower() not in ("status", "content-length"):
                self.send_header(key, value)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)


def serve(root, args, env, bundle=None):
    server = LocalServer(("127.0.0.1", 0), Handler)
    server.root, server.git, server.env = root, args.git, env
    server.bundle = bundle
    server.tls = None
    server.telemetry = Counters()
    server.allow_ranges = False
    server.latency = args.latency_ms / 1000
    server.stream_bytes_per_second = args.stream_mbps * 1e6 / 8
    if bundle:
        with bundle.open("rb") as contents:
            server.etag = '"' + hashlib.file_digest(contents, "sha256").hexdigest() + '"'
        certificate = root / "loopback.pem"
        certificate.write_text(pem("CERTIFICATE", (TLS_FIXTURES / "test-loopback.der").read_bytes()))
        key = root / "loopback-key.pem"
        key.touch(mode=0o600)
        key.write_text(pem("PRIVATE KEY", (TLS_FIXTURES / "test-loopback.pkcs8").read_bytes()))
        server.tls = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
        server.tls.load_cert_chain(certificate, key)
    worker = threading.Thread(target=server.serve_forever, daemon=True)
    worker.start()
    return server, worker


def stop(pair):
    server, worker = pair
    server.shutdown()
    worker.join()
    server.server_close()


def local_url(pair, path):
    server, _ = pair
    return f"{'https' if server.tls else 'http'}://127.0.0.1:{server.server_port}/{path}"


def make_source(args, env, root):
    source = root / "fixture"
    if args.revision is None:
        git([args.git, "clone", "--quiet", "--single-branch", "--no-local",
             args.repo.as_uri(), source], env)
    else:
        revision = git([args.git, "-C", args.repo, "rev-parse", "--verify", "--end-of-options",
                        f"{args.revision}^{{commit}}"], env).decode().strip()
        object_format = git([args.git, "-C", args.repo, "rev-parse", "--show-object-format"],
                            env).decode().strip()
        git([args.git, "init", "--quiet", f"--object-format={object_format}", source], env)
        git([args.git, "-C", source, "-c", "fetch.unpackLimit=1", "fetch", "--quiet", "--no-tags",
             args.repo.as_uri(), revision], env)
        git([args.git, "-C", source, "checkout", "--quiet", "-b", "fixture", "FETCH_HEAD"], env)
    target = args.blame_path
    if target is None:
        tracked = git([args.git, "-C", source, "ls-files", "-z"], env).split(b"\0")
        target = next((name for name in ("README.md", "README", "Cargo.toml")
                       if os.fsencode(name) in tracked), None)
        if target is None:
            for raw in tracked:
                name = os.fsdecode(raw)
                path = source / name
                if raw and path.is_file() and not path.is_symlink() and path.stat().st_size < 1_000_000:
                    if b"\0" not in path.read_bytes():
                        target = name
                        break
    if target is None:
        raise RuntimeError("no text file for blame; pass --blame-path")
    return source, target


def make_transport(args, env, root, source):
    remote = root / "origin.git"
    git([args.git, "clone", "--quiet", "--bare", "--no-local", source.as_uri(), remote], env)
    git([args.git, "-C", remote, "config", "uploadpack.allowFilter", "true"], env)
    bundle = root / "snapshot.bundle"
    git([args.git, "-C", remote, "bundle", "create", bundle, "--all"], env)
    minimum = args.min_bundle_mib * 1024 ** 2
    padded = bundle.stat().st_size < minimum
    if padded:
        fixture = root / "transport-work"
        git([args.git, "clone", "--quiet", "--no-local", remote.as_uri(), fixture], env)
        name = "rgit-benchmark-padding.bin"
        path = fixture / name
        if path.exists() or path.is_symlink():
            raise RuntimeError(f"benchmark padding path already exists: {name}")
        with path.open("wb") as output:
            for index in range(args.min_bundle_mib):
                output.write(hashlib.shake_256(f"rgit-bench-v1:{index}".encode()).digest(1024 ** 2))
        git([args.git, "-C", fixture, "add", "--", name], env)
        git([args.git, "-C", fixture, "commit", "--quiet", "-m", "Benchmark range payload"], env)
        git([args.git, "-C", fixture, "push", "--quiet", "origin", "HEAD"], env)
        git([args.git, "-C", remote, "bundle", "create", bundle, "--all"], env)
    return bundle, padded


def operation_args(tool, op, work, path, destination, local, http, https):
    prefix = [tool, "-C", str(work)]
    reads = {"status": ["status", "--porcelain"], "diff": ["diff"],
             "log": ["log", "-n", "100"], "rev-list": ["rev-list", "--count", "HEAD"],
             "blame": ["blame", "HEAD", "--", path], "repack": ["repack", "-a", "-d"],
             "gc": ["gc", "--quiet"]}
    if op in reads:
        return prefix + reads[op]
    if op in PACK_OPERATIONS:
        flag = "--use-bitmap-index" if op == "pack-bitmap" else "--no-use-bitmap-index"
        return prefix + ["pack-objects", "--stdout", "--revs", "--all", flag]
    if op == "worktree-add":
        return prefix + ["worktree", "add", "--detach", str(destination), "HEAD"]
    if op == "reshare":
        return prefix + ["worktree", "reshare"]
    if op in ("clone", "local-clone"):
        return prefix + ["clone", "--no-checkout", str(local), str(destination)]
    if op == "partial-clone":
        return prefix + ["clone", "--filter=blob:none", "--no-checkout", http, str(destination)]
    return prefix + ["clone", "--no-checkout", f"--bundle-uri={https}", http, str(destination)]


def usage_text(m, detailed=False):
    if m["cpu_seconds"] is None:
        return "CPU and RSS unavailable"
    parts = f"(user {m['user_seconds']:.4f}, sys {m['system_seconds']:.4f})  " if detailed else ""
    return f"{m['cpu_seconds']:.4f} cpu-s  {parts}{m['peak_rss_mib']:.1f} MiB"


def medians(samples):
    result = {}
    for key in samples[0]:
        values = [sample[key] for sample in samples if sample[key] is not None]
        result[key] = statistics.median(values) if values else None
    return result


def prepare_worktree(args, env, source, case, operation):
    work = case / "work"
    git([args.git, "clone", "--quiet", "--local", "--no-hardlinks", source, work], env)
    if operation == "worktree-add":
        git([args.git, "-C", work, "config", "rgit.cowCheckout", "always"], env)
    else:
        # Each live reshare needs a fresh unshared worktree.
        git([args.git, "-C", work, "worktree", "add", "--quiet",
             "--detach", case / "destination", "HEAD"], env)
    return work


def measure_reshare(argv, env):
    with tempfile.TemporaryFile() as report:
        sample = measure(argv, env, stdout=report)
        report.seek(0)
        counts = re.search(rb"reshared (\d+) files?, (\d+) bytes", report.read())
    if not counts or not int(counts[1]):
        raise RuntimeError("reshare did not replace any files")
    sample.update(reshared_files=int(counts[1]), reshared_bytes=int(counts[2]))
    return sample


def benchmark(args, root):
    (root / "ca.pem").write_text(pem("CERTIFICATE", (TLS_FIXTURES / "test-ca.der").read_bytes()))
    env = isolated_env(root)
    source, path = make_source(args, env, root)
    revision = git([args.git, "-C", source, "rev-parse", "HEAD"], env).decode().strip()
    fixture_packs = {pack.name: pack.stat().st_size
                     for pack in sorted((source / ".git/objects/pack").glob("*.pack"))}
    # Both selection modes read the same single bitmap-covered pack. Leave
    # the original source untouched for the local clone and maintenance runs.
    packed = root / "bitmap"
    if any(op in PACK_OPERATIONS for op in args.operations):
        git([args.git, "clone", "--quiet", "--local", "--no-hardlinks", source, packed], env)
        git([args.git, "-C", packed, "repack", "-adbq"], env)
        if not list((packed / ".git/objects/pack").glob("*.bitmap")):
            raise RuntimeError("repack did not create a bitmap")
    bundle, padded = make_transport(args, env, root, source)
    http = serve(root, args, env)
    https = serve(root, args, env, bundle)
    implementations = [("rgit", args.rgit), ("git", args.git)]
    if args.baseline_rgit is not None:
        implementations.insert(0, ("before", args.baseline_rgit))
    def clone_worktree(work):
        # Paired comparisons give each mutating trial its own copy of the
        # exact encoded source pack and index, independent of pack generation.
        if args.baseline_rgit is not None:
            git([args.git, "clone", "--quiet", "--local", "--no-hardlinks", source, work], env)
        else:
            git([args.git, "clone", "--quiet", "--no-local", source.as_uri(), work], env)
    rows = []
    try:
        for operation in args.operations:
            for label, binary in implementations:
                if operation == "reshare" and label == "git":
                    continue  # C Git has no reshare command.
                for phase in ("first", "warm"):
                    trials = []
                    for index in range(args.samples):
                        case = root / f"{operation}-{label}-{phase}-{index}"
                        case.mkdir()
                        work = packed if operation in PACK_OPERATIONS else source
                        if operation in WORKTREE_OPERATIONS:
                            work = prepare_worktree(args, env, source, case, operation)
                        if operation in ("repack", "gc"):
                            work = case / "work"
                            clone_worktree(work)
                        args_for_op = operation_args(binary, operation, work, path,
                                                     case / "destination", source,
                                                     local_url(http, "origin.git"),
                                                     local_url(https, "snapshot.bundle"))
                        tls, _ = https
                        tls.allow_ranges = operation == "bundle-range"
                        if operation in ("status", "diff") and phase == "first":
                            work = case / "work"
                            clone_worktree(work)
                            args_for_op[2] = str(work)
                        if phase == "warm" and operation in ("status", "diff", "log", "rev-list", "blame",
                                                              *PACK_OPERATIONS):
                            measure(args_for_op, env)
                        tls.telemetry.reset()
                        if operation == "reshare":
                            sample = measure_reshare(args_for_op, env)
                        else:
                            sample = measure(args_for_op, env)
                        if operation in WORKTREE_OPERATIONS:
                            if git([args.git, "-C", case / "destination", "status", "--porcelain"], env):
                                raise RuntimeError(f"{label} left a dirty linked worktree")
                        if operation.startswith("bundle-"):
                            sample.update(tls.telemetry.snapshot())
                            if sample["bundle_bytes"] != bundle.stat().st_size:
                                raise RuntimeError(f"{label} did not consume exactly one bundle")
                            if operation == "bundle-range" and label != "git" and args.min_bundle_mib >= 4:
                                if sample["range_requests"] < 2 or sample["full_gets"]:
                                    raise RuntimeError("rgit did not exercise Range fanout")
                        trials.append(sample)
                        shutil.rmtree(case)
                    row = {"operation": operation, "implementation": label, "phase": phase,
                           "median": medians(trials), "samples": trials}
                    rows.append(row)
                    m = row["median"]
                    details = ""
                    if "range_requests" in m:
                        inits = m["tls_inits"] if m["tls_inits"] is not None else "n/a"
                        details = (f"   {m['bundle_mb_per_second']:.1f} MB/s  "
                                   f"{m['range_requests']:g} ranges  {m['tls_handshakes']:g} TLS  "
                                   f"{inits} TLS inits")
                    print(f"{operation:15} {label:4} {phase:5} {m['seconds']:.4f} s  "
                          f"{usage_text(m)}{details}", flush=True)
    finally:
        stop(https)
        stop(http)
        for server, _ in (http, https):
            if hasattr(server, "command_timeout"):
                raise server.command_timeout
    return {"repository": str(args.repo), "revision": revision, "platform": platform.platform(),
            "blame_path": path, "rgit": args.rgit, "baseline_rgit": args.baseline_rgit,
            "fixture_packs": fixture_packs,
            "git": git([args.git, "--version"], env).decode().strip(),
            "bundle_bytes": bundle.stat().st_size, "bundle_padded": padded,
            "latency_ms": args.latency_ms, "stream_mbps": args.stream_mbps, "rows": rows}


STATUS_VARIANTS = {
    "diff": ["diff", "--name-only"],
    "status": ["status", "--porcelain=v1"],
    "status-uno": ["status", "--porcelain=v1", "--untracked-files=no"],
    "status-v2-branch": ["status", "--porcelain=v2", "--branch"],
}
STATUS_CONFIG = ("core.fsmonitor", "core.untrackedcache", "core.trustctime", "core.checkstat",
                 "index.version", "index.skiphash", "feature.manyfiles",
                 "rgit.apfsgencache")


def existing_repo_status(args):
    """Measure status in place on an existing checkout without cloning it.

    Both tools run with optional locks disabled, so neither refreshes or
    rewrites the index during measurement. Prime the index stat data with one
    ordinary `git status` beforehand so C Git does not rehash racy entries.
    """
    with tempfile.TemporaryDirectory(prefix="rgit-bench-xdg-") as xdg:
        return measure_status(args, xdg)


def measure_status(args, xdg):
    repo = args.existing_repo
    env = isolated_env(repo)
    env.pop("GIT_SSL_CAINFO", None)
    env.pop("RGIT_HTTP_CA_DER", None)
    env.pop("RGIT_TRANSPORT_TELEMETRY", None)
    # No personal excludes file: rgit does not read one, and C Git's
    # untracked cache is only reusable when none was consulted.
    env["XDG_CONFIG_HOME"] = xdg
    revision = git([args.git, "-C", repo, "rev-parse", "HEAD"], env).decode().strip()
    config = {}
    for key in STATUS_CONFIG:
        result = commands.run([args.git, "-C", str(repo), "config", "--local", "--get", key],
                                env=env, capture_output=True, check=False)
        config[key] = result.stdout.decode("utf-8", "replace").strip() or None
    index = repo / ".git" / "index"
    tracked = len(git([args.git, "-C", repo, "ls-files", "-z"], env).split(b"\0")) - 1
    rows = []
    implementations = [("rgit", args.rgit), ("git", args.git)]
    if args.baseline_rgit is not None:
        implementations.insert(0, ("before", args.baseline_rgit))
    for variant in args.status_variants:
        outputs = {}
        for label, binary in implementations:
            argv = [binary, "-C", str(repo), *STATUS_VARIANTS[variant]]
            outputs[label] = commands.run(argv, env=env, capture_output=True,
                                            check=True).stdout
            # The primer above is the warm-up; every sample is a fresh process.
            trials = [measure(argv, env) for _ in range(args.samples)]
            m = medians(trials)
            rows.append({"operation": variant, "implementation": label, "phase": "warm",
                         "median": m, "samples": trials})
            print(f"{variant:17} {label:4} {m['seconds']:.4f} s  {usage_text(m, detailed=True)}", flush=True)
        if args.require_same_output and any(out != outputs["git"] for out in outputs.values()):
            raise RuntimeError(f"{variant}: rgit and C Git output differ")
        by = {row["implementation"]: row["median"] for row in rows if row["operation"] == variant}
        if by["git"]["cpu_seconds"]:
            reduction = 100 * (1 - by["rgit"]["cpu_seconds"] / by["git"]["cpu_seconds"])
            print(f"{variant:17} CPU reduction vs C Git: {reduction:.1f}%  "
                  f"wall speedup: {by['git']['seconds'] / by['rgit']['seconds']:.1f}x", flush=True)
    return {"repository": str(repo), "revision": revision, "platform": platform.platform(),
            "tracked_files": tracked, "index_bytes": index.stat().st_size if index.exists() else None,
            "config": config, "rgit": args.rgit, "baseline_rgit": args.baseline_rgit,
            "git": git([args.git, "--version"], env).decode().strip(), "rows": rows}


SYNTHETIC_CONFIGS = {
    "stock": {},
    "no-gen": {"rgit.apfsGenCache": "never"},
    "monitor": {"core.untrackedCache": "true", "core.fsmonitor": "true"},
}


def make_synthetic(args, root):
    """Build a reproducible worktree with C Git: eight small files per leaf
    directory under a three-level fanout, one packed commit, and a little
    staged, modified and untracked state so status has something to say."""
    repo = root / "synthetic"
    repo.mkdir()
    env = isolated_env(repo)
    git([args.git, "init", "-q", repo], env)
    for number in range(args.synthetic_files):
        leaf = number // 8
        directory = repo / f"p{leaf // 4096:03}" / f"q{leaf // 64 % 64:02}" / f"r{leaf % 64:02}"
        if number % 8 == 0:
            directory.mkdir(parents=True, exist_ok=True)
        (directory / f"file{number % 8}.txt").write_bytes(b"line %d\n" % number)
    git([args.git, "-C", repo, "add", "-A"], env)
    git([args.git, "-C", repo, "commit", "-q", "-m", "synthetic"], env)
    git([args.git, "-C", repo, "gc", "-q"], env)
    (repo / "p000" / "q00" / "r00" / "file0.txt").write_bytes(b"modified\n")
    (repo / "p000" / "q00" / "r01" / "file1.txt").write_bytes(b"staged\n")
    git([args.git, "-C", repo, "add", "p000/q00/r01/file1.txt"], env)
    (repo / "untracked.txt").write_bytes(b"new\n")
    (repo / "p000" / "new-directory").mkdir()
    (repo / "p000" / "new-directory" / "file.txt").write_bytes(b"new\n")
    return repo


def synthetic_status(args):
    """Measure status on a fresh synthetic worktree in each configuration."""
    # A short root keeps `.git/fsmonitor--daemon.ipc` within the Unix socket
    # path limit (104 bytes on macOS); rgit declines a longer monitor path.
    root = "/tmp" if Path("/tmp").is_dir() else None
    with tempfile.TemporaryDirectory(prefix="rgs-", dir=root) as scratch:
        repo = make_synthetic(args, Path(scratch))
        args.existing_repo = repo
        runs = []
        for name in args.synthetic_configs:
            env = isolated_env(repo)
            env.pop("GIT_OPTIONAL_LOCKS")
            keys = {key for config in SYNTHETIC_CONFIGS.values() for key in config}
            for key in sorted(keys):
                commands.run([args.git, "-C", str(repo), "config", "--local", "--unset-all", key],
                               env=env, capture_output=True, check=False)
            for key, value in SYNTHETIC_CONFIGS[name].items():
                git([args.git, "-C", repo, "config", "--local", key, value], env)
            try:
                # C Git refreshes stat data and writes its extensions; both
                # tools then read the same index without rewriting it.
                for _ in range(2):
                    git([args.git, "-C", repo, "status", "--porcelain=v1"], env)
                print(f"-- synthetic {args.synthetic_files} files, {name}", flush=True)
                data = existing_repo_status(args)
            finally:
                if name == "monitor":
                    commands.run([args.git, "-C", str(repo), "fsmonitor--daemon", "stop"],
                                   env=env, capture_output=True, check=False)
            data["configuration"] = name
            sidecar = repo / ".git/rgit-apfs-gen"
            data["sidecar_bytes"] = sidecar.stat().st_size if sidecar.exists() else 0
            runs.append(data)
    return {"synthetic_files": args.synthetic_files, "runs": runs}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--repo", type=Path, default=ROOT)
    parser.add_argument("--revision", help="pin the fixture to this commit in --repo")
    parser.add_argument("--rgit", type=executable, default=str(ROOT / "target/release/rgit"))
    parser.add_argument("--baseline-rgit", type=executable,
                        help="also time an earlier rgit binary on the same fixture")
    parser.add_argument("--git", type=executable, default="git")
    parser.add_argument("--operations", nargs="+", choices=(*OPERATIONS, "local-clone",
                                                            *PACK_OPERATIONS, *WORKTREE_OPERATIONS),
                        default=OPERATIONS)
    parser.add_argument("--samples", type=int, default=3)
    parser.add_argument("--quick", action="store_true", help="one trial per phase")
    parser.add_argument("--blame-path")
    parser.add_argument("--min-bundle-mib", type=int, default=8)
    parser.add_argument("--latency-ms", type=float, default=0)
    parser.add_argument("--stream-mbps", type=float, default=0)
    parser.add_argument("--json", type=Path, help="write raw samples and metadata")
    parser.add_argument("--existing-repo", type=Path,
                        help="measure status in place on this checkout instead of cloning --repo")
    parser.add_argument("--status-only", action="store_true",
                        help="with --existing-repo, the only supported mode: status variants")
    parser.add_argument("--status-variants", nargs="+", choices=tuple(STATUS_VARIANTS),
                        default=("status", "status-uno"))
    parser.add_argument("--require-same-output", action="store_true",
                        help="fail when rgit and C Git print different inspection results")
    parser.add_argument("--synthetic-files", type=int,
                        help="measure status on a generated worktree with this many files")
    parser.add_argument("--synthetic-configs", nargs="+", choices=tuple(SYNTHETIC_CONFIGS),
                        default=("stock", "monitor"))
    commands.options(parser)
    args = parser.parse_args()
    commands.configure(args)
    try:
        execute(args, parser)
    except commands.Timeout as error:
        if args.json:
            args.json.parent.mkdir(parents=True, exist_ok=True)
            args.json.write_text(json.dumps(error.details, indent=2) + "\n")
            args.json.with_suffix(".md").write_text(f"# Benchmark stopped\n\n{error}\n")
        raise SystemExit(str(error)) from error


def execute(args, parser):
    if args.samples < 1 or not 0 <= args.min_bundle_mib <= 64 or min(args.latency_ms, args.stream_mbps) < 0:
        parser.error("invalid sample count or transport parameters")
    args.samples = 1 if args.quick else args.samples
    if args.synthetic_files is not None:
        if not 1000 <= args.synthetic_files <= 2_000_000:
            parser.error("--synthetic-files must be between 1000 and 2000000")
        data = synthetic_status(args)
        if args.json:
            args.json.parent.mkdir(parents=True, exist_ok=True)
            args.json.write_text(json.dumps(data, indent=2) + "\n")
        return
    if args.existing_repo or args.status_only:
        if not args.existing_repo:
            parser.error("--status-only requires --existing-repo")
        args.existing_repo = args.existing_repo.resolve()
        data = existing_repo_status(args)
        if args.json:
            args.json.parent.mkdir(parents=True, exist_ok=True)
            args.json.write_text(json.dumps(data, indent=2) + "\n")
        return
    args.repo = args.repo.resolve()
    with tempfile.TemporaryDirectory(prefix="rgit-bench-") as scratch:
        data = benchmark(args, Path(scratch))
    if args.json:
        args.json.parent.mkdir(parents=True, exist_ok=True)
        args.json.write_text(json.dumps(data, indent=2) + "\n")


if __name__ == "__main__":
    main()
