"""Darwin MAP_SHARED gate for `rgit worktree reshare` (PWR-174, PWR-579).

Like native_mmap.py: libc mmap with the mapper FD closed before any rgit run,
and deliberately no msync/fsync. The mapped file is a clean duplicate in the
linked worktree. Edit it through the mapping (same size), then require that a
dry run and a live reshare both see the edit, skip that file, and leave the
mapped inode at its path. The live phase keeps the mapping and writes through
it again afterwards; the final-unmap phase unmaps before any rgit run.
The Rust test bounds this whole helper, including every fresh rgit process.
"""

import ctypes
import os
import subprocess
import sys


class StatFS(ctypes.Structure):
    # Darwin's public struct statfs (sys/mount.h), including its trailing fields.
    _fields_ = [
        ("bsize", ctypes.c_uint32),
        ("iosize", ctypes.c_int32),
        ("blocks", ctypes.c_uint64),
        ("bfree", ctypes.c_uint64),
        ("bavail", ctypes.c_uint64),
        ("files", ctypes.c_uint64),
        ("ffree", ctypes.c_uint64),
        ("fsid", ctypes.c_int32 * 2),
        ("owner", ctypes.c_uint32),
        ("type", ctypes.c_uint32),
        ("flags", ctypes.c_uint32),
        ("fssubtype", ctypes.c_uint32),
        ("fstypename", ctypes.c_char * 16),
        ("mntonname", ctypes.c_char * 1024),
        ("mntfromname", ctypes.c_char * 1024),
        ("flags_ext", ctypes.c_uint32),
        ("reserved", ctypes.c_uint32 * 7),
    ]


def check(result, operation):
    if result == -1:
        raise OSError(ctypes.get_errno(), operation)
    return result


def flip(data, start, end, mask):
    return data[:start] + bytes(byte ^ mask for byte in data[start:end]) + data[end:]


def main():
    binary, main_root, linked_root, phase, *checkout = sys.argv[1:]
    assert sys.platform == "darwin"
    assert phase in ("live", "final-unmap")
    libc = ctypes.CDLL("/usr/lib/libSystem.B.dylib", use_errno=True)
    # Intel exports the matching 64-bit layout under a versioned symbol.
    statfs = getattr(libc, "statfs$INODE64", libc.statfs)
    statfs.argtypes = [ctypes.c_char_p, ctypes.POINTER(StatFS)]
    statfs.restype = ctypes.c_int
    info = StatFS()
    check(statfs(os.fsencode(linked_root), ctypes.byref(info)), "statfs")
    filesystem = bytes(info.fstypename).decode("ascii")
    if filesystem != "apfs":
        print(f"SKIP: native APFS reshare {phase} gate: filesystem is {filesystem}")
        return

    libc.mmap.argtypes = [
        ctypes.c_void_p, ctypes.c_size_t, ctypes.c_int, ctypes.c_int,
        ctypes.c_int, ctypes.c_int64,
    ]
    libc.mmap.restype = ctypes.c_void_p
    libc.munmap.argtypes = [ctypes.c_void_p, ctypes.c_size_t]
    libc.munmap.restype = ctypes.c_int

    path = os.path.join(linked_root, "big.bin")
    with open(path, "rb") as reader:
        original = reader.read()
    changed = flip(original, 0, 4096, 0xFF)
    final = flip(changed, 4096, 8192, 0x0F) if phase == "live" else changed

    def reshare(*args):
        result = subprocess.run(
            [binary, "-C", main_root, "worktree", "reshare", *args],
            capture_output=True, timeout=30, check=False,
        )
        assert result.returncode == 0, (args, result.returncode, result.stderr)
        return result.stdout.decode("utf-8", "surrogateescape")

    def independent():
        # A new file descriptor verifies bytes independently from the mapping.
        with open(path, "rb") as reader:
            return reader.read()

    descriptor = os.open(path, os.O_RDWR)
    try:
        # PROT_READ | PROT_WRITE, MAP_SHARED; no Python mmap duplicate FD.
        address = libc.mmap(None, len(original), 0x1 | 0x2, 0x1, descriptor, 0)
        if address == ctypes.c_void_p(-1).value:
            raise OSError(ctypes.get_errno(), "mmap")
    finally:
        os.close(descriptor)
    try:
        try:
            os.fstat(descriptor)
        except OSError as error:
            assert error.errno == 9  # EBADF: mapper FD really is closed.
        else:
            raise AssertionError("mapper FD remained open")

        baseline = reshare("--dry-run", "--verbose")
        assert f"would reshare {path} from " in baseline, (
            "baseline must offer the clean mapped duplicate", baseline)
        before = os.stat(path)
        ctypes.memmove(address, changed, len(changed))
        assert ctypes.string_at(address, len(changed)) == changed
        if phase == "final-unmap":
            check(libc.munmap(address, len(original)), "munmap")
            address = None  # Last shared mapping is gone before reader/rgit.
        assert independent() == changed, "independent reader saw stale bytes"
        after = os.stat(path)
        assert before.st_size == after.st_size

        dry = reshare("--dry-run", "--verbose")
        assert f"would reshare {path} " not in dry, f"{phase}: dry run offered the edit\n{dry}"
        assert f"skipped {path}: modified" in dry, f"{phase}: dry run missed the edit\n{dry}"
        tool = os.path.join(linked_root, "tool.sh")
        sampled = checkout == ["--sampled"]
        if sampled:
            initial = os.stat(tool).st_ino
            result = subprocess.run(
                [binary, "-C", linked_root, "switch", "--detach", "HEAD"],
                capture_output=True, timeout=30, check=False,
            )
            assert result.returncode == 0, result.stderr
            assert os.stat(tool).st_ino != initial, "automatic repair did no work"
        else:
            live = reshare("--verbose")
            assert f"reshared {path} " not in live, f"{phase}: reshare swapped the edit\n{live}"
            assert f"skipped {path}: modified" in live, f"{phase}: reshare missed the edit\n{live}"
            assert f"reshared {tool} from " in live, f"{phase}: live run did no work\n{live}"

        if checkout and not sampled:
            # Pin the edited donor while the mapping is still live (or just
            # unmapped). The recipient must get the original smudged bytes.
            destination, log = checkout
            assert not os.path.exists(log), "reshare launched a filter"
            result = subprocess.run(
                [binary, "-C", main_root, "worktree", "add", "--detach",
                 "--reflink-source", linked_root, destination, "HEAD"],
                capture_output=True, timeout=30, check=False,
            )
            assert result.returncode == 0, result.stderr
            assert os.path.exists(log), "checkout bypassed the filter"
            with open(os.path.join(destination, "big.bin"), "rb") as reader:
                assert reader.read() == original, "checkout published the mapped edit"

        current = os.stat(path)
        assert current.st_ino == before.st_ino, f"{phase}: mapped inode left its path"
        assert independent() == changed, f"{phase}: reshare changed the edited bytes"
        if phase == "live":
            # The mapping still backs the file at the path.
            assert ctypes.string_at(address, len(changed)) == changed
            ctypes.memmove(address, final, len(final))
            assert independent() == final, "live mapping no longer backs the path"
        print(
            f"PASS: APFS reshare {phase}; closed mapper FD; independent bytes verified; "
            f"dry run and live reshare skipped the edit; inode {current.st_ino} kept; "
            f"mtime_ns {before.st_mtime_ns}->{after.st_mtime_ns}; "
            f"ctime_ns {before.st_ctime_ns}->{after.st_ctime_ns}"
        )
    finally:
        if address is not None:
            check(libc.munmap(address, len(original)), "munmap cleanup")


if __name__ == "__main__":
    main()
