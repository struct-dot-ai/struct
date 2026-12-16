"""The native capture-policy read against the Python policy it reproduces.

Every state runs through both. A native answer must equal the Python answer; where the native
read cannot decide it must say so (`defer`, `unarmed`), and the lifecycle then refuses the capture
and counts `policy_unproven` (no Python call). The file needs the compiled module built with the
adapter test surface and the real `opentelemetry-api`; Temporal cases need `temporalio`.
"""

from __future__ import annotations

import asyncio
import collections
import contextvars
import importlib
import os
import subprocess
import sys
import textwrap
import threading
import types
from pathlib import Path

import pytest
from struct_sdk_native import _policy_proof, lifecycle
from test_lifecycle import activate, observation, paired
from test_lifecycle import app as shared_app

# CI sets this: the real libraries are installed, so a skip below would hide a failure. Temporal
# is only located, not imported: importing it changes what the in-process cases prove.
if os.environ.get("STRUCT_SDK_NATIVE_REQUIRE_OTEL"):
    __import__("opentelemetry.context")
    if importlib.util.find_spec("temporalio") is None:
        raise ModuleNotFoundError(
            "STRUCT_SDK_NATIVE_REQUIRE_OTEL is set, but temporalio is not installed"
        )

# CI also sets this: the test-surface build is in place, so these must not skip without it.
if os.environ.get("STRUCT_SDK_NATIVE_REQUIRE_ADAPTER") == "1":
    from struct_sdk_native import _native as native

    if not hasattr(native, "_policy_native_evaluate"):
        raise ImportError(
            "STRUCT_SDK_NATIVE_REQUIRE_ADAPTER is set, but the test surface is not built"
        )
native = pytest.importorskip("struct_sdk_native._native")
if not hasattr(native, "_policy_native_evaluate"):
    pytest.skip("not a native-policy build", allow_module_level=True)
context = pytest.importorskip("opentelemetry.context")
if not hasattr(context, "_RUNTIME_CONTEXT"):
    pytest.skip("opentelemetry.context is a stand-in here", allow_module_level=True)
assert shared_app

POLICY = lifecycle._capture_allowed
KEY = context._SUPPRESS_INSTRUMENTATION_KEY
HERE = Path(__file__).resolve().parent


def arm() -> bool:
    return native._policy_native_arm(_policy_proof.prove, POLICY)


def both(expect: str | None = None) -> tuple[str, bool]:
    """The native read and the Python policy on the same state; a native answer must agree."""
    read = native._policy_native_evaluate(POLICY)
    asked = POLICY()
    if read in ("allowed", "refused"):
        assert (read == "allowed") is asked, (read, asked)
    if expect is not None:
        assert read == expect, (read, asked)
    return read, asked


@pytest.fixture(autouse=True)
def armed():
    assert arm()
    assert both("allowed") == ("allowed", True)
    yield


class attached:
    def __init__(self, value: object) -> None:
        self.value = value

    def __enter__(self) -> None:
        self.token = context._RUNTIME_CONTEXT._current_context.set(self.value)

    def __exit__(self, *_: object) -> None:
        context._RUNTIME_CONTEXT._current_context.reset(self.token)


def suppress(value: object = True) -> attached:
    return attached(context.Context({KEY: value}))


# --- OpenTelemetry states the native read decides ---------------------------------------------


@pytest.mark.parametrize(
    "value",
    [
        True,
        False,
        None,
        0,
        1,
        -1,
        2**70,
        0.0,
        2.5,
        float("nan"),
        "",
        "x",
        b"",
        b"x",
        (),
        (0,),
        [],
        [0],
        {},
        {0: 0},
    ],
    ids=repr,
)
def test_plain_flag_values_are_read_natively(value):
    with suppress(value):
        read, asked = both()
    assert read == ("refused" if value else "allowed")
    assert asked is (not value)
    both("allowed")


def test_other_keys_and_key_copies():
    span_key = context.create_key("current-span")
    other = context.Context(
        {span_key: object(), context._SUPPRESS_HTTP_INSTRUMENTATION_KEY: True}
    )
    with attached(other):
        both("allowed")
    copy = "".join(list(KEY))
    assert copy == KEY and copy is not KEY
    with attached(context.Context({span_key: 1, copy: True})):
        both("refused")
    with attached(
        context.Context({None: 1, 3: 1, 2.5: 1, b"k": 1, (KEY,): 1, True: 1})
    ):
        both("allowed")
    with attached(context.Context({None: 1, KEY: 1})):
        both("refused")


def test_a_fresh_context_and_the_variables_default():
    assert contextvars.Context().run(both, "allowed") == ("allowed", True)
    with suppress():
        assert contextvars.Context().run(both, "allowed") == ("allowed", True)
        assert contextvars.copy_context().run(both, "refused") == ("refused", False)


def test_threads_and_tasks_have_their_own_context():
    seen = []
    with suppress():
        worker = threading.Thread(target=lambda: seen.append(both("allowed")))
        worker.start()
        worker.join(10)
        both("refused")

    async def task(flag):
        token = context.attach(context.set_value(KEY, flag))
        await asyncio.sleep(0)
        result = both("refused" if flag else "allowed")
        context.detach(token)
        return result

    async def main():
        return await asyncio.gather(
            *(task(flag) for flag in (True, False, True, False))
        )

    assert asyncio.run(main()) == [("refused", False), ("allowed", True)] * 2
    assert seen == [("allowed", True)]


# --- OpenTelemetry states the read cannot prove (refused, counted) -------------------------------------------------------


class Truthy:
    pass


class Falsy:
    def __bool__(self) -> bool:
        return False


class Empty:
    def __len__(self) -> int:
        return 0


class Raises:
    def __bool__(self) -> bool:
        raise RuntimeError("no truth")


class IntLike(int):
    def __bool__(self) -> bool:
        return False


class Collides:
    """A key with the suppress key's hash whose `__eq__` decides, and says it ran."""

    ran = 0

    def __init__(self, equal: bool) -> None:
        self.equal = equal

    def __hash__(self) -> int:
        return hash(KEY)

    def __eq__(self, other: object) -> bool:
        Collides.ran += 1
        return self.equal


class KeyLike(str):
    pass


@pytest.mark.parametrize(
    "value",
    [Truthy(), Falsy(), Empty(), Raises(), IntLike(1)],
    ids=lambda v: type(v).__name__,
)
def test_a_value_whose_truth_could_run_code_is_unproven(value):
    with suppress(value):
        both("defer")


def test_keys_that_could_equal_the_flag_are_unproven_and_never_compared():
    for equal in (True, False):
        with attached(context.Context({Collides(equal): True})):
            before = Collides.ran
            assert native._policy_native_evaluate(POLICY) == "defer"
            assert Collides.ran == before
            assert POLICY() is (not equal)
            assert (
                Collides.ran > before
            )  # `dict.get` compares it, sometimes more than once
    with attached(context.Context({KeyLike(KEY): True})):
        assert both("defer")[1] is False


def test_a_colliding_key_after_the_flag_in_insertion_order_is_still_unproven():
    """`dict.get` follows probe order, not insertion order. A colliding key that reuses a freed slot
    ahead of the flag's is compared first by Python, so finding the flag earlier in a scan proves
    nothing: any custom key anywhere in the context leaves it unproven."""
    early = Collides(False)
    ctx = context.Context()
    dict.__setitem__(ctx, early, True)
    dict.__setitem__(ctx, KEY, False)
    dict.__delitem__(ctx, early)
    late = Collides(False)
    dict.__setitem__(
        ctx, late, True
    )  # takes the freed slot, ahead of the flag's in probe order
    late.equal = True
    with attached(ctx):
        assert POLICY() is False  # Python compares `late` first: suppressed
        assert native._policy_native_evaluate(POLICY) == "defer"


def test_a_large_context_is_unproven():
    many = {f"k{i}": i for i in range(40)}
    with attached(context.Context(many)):
        both("defer")
    with attached(context.Context(many | {KEY: True})):
        assert both("defer")[1] is False


def test_objects_that_are_not_exactly_a_context_are_unproven():
    class Sub(context.Context):
        def get(self, key, default=None):
            return True

    shadowed = context.Context()
    shadowed.get = lambda key: True  # an instance attribute shadows `dict.get`
    tagged = context.Context({KEY: True})
    tagged.note = "an unrelated instance attribute"
    plain = context.Context()
    plain.note = "x"
    for value, expect, asked in [
        ({KEY: True}, "defer", False),
        ({}, "defer", True),
        (Sub(), "defer", False),
        (shadowed, "defer", False),
        (tagged, "refused", False),
        (plain, "allowed", True),
        (None, "defer", False),
        (object(), "defer", False),
    ]:
        with attached(value):
            assert both(expect) == (expect, asked)
    both("allowed")


