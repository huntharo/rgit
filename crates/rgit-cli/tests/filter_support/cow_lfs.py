"""Log every launch. Use the real process or a local v1 pointer fixture."""
import hashlib
import os
from pathlib import Path
import sys

action, log = sys.argv[1:]
with open(log, "a") as stream:
    print(action, file=stream)
if action == "process":
    os.execvp("git-lfs", ["git-lfs", "filter-process"])

cache = Path(log).parent
data = sys.stdin.buffer.read()
version = b"version https://git-lfs.github.com/spec/v1\n"
if action == "clean" and not data.startswith(version):
    oid = hashlib.sha256(data).hexdigest()
    (cache / oid).write_bytes(data)
    data = version + f"oid sha256:{oid}\nsize {len(data)}\n".encode()
elif action == "smudge" and os.getenv("GIT_LFS_SKIP_SMUDGE") != "1":
    oid = data.splitlines()[1].split(b":")[1].decode()
    data = (cache / oid).read_bytes()
sys.stdout.buffer.write(data)
