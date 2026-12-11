"""Native APFS fixture. Every observation opens the file in a fresh process."""

import ctypes
import os
from pathlib import Path
import re
import subprocess
import sys
from contextlib import contextmanager

binary, test_binary, root = sys.argv[1:]
path = Path(root) / "tracked"
original, edited = b"old line\n", b"new line\n"
size = len(original)
env = os.environ.copy()
env.update(GIT_CONFIG_NOSYSTEM="1", GIT_CONFIG_GLOBAL=os.devnull, GIT_CONFIG_COUNT="0")
env.pop("GIT_CONFIG_PARAMETERS", None)

libc = ctypes.CDLL("/usr/lib/libSystem.B.dylib", use_errno=True)
libc.mmap.argtypes = [
    ctypes.c_void_p, ctypes.c_size_t, ctypes.c_int, ctypes.c_int,
    ctypes.c_int, ctypes.c_int64,
]
libc.mmap.restype = ctypes.c_void_p
libc.munmap.argtypes = [ctypes.c_void_p, ctypes.c_size_t]
libc.munmap.restype = ctypes.c_int


@contextmanager
def mapped(writable):
    fd = os.open(path, os.O_RDWR if writable else os.O_RDONLY)
    try:
        # PROT_READ, optionally PROT_WRITE, MAP_SHARED.
        address = libc.mmap(None, size, 3 if writable else 1, 1, fd, 0)
        if address == ctypes.c_void_p(-1).value:
            raise OSError(ctypes.get_errno(), "mmap")
    finally:
        os.close(fd)
    try:
        yield address
    finally:
        if libc.munmap(address, size) != 0:
            raise OSError(ctypes.get_errno(), "munmap")


def generation():
    process = subprocess.run(
        [test_binary, "--exact", "apfs_mmap_detection::read_generation_child",
         "--ignored", "--nocapture"],
        env=dict(env, RGIT_APFS_PROBE_PATH=os.fspath(path)),
        capture_output=True, timeout=10, check=True,
    )
    match = re.search(rb"APFS_GENERATION=(\d+)", process.stdout)
    assert match is not None, process.stdout
    return int(match[1])


def rgit(*args):
    process = subprocess.run(
        [binary, "-C", root, *args], env=env, capture_output=True, timeout=10,
    )
    assert process.returncode == 0 and not process.stderr, (args, process)
    return process.stdout


def check(dirty):
    assert path.read_bytes() == (edited if dirty else original)
    assert rgit("status", "--porcelain=v1", "-uno", "-z") == (
        b" M tracked\0" if dirty else b""
    )
    assert rgit("diff", "--name-only", "-z") == (b"tracked\0" if dirty else b"")
    assert rgit("diff", "--cached") == b""
    patch = rgit("diff", "HEAD", "--", "tracked")
    if dirty:
        assert b"\n-old line\n+new line\n" in patch, patch
    else:
        assert patch == b"", patch


def stamp():
    stat = path.lstat()
    return stat.st_size, stat.st_mtime_ns, stat.st_ctime_ns, stat.st_birthtime


clean = generation()
assert clean > 0, "fresh, unmapped APFS file has no comparable write generation"
check(False)
with mapped(writable=False):
    assert generation() == clean
    check(False)
    with mapped(writable=True) as address:
        assert generation() == 0
        check(False)
        before = stamp()
        ctypes.memmove(address, edited, size)
        assert stamp() == before, "fixture needs a live edit invisible to lstat"
        assert generation() == 0
        check(True)

    # An earlier writable mapping leaves uncommitted changes visible while a
    # read-only mapping still refers to the same file.
    assert stamp() == before
    assert generation() == 0
    check(True)

# No mapper descriptor or mapping remains. A new process must still report
# the modification. The mtime remains the old index mtime on this path.
after = stamp()
published = generation()
assert published > 0 and published != clean, (clean, published)
check(True)
print(f"APFS generation {clean} -> unavailable -> {published}; "
      f"stat before {before}, after {after}")