def test_a_variable_with_no_value_is_unproven():
    runtime = context._RUNTIME_CONTEXT
    original = runtime._current_context
    try:
        runtime._current_context = contextvars.ContextVar("no-default")
        # `ContextVar.get()` raises LookupError and the policy refuses. The native read sees
        # that the instance no longer holds the proved variable.
        assert both("defer") == ("defer", False)
    finally:
        runtime._current_context = original
    both("allowed")


# --- Every link the proof names: a change ends the plan or defers ------------------------------


def swap(owner, name, value):
    """Sets `owner.name` and returns the undo."""
    missing = object()
    own = name not in ("__code__", "__defaults__", "__kwdefaults__")
    old = vars(owner).get(name, missing) if own else getattr(owner, name)
    setattr(owner, name, value)

    def undo():
        if old is missing:
            delattr(owner, name)
        else:
            setattr(owner, name, old)

    return undo


def other_code():
    return True


RUNTIME_TYPE = type(context._RUNTIME_CONTEXT)
# A dict default on purpose: OpenTelemetry's context is a dict subclass, and these cases plant
# plain dicts where a `Context` belongs.
ONE: dict[object, object] = {KEY: 1}
SUPPRESSING: dict[object, object] = {KEY: True}
CLASS_LEVEL = contextvars.ContextVar("class-level", default=ONE)


def SUPPRESSED(*_: object) -> bool:
    return True


def module_swaps():
    stand_in = types.ModuleType("opentelemetry.context")
    stand_in._SUPPRESS_INSTRUMENTATION_KEY = "k"
    stand_in.get_value = SUPPRESSED
    replacement = RUNTIME_TYPE()
    replacement._current_context.set(context.Context({KEY: True}))
    return {
        "sys.modules entry replaced": lambda: swap_item(
            sys.modules, "opentelemetry.context", stand_in
        ),
        "sys.modules rebound to another dict": lambda: swap(
            sys, "modules", dict(sys.modules)
        ),
        "sys.modules entry removed": lambda: swap_item(
            sys.modules, "opentelemetry.context", None
        ),
        "get_value replaced": lambda: swap(context, "get_value", SUPPRESSED),
        "get_current replaced": lambda: swap(
            context, "get_current", lambda: {KEY: True}
        ),
        "runtime context replaced": lambda: swap(
            context, "_RUNTIME_CONTEXT", replacement
        ),
        "key replaced": lambda: swap(
            context, "_SUPPRESS_INSTRUMENTATION_KEY", "another"
        ),
        "policy's sys replaced": lambda: swap(
            lifecycle, "sys", types.SimpleNamespace(modules={})
        ),
        "runtime method replaced on the class": lambda: swap(
            RUNTIME_TYPE, "get_current", lambda self: {KEY: True}
        ),
        "runtime method replaced on a base": lambda: swap(
            RUNTIME_TYPE.__mro__[1], "get_current", lambda self: {}
        ),
        "runtime gains a class-level variable": lambda: swap(
            RUNTIME_TYPE, "_current_context", property(lambda self: CLASS_LEVEL)
        ),
        "Context.get overridden": lambda: swap(
            context.Context, "get", lambda self, key: True
        ),
        "Context gains __getattribute__": lambda: swap(
            context.Context, "__getattribute__", lambda self, name: SUPPRESSED
        ),
        "Context gains __getattr__": lambda: swap(
            context.Context, "__getattr__", lambda self, name: SUPPRESSED
        ),
    }


def swap_item(mapping, key, value):
    missing = object()
    old = mapping.get(key, missing)
    if value is None:
        del mapping[key]
    else:
        mapping[key] = value

    def undo():
        if old is missing:
            mapping.pop(key, None)
        else:
            mapping[key] = old

    return undo


def test_a_sys_modules_stand_in_refuses_while_a_policy_half_is_missing():
    """The read holds the modules the proof found and never looks them up in `sys.modules`. A
    stand-in that copies the dict would take a first import of a missing half (here Temporal,
    never imported in this process) in itself only, which no watcher sees: so while one is there,
    a plan without both halves refuses. Writes through a stand-in that writes through still
    reach the watched dict, and a held module's entry rebound ends the plan."""
    # Temporal is the missing half here; an earlier test in this process must not have loaded it.
    assert "temporalio.workflow" not in sys.modules
    assert arm()
    both("allowed")
    before = native.policy_counts()["invalidations"]
    stand_in = collections.UserDict()
    stand_in.data = (
        sys.modules
    )  # reads and writes go to the real dict, as Temporal's proxy does
    undo = swap(sys, "modules", stand_in)
    try:
        assert both("defer") == ("defer", True)
        assert native.policy_counts()["invalidations"] == before
        reloaded = types.ModuleType("opentelemetry.context")
        restore = swap_item(stand_in, "opentelemetry.context", reloaded)
        try:
            assert both()[0] == "unarmed"
        finally:
            restore()
    finally:
        undo()
    assert both()[0] == "unarmed"  # a plan never comes back by itself
    assert arm()
    both("allowed")


@pytest.mark.parametrize("name", list(module_swaps()))
def test_a_watched_change_ends_the_plan(name):
    undo = module_swaps()[name]()
    try:
        read, _ = both()
        assert read == "unarmed", name
        with suppress():
            assert both()[0] == "unarmed"
    finally:
        undo()
    assert both()[0] == "unarmed"  # a plan never comes back by itself
    assert arm()
    both("allowed")


def unwatched_swaps():
    class Module(types.ModuleType):
        @property
        def get_value(self):
            return SUPPRESSED

    class Runtime(RUNTIME_TYPE):
        def get_current(self):
            return {KEY: True}

    def set_class(target, new):
        old = target.__class__
        target.__class__ = new
        return lambda: setattr(target, "__class__", old)

    def set_dict(target, new):
        old = target.__dict__
        target.__dict__ = new
        return lambda: setattr(target, "__dict__", old)

    runtime = context._RUNTIME_CONTEXT
    return {
        "get_value code": lambda: swap(
            context.get_value, "__code__", (lambda key, context=None: True).__code__
        ),
        "get_value defaults": lambda: swap(
            context.get_value, "__defaults__", ({KEY: True},)
        ),
        "get_value keyword defaults": lambda: swap(
            context.get_value, "__kwdefaults__", {"x": 1}
        ),
        "get_current code": lambda: swap(
            context.get_current, "__code__", (lambda: {KEY: True}).__code__
        ),
        "runtime method code": lambda: swap(
            RUNTIME_TYPE.get_current, "__code__", (lambda self: {KEY: True}).__code__
        ),
        "policy code": lambda: swap(POLICY, "__code__", (lambda: False).__code__),
        "module class": lambda: set_class(context, Module),
        "runtime class": lambda: set_class(runtime, Runtime),
        "runtime method shadowed on the instance": lambda: swap(
            runtime, "get_current", lambda: {KEY: True}
        ),
        "runtime variable replaced": lambda: swap(
            runtime,
            "_current_context",
            contextvars.ContextVar("x", default=SUPPRESSING),
        ),
        "runtime dict": lambda: set_dict(
            runtime,
            {"_current_context": contextvars.ContextVar("d", default=SUPPRESSING)},
        ),
    }


@pytest.mark.parametrize("name", list(unwatched_swaps()))
def test_a_change_no_watcher_reports_is_seen_at_the_next_evaluation(name):
    undo = unwatched_swaps()[name]()
    try:
        # Keyword defaults nothing reads leave the Python answer alone; the rest reverse it. 3.14
        # specializes `LOAD_ATTR_MODULE` for module subclasses, so a warmed Python policy can
        # skip the swapped-in class's property (CPython gh-156399, still in 3.14.10): its answer
        # then depends on that, and only the native read's deferral is checked.
        asked = both("defer")[1]
        if name != "module class" or sys.version_info < (3, 14):
            assert asked is (name == "get_value keyword defaults"), name
    finally:
        undo()
    both("allowed")  # the route is whole again, and no answer was ever remembered


