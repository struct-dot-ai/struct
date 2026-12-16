"""Locals read from running frames, frame and code identity, weak references, panics and threads."""

import asyncio
import gc
import subprocess
import sys
import threading
import types

import pytest
from adapter_support import (
    MISSING,
    VALID_INT_5,
    HostileMethods,
    field,
    key,
    native,
    no_customer_code,
)


def test_parameters_and_locals_read_from_the_running_frame():
    def target(parameter, *rest, keyword=3, **others):
        assigned = {"total": parameter}
        extra_key, total_key = [key("extra")], [key("total")]
        with no_customer_code():
            return (
                native._adapter_read("local:parameter", [], "int", {}),
                native._adapter_read("local:rest", [], "int", {}),
                native._adapter_read("local:keyword", [], "int", {}),
                native._adapter_read("local:others", extra_key, "int", {}),
                native._adapter_read("local:assigned", total_key, "int", {}),
            ), assigned

    outcome, _ = target(5, 6, extra=7)
    assert outcome[0] == VALID_INT_5
    assert outcome[1][1] == "type_mismatch"
    assert outcome[2] == (3, "valid", "present", 0)
    assert outcome[3] == (7, "valid", "present", 0)
    assert outcome[4] == VALID_INT_5


def test_an_unassigned_or_deleted_local_is_missing():
    def target():
        before = native._adapter_read("local:later", [], "int", {})
        later = 5
        during = native._adapter_read("local:later", [], "int", {})
        del later
        after = native._adapter_read("local:later", [], "int", {})
        return before, during, after

    before, during, after = target()
    assert before == MISSING
    assert during == VALID_INT_5
    assert after == MISSING


def test_a_reassigned_parameter_reads_its_current_value():
    def target(value):
        value = 5
        return native._adapter_read("local:value", [], "int", {}), value

    assert target(1)[0] == VALID_INT_5


def test_cell_and_free_variables_read_through_their_cells():
    def outer():
        shared = 5
        unassigned_cell_read = native._adapter_read("local:late", [], "int", {})
        own = native._adapter_read("local:shared", [], "int", {})

        def inner():
            return native._adapter_read("local:shared", [], "int", {}), shared

        late = 1
        return unassigned_cell_read, own, inner()[0], (lambda: late)

    missing, own, free, _keep = outer()
    assert missing == MISSING
    assert own == VALID_INT_5
    assert free == VALID_INT_5


def test_a_parameter_captured_by_a_closure_and_a_deleted_cell():
    def target(captured):
        as_parameter = native._adapter_read("local:captured", [], "int", {})
        def use_it():
            return captured

        def clear():
            nonlocal captured
            del captured

        as_cell = use_it()
        clear()
        deleted = native._adapter_read("local:captured", [], "int", {})
        return as_parameter, as_cell, deleted

    as_parameter, as_cell, deleted = target(5)
    assert as_parameter == VALID_INT_5
    assert as_cell == 5
    assert deleted == MISSING


TWO_SLOTS_SOURCE = """
def outer(read, frame_locals):
    x = 7

    def inner():
        nonlocal x
        outcome = read("local:x", [], "int", {})
        expected = frame_locals()["x"]
        kept = [lambda: x for x in range(2)]
        return outcome, expected, kept

    return inner
"""


def test_a_name_with_two_slots_reads_the_real_one():
    # A comprehension reusing a free variable's name gives the name a dead local slot and the real
    # free slot. Both `f_locals` and the program see the free one.
    namespace: dict = {}
    types.FunctionType(compile(TWO_SLOTS_SOURCE, "<two slots>", "exec"), namespace)()

    def frame_locals():
        return sys._getframe(1).f_locals

    inner = namespace["outer"](native._adapter_read, frame_locals)
    code = inner.__code__
    assert (code.co_varnames + code.co_cellvars + code.co_freevars).count("x") >= 2
    outcome, expected, _ = inner()
    assert expected == 7
    assert outcome == (7, "valid", "present", 0)


