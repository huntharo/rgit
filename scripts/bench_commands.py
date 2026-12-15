"""Shared deadlines for measured commands, fixture setup and streaming helpers."""

from contextlib import contextmanager
import math
import os
import signal
import subprocess
import threading
import time

command_timeout = 120.0
deadline = None


def positive(value):
    number = float(value)
    if not math.isfinite(number) or number <= 0:
        raise ValueError("expected a finite positive number")
    return number


def options(parser):
    parser.add_argument("--command-timeout", type=positive, default=120.0, metavar="SECONDS")
    parser.add_argument("--total-timeout", type=positive, metavar="SECONDS")


def configure(args):
    global command_timeout, deadline
    command_timeout = args.command_timeout
    deadline = time.monotonic() + args.total_timeout if args.total_timeout else None


class Timeout(Exception):
    def __init__(self, argv, seconds, scope):
        command = [os.fsdecode(a) for a in argv]
        self.details = dict(timed_out=True, command=command, timeout_seconds=seconds, scope=scope)
        super().__init__(f"timed_out: true ({scope} timeout after {seconds:g}s) {command!r}")


def wait_usage(child):
    """Collect this child's usage where supported, otherwise wall time only."""
    if not hasattr(os, "wait4"):
        child.wait()
        return None
    _, status, usage = os.wait4(child.pid, 0)
    child.returncode = os.waitstatus_to_exitcode(status)
    return usage


def terminate(child):
    if os.name != "posix":
        # A descendant holding a redirected pipe can outlive the leader.
        # The Windows utility is optional. Keep the direct kill as fallback.
        if os.name == "nt" and child.poll() is None:
            try:
                tool = os.path.join(os.environ["SystemRoot"], "System32", "taskkill.exe")
                subprocess.run([tool, "/PID", str(child.pid), "/T", "/F"], timeout=2,
                               stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
            except (KeyError, OSError, subprocess.TimeoutExpired):
                pass
        child.kill()
        return
    try:
        os.killpg(child.pid, signal.SIGTERM)
        # The leader can exit while descendants still hold a pipe open.
        time.sleep(0.25)
        os.killpg(child.pid, signal.SIGKILL)
    except PermissionError:
        # Darwin may reject a group signal once the last child is a zombie.
        if child.returncode is None:
            child.kill()
    except ProcessLookupError:
        pass


@contextmanager
def process(argv, **kwargs):
    seconds, scope = command_timeout, "command"
    if deadline is not None and (remaining := deadline - time.monotonic()) < seconds:
        if remaining <= 0:
            raise Timeout(argv, 0, "total")
        seconds, scope = remaining, "total"
    with subprocess.Popen(argv, start_new_session=os.name == "posix", **kwargs) as child:
        finished = threading.Event()
        expired = threading.Event()

        def watchdog():
            if not finished.wait(seconds):
                expired.set()
                terminate(child)

        # Keep wait4 in the measuring thread for per-child rusage, without
        # adding polling intervals to short commands. Also covers pipe reads.
        timer = threading.Thread(target=watchdog)
        timer.start()
        try:
            yield child
        except BaseException:
            if not expired.is_set() and child.poll() is None:
                terminate(child)
            raise
        finally:
            finished.set()
            timer.join()
            if expired.is_set():
                raise Timeout(argv, seconds, scope)


def run(argv, *, input=None, capture_output=False, check=False, **kwargs):
    if input is not None:
        kwargs["stdin"] = subprocess.PIPE
    if capture_output:
        kwargs.update(stdout=subprocess.PIPE, stderr=subprocess.PIPE)
    with process(argv, **kwargs) as child:
        out, err = child.communicate(input)
        result = subprocess.CompletedProcess(argv, child.returncode, out, err)
    if check:
        result.check_returncode()
    return result


def check_output(argv, **kwargs):
    return run(argv, stdout=subprocess.PIPE, check=True, **kwargs).stdout