@pytest.mark.parametrize(
    "mutate",
    [
        lambda d: d.__setitem__("get_value", SUPPRESSED),
        lambda d: d.update(get_value=SUPPRESSED),
        lambda d: d.__ior__({"get_value": SUPPRESSED}),
        lambda d: d.pop("get_value"),
        lambda d: d.__delitem__("get_value"),
        lambda d: dict.__init__(d, get_value=SUPPRESSED),
        lambda d: d.setdefault(KeyLike("a_new_key_that_is_not_exactly_a_str"), 1),
        lambda d: d.clear(),
    ],
    ids=["setitem", "update", "ior", "pop", "delitem", "init", "setdefault", "clear"],
)
def test_every_way_of_changing_a_watched_dict_is_reported(mutate):
    names = vars(context)
    saved = dict(names)
    try:
        mutate(names)
        assert native._policy_native_evaluate(POLICY) == "unarmed"
    finally:
        names.clear()
        names.update(saved)
    assert arm()
    both("allowed")


def test_a_runtime_class_swap_is_seen_before_any_attribute_is_read():
    runtime = context._RUNTIME_CONTEXT
    variable = runtime._current_context
    calls = []

    class Counting(RUNTIME_TYPE):
        @property
        def _current_context(self):
            calls.append(1)
            return variable

    runtime.__class__ = Counting
    try:
        assert native._policy_native_evaluate(POLICY) == "defer"
        assert calls == []  # the getter would be host code inside the native read
        assert POLICY() is True
        assert calls
    finally:
        runtime.__class__ = RUNTIME_TYPE
    both("allowed")


def test_a_specialized_attribute_store_on_the_runtime_context_is_seen():
    def store(target, value):
        target._current_context = value

    warm = RUNTIME_TYPE()
    for _ in range(
        200
    ):  # let the interpreter specialize the store before it meets the real one
        store(warm, warm._current_context)
    runtime = context._RUNTIME_CONTEXT
    original = runtime._current_context
    try:
        store(runtime, contextvars.ContextVar("s", default=SUPPRESSING))
        assert both("defer") == ("defer", False)
    finally:
        store(runtime, original)
    both("allowed")


def test_arming_leaves_the_runtime_context_as_the_host_built_it():
    """Fetching the instance's `__dict__` would make every later `get_current()` slower."""
    if not hasattr(native, "_adapter_instance_storage"):
        pytest.skip("needs the adapter test surface")
    script = textwrap.dedent(
        """
        from struct_sdk_native import _native as native, _policy_proof, lifecycle
        import opentelemetry.context as context
        runtime = context._RUNTIME_CONTEXT
        before = native._adapter_instance_storage(runtime)
        policy = lifecycle._capture_allowed
        assert native._policy_native_arm(_policy_proof.prove, policy)
        for _ in range(1000):
            assert native._policy_native_evaluate(policy) == "allowed"
        assert before == native._adapter_instance_storage(runtime) == "values", before
        runtime.extra = 1  # an unrelated attribute is not on the route
        assert native._policy_native_evaluate(policy) == "allowed"
        assert runtime.__dict__ is not None  # and the other storage form reads the same
        assert native._adapter_instance_storage(runtime) == "dict"
        assert native._policy_native_evaluate(policy) == "allowed"
        token = context.attach(context.set_value(context._SUPPRESS_INSTRUMENTATION_KEY, True))
        assert native._policy_native_evaluate(policy) == "refused"
        print("ok")
        """
    )
    done = subprocess.run(
        [sys.executable, "-c", script],
        capture_output=True,
        text=True,
        timeout=60,
        check=False,
    )
    assert done.returncode == 0 and done.stdout.strip() == "ok", done.stderr[-2000:]


def test_the_plan_arms_with_the_installed_libraries():
    """The drift alarm: a library release that changes any proved function shows up here."""
    plan = _policy_proof.prove(POLICY)
    assert plan is not None
    assert plan[6] is not None  # the OpenTelemetry half
    stats = native.policy_counts()
    assert stats["arms"] >= 1


def test_a_route_that_stays_broken_is_proved_again_and_refused_until_restored():
    """A change no watcher reports (here a replaced `__code__`, as Struct's own rewriter makes)
    leaves the plan valid but its route broken: the next arm proves again, the proof refuses the
    changed function, and captures stay refused until the function is restored."""
    function = context.get_current
    original = function.__code__
    function.__code__ = (lambda: context._RUNTIME_CONTEXT.get_current()).__code__
    try:
        assert native._policy_native_evaluate(POLICY) == "defer"
        assert arm() is False
        assert native._policy_native_evaluate(POLICY) in ("defer", "unarmed")
    finally:
        function.__code__ = original
    assert arm() is True
    assert both("allowed") == ("allowed", True)


def copy_function(function):
    """A new function object running the same code: what a proof accepts, with another identity."""
    clone = types.FunctionType(
        function.__code__,
        function.__globals__,
        function.__name__,
        function.__defaults__,
        function.__closure__,
    )
    clone.__kwdefaults__ = function.__kwdefaults__
    return clone


def test_a_new_plan_reads_as_no_plan_until_the_second_proof_confirms_it():
    """A plan is installed after the first proof and confirmed by the second: a capture that runs
    while the second proof does (Python runs there, so another thread can) reads no plan. A link
    rebound between the proofs, even to a function the proof accepts, leaves no plan standing."""
    read_during = []

    def watching(policy):
        read_during.append(native._policy_native_evaluate(POLICY))
        return _policy_proof.prove(policy)

    swap(context, "get_value", SUPPRESSED)()  # a watched change, undone: the plan has ended
    assert native._policy_native_evaluate(POLICY) == "unarmed"
    assert native._policy_native_arm(watching, POLICY)
    assert read_during == ["unarmed", "unarmed"]
    both("allowed")

    proofs = []
    undo = []

    def rebinding(policy):
        proofs.append(policy)
        plan = _policy_proof.prove(policy)
        if len(proofs) == 1:
            # After the first proof, before its watchers exist: only the confirming proof, which
            # names the new function, can tell. The plan is retired, not counted as invalidated.
            undo.append(swap(context, "get_current", copy_function(context.get_current)))
        return plan

    swap(context, "get_value", SUPPRESSED)()
    invalidations = native.policy_counts()["invalidations"]
    try:
        assert native._policy_native_arm(rebinding, POLICY) is False
        assert len(proofs) == 2
        assert native._policy_native_evaluate(POLICY) == "unarmed"
        assert native.policy_counts()["invalidations"] == invalidations
    finally:
        for step in undo:
            step()
    assert arm()
    both("allowed")


def test_a_proof_that_keeps_failing_is_retried_with_backoff_and_recovers_within_64_calls(
    shared_app,
):
    """`Lifecycle.arm_policy` proves again after a failure only once 2, 4, ... 64 calls have
    passed: 200 calls with the route broken prove 8 times (calls 1, 3, 7, 15, 31, 63, 127, 191).
    Restored, a plan stands again within the next 64 calls."""
    runtime = lifecycle.Lifecycle(lambda record: None)
    function = context.get_current
    original = function.__code__
    try:
        activate(runtime, [observation(paired(shared_app))])
        function.__code__ = (lambda: context._RUNTIME_CONTEXT.get_current()).__code__
        before = native.policy_counts()["arm_failures"]
        try:
            assert not any(runtime.arm_policy() for _ in range(200))
            assert native.policy_counts()["arm_failures"] - before == 8
        finally:
            function.__code__ = original
        # Restored, the old plan would stand again with no proof: end it, so one must run.
        swap(context, "get_value", SUPPRESSED)()
        arms = native.policy_counts()["arms"]
        calls = 1
        while not runtime.arm_policy():
            calls += 1
            assert calls <= 64
        assert calls > 1  # it waited out the backoff
        assert native.policy_counts()["arms"] == arms + 1
        assert native._policy_native_evaluate(POLICY) == "allowed"
    finally:
        runtime.close()


def test_unrelated_changes_to_watched_namespaces_keep_the_plan():
    before = native.policy_counts()["invalidations"]
    sys.modules["_struct_policy_unrelated"] = types.ModuleType(
        "_struct_policy_unrelated"
    )
    del sys.modules["_struct_policy_unrelated"]
    context._struct_policy_unrelated = 1
    del context._struct_policy_unrelated
    lifecycle._struct_policy_unrelated = 1
    del lifecycle._struct_policy_unrelated
    sys._struct_policy_unrelated = 1
    del sys._struct_policy_unrelated
    sys.modules.pop("json.tool", None)
    importlib.import_module("json.tool")  # a real import while armed

    both("allowed")
    assert native.policy_counts()["invalidations"] == before


def same_code_elsewhere(function, **changes):
    """`function`'s own bytecode in a new function object, with one thing about it changed."""
    return types.FunctionType(
        function.__code__,
        changes.get("globals", function.__globals__),
        function.__name__,
        changes.get("defaults", function.__defaults__),
    )