def test_a_binding_from_other_code_is_a_fault_and_reads_nothing():
    def other(value):
        return value

    def target():
        value = 5
        options = {"binding_code": other.__code__}
        return native._adapter_read("local:value", [], "int", options), value

    assert target()[0] == (None, "blocked_read", "unknown", 1)


def test_a_module_level_code_object_is_refused_at_binding():
    module_code = compile("x = 1", "<module>", "exec")
    with pytest.raises(ValueError, match="not a function's code"):
        native._adapter_read("local:x", [], "int", {"binding_code": module_code})


def test_a_getter_patched_into_the_code_type_never_runs():
    script = """
import gc, types, ctypes
from struct_sdk_native import _native

ran = []
patched = gc.get_referents(types.CodeType.__dict__)[0]
patched["co_name"] = property(lambda self: ran.append("co_name") or "pwn")
patched["co_filename"] = property(lambda self: ran.append("co_filename") or "pwn")
ctypes.pythonapi.PyType_Modified(ctypes.py_object(types.CodeType))

def fails():
    raise ValueError

try:
    fails()
except ValueError as error:
    caught = error
outcome = _native._adapter_read("exception.stacktrace", [], "str", {"exception": caught})
assert outcome[1] == "valid" and "pwn" not in outcome[0], outcome
facts = _native._adapter_code_facts(fails.__code__)
assert facts["name"] == "fails", facts
assert ran == [], ran
"""
    result = run_script(script)
    assert result.returncode == 0, result.stderr


def test_a_name_the_code_does_not_have_is_refused_at_binding():
    def target():
        return native._adapter_read("local:nonexistent", [], "int", {})

    with pytest.raises(ValueError, match="no local named"):
        target()


def test_reading_a_local_does_not_sync_the_frames_locals_dictionary():
    def target():
        value = 1
        snapshot = sys._getframe().f_locals
        value = 5
        outcome = native._adapter_read("local:value", [], "int", {})
        return outcome, snapshot["value"], value

    outcome, in_snapshot, _value = target()
    assert outcome == VALID_INT_5
    # 3.12's `f_locals` is a dict synced when asked for, so a read that synced it would show 5.
    # 3.13's is a live proxy over the slots (PEP 667) and always shows 5: nothing to sync.
    assert in_snapshot == (5 if sys.version_info >= (3, 13) else 1)


def test_hostile_locals_run_nothing():
    class Hostile(HostileMethods):
        pass

    def target():
        hostile = Hostile()
        hostile.total = 5
        keyed = {Hostile(): 1, "total": 5}
        total_field, total_key = [field("total")], [key("total")]
        with no_customer_code():
            return (
                native._adapter_read("local:hostile", total_field, "int", {}),
                native._adapter_read("local:keyed", total_key, "int", {}),
                native._adapter_read("local:hostile", [], "int", {}),
            ), keyed

    outcome, _ = target()
    assert outcome[0] == VALID_INT_5
    assert outcome[1] == VALID_INT_5
    assert outcome[2] == (None, "type_mismatch", "present", 0)


def test_an_unbound_read_inside_except_leaves_the_handled_exception_alone():
    class Loud(Exception):
        def __str__(self):
            raise AssertionError("__str__ ran")

        def __repr__(self):
            raise AssertionError("__repr__ ran")

        def __getattribute__(self, name):
            raise AssertionError("__getattribute__ ran")

    def target():
        never_set = None
        del never_set
        try:
            raise Loud
        except Loud as error:
            with no_customer_code():
                outcome = native._adapter_read("local:never_set", [], "int", {})
            assert sys.exception() is error
            assert BaseException.__getattribute__(error, "__context__") is None
        return outcome

    assert target() == MISSING


def test_an_error_already_pending_survives_a_read():
    def target():
        never_set = None
        del never_set
        return native._adapter_pending_error_survives()

    assert target() is True


def test_generator_and_coroutine_frames_read_across_suspensions():
    def generator():
        value = 5
        yield native._adapter_read("local:value", [], "int", {}), value
        value = 6
        yield native._adapter_read("local:value", [], "int", {}), value

    assert [outcome for outcome, _ in generator()] == [VALID_INT_5, (6, "valid", "present", 0)]

    async def coroutine():
        value = 5
        await asyncio.sleep(0)
        return native._adapter_read("local:value", [], "int", {}), value

    assert asyncio.run(coroutine())[0] == VALID_INT_5


