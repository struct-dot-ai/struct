"""A read must not run a pending collection or a Python signal handler.

Both wait for CPython's eval loop, or for anything that calls `PyErr_CheckSignals`, such as
`PyObject_Repr`. So these tests call everything from C, through `map(operator.call, ...)`. No bytecode
runs between the steps, and whatever ran during a step ran inside it.
"""

import ctypes
import functools
import gc
import operator
import signal

import pytest
from adapter_support import native

STEPS_BEFORE_THE_READ_ALLOCATE = dict


class HasFields:
    def __init__(self):
        self.total = 5


def read_cases():
    """Every kind of read, each as a call from the frame that runs the steps."""
    raised = None
    try:
        raise ValueError("boom")
    except ValueError as error:
        raised = error
    return {
        "dict key": ("result", [("key", "a")], "int", {"result": {"a": 1}}),
        "missing dict key": ("result", [("key", "absent")], "int", {"result": {1: 1}}),
        "stored field": ("result", [("field", "total")], "int", {"result": HasFields()}),
        "missing field": ("result", [("field", "absent")], "int", {"result": HasFields()}),
        "string": ("result", [], "str", {"result": "é" * 10}),
        "too long string": ("result", [], "str", {"result": "a" * 10000}),
        "no result": ("result", [], "int", {}),
        "exception type": ("exception.type", [], "str", {"exception": raised}),
        "exception message": ("exception.message", [], "str", {"exception": raised}),
        "exception stack": ("exception.stacktrace", [], "str", {"exception": raised}),
        "cancellation": ("exception.is_cancellation", [], "bool", {"exception": raised}),
        "bound local": ("local:bound", [], "int", {}),
        "unassigned local": ("local:unassigned", [], "int", {}),
    }


CASES = sorted(read_cases())


def run_during_pending_collection(case):
    """Returns what the finalizers had done by the time the read returned, and after."""
    bound = 5
    unassigned = None
    del unassigned
    finalized = []

    class Finalized:
        def __del__(self):
            finalized.append(1)

    read = functools.partial(native._adapter_read, *read_cases()[case])
    gc.collect()
    previous = gc.get_threshold()
    gc.disable()
    gc.set_threshold(1, 1, 1)
    try:
        for _ in range(50):
            cycle = Finalized()
            cycle.me = cycle
            del cycle
            # `dict` allocates with the collector on, which schedules a collection without
            # running it. Then the read runs, and the snapshot straight after it.
            steps = [gc.enable, STEPS_BEFORE_THE_READ_ALLOCATE, read, finalized.copy]
            results = list(map(operator.call, steps))
            gc.disable()
            assert results[3] == [], "a finalizer ran inside the read"
            finalized.clear()
    finally:
        gc.set_threshold(*previous)
        gc.enable()
        gc.collect()
    return results[2], bound


@pytest.mark.parametrize("case", CASES)
def test_a_pending_collection_does_not_run_inside_a_read(case):
    outcome, _ = run_during_pending_collection(case)
    assert outcome[3] == 0


def run_with_tripped_signal(case):
    bound = 5
    unassigned = None
    del unassigned
    handled = []

    def handler(signum, frame):
        handled.append(signum)

    previous = signal.signal(signal.SIGUSR1, handler)
    trip = functools.partial(ctypes.pythonapi.PyErr_SetInterruptEx, ctypes.c_int(signal.SIGUSR1))
    read = functools.partial(native._adapter_read, *read_cases()[case])
    try:
        results = list(map(operator.call, [trip, read, handled.copy]))
        # The eval loop delivers it as soon as bytecode runs again.
        for _ in range(100):
            if handled:
                break
    finally:
        signal.signal(signal.SIGUSR1, previous)
    return results, list(handled), bound


@pytest.mark.parametrize("case", CASES)
def test_a_tripped_signal_waits_for_the_eval_loop_and_is_not_lost(case):
    results, handled, _ = run_with_tripped_signal(case)
    assert results[2] == [], "a signal handler ran inside the read"
    assert results[1][3] == 0
    assert handled == [signal.SIGUSR1]