def links_already_different():
    runtime_method = RUNTIME_TYPE.get_current

    def body_get_value(key, context=None):
        return True

    def body_get_current():
        return {KEY: True}

    def body_runtime(self):
        return {KEY: True}

    elsewhere = {
        "get_current": body_get_current,
        "_RUNTIME_CONTEXT": context._RUNTIME_CONTEXT,
    }
    return {
        "get_value with another body": lambda: swap(
            context, "get_value", body_get_value
        ),
        "get_value with the same body and other globals": lambda: swap(
            context,
            "get_value",
            same_code_elsewhere(context.get_value, globals=elsewhere),
        ),
        "get_value with the same body and another default": lambda: swap(
            context,
            "get_value",
            same_code_elsewhere(context.get_value, defaults=({KEY: True},)),
        ),
        "get_current with another body": lambda: swap(
            context, "get_current", body_get_current
        ),
        "get_current with the same body and other globals": lambda: swap(
            context,
            "get_current",
            same_code_elsewhere(context.get_current, globals=dict(elsewhere)),
        ),
        "runtime method with another body": lambda: swap(
            RUNTIME_TYPE, "get_current", body_runtime
        ),
        "runtime method with a default": lambda: swap(
            RUNTIME_TYPE,
            "get_current",
            same_code_elsewhere(runtime_method, defaults=(1,)),
        ),
        "a key that is not a str": lambda: swap(
            context, "_SUPPRESS_INSTRUMENTATION_KEY", KeyLike(KEY)
        ),
        "a runtime context of another class": lambda: swap(
            context,
            "_RUNTIME_CONTEXT",
            type("Other", (), {"get_current": body_runtime})(),
        ),
    }


@pytest.mark.parametrize("name", list(links_already_different()))
def test_a_link_that_is_already_different_is_not_proved(name):
    undo = links_already_different()[name]()
    try:
        assert _policy_proof.prove(POLICY) is None, name
        assert arm() is False
        assert native._policy_native_evaluate(POLICY) == "unarmed"
    finally:
        undo()
    assert arm()
    both("allowed")


def test_a_context_class_that_overrides_get_is_not_proved_and_its_instances_defer():
    other = type("Context", (dict,), {"get": lambda self, key: True})
    real = context.Context({KEY: True})
    undo = swap(context, "Context", other)
    try:
        assert _policy_proof.prove(POLICY) is None
        # The name is not on the policy's route, so the standing plan is still right: it reads
        # real contexts and leaves an instance of any other class to Python.
        with attached(other()):
            assert both("defer") == ("defer", False)
        with attached(real):
            both("refused")
    finally:
        undo()
    both("allowed")


def test_the_proof_is_only_for_the_sdks_own_policy_code():
    def body():
        return False

    impostor = types.FunctionType(body.__code__, vars(lifecycle), "_capture_allowed")
    assert _policy_proof.prove(impostor) is None
    assert native._policy_native_arm(_policy_proof.prove, impostor) is False
    assert native._policy_native_evaluate(impostor) == "unarmed"
    both("allowed")


def test_a_custom_policy_is_never_read_natively():
    def custom():
        return False

    assert native._policy_native_arm(_policy_proof.prove, custom) is False
    assert native._policy_native_evaluate(custom) == "unarmed"
    assert _policy_proof.prove(custom) is None
    both("allowed")


def test_a_stand_in_module_present_before_arming_is_not_proved(monkeypatch):
    stand_in = types.ModuleType("opentelemetry.context")
    stand_in._SUPPRESS_INSTRUMENTATION_KEY = "k"
    stand_in.get_value = SUPPRESSED
    monkeypatch.setitem(sys.modules, "opentelemetry.context", stand_in)
    assert arm() is False
    assert both("unarmed") == ("unarmed", False)
    monkeypatch.undo()
    assert arm()
    both("allowed")


def test_what_a_proof_raised_for_the_host_is_kept_for_the_code_that_called_it():
    """A proof is Python, so the host's own exception can be raised inside it (a Ctrl-C, a
    shutdown). It is kept for the SDK code that called the proof, which raises it once its setup is
    done (`take_host_interrupt`), on the thread it was raised on; the proof's own failure (an
    `Exception`) keeps nothing."""

    def raising(error):
        def prove(policy):
            raise error

        return prove

    undo = swap(
        context, "get_value", SUPPRESSED
    )  # ends the plan, so the next arm proves
    try:
        shutdown = SystemExit("from the host")
        assert not native._policy_native_arm(raising(shutdown), POLICY)
        assert native.take_host_interrupt() is shutdown
        assert native.take_host_interrupt() is None  # taken once
        assert not native._policy_native_arm(raising(RuntimeError("the proof's own")), POLICY)
        assert native.take_host_interrupt() is None
        interrupt, seen = KeyboardInterrupt("on a worker"), []

        def worker():
            native._policy_native_arm(raising(interrupt), POLICY)
            seen.append(native.take_host_interrupt())

        thread = threading.Thread(target=worker)
        thread.start()
        thread.join(10)
        assert not thread.is_alive() and seen == [interrupt]
        assert native.take_host_interrupt() is None  # kept on its own thread only
    finally:
        undo()
    assert arm()


def test_a_forked_child_counts_only_its_own_unproven_checks():
    """`policy_unproven` (the `struct.capture.policy_unproven` self-metric) is per process: a
    forked child starts from zero rather than reporting its parent's refusals as its own."""
    script = textwrap.dedent(
        """
        import os
        from struct_sdk_native import _native as native, lifecycle
        policy = lifecycle._capture_allowed
        for _ in range(3):
            native._policy_native_permitted(policy)  # unarmed: refused, counted
        assert native._policy_native_permitted(policy) == (False, 4)
        pid = os.fork()
        if pid == 0:
            os._exit(0 if native._policy_native_permitted(policy) == (False, 1) else 1)
        assert os.waitpid(pid, 0)[1] == 0
        assert native._policy_native_permitted(policy) == (False, 5)
        print("ok")
        """
    )
    done = subprocess.run(
        [sys.executable, "-c", script],
        capture_output=True,
        text=True,
        timeout=60,
        check=False,
    )
    assert done.returncode == 0 and done.stdout.strip() == "ok", done.stderr[-2000:]


def test_a_forked_child_reads_its_own_state():
    script = textwrap.dedent(
        """
        import os, sys
        from struct_sdk_native import _native as native, _policy_proof, lifecycle
        import opentelemetry.context as context
        policy = lifecycle._capture_allowed
        assert native._policy_native_arm(_policy_proof.prove, policy)
        token = context.attach(context.set_value(context._SUPPRESS_INSTRUMENTATION_KEY, True))
        pid = os.fork()
        if pid == 0:
            ok = native._policy_native_evaluate(policy) == "refused" and policy() is False
            context.detach(token)
            ok = ok and native._policy_native_evaluate(policy) == "allowed" and policy() is True
            context.get_value = lambda key: True
            ok = ok and native._policy_native_evaluate(policy) == "unarmed"
            os._exit(0 if ok else 1)
        assert os.waitpid(pid, 0)[1] == 0
        assert native._policy_native_evaluate(policy) == "refused"  # the child's change is its own
        print("ok")
        """
    )
    done = subprocess.run(
        [sys.executable, "-c", script],
        capture_output=True,
        text=True,
        timeout=60,
        check=False,
    )
    assert done.returncode == 0 and done.stdout.strip() == "ok", done.stderr[-2000:]


# --- Temporal ---------------------------------------------------------------------------------


def run_fresh(body: str, env: dict[str, str] | None = None) -> str:
    """Temporal changes `sys.modules` for good, so each case gets its own interpreter."""
    script = f"import sys\nsys.path.insert(0, {str(HERE)!r})\n" + textwrap.dedent(body)
    done = subprocess.run(
        [sys.executable, "-c", script],
        capture_output=True,
        text=True,
        timeout=120,
        check=False,
        env=None if env is None else {**os.environ, **env},
    )
    assert done.returncode == 0, done.stderr[-3000:]
    return done.stdout


PRELUDE = """
import asyncio, threading, types
from struct_sdk_native import _native as native, _policy_proof, lifecycle
import opentelemetry.context as context
POLICY = lifecycle._capture_allowed
KEY = context._SUPPRESS_INSTRUMENTATION_KEY
def arm(): return native._policy_native_arm(_policy_proof.prove, POLICY)
def both(expect=None):
    read = native._policy_native_evaluate(POLICY); asked = POLICY()
    if read in ("allowed", "refused"): assert (read == "allowed") is asked, (read, asked)
    if expect is not None: assert read == expect, (read, asked)
    return read, asked
def in_loop(body):
    async def main(): return body()
    return asyncio.run(main())
def outside():
    # Once Temporal is loaded, a thread with no running loop: 1.13 and later allow; 1.11 and 1.12
    # raise in `maybe_current`, which the Python policy refuses.
    return ("allowed", True) if POLICY() else ("refused", False)
"""