def test_recursion_reads_each_frames_own_value():
    def target(depth):
        outcome = native._adapter_read("local:depth", [], "int", {})
        return [outcome[0], *target(depth - 1)] if depth else [outcome[0]]

    assert target(3) == [3, 2, 1, 0]


def test_frame_identity_is_stable_within_a_frame_and_distinct_between_frames():
    def generator():
        first = native._adapter_frame_identity()
        yield first
        yield native._adapter_frame_identity()

    gen = generator()
    start, resumed = next(gen), next(gen)
    assert start[:2] == resumed[:2]
    assert start[2] != resumed[2]

    def recursive(depth):
        here = native._adapter_frame_identity()
        return [here, *recursive(depth - 1)] if depth else [here]

    frames = recursive(2)
    assert len({frame for frame, _, _ in frames}) == 3
    assert len({code for _, code, _ in frames}) == 1

    def other():
        return native._adapter_frame_identity()

    assert other()[1] != frames[0][1]
    assert frames[0][1] == id(recursive.__code__)


def test_only_a_generator_frame_has_an_owner():
    """3.14's `PyFrame_GetGenerator` answers `None` for an ordinary frame, where 3.12 and 3.13
    answer null; both mean no owner."""

    def ordinary():
        return native._adapter_frame_owner()

    def generator():
        yield native._adapter_frame_owner()

    async def coroutine():
        return native._adapter_frame_owner()

    assert ordinary() is None
    gen = generator()
    assert next(gen)() is gen
    coro = coroutine()
    try:
        coro.send(None)
    except StopIteration as stop:
        assert stop.value() is coro
    else:
        raise AssertionError("the coroutine should have returned")


@pytest.mark.parametrize("filename", ["x" * 5000, "bad\ud800name"])
def test_code_facts_leave_out_only_the_text_they_cannot_keep(filename):
    def target():
        pass

    facts = native._adapter_code_facts(target.__code__.replace(co_filename=filename))
    assert facts["filename"] is None
    assert facts["name"] == "target"


def test_code_facts_describe_a_real_code_object():
    def target(a, b, /, c, *d, e, **f):
        g = a

        def inner():
            return g + b

        return inner

    facts = native._adapter_code_facts(target.__code__)
    assert facts == {
        "name": "target",
        "qualname": "test_code_facts_describe_a_real_code_object.<locals>.target",
        "filename": __file__,
        "first_line": target.__code__.co_firstlineno,
        "flags": target.__code__.co_flags,
        "positional_count": 3,
        "positional_only_count": 2,
        "keyword_only_count": 1,
        "variable_names": target.__code__.co_varnames,
        "cell_names": target.__code__.co_cellvars,
        "free_names": target.__code__.co_freevars,
    }
    assert native._adapter_code_facts(target) is None
    assert native._adapter_code_facts(HostileMethods()) is None


def test_a_weak_reference_recognizes_its_object_without_keeping_it_alive():
    def build():
        return compile("1", "<weak>", "eval")

    code = build()
    probe = native.WeakProbe(code)
    assert probe.is_alive()
    assert probe.refers_to(code)
    assert not probe.refers_to(build())
    del code
    gc.collect()
    assert not probe.is_alive()


def test_a_weak_reference_to_a_hostile_object_runs_nothing_and_an_unsupported_type_is_refused():
    class Hostile(HostileMethods):
        pass

    hostile = Hostile()
    with no_customer_code():
        probe = native.WeakProbe(hostile)
        same = probe.refers_to(hostile)
    assert same is True

    class NoWeakrefs:
        __slots__ = ()

    with pytest.raises(ValueError, match="unsupported"):
        native.WeakProbe(NoWeakrefs())


