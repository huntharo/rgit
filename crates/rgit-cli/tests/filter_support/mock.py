"""Independent filter driver driven by Git's public filter protocol."""
import os
import sys
from pathlib import Path

source = sys.stdin.buffer
sink = sys.stdout.buffer
command, log = sys.argv[1:3]


def log_event(event, path=b""):
    with open(log, "ab") as stream:
        stream.write(event + b":" + path + b"\n")


def convert(direction, content, path):
    old, new = (b"work:", b"repo:") if direction == b"clean" else (b"repo:", b"work:")
    if path.endswith((b"-encoded.bin", b"-encoded-le.bin", b"-eol.bin")):
        log_event(b"input-" + direction, path + b" " + content.hex().encode())
    if path.endswith((b"-encoded.bin", b"-encoded-le.bin")):
        bom = b"\xff\xfe" if path.endswith(b"-encoded.bin") else b""
        old = bom + old.decode().encode("utf-16-le")
        new = bom + new.decode().encode("utf-16-le")
    return new + content[len(old):] if content.startswith(old) else content


def read_packets():
    while True:
        header = source.read(4)
        if not header:
            raise EOFError
        size = int(header, 16)
        if size == 0:
            return
        assert 4 < size <= 65520
        data = source.read(size - 4)
        assert len(data) == size - 4
        yield data


def send(*packets):
    for data in packets:
        sink.write(f"{len(data) + 4:04x}".encode() + data)
    sink.write(b"0000")
    sink.flush()


def success(content):
    send(b"status=success\n")
    send(*(content[i:i+65516] for i in range(0, len(content), 65516)))
    send()


if command != "process":
    assert len(sys.argv) == 4
    path = os.fsencode(sys.argv[3])
    log_event(command.encode(), path)
    sink.write(convert(command.encode(), source.read(), path))
    sys.exit()

log_event(b"start")
assert list(read_packets()) == [b"git-filter-client\n", b"version=2\n"]
send(b"git-filter-server\n", b"version=2\n")
caps = list(read_packets())
assert all(cap in caps for cap in [b"capability=clean\n", b"capability=smudge\n"])
send(*(cap for cap in caps if cap in (b"capability=clean\n", b"capability=smudge\n", b"capability=delay\n")))
delayed = {}
while True:
    try:
        headers = dict(packet.removesuffix(b"\n").split(b"=", 1) for packet in read_packets())
    except EOFError:
        log_event(b"eof")
        sys.exit()
    direction = headers[b"command"]
    if direction == b"list_available_blobs":
        log_event(b"list", str(len(delayed)).encode())
        send(*(b"pathname=" + path + b"\n" for path in reversed(delayed)))
        send(b"status=success\n")
        continue
    path = headers[b"pathname"]
    content = b"".join(read_packets())
    log_event(direction, path)
    if path.startswith(b"abort"):
        send(b"status=abort\n")
    elif path.startswith(b"error"):
        send(b"status=error\n")
    elif path.startswith(b"trailer"):
        send(b"status=success\n")
        send(b"bad output")
        send(b"status=error\n")
    elif path.startswith(b"broken"):
        sys.exit(1)
    elif path.startswith(b"oversize"):
        sink.write(b"fff1")
        sink.flush()
        sys.exit(1)
    elif headers.get(b"can-delay") == b"1" and path.startswith(b"delay"):
        assert direction == b"smudge"
        delayed[path] = content
        send(b"status=delayed\n")
    elif path in delayed:
        assert content == (b"\xff\xfe" if path == b"delay-encoded.bin" else b"")
        success(convert(direction, delayed.pop(path), path))
    else:
        success(convert(direction, content, path))