@pytest.mark.parametrize("kind", ["dict", "type"])
def test_a_proof_made_while_another_tool_holds_every_watcher_slot_succeeds_once_one_is_free(kind):
    """With all eight dict (or type) watcher slots taken before the first proof, the proof fails
    and capture is refused; once a slot is given back, a later proof registers and arms. A dict
    slot taken for a type registration that failed is given back."""
    run_fresh(
        PRELUDE
        + f"""
kind = {kind!r}
free = native._policy_native_occupy_watchers("dict")
native._policy_native_release_watchers("dict", free)
taken = native._policy_native_occupy_watchers(kind)
assert taken, "no free slot to take"
assert not arm()
assert native._policy_native_evaluate(POLICY) == "unarmed"
if kind == "type":
    # The dict slot the failed proof took is given back: as many are free as before it.
    spare = native._policy_native_occupy_watchers("dict")
    native._policy_native_release_watchers("dict", spare)
    assert len(spare) == len(free), (len(spare), len(free))
native._policy_native_release_watchers(kind, taken[-1:])
assert arm()
both("allowed")
"""
    )


@pytest.mark.parametrize("where", ["sys.modules", "a module's namespace"])
def test_a_route_dict_holding_a_key_that_compares_by_its_own_eq_is_not_proved(where):
    """A key with a proved name's hash and its own `__eq__` could later answer that lookup
    differently with no dict write the watchers see, so no plan is proved through a dict that
    holds one; without it, the same route proves."""
    run_fresh(
        PRELUDE
        + f"""
import sys
class Shadow:
    equal = False
    def __hash__(self): return hash("opentelemetry.context")
    def __eq__(self, other): return Shadow.equal
target = sys.modules if {where!r} == "sys.modules" else vars(context)
target[Shadow()] = object()   # a write: the standing plan ends
assert not arm()
assert native._policy_native_evaluate(POLICY) == "unarmed"
for key in [k for k in target if type(k) is Shadow]:
    del target[key]
assert arm()
both("allowed")
"""
    )


def test_a_class_namespace_holding_a_custom_key_refuses_the_proof():
    """A class namespace holding a key with a proved name's hash and its own `__eq__` could later
    change which method a lookup finds with no class write, so no type watcher sees it: a proof
    whose lookup passes through such a namespace (the runtime context's class here) is refused,
    whole; without the key, the same route proves."""
    run_fresh(
        PRELUDE
        + """
class Shadow:
    equal = False
    def __hash__(self): return hash("get_current")
    def __eq__(self, other): return Shadow.equal
runtime_type = type(context._RUNTIME_CONTEXT)
Hidden = type("Hidden", (runtime_type,), {Shadow(): lambda self: None})
real = context._RUNTIME_CONTEXT
hidden = Hidden.__new__(Hidden)
hidden.__dict__.update(vars(real))
context._RUNTIME_CONTEXT = hidden
assert not arm()
assert native._policy_native_evaluate(POLICY) == "unarmed"
context._RUNTIME_CONTEXT = real
assert arm()
both("allowed")
"""
    )


temporal = pytest.mark.skipif(
    importlib.util.find_spec("temporalio") is None, reason="temporalio is not installed"
)


@temporal
def test_temporal_imported_after_arming_ends_the_plan_and_a_new_proof_covers_it():
    out = run_fresh(
        PRELUDE
        + """
assert arm() and both("allowed") == ("allowed", True)
assert "temporalio.workflow" not in sys.modules
import temporalio.workflow as workflow
OUTSIDE = outside()
assert both("unarmed") == ("unarmed", OUTSIDE[1])
assert arm()
assert both(OUTSIDE[0]) == OUTSIDE                               # no running loop on this thread
token = context.attach(context.set_value(KEY, True))
assert both("refused") == ("refused", False)
context.detach(token)
assert in_loop(lambda: both("allowed")) == ("allowed", True)    # a loop that is not a workflow's
def marked():
    loop = asyncio.get_running_loop()
    workflow._Runtime.set_on_loop(loop, object())
    try: return both("refused")
    finally: workflow._Runtime.set_on_loop(loop, None)
assert in_loop(marked) == ("refused", False)                     # a workflow's loop, read natively
def crowded():
    loop = asyncio.get_running_loop()
    for n in range(80):  # Temporal's own workflow loop carries 65 attributes
        setattr(loop, f"_attribute_{n}", n)
    workflow._Runtime.set_on_loop(loop, object())
    try: return both("refused")
    finally: workflow._Runtime.set_on_loop(loop, None)
assert in_loop(crowded) == ("refused", False)                    # refused, not unproven
assert in_loop(lambda: both("allowed")) == ("allowed", True)    # the marker cleared again
def class_marked():
    loop = asyncio.get_running_loop()
    type(loop).__temporal_workflow_runtime = object()  # after the loop type's proof was cached
    try: return both("defer")
    finally: del type(loop).__temporal_workflow_runtime
assert in_loop(class_marked) == ("defer", False)                 # the class change is seen
assert in_loop(lambda: both("allowed")) == ("allowed", True)
class Custom(asyncio.SelectorEventLoop):
    def __getattr__(self, name): return object()
async def probe(): return both("defer")
loop = Custom()
try: assert loop.run_until_complete(probe()) == ("defer", False)  # a custom lookup: unprovable, refused
finally: loop.close()
seen = []
def on_thread(): seen.append(both(OUTSIDE[0]))
async def with_thread():
    worker = threading.Thread(target=on_thread); worker.start(); worker.join(10)
asyncio.run(with_thread())
assert seen == [OUTSIDE]                                         # another thread's loop is not ours
print("ok")
"""
    )
    assert out.strip() == "ok"


@temporal
def test_temporal_mid_activation_on_another_thread_leaves_activity_captures_readable():
    """Temporal's own sandbox importer, applied on a thread as it is around every workflow
    activation, sets `sys.modules` to its thread-local proxy for the whole process. Captures on
    other threads (an activity) still read natively and agree with the Python policy, with no
    new proof; the activation's own thread is refused by the workflow marker, not by this."""
    out = run_fresh(
        PRELUDE
        + """
import sys
import temporalio.workflow as workflow
from temporalio.worker.workflow_sandbox._importer import Importer
from temporalio.worker.workflow_sandbox._restrictions import RestrictionContext, SandboxRestrictions
OUTSIDE = outside()
assert arm()
assert in_loop(lambda: both("allowed")) == ("allowed", True)
real = sys.modules
before = native.policy_counts()["invalidations"]
entered, release = threading.Event(), threading.Event()
def activation():
    with Importer(SandboxRestrictions.default, RestrictionContext()).applied():
        entered.set(); release.wait(30)
step = threading.Thread(target=activation); step.start()
try:
    assert entered.wait(30)
    assert sys.modules is not real and type(sys.modules).__name__ == "_ThreadLocalSysModules"
    assert in_loop(lambda: both("allowed")) == ("allowed", True)   # an async activity
    assert both(OUTSIDE[0]) == OUTSIDE                              # a thread with no loop
    token = context.attach(context.set_value(KEY, True))
    assert in_loop(lambda: both("refused")) == ("refused", False)
    context.detach(token)
    seen = []
    worker = threading.Thread(target=lambda: seen.append(in_loop(lambda: both("allowed"))))
    worker.start(); worker.join(10)
    assert seen == [("allowed", True)]                              # a sync activity's own thread
finally:
    release.set(); step.join(30)
assert sys.modules is real
assert in_loop(lambda: both("allowed")) == ("allowed", True)
assert native.policy_counts()["invalidations"] == before
print("ok")
"""
    )
    assert out.strip() == "ok"


@temporal
def test_a_workflow_thread_before_its_loop_reads_as_not_in_a_workflow():
    """Known limit: Temporal's marker is on the workflow's event loop, so code a step
    runs on its own thread before that loop starts (payload conversion, a sandboxed import) reads
    as "not in a workflow", natively and in the Python policy alike; 1.11 and 1.12 refuse there."""
    out = run_fresh(
        PRELUDE
        + """
import temporalio.workflow as workflow
from temporalio.worker.workflow_sandbox._importer import Importer
from temporalio.worker.workflow_sandbox._restrictions import RestrictionContext, SandboxRestrictions
OUTSIDE = outside()
assert arm()
seen = []
def step():
    with Importer(SandboxRestrictions.default, RestrictionContext()).applied():
        import temporalio.workflow  # as the workflow's own module does, before any step
        seen.append(both(OUTSIDE[0]))
worker = threading.Thread(target=step); worker.start(); worker.join(30)
assert seen == [OUTSIDE]
print("ok")
"""
    )
    assert out.strip() == "ok"