def test_a_refused_weak_reference_builds_no_exception():
    # A failed `PyWeakref_NewRef` builds a `TypeError`, and if that fails CPython reaches
    # `PyObject_Repr`. So the refusal comes first, and allocates nothing at all.
    result = run_script(
        """
import functools, tracemalloc
from struct_sdk_native import _native

class NoWeakrefs:
    __slots__ = ()

def peak_during(call):
    tracemalloc.reset_peak()
    start = tracemalloc.get_traced_memory()[0]
    call()
    return tracemalloc.get_traced_memory()[1] - start

refused = functools.partial(_native._adapter_weak_refused, NoWeakrefs())
control = functools.partial(bool, 1)
tracemalloc.start()
peak_during(control)
peak_during(refused)
baseline = peak_during(control)
during = peak_during(refused)
tracemalloc.stop()
assert refused() is True
assert during <= baseline, (during, baseline)
"""
    )
    assert result.returncode == 0, result.stderr


def test_the_layout_check_passes_on_this_interpreter():
    assert native.adapter_layout_verified() is True


def test_the_layout_check_runs_no_python_and_fires_no_audit_event():
    result = run_script(
        "import sys, threading\n"
        "from struct_sdk_native import _native\n"
        "events = []\n"
        "sys.addaudithook(lambda event, args: events.append(event))\n"
        "entered = []\n"
        "sys.setprofile(lambda frame, event, arg: event == 'call' and entered.append(frame))\n"
        "before = len(events)\n"
        "assert _native.adapter_layout_verified() is True\n"
        "sys.setprofile(None)\n"
        "assert entered == [], entered\n"
        "assert [event for event in events[before:] if event != 'sys.setprofile'] == [], events\n"
    )
    assert result.returncode == 0, result.stderr


def run_script(script):
    return subprocess.run(
        [sys.executable, "-c", script], capture_output=True, text=True, timeout=60, check=False
    )


WATCHER_SETUP = """
import ctypes
from struct_sdk_native import _native

api = ctypes.pythonapi
events = []

def record(*_args):
    events.append(_args[0])
    return 0

CODE = ctypes.PYFUNCTYPE(ctypes.c_int, ctypes.c_int, ctypes.c_void_p)
FUNCTION = ctypes.PYFUNCTYPE(ctypes.c_int, ctypes.c_int, ctypes.c_void_p, ctypes.c_void_p)
api.PyCode_AddWatcher.argtypes = [CODE]
api.PyFunction_AddWatcher.argtypes = [FUNCTION]
code_watcher = CODE(record)
function_watcher = FUNCTION(record)
"""


def test_the_layout_check_fires_no_watcher_and_leaves_every_one_registered():
    result = run_script(
        WATCHER_SETUP
        + """
def main():
    code_ids = [api.PyCode_AddWatcher(code_watcher) for _ in range(8)]
    function_ids = [api.PyFunction_AddWatcher(function_watcher) for _ in range(8)]
    verdict = _native.adapter_layout_verified()
    during = list(events)
    compile("0", "fires", "eval")
    code_fired = len(events)
    type(main)(main.__code__, {})
    function_fired = len(events) - code_fired
    for watcher in code_ids:
        assert api.PyCode_ClearWatcher(watcher) == 0
    for watcher in function_ids:
        assert api.PyFunction_ClearWatcher(watcher) == 0
    assert verdict is True
    assert during == [], during
    assert code_fired > 0, "the check removed someone's code watcher"
    assert function_fired > 0, "the check removed someone's function watcher"
    assert code_ids == list(range(8)), code_ids
    assert function_ids == list(range(8)), function_ids

main()
"""
    )
    assert result.returncode == 0, result.stderr


PATCHES = {
    "object.__init_subclass__": ("object", "__init_subclass__", "classmethod(hook)"),
    "object.__new__": ("object", "__new__", "staticmethod(hook)"),
    "object.__init__": ("object", "__init__", "hook"),
    "object.__setattr__": ("object", "__setattr__", "hook"),
    "object.__getattribute__": ("object", "__getattribute__", "hook"),
    "object.__del__": ("object", "__del__", "hook"),
    "str.__set_name__": ("str", "__set_name__", "hook"),
    "tuple.__set_name__": ("tuple", "__set_name__", "hook"),
}


