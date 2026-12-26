#!/usr/bin/env python3
"""Controls over the memory guard of `doc-touched.py` (LV-1541).

The land gate of d1cc1e4a went red on 2026-12-12 because the guard read
`MemAvailable` once, found 2547 MB against a need of 2879 MB while a pass
ran beside the gate, and refused after one second, although its own text
said "or wait". The guard now waits a bounded time and starts as soon as
there is enough. These controls pin that:

  (i)   short on the first reads, enough on a later one: it starts;
  (ii)  short for the whole wait: exit 2, and the message names the wait;
  (iii) enough at once: it starts without sleeping;
  (iv)  `DOC_TOUCHED_MEM_WAIT_S` shortens the wait;
  (v)   a `DOC_TOUCHED_MEM_WAIT_S` that is no whole number of seconds >= 0
        is refused with exit 2 before anything runs;
  (vi)  no `MemAvailable` line at all: it starts without waiting.

A separate file rather than a `--selftest` flag of the script, so the
controls run unchanged against the script before the wait existed (that
is how case (i) was shown red first). The script is loaded in-process and
everything around the guard is replaced by fakes: the touched paths, cargo
metadata, the doc directories, `subprocess`, the RSS watch, the
`MemAvailable` reader and the clock. No cargo, no /proc, under a second.

Usage: python3 -I scripts/doc-touched-selftest.py
"""

import contextlib
import importlib.util
import io
import os
import sys
import types

HERE = os.path.dirname(os.path.abspath(__file__))
WAIT_ENV = "DOC_TOUCHED_MEM_WAIT_S"


def load():
    """A fresh copy of doc-touched.py as a module."""
    spec = importlib.util.spec_from_file_location(
        "doc_touched", os.path.join(HERE, "doc-touched.py")
    )
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


class Clock:
    """A clock that only moves when somebody sleeps."""

    def __init__(self):
        self.now = 0.0
        self.sleeps = []

    def monotonic(self):
        return self.now

    def time(self):
        return self.now

    def sleep(self, seconds):
        self.sleeps.append(seconds)
        self.now += seconds


class FakeProc:
    pid = 1
    returncode = 0

    def poll(self):
        return 0


def run(readings, env_wait=None):
    """Drive main() with MemAvailable readings in MB; the last one repeats.

    Returns (exit code, started, stdout, stderr, clock, reads).
    """
    dt = load()
    need = dt.NEED_MB
    values = [need + r if isinstance(r, int) else r for r in readings]
    reads = []

    def mem_available_mb():
        value = values[min(len(reads), len(values) - 1)]
        reads.append(value)
        return value

    popen_calls = []

    def popen(*args, **kwargs):
        popen_calls.append(args)
        return FakeProc()

    clock = Clock()
    dt.changed_paths = lambda: {"leviculum-core/src/lib.rs"}
    dt.metadata = lambda: {
        "workspace_root": "/ws",
        "target_directory": "/ws/target",
        "packages": [
            {"name": "leviculum-core", "manifest_path": "/ws/leviculum-core/Cargo.toml"}
        ],
    }
    dt.doc_dirs = lambda target: []
    dt.watch_peak_rss = lambda proc, interval=0.1: (0, 0)
    dt.mem_available_mb = mem_available_mb
    dt.subprocess = types.SimpleNamespace(Popen=popen, run=None)
    dt.time = clock

    saved = os.environ.pop(WAIT_ENV, None)
    if env_wait is not None:
        os.environ[WAIT_ENV] = env_wait
    out, err = io.StringIO(), io.StringIO()
    try:
        with contextlib.redirect_stdout(out), contextlib.redirect_stderr(err):
            try:
                code = dt.main()
            except SystemExit as exit_:
                code = exit_.code
    finally:
        os.environ.pop(WAIT_ENV, None)
        if saved is not None:
            os.environ[WAIT_ENV] = saved
    return code, bool(popen_calls), out.getvalue(), err.getvalue(), clock, reads


FAILURES = []


def check(name, condition, detail):
    if condition:
        print(f"ok   {name}")
    else:
        print(f"FAIL {name}: {detail}")
        FAILURES.append(name)


def case_i():
    # Short by 300 MB on the first three reads, enough on the fourth.
    code, started, out, err, clock, reads = run([-300, -300, -300, 0])
    detail = f"code={code} started={started} reads={len(reads)} sleeps={clock.sleeps}\n{out}{err}"
    check("(i) short, then enough: starts", code == 0 and started, detail)
    check("(i) read four times, slept three intervals", len(reads) == 4 and len(clock.sleeps) == 3, detail)
    check("(i) one line per short read in the log", out.count("waiting for memory") == 3, detail)


def case_ii():
    code, started, out, err, clock, reads = run([-300])
    detail = f"code={code} started={started} waited={clock.now}\n{out}{err}"
    check("(ii) short throughout: exit 2, nothing started", code == 2 and not started, detail)
    check("(ii) waited the full default wait", clock.now >= 600, detail)
    check("(ii) the refusal names the wait", "refusing to start" in err and "after waiting 600 s" in err, detail)


def case_iii():
    code, started, out, err, clock, reads = run([0])
    detail = f"code={code} started={started} sleeps={clock.sleeps}\n{out}{err}"
    check("(iii) enough at once: starts", code == 0 and started, detail)
    check("(iii) no sleep, one read", clock.sleeps == [] and len(reads) == 1, detail)
    check("(iii) no wait line", "waiting for memory" not in out, detail)


def case_iv():
    code, started, out, err, clock, reads = run([-300], env_wait="30")
    detail = f"code={code} waited={clock.now}\n{out}{err}"
    check("(iv) the environment shortens the wait", code == 2 and clock.now == 30, detail)
    check("(iv) the refusal names the shorter wait", "after waiting 30 s" in err, detail)


def case_v():
    code, started, out, err, clock, reads = run([0], env_wait="ten")
    detail = f"code={code} started={started}\n{out}{err}"
    check("(v) a bad wait value: exit 2, nothing started", code == 2 and not started, detail)
    check("(v) the refusal names the variable", WAIT_ENV in err, detail)


def case_v_negative():
    code, started, out, err, clock, reads = run([0], env_wait="-5")
    detail = f"code={code} started={started}\n{out}{err}"
    check("(v) a negative wait: exit 2, nothing started", code == 2 and not started, detail)


def case_vi():
    code, started, out, err, clock, reads = run([None])
    detail = f"code={code} started={started} sleeps={clock.sleeps}\n{out}{err}"
    check("(vi) no MemAvailable line: starts without sleeping", code == 0 and started and clock.sleeps == [], detail)


def main():
    for case in (case_i, case_ii, case_iii, case_iv, case_v, case_v_negative, case_vi):
        case()
    if FAILURES:
        print(f"doc-touched-selftest: {len(FAILURES)} control(s) failed")
        return 1
    print("doc-touched-selftest: all controls passed")
    return 0


if __name__ == "__main__":
    sys.exit(main())