@temporal
def test_a_thread_state_key_that_compares_by_its_own_eq_leaves_the_loop_read_unproven():
    """On 3.12, on a thread whose cached loop is another thread's, `_asyncio._get_running_loop()`
    looks the loop up in the thread-state dict, which calls the `__eq__` of a key with the same
    hash. The native read walks that dict instead: with such a key in it, on a fresh thread whose
    cached loop is the main thread's, and again in a running loop, no `__eq__` runs and the read is
    unproven; without it, the same thread reads as the Python policy does. 3.13 keeps the loop out
    of that dict, so the key changes nothing and is never compared."""
    out = run_fresh(
        PRELUDE
        + """
import ctypes
import temporalio.workflow
OUTSIDE = outside()
assert arm()
get_dict = ctypes.pythonapi.PyThreadState_GetDict
get_dict.restype = ctypes.c_void_p
def thread_state():
    # A borrowed reference: `.value` takes its own. A `py_object` restype would steal one and
    # free the thread's dict early, which crashes 3.14's shutdown collection.
    return ctypes.cast(get_dict(), ctypes.py_object).value
class Shadow:
    calls = 0
    def __hash__(self): return hash("__asyncio_running_event_loop__")
    def __eq__(self, other):
        Shadow.calls += 1
        return False
def evaluated():
    before = Shadow.calls
    return native._policy_native_evaluate(POLICY), Shadow.calls - before
seen = []
def fresh():
    state = thread_state()
    key = Shadow()
    state[key] = None                       # no loop has run here, so nothing to compare it with
    seen.append(evaluated())                # `_asyncio`'s cache holds the main thread's: a miss
    seen.append(in_loop(evaluated))         # a running loop, its entry beside the key
    del state[key]
    seen.append(both(OUTSIDE[0]))
    seen.append(in_loop(lambda: both("allowed")))
in_loop(lambda: None)                       # the main thread's loop fills `_asyncio`'s cache
worker = threading.Thread(target=fresh); worker.start(); worker.join(30)
if sys.version_info >= (3, 13):
    # 3.13's read asks `_asyncio._get_running_loop`'s C function, which reads the thread state's
    # own loop field and never the thread-state dict: the key is never compared either.
    assert seen == [(OUTSIDE[0], 0), ("allowed", 0), OUTSIDE, ("allowed", True)], seen
else:
    assert seen == [("defer", 0), ("defer", 0), OUTSIDE, ("allowed", True)], seen
print("ok")
"""
    )
    assert out.strip() == "ok"


@temporal
def test_a_half_imported_temporal_module_is_unproven():
    out = run_fresh(
        PRELUDE
        + """
assert arm()
half = types.ModuleType("temporalio.workflow")
sys.modules["temporalio.workflow"] = half
assert both("unarmed") == ("unarmed", False)                     # no in_workflow yet: Python refuses
assert arm() is False
assert both("unarmed") == ("unarmed", False)
del sys.modules["temporalio.workflow"]
assert arm() and both("allowed") == ("allowed", True)
print("ok")
"""
    )
    assert out.strip() == "ok"


@temporal
@pytest.mark.parametrize(
    "change",
    [
        "workflow.in_workflow = lambda: True",
        "workflow._Runtime.maybe_current = staticmethod(lambda: 1)",
        "type(workflow._Runtime).maybe_current = property(lambda cls: (lambda: 1))",
        "asyncio.get_running_loop = lambda: types.SimpleNamespace(__temporal_workflow_runtime=1)",
        "import builtins; builtins.getattr = lambda *a: 1",
        "import builtins; builtins.RuntimeError = KeyError",
        "vars(sys.modules[workflow.in_workflow.__module__])['_Runtime'] = types.SimpleNamespace(maybe_current=lambda: 1)",
        "vars(sys.modules[workflow._Runtime.maybe_current.__module__])['asyncio'] = types.SimpleNamespace(get_running_loop=lambda: types.SimpleNamespace(__temporal_workflow_runtime=1))",
        "vars(sys.modules[workflow._Runtime.maybe_current.__module__])['getattr'] = lambda *a: 1",
        "sys.modules['temporalio.workflow'] = types.SimpleNamespace(in_workflow=lambda: True)",
        "import _asyncio; _asyncio._get_running_loop = _asyncio.get_event_loop",
    ],
)
def test_a_watched_temporal_change_ends_the_plan(change):
    out = run_fresh(
        PRELUDE
        + f"""
import temporalio.workflow as workflow
OUTSIDE = outside()
assert arm() and both(OUTSIDE[0]) == OUTSIDE
keep = getattr
{change}
read = native._policy_native_evaluate(POLICY)
import builtins; builtins.getattr = keep
assert read == "unarmed", read
print("ok")
"""
    )
    assert out.strip() == "ok"


@temporal
@pytest.mark.parametrize(
    "change",
    [
        "workflow.in_workflow = lambda: True",
        "workflow.in_workflow = types.FunctionType(workflow.in_workflow.__code__, {'_Runtime': types.SimpleNamespace(maybe_current=lambda: 1)})",
        "workflow._Runtime.maybe_current = staticmethod(lambda: 1)",
        "workflow._Runtime.maybe_current = classmethod(lambda cls: 1)",
        "workflow._Runtime.maybe_current = classmethod(vars(workflow._Runtime)['maybe_current'].__func__)",
        "workflow.in_workflow = types.FunctionType((lambda: True).__code__, workflow.in_workflow.__globals__)",
        "asyncio.get_running_loop = asyncio.events._py_get_running_loop",
        "import _asyncio; asyncio.get_running_loop = _asyncio._get_running_loop",
        "import _asyncio; asyncio.get_running_loop = _asyncio.get_event_loop",
        "import _asyncio; _asyncio._get_running_loop = _asyncio.get_event_loop",
        "import _asyncio; _asyncio.get_running_loop = _asyncio.get_event_loop; asyncio.get_running_loop = _asyncio.get_event_loop",
    ],
)
def test_a_temporal_link_that_is_already_different_is_not_proved(change):
    out = run_fresh(
        PRELUDE
        + f"""
import temporalio.workflow as workflow
{change}
assert _policy_proof.prove(POLICY) is None
assert arm() is False
assert native._policy_native_evaluate(POLICY) == "unarmed"
print("ok")
"""
    )
    assert out.strip() == "ok"


@temporal
@pytest.mark.parametrize(
    "change",
    [
        "workflow.in_workflow.__code__ = (lambda: True).__code__",
        "workflow._Runtime.maybe_current.__code__ = (lambda: 1).__code__",
        "workflow.__class__ = type('M', (types.ModuleType,), {'in_workflow': property(lambda self: (lambda: True))})",
    ],
)
def test_an_unwatched_temporal_change_defers(change):
    out = run_fresh(
        PRELUDE
        + f"""
import temporalio.workflow as workflow
OUTSIDE = outside()
assert arm() and both(OUTSIDE[0]) == OUTSIDE
{change}
read, asked = both("defer")
# 3.14 specializes `LOAD_ATTR_MODULE` for module subclasses, so the warmed Python policy can skip
# a swapped-in class's property and still call the module's function (CPython gh-156399, still
# in 3.14.10). The native read defers either way.
assert asked is False or (sys.version_info >= (3, 14) and "__class__" in {change!r})
print("ok")
"""
    )
    assert out.strip() == "ok"


# --- Through the lifecycle --------------------------------------------------------------------