@pytest.mark.parametrize("patch", sorted(PATCHES))
def test_the_layout_check_runs_no_hook_patched_into_a_builtin(patch):
    owner, name, value = PATCHES[patch]
    # The class built afterwards is the control: a class made by calling `type` does run these.
    result = run_script(
        f"""
import ctypes, gc, os, sys
from struct_sdk_native import _native

calls = []

def hook(*_args, **_kwargs):
    calls.append(1)

def control():
    try:
        made = type("Control", (), {{"text": "text", "numbers": (1,)}})()
        made.field = 1
        made.field
        del made
    except BaseException:
        pass

def main():
    # Bound first: a patched `__getattribute__` would answer these lookups, depending on the type cache.
    modified = ctypes.pythonapi.PyType_Modified
    target = ctypes.py_object({owner})
    verify = _native.adapter_layout_verified
    patched = gc.get_referents({owner}.__dict__)[0]
    patched["{name}"] = {value}
    modified(target)
    verdict = verify()
    during = list(calls)
    control()
    assert verdict is True
    assert during == [], during
    assert calls, "the patch didn't take, so this test proves nothing"
    sys.stdout.flush()
    os._exit(0)

main()
"""
    )
    assert result.returncode == 0, result.stderr


@pytest.mark.parametrize("owner", ["type", "object"])
def test_fallback_slot_probe_refuses_interception_and_retries(owner):
    result = run_script(
        f"""
import ctypes, gc
from struct_sdk_native import _native

calls = []
class Intercepts:
    def __get__(self, instance, owner):
        calls.append("get")
        raise AssertionError("probe getter ran")
    def __set__(self, instance, value):
        calls.append("set")
        raise AssertionError("probe setter ran")

verify = _native.adapter_layout_verified
modified = ctypes.pythonapi.PyType_Modified
target = ctypes.py_object({owner})
namespace = gc.get_referents({owner}.__dict__)[0]
namespace["__getattr__"] = Intercepts()
modified(target)
try:
    assert verify() is False
    assert calls == [], calls
finally:
    del namespace["__getattr__"]
    modified(target)
assert verify() is True
assert calls == [], calls
"""
    )
    assert result.returncode == 0, result.stderr


def test_a_descriptor_patched_over_a_probe_attribute_refuses_without_running_and_retries():
    result = run_script(
        """
import ctypes, gc, os, sys
from struct_sdk_native import _native

calls = []

class Intercepts:
    def __get__(self, instance, owner=None):
        calls.append("get")

    def __set__(self, instance, value):
        calls.append("set")

def main():
    patched = gc.get_referents(object.__dict__)[0]
    patched["_struct_probe_alpha"] = Intercepts()
    ctypes.pythonapi.PyType_Modified(ctypes.py_object(object))
    verdict = _native.adapter_layout_verified()
    during = list(calls)
    del patched["_struct_probe_alpha"]
    ctypes.pythonapi.PyType_Modified(ctypes.py_object(object))
    assert verdict is False
    assert during == [], during
    assert _native.adapter_layout_verified() is True
    sys.stdout.flush()
    os._exit(0)

main()
"""
    )
    assert result.returncode == 0, result.stderr


@pytest.mark.parametrize(
    "make_key",
    [
        "Colliding(hash('_struct_probe_alpha'))",
        "Colliding(hash('_struct_probe_held'))",
        "Text('_struct_probe_alpha')",
    ],
)
def test_a_custom_key_patched_into_object_refuses_without_being_compared_and_retries(make_key):
    result = run_script(
        f"""
import ctypes, gc, os, sys
from struct_sdk_native import _native

calls = []

class Colliding:
    def __init__(self, hashed):
        self.hashed = hashed

    def __hash__(self):
        return self.hashed

    def __eq__(self, other):
        calls.append("eq")
        return True

class Text(str):
    __hash__ = str.__hash__

    def __eq__(self, other):
        calls.append("eq")
        return True

def main():
    patched = gc.get_referents(object.__dict__)[0]
    key = {make_key}
    patched[key] = 1
    ctypes.pythonapi.PyType_Modified(ctypes.py_object(object))
    calls.clear()
    verdict = _native.adapter_layout_verified()
    during = list(calls)
    del patched[key]
    ctypes.pythonapi.PyType_Modified(ctypes.py_object(object))
    assert verdict is False
    assert during == [], during
    assert _native.adapter_layout_verified() is True
    sys.stdout.flush()
    os._exit(0)

main()
"""
    )
    assert result.returncode == 0, result.stderr


