"""Deciding whose failure it is (`host_interrupt.rs`) runs none of the host's code.

It walks the failure's traceback for an installed signal handler's frame, and finds `_signal`
and `_functools` in the module registry. The script uses only `is_host_exception`, so it runs on
a release build too. Neither may run an audit hook (`tb_frame` is an audited
member, and the `f_code` getter audits) or an object the host put in `sys.modules`. Audit hooks
can't be removed, so each case runs in its own interpreter.
"""

import subprocess
import sys
import textwrap

from adapter_support import native

# The import above skips this file without the compiled adapter.
assert native is not None

SCRIPT = textwrap.dedent("""
    import signal
    import sys

    from struct_sdk_native import _native as native

    class SoftTimeLimit(Exception):
        pass

    def on_alarm(signum, frame):
        raise SoftTimeLimit("soft time limit")

    def through(depth):
        if depth == 0:
            on_alarm(signal.SIGALRM, None)
        through(depth - 1)

    def own_failure():
        raise SoftTimeLimit("the call's own")

    def raised(call):
        try:
            call()
        except SoftTimeLimit as error:
            return error
        raise AssertionError("nothing raised")

    signal.signal(signal.SIGALRM, on_alarm)
    from_handler = raised(lambda: through(5))
    own = raised(own_failure)

    events = []
    recording = [False]

    def audit(event, args):
        if recording[0]:
            events.append((event, args[1] if event == "object.__getattr__" else None))

    sys.addaudithook(audit)
    recording[0] = True
    decided = (native.is_host_exception(from_handler), native.is_host_exception(own))
    recording[0] = False
    # The walk found the handler's frame, under five others, and found none in the other.
    assert decided == (True, False), decided
    assert events == [], events

    touched = []

    class Lazy:
        # Stands in for a lazy module: any attribute read would load (run) it.
        def __getattribute__(self, name):
            touched.append(name)
            raise AttributeError(name)

    real = sys.modules["_signal"]
    sys.modules["_signal"] = Lazy()
    try:
        # Not an exact module: the handlers can't be read without running it, so none are found.
        assert native.is_host_exception(from_handler) is False
    finally:
        sys.modules["_signal"] = real
    assert touched == [], touched
    assert native.is_host_exception(from_handler) is True

    # A `functools.partial` handler is unwrapped through `_functools.partial`. Not an exact
    # module: the partial isn't recognized, a function handler still is, and neither runs it.
    import functools

    partial = functools.partial(on_alarm)
    real = sys.modules["_functools"]
    sys.modules["_functools"] = Lazy()
    recording[0] = True
    try:
        signal.signal(signal.SIGALRM, partial)
        unwrapped = native.is_host_exception(from_handler)
        signal.signal(signal.SIGALRM, on_alarm)
        direct = native.is_host_exception(from_handler)
    finally:
        recording[0] = False
        sys.modules["_functools"] = real
    assert (unwrapped, direct) == (False, True), (unwrapped, direct)
    assert events == [] and touched == [], (events, touched)
    signal.signal(signal.SIGALRM, partial)
    assert native.is_host_exception(from_handler) is True
    signal.signal(signal.SIGALRM, on_alarm)

    # Past the scan budget (100,000 table entries) the registry is unreadable: no handler is
    # recognized. Last, since deleted entries keep their slots until the table resizes.
    sys.modules.update({f"_budget_{index}": None for index in range(100_001)})
    assert native.is_host_exception(from_handler) is False
    print("no audit event, no registry entry touched")
""")


def test_deciding_whose_failure_it_is_runs_no_audit_hook_and_touches_no_registry_entry():
    result = subprocess.run(
        [sys.executable, "-c", SCRIPT],
        capture_output=True,
        text=True,
        timeout=30,
        check=False,
    )
    assert result.returncode == 0, result.stdout + result.stderr
    assert result.stdout.strip() == "no audit event, no registry entry touched"