def test_the_lifecycle_reads_the_policy_natively_and_refuses_what_it_cannot_prove(
    shared_app,
):
    """Through the real lifecycle: no Python policy call, an unproven state refuses and counts
    `policy_unproven`, and a plan a watched change ended stands again only after the controller
    proves it (`Lifecycle.arm_policy`), never from inside a hook."""
    app = shared_app
    before = native.policy_counts()
    records = []
    runtime = lifecycle.Lifecycle(records.append)
    calls = []

    def profile(frame, event, arg):
        # The monitor holds the policy function itself, so rebinding the module global would
        # observe nothing: watch for its code running instead.
        if event == "call" and frame.f_code is lifecycle._CAPTURE_POLICY_CODE:
            calls.append(1)

    try:
        activate(runtime, [observation(paired(app))])
        app.run(1)  # allowed
        with suppress():
            app.run(2)  # refused: suppressed
        app.run(3)  # allowed
        with suppress(Falsy()):
            app.run(
                4
            )  # Python would allow; the native read cannot prove a custom truth value
        with attached({KEY: True}):
            app.run(5)  # a plain dict context: unproven, refused
        with pytest.raises(ValueError):
            app.run(6, fail=ValueError("x"))  # allowed
        undo = swap(context, "get_value", SUPPRESSED)
        try:
            app.run(7)  # the watched swap ended the plan: refused until proved again
        finally:
            undo()
        app.run(8)  # still unarmed: nothing proves inside a hook
        # The drain snapshot carries the count to the SDK's `struct.capture.policy_unproven`.
        assert (
            runtime._monitor.snapshot()["policy_unproven"] > before["policy_unproven"]
        )
        assert runtime.arm_policy()  # the controller's tick
        app.run(9)  # allowed again
        worker = threading.Thread(target=app.run, args=(10,))
        with suppress():
            worker.start()
            worker.join(10)  # another thread's context: allowed
        # The Python policy is the proof's reference; no capture runs it.
        sys.setprofile(profile)
        try:
            app.run(11)
        finally:
            sys.setprofile(None)
    finally:
        runtime.close()
    after = native.policy_counts()
    delta = {name: after[name] - before[name] for name in after}
    starts = [r for r in records if r.completion == "started"]
    assert len(starts) == 6, [
        (r.completion, r.capture and r.capture.fields) for r in records
    ]
    assert calls == []
    assert delta["policy_unproven"] >= 4  # calls 4, 5, 7 and 8
    assert delta["native_answers"] > 0
    assert delta["invalidations"] >= 1 and delta["arms"] >= 1


def test_a_lifecycle_that_captures_nothing_has_no_policy_to_prove():
    """No monitor installed (a failed installation), closed, or a forked child's: nothing captures,
    so there is no `capture_policy` loss for the SDK's health to report."""
    from types import SimpleNamespace

    for state in (
        SimpleNamespace(_monitor=None, _closed=False),
        SimpleNamespace(_monitor=object(), _closed=True),
    ):
        assert lifecycle.Lifecycle.arm_policy(state) is True


def test_drain_proves_again_for_an_sdk_that_never_calls_arm_policy(shared_app):
    """An SDK released before the native policy read never calls `Lifecycle.arm_policy`, but every
    SDK's controller calls `drain` each tick: a plan a watched change ended is proved again there."""
    runtime = lifecycle.Lifecycle(lambda record: None)
    try:
        activate(runtime, [observation(paired(shared_app))])
        assert native._policy_native_evaluate(POLICY) == "allowed"
        undo = swap(context, "get_value", SUPPRESSED)
        try:
            assert native._policy_native_evaluate(POLICY) == "unarmed"
        finally:
            undo()
        assert native._policy_native_evaluate(POLICY) == "unarmed"
        runtime.drain()
        assert native._policy_native_evaluate(POLICY) == "allowed"
    finally:
        runtime.close()


def test_no_python_frame_runs_during_a_native_read():
    frames = []

    def profile(frame, event, arg):
        frames.append((event, frame.f_code.co_name))

    with suppress():
        sys.setprofile(profile)
        try:
            read = native._policy_native_evaluate(POLICY)
        finally:
            sys.setprofile(None)
    assert read == "refused"
    # Only the C call into the test function itself is reported: no Python frame, no other C call.
    assert [f for f in frames if f[0] in ("call", "return")] == []


@temporal
def test_temporal_1_11_refuses_without_a_running_loop_as_the_python_policy_does():
    """Temporal 1.11 and 1.12's `maybe_current` has no guard: with no running loop it raises and the
    Python policy refuses. Both shapes are proved; the native read answers as each does."""
    out = run_fresh(
        PRELUDE
        + """
import temporalio.workflow as workflow
module = vars(sys.modules[workflow._Runtime.maybe_current.__module__])
# Compiled beside `import asyncio`, as Temporal's module is: the compiler emits a different
# attribute load for a module bound by import.
source = "import asyncio\\ndef maybe_current():\\n    return getattr(asyncio.get_running_loop(), '__temporal_workflow_runtime', None)\\n"
code = next(c for c in compile(source, "<temporal 1.11>", "exec").co_consts if isinstance(c, types.CodeType))
workflow._Runtime.maybe_current = staticmethod(types.FunctionType(code, module))
assert arm()
assert both("refused") == ("refused", False)                      # no running loop: 1.11 raises
assert in_loop(lambda: both("allowed")) == ("allowed", True)     # a loop that is not a workflow's
def marked():
    loop = asyncio.get_running_loop()
    workflow._Runtime.set_on_loop(loop, object())
    try: return both("refused")
    finally: workflow._Runtime.set_on_loop(loop, None)
assert in_loop(marked) == ("refused", False)
print("ok")
"""
    )
    assert out.strip() == "ok"


def test_a_context_whose_deleted_slots_pass_the_bound_is_unproven_before_any_scan():
    """One `PyDict_Next` call walks every deleted slot before a live entry, so the bound counts the
    table, not the live keys: 1,000 slots with one key left is over 32 and never scanned."""
    out = run_fresh(
        PRELUDE
        + """
assert arm()
big = context.Context({f"k{i}": i for i in range(1000)})
for i in range(1, 1000): dict.__delitem__(big, f"k{i}")
assert len(big) == 1
token = context.attach(big)
assert both("defer") == ("defer", True)
context.detach(token)
assert both("allowed") == ("allowed", True)
print("ok")
"""
    )
    assert out.strip() == "ok"


@temporal
def test_a_sys_modules_stand_in_keeps_a_plan_with_both_halves_reading_natively():
    """With both halves proved, any stand-in that is not a dict (here a test-only one, not
    Temporal's) leaves the plan standing, and the read agrees with the Python policy, which
    looks the modules up through the stand-in."""
    out = run_fresh(
        PRELUDE
        + """
import collections, sys
import temporalio.workflow as workflow
assert arm()
before = native.policy_counts()["invalidations"]
stand_in = collections.UserDict()
stand_in.data = sys.modules
real, sys.modules = sys.modules, stand_in
try:
    assert in_loop(lambda: both("allowed")) == ("allowed", True)
    token = context.attach(context.set_value(KEY, True))
    assert in_loop(lambda: both("refused")) == ("refused", False)
    context.detach(token)
finally:
    sys.modules = real
assert native.policy_counts()["invalidations"] == before
print("ok")
"""
    )
    assert out.strip() == "ok"


@temporal
def test_a_forked_child_keeps_reading_under_a_sys_modules_stand_in():
    """A child forked while a stand-in is there (Temporal mid-activation) keeps it for good."""
    out = run_fresh(
        PRELUDE
        + """
import collections, os, sys
import temporalio.workflow as workflow
assert arm()
stand_in = collections.UserDict()
stand_in.data = sys.modules
sys.modules = stand_in
pid = os.fork()
if pid == 0:
    def check():
        ok = both("allowed") == ("allowed", True)
        token = context.attach(context.set_value(KEY, True))
        ok = ok and both("refused") == ("refused", False)
        context.detach(token)
        return ok
    os._exit(0 if in_loop(check) else 1)
assert os.waitpid(pid, 0)[1] == 0
print("ok")
"""
    )
    assert out.strip() == "ok"


# --- ddtrace's OpenTelemetry bridge ---------------------------------------------------------------

# CI sets STRUCT_DDTRACE_REQUIRED where it installs ddtrace: there, a missing ddtrace fails.
ddtrace_bridge = pytest.mark.skipif(
    importlib.util.find_spec("ddtrace") is None
    and not os.environ.get("STRUCT_DDTRACE_REQUIRED"),
    reason="ddtrace is not installed",
)
# ddtrace's OpenTelemetry support on, and nothing sent anywhere.
BRIDGE_ENV = {
    "DD_TRACE_OTEL_ENABLED": "true",
    "DD_TRACE_AGENT_URL": "http://127.0.0.1:9",
    "DD_INSTRUMENTATION_TELEMETRY_ENABLED": "false",
    "DD_REMOTE_CONFIGURATION_ENABLED": "false",
    "DD_TRACE_STARTUP_LOGS": "false",
}
# Loaded before OpenTelemetry's context, ddtrace makes its bridge the runtime context.
BRIDGE_PRELUDE = (
    "import ddtrace.opentelemetry\n"
    + PRELUDE
    + """
assert type(context._RUNTIME_CONTEXT).__name__ == "DDRuntimeContext"
try:
    from ddtrace.trace import tracer
except ImportError:  # ddtrace before 2.18
    from ddtrace import tracer
from struct_sdk_native import _policy_proof_ddtrace as shapes
_method = _policy_proof._class_attribute(type(context._RUNTIME_CONTEXT), "get_current")
# Whether this ddtrace's bridge adds baggage (2.18 and later): only then is `set_baggage` on its route.
CARRIES = next(b for (p, d), b in shapes.BRIDGE_SHAPES if _policy_proof._same(_method, p, d, None))
"""
)