def test_a_check_from_a_frame_with_no_slots_and_an_empty_stack_passes():
    # The caller saved `stacktop` as 0 while the frame it just called is cleared. The probe checks
    # the frame first, so its classes only exist if that check passed, and a retry can't hide it.
    result = run_script(
        """
from struct_sdk_native import _native

class Finalized:
    __del__ = _native.adapter_layout_verified

def holds_one():
    held = Finalized()

def caller():
    holds_one()

caller()
names = [cls.__name__ for cls in object.__subclasses__()]
assert "_StructLayoutProbe" in names
assert _native.adapter_layout_verified() is True
"""
    )
    assert result.returncode == 0, result.stderr


def test_a_check_with_no_python_frame_refuses_and_retries():
    # `_thread` calls the callable from C, and each of these is C too, so no Python frame is running.
    result = run_script(
        """
import _thread, functools, operator, time
from struct_sdk_native import _native

answers = []
_thread.start_new_thread(
    functools.partial(answers.extend, map(operator.call, [_native.adapter_layout_verified])), ()
)
deadline = time.monotonic() + 30
while not answers and time.monotonic() < deadline:
    time.sleep(0.01)
assert answers == [False], answers
assert _native.adapter_layout_verified() is True
"""
    )
    assert result.returncode == 0, result.stderr


@pytest.mark.parametrize("state", ["first check", "cached"])
def test_the_layout_check_keeps_a_pending_error(state):
    result = run_script(
        f"""
from struct_sdk_native import _native

if {state!r} == "cached":
    assert _native.adapter_layout_verified() is True
assert _native._adapter_layout_check_keeps_pending_error() is True
"""
    )
    assert result.returncode == 0, result.stderr


def test_a_failed_check_keeps_a_pending_error():
    result = run_script(
        """
import _thread, functools, operator, time
from struct_sdk_native import _native

answers = []
_thread.start_new_thread(
    functools.partial(
        answers.extend, map(operator.call, [_native._adapter_layout_check_keeps_pending_error])
    ),
    (),
)
deadline = time.monotonic() + 30
while not answers and time.monotonic() < deadline:
    time.sleep(0.01)
assert answers == [True], answers
"""
    )
    assert result.returncode == 0, result.stderr


def test_reads_fire_no_watcher_once_the_layout_is_verified():
    result = run_script(
        WATCHER_SETUP
        + """
TYPE = ctypes.PYFUNCTYPE(ctypes.c_int, ctypes.c_void_p)
DICT = ctypes.PYFUNCTYPE(
    ctypes.c_int, ctypes.c_int, ctypes.c_void_p, ctypes.c_void_p, ctypes.c_void_p
)
api.PyType_AddWatcher.argtypes = [TYPE]
api.PyDict_AddWatcher.argtypes = [DICT]
api.PyType_Watch.argtypes = [ctypes.c_int, ctypes.py_object]
api.PyType_Unwatch.argtypes = [ctypes.c_int, ctypes.py_object]
api.PyDict_Watch.argtypes = [ctypes.c_int, ctypes.py_object]
api.PyDict_Unwatch.argtypes = [ctypes.c_int, ctypes.py_object]
type_watcher = TYPE(record)
dict_watcher = DICT(record)

class Holder:
    def __init__(self):
        self.total = 5

def error():
    try:
        raise ValueError("boom")
    except ValueError as caught:
        return caught

def main():
    bound = 5
    holder = Holder()
    vars(holder)
    caught = error()
    watched_types = (Holder, ValueError, object, type)
    watched_dicts = (vars(holder), globals())
    assert _native.adapter_layout_verified() is True
    code_id = api.PyCode_AddWatcher(code_watcher)
    function_id = api.PyFunction_AddWatcher(function_watcher)
    type_id = api.PyType_AddWatcher(type_watcher)
    dict_id = api.PyDict_AddWatcher(dict_watcher)
    for watched in watched_types:
        api.PyType_Watch(type_id, watched)
    for watched in watched_dicts:
        api.PyDict_Watch(dict_id, watched)
    assert _native.adapter_layout_verified() is True
    answers = [
        _native._adapter_read("local:bound", [], "int", {}),
        _native._adapter_read("result", [("field", "total")], "int", {"result": holder}),
        _native._adapter_read("exception.stacktrace", [], "str", {"exception": caught}),
        _native._adapter_frame_identity(),
    ]
    during = list(events)
    for watched in watched_dicts:
        api.PyDict_Unwatch(dict_id, watched)
    for watched in watched_types:
        api.PyType_Unwatch(type_id, watched)
    api.PyDict_ClearWatcher(dict_id)
    api.PyType_ClearWatcher(type_id)
    api.PyCode_ClearWatcher(code_id)
    api.PyFunction_ClearWatcher(function_id)
    assert during == [], during
    assert answers[0][0] == 5 and answers[1][0] == 5, answers
    assert bound == 5

main()
"""
    )
    assert result.returncode == 0, result.stderr