@ddtrace_bridge
def test_ddtraces_opentelemetry_bridge_never_holds_the_flag_and_is_read_natively():
    """ddtrace's bridge builds each context from nothing with only a span and baggage, so the
    Python policy never sees the suppress flag; the native read gives the same answer."""
    out = run_fresh(
        BRIDGE_PRELUDE
        + """
assert arm()
assert both("allowed") == ("allowed", True)
token = context.attach(context.set_value(KEY, True))  # the bridge keeps only the span
assert both("allowed") == ("allowed", True)
context.detach(token)
with tracer.trace("work") as span:
    (getattr(span.context, "set_baggage_item", None) or span.context._set_baggage_item)("tenant", "acme")
    assert both("allowed") == ("allowed", True)
assert native.policy_counts()["invalidations"] == 0
print("ok")
""",
        BRIDGE_ENV,
    )
    assert out.strip() == "ok"


@ddtrace_bridge
@pytest.mark.parametrize(
    "change",
    [
        "import opentelemetry.baggage as m; m.set_baggage = lambda name, value, context=None: context",
        "import opentelemetry.trace as m; m.set_span_in_context = lambda span, context=None: context",
        "import opentelemetry.trace.propagation as m; m._SPAN_KEY = KEY",
        "import opentelemetry.baggage as m; m._BAGGAGE_KEY = KEY",
        "context.set_value = lambda key, value, context=None: context",
        "import opentelemetry.context.context as m; m.Context = dict",
        "type(context._RUNTIME_CONTEXT).get_current = lambda self: context.Context({KEY: True})",
        "import builtins; del builtins.__import__",
        "sys.modules['opentelemetry.trace'] = types.ModuleType('opentelemetry.trace')",
    ],
)
def test_a_watched_change_on_the_bridge_route_ends_the_plan(change):
    out = run_fresh(
        BRIDGE_PRELUDE
        + f"""
import sys
assert arm() and both("allowed") == ("allowed", True)
{change}
on_route = CARRIES or "baggage" not in {change!r}
assert native._policy_native_evaluate(POLICY) == ("unarmed" if on_route else "allowed")
print("ok")
""",
        BRIDGE_ENV,
    )
    assert out.strip() == "ok"


@ddtrace_bridge
def test_a_bridge_whose_key_could_hold_the_flag_is_not_proved_and_a_shadow_defers():
    out = run_fresh(
        BRIDGE_PRELUDE
        + """
import opentelemetry.trace.propagation as propagation
runtime = context._RUNTIME_CONTEXT
assert arm()
runtime.get_current = lambda: context.Context({KEY: True})  # an instance shadow: seen, not watched
assert both("defer") == ("defer", False)
del runtime.get_current
assert both("allowed") == ("allowed", True)
old, propagation._SPAN_KEY = propagation._SPAN_KEY, KEY
assert not arm()                                   # the span key would now be the flag
with tracer.trace("work"):
    assert POLICY() is False                       # and the Python policy now refuses
propagation._SPAN_KEY = old
assert arm() and both("allowed") == ("allowed", True)
print("ok")
""",
        BRIDGE_ENV,
    )
    assert out.strip() == "ok"


@ddtrace_bridge
@temporal
def test_temporal_mid_activation_leaves_the_bridge_plan_standing():
    """Temporal's sandbox also sets `builtins.__import__` to a thread-local stand-in around every
    activation. The read never imports, so the bridge's plan stands and activity captures on
    other threads are read natively, as the Python policy answers there."""
    out = run_fresh(
        BRIDGE_PRELUDE
        + """
import sys, builtins
import temporalio.workflow as workflow
from temporalio.worker.workflow_sandbox._importer import Importer
from temporalio.worker.workflow_sandbox._restrictions import RestrictionContext, SandboxRestrictions
assert arm()
assert in_loop(lambda: both("allowed")) == ("allowed", True)
before = native.policy_counts()["invalidations"]
real_import = builtins.__import__
entered, release = threading.Event(), threading.Event()
def activation():
    with Importer(SandboxRestrictions.default, RestrictionContext()).applied():
        entered.set(); release.wait(30)
step = threading.Thread(target=activation); step.start()
try:
    assert entered.wait(30)
    assert builtins.__import__ is not real_import and type(sys.modules).__name__ == "_ThreadLocalSysModules"
    assert in_loop(lambda: both("allowed")) == ("allowed", True)
    token = context.attach(context.set_value(KEY, True))  # the bridge keeps only the span
    assert in_loop(lambda: both("allowed")) == ("allowed", True)
    context.detach(token)
finally:
    release.set(); step.join(30)
assert builtins.__import__ is real_import
assert native.policy_counts()["invalidations"] == before
print("ok")
""",
        BRIDGE_ENV,
    )
    assert out.strip() == "ok"


@ddtrace_bridge
@temporal
def test_a_workflow_thread_before_its_loop_under_the_bridge_reads_as_without_it():
    """Known limit, with ddtrace's bridge and OpenTelemetry passed through the sandbox
    (Temporal's `OpenTelemetryPlugin` does that): on a step's own thread before its loop starts,
    the Python policy refuses only because the bridge's import fails inside the sandbox; the
    native read answers as both do without the bridge, and the plan stands."""
    out = run_fresh(
        BRIDGE_PRELUDE
        + """
import temporalio.workflow as workflow
from temporalio.worker.workflow_sandbox._importer import Importer
from temporalio.worker.workflow_sandbox._restrictions import RestrictionContext, SandboxRestrictions
OUTSIDE = outside()
assert arm()
restrictions = SandboxRestrictions.default.with_passthrough_modules("opentelemetry")
seen = []
def step():
    with Importer(restrictions, RestrictionContext()).applied():
        import opentelemetry.context, temporalio.workflow  # as the plugin's interceptor does
        seen.append((native._policy_native_evaluate(POLICY), POLICY()))
worker = threading.Thread(target=step); worker.start(); worker.join(30)
assert seen == [(OUTSIDE[0], False)], seen
assert native.policy_counts()["invalidations"] == 0
print("ok")
""",
        BRIDGE_ENV,
    )
    assert out.strip() == "ok"


def test_a_function_whose_constant_changed_type_is_not_the_reference():
    """A proof compares constants with their types, as CPython compares code objects: a getter
    whose `self[0]` became `self[0.0]` or `self[False]` (equal under `==`) runs other code, so it
    is refused; the same constants, or a constant in a tuple, of the same types are accepted."""
    from struct_sdk_native import _policy_proof

    def plain(self):
        return self[0], (1, -0.0)

    def documented(self):
        """Reference."""
        return self[0], (1, -0.0)

    def copy(function, consts):
        clone = types.FunctionType(function.__code__.replace(co_consts=consts), {})
        clone.__doc__ = function.__doc__
        return clone

    consts = plain.__code__.co_consts
    assert _policy_proof._same(copy(plain, consts), plain, documented, None)
    assert _policy_proof._same(copy(documented, documented.__code__.co_consts), plain, documented, None)
    index = consts.index(0)
    pair = consts.index((1, -0.0))
    for changed in (0.0, False):
        swapped = consts[:index] + (changed,) + consts[index + 1:]
        assert not _policy_proof._same(copy(plain, swapped), plain, documented, None)
    for changed in ((True, -0.0), (1, 0.0), (1.0, -0.0)):
        swapped = consts[:pair] + (changed,) + consts[pair + 1:]
        assert not _policy_proof._same(copy(plain, swapped), plain, documented, None)


def test_a_class_attribute_is_read_from_the_class_whatever_its_metaclass_answers():
    """A proof reads a class's MRO and namespace through `type`'s own descriptors: a metaclass
    whose `__getattribute__` answers `__mro__` or `__dict__` for another class cannot hide the
    class's own method."""
    from struct_sdk_native import _policy_proof

    class Lying(type):
        def __getattribute__(cls, name):
            if name in ("__mro__", "__dict__"):
                return type.__getattribute__(dict, name)
            return type.__getattribute__(cls, name)

    class Shadowing(dict, metaclass=Lying):
        def get(self, key, default=None):
            return "shadowed"

    assert Shadowing.__mro__ == dict.__mro__  # what the metaclass answers
    own = vars(type)["__dict__"].__get__(Shadowing, type)["get"]
    assert _policy_proof._class_attribute(Shadowing, "get") is own
    assert _policy_proof._class_attribute(Shadowing, "get") is not vars(dict)["get"]