def test_a_contained_panic_is_a_fault_and_prints_nothing():
    result = run_script(
        "from struct_sdk_native import _native\n"
        "assert _native._adapter_contain_panic() is True\n"
    )
    assert result.returncode == 0, result.stderr
    assert result.stderr == ""
    assert result.stdout == ""


def test_a_panic_outside_containment_still_reaches_the_hook_that_was_there_before():
    result = run_script(
        "from struct_sdk_native import _native\n"
        "assert _native._adapter_contain_panic() is True\n"
        "try:\n"
        "    _native._adapter_uncontained_panic()\n"
        "except BaseException as error:\n"
        "    assert type(error).__name__ == 'PanicException'\n"
        "else:\n"
        "    raise SystemExit('no panic')\n"
    )
    assert result.returncode == 0, result.stderr
    assert "uncontained test panic" in result.stderr or "panicked at" in result.stderr


def test_importing_the_module_runs_no_adapter_code():
    result = run_script(
        "import sys\n"
        "from struct_sdk_native import _native\n"
        "names = [name for name in (cls.__name__ for cls in object.__subclasses__())"
        " if name == '_StructLayoutProbe']\n"
        "assert names == [], names\n"
    )
    assert result.returncode == 0, result.stderr


def test_no_result_at_this_point_is_missing():
    assert native._adapter_read("result", [], "int", {}) == MISSING


def test_a_child_forked_while_a_thread_makes_the_first_check_does_not_hang():
    script = """
import os, sys, threading
from struct_sdk_native import _native

sys.setswitchinterval(1e-5)
first = threading.Thread(target=_native.adapter_layout_verified)
first.start()
child = os.fork()
if child == 0:
    os._exit(0 if _native.adapter_layout_verified() else 3)
first.join()
_, status = os.waitpid(child, 0)
sys.exit(os.waitstatus_to_exitcode(status))
"""
    for _ in range(20):
        result = run_script(script)
        assert result.returncode == 0, result.stderr


def test_reads_stay_correct_while_other_threads_mutate_the_objects():
    class Shared:
        def __init__(self):
            self.total = 5
            self.toggled = 0

    shared = Shared()
    mapping = {"total": 5}
    stop = threading.Event()

    def mutate():
        number = 0
        while not stop.is_set():
            number += 1
            shared.toggled = number
            mapping[f"k{number % 64}"] = number
            mapping.pop(f"k{(number + 32) % 64}", None)
            del shared.toggled

    worker = threading.Thread(target=mutate)
    previous_interval = sys.getswitchinterval()
    sys.setswitchinterval(1e-5)
    worker.start()
    try:
        for _ in range(20_000):
            assert native._adapter_read("result", [field("total")], "int", {"result": shared}) == VALID_INT_5
            assert native._adapter_read("result", [key("total")], "int", {"result": mapping}) == VALID_INT_5
    finally:
        stop.set()
        worker.join()
        sys.setswitchinterval(previous_interval)
