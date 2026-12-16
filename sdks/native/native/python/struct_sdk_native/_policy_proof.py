"""The proof the native read of the capture policy is armed with.

`lifecycle._capture_allowed` reads OpenTelemetry's suppress flag and Temporal's workflow marker
through a fixed chain of module attributes, functions and classes. `prove` walks that chain once,
checks every link is the one whose behaviour the native read reproduces, and returns the objects
the native side then pins: what to watch for changes and what to read at each evaluation. Anything
unexpected raises or returns `None`, and the lifecycle refuses capture until a proof stands.

It runs at `init()` on the thread that calls it, and on controller ticks and in `drain` when no
proof stands; never in a hook and never inside the native read.
"""

from __future__ import annotations

from contextvars import ContextVar
from importlib import import_module
from types import BuiltinFunctionType, CodeType, FunctionType, ModuleType
from typing import Any, TypeGuard

_OTEL = "opentelemetry.context"
_TEMPORAL = "temporalio.workflow"
# `co_exceptiontable` (3.11+), named here so a type checker set for older Pythons accepts it.
_EXCEPTION_TABLE = "co_exceptiontable"
# Arguments, generator and coroutine kinds; `from __future__` and nesting bits say nothing here.
_CODE_KIND = 0x3AC

# Stand-ins so the reference functions below compile the same global loads as the originals.
get_current: Any = None
_RUNTIME_CONTEXT: Any = None


def _get_value(key: Any, context: Any = None) -> Any:
    return context.get(key) if context is not None else get_current().get(key)


def _get_value_documented(key: Any, context: Any = None) -> Any:
    """Reference."""
    return context.get(key) if context is not None else get_current().get(key)


def _get_current() -> Any:
    return _RUNTIME_CONTEXT.get_current()


def _get_current_documented() -> Any:
    """Reference."""
    return _RUNTIME_CONTEXT.get_current()


def _runtime_get_current(self: Any) -> Any:
    return self._current_context.get()


def _runtime_get_current_documented(self: Any) -> Any:
    """Reference."""
    return self._current_context.get()


# Constant types a compiled function can hold. Keyed with these types, comparing and hashing run no
# Python code (a crafted code object nested in a frozenset constant hashes its own constants;
# arm time only).
_CONSTANT_TYPES = (int, bool, float, complex, str, bytes, type(None), type(Ellipsis), CodeType)


def _constant_key(value: object) -> object:
    """A constant keyed with its type, as CPython keys constants when it compares code objects, so
    `0`, `0.0`, `False` and `-0.0` differ, alone or inside a tuple or frozenset. A constant of any
    other type keys by identity and so never matches a reference's."""
    kind = type(value)
    if kind is tuple and isinstance(value, tuple):
        return (tuple, tuple(_constant_key(item) for item in value))
    if kind is frozenset and isinstance(value, frozenset):
        return (frozenset, frozenset(_constant_key(item) for item in value))
    if kind is float or kind is complex:
        return (kind, repr(value))
    if any(kind is allowed for allowed in _CONSTANT_TYPES):
        return (kind, value)
    return (object, id(value))


def _shape(function: FunctionType, documented: bool) -> tuple[object, ...]:
    code = function.__code__
    consts = code.co_consts[1:] if documented else code.co_consts
    return (
        code.co_code,
        code.co_names,
        code.co_varnames,
        code.co_freevars,
        code.co_cellvars,
        code.co_argcount,
        code.co_posonlyargcount,
        code.co_kwonlyargcount,
        getattr(code, _EXCEPTION_TABLE),
        code.co_flags & _CODE_KIND,
        tuple(_constant_key(constant) for constant in consts),
    )


def _same(
    function: object,
    plain: FunctionType,
    documented: FunctionType,
    defaults: tuple[object, ...] | None,
) -> TypeGuard[FunctionType]:
    """Whether `function` runs the reference's bytecode, with no closure and the given defaults."""
    if type(function) is not FunctionType:
        return False
    if function.__closure__ is not None or function.__kwdefaults__ is not None:
        return False
    actual = function.__defaults__
    if defaults is None:
        if actual is not None:
            return False
    elif (
        type(actual) is not tuple
        or len(actual) != len(defaults)
        or any(a is not b for a, b in zip(actual, defaults, strict=True))
    ):
        return False
    has_doc = function.__doc__ is not None
    return _shape(function, has_doc) == _shape(
        documented if has_doc else plain, has_doc
    )


# A class's MRO and its own namespace, read through `type`'s own descriptors: `owner.__mro__` and
# `vars(owner)` look up through the metaclass, whose `__getattribute__` could answer for them.
_TYPE_MRO: Any = vars(type)["__mro__"]
_TYPE_DICT: Any = vars(type)["__dict__"]


def _mro(owner: type) -> tuple[type, ...]:
    """`owner.__mro__` as CPython stores it, whatever its metaclass answers."""
    return _TYPE_MRO.__get__(owner, type)


class _CustomKey(Exception):
    """A class namespace the proof looked through holds a key that is not an exact `str`."""


def _class_attribute(owner: type, name: str) -> object:
    """What a lookup through the type finds first along the MRO, without binding it. Read from
    the type itself, so a metaclass's `__getattribute__` cannot hide or change the answer.

    Every namespace the lookup passes through must hold only exact `str` keys: a key with the
    name's hash and its own `__eq__` could later change which entry the lookup finds with no
    class write, so no type watcher would see it. The whole proof is refused (`_CustomKey`)."""
    for klass in _mro(owner):
        namespace = _TYPE_DICT.__get__(klass, type)
        if any(type(key) is not str for key in namespace):
            raise _CustomKey(klass)
        found = namespace.get(name, _MISSING)
        if found is not _MISSING:
            return found
    return _MISSING


_MISSING: Any = object()

_BRIDGE = "ddtrace.internal.opentelemetry.context"
_BAGGAGE = ("opentelemetry.baggage", "set_baggage")
# What ddtrace's bridge imports inside `get_current` that reaches the context, and the name it
# takes from each; `set_baggage` too for the shapes that add baggage.
_BRIDGE_IMPORTS = (
    ("opentelemetry.context.context", "Context"),
    ("opentelemetry.trace", "set_span_in_context"),
)


def _bridge(
    modules: dict[str, object],
    names: dict[str, object],
    runtime_type: type,
    method: object,
    context_type: type,
    key: str,
) -> tuple[list[object], list[object], list[tuple[object, list[str]]], object] | None:
    """The links that make ddtrace's OpenTelemetry bridge never hold the suppress flag, or `None`.

    `DDRuntimeContext.get_current` builds a new `Context` and only ever adds the span key and,
    in the shapes that carry baggage, the baggage key to it, through `set_span_in_context` and
    `set_baggage`, which add one key each through `set_value`. Neither key is the suppress key,
    so `get_value` of it is always `None`. Also returns the builtins dict its imports go through.
    """
    from . import _policy_proof_ddtrace as reference

    home = modules.get(_BRIDGE)
    if (
        type(home) is not ModuleType
        or vars(home).get("DDRuntimeContext") is not runtime_type
    ):
        return None
    carries = next(
        (
            baggage
            for (plain, documented), baggage in reference.BRIDGE_SHAPES
            if _same(method, plain, documented, None)
        ),
        None,
    )
    if carries is None:
        return None
    # The bridge imports inside the function: through the builtin `__import__`, a module already
    # in `sys.modules` is returned as it is, and the name is then read from it.
    builtins = getattr(method, "__builtins__", None)
    loader = builtins.get("__import__") if type(builtins) is dict else None
    if (
        not isinstance(loader, BuiltinFunctionType)
        or loader.__name__ != "__import__"
        or loader.__self__ is not modules.get("builtins")
    ):
        return None
    imports = (*_BRIDGE_IMPORTS, _BAGGAGE) if carries else _BRIDGE_IMPORTS
    # The bridge imports `opentelemetry.baggage` on its first call; importing it here does only
    # what that call would. The proof never runs in a hook.
    for name, _ in imports:
        if name not in modules:
            import_module(name)
    homes = [modules.get(name) for name, _ in imports]
    if any(type(module) is not ModuleType for module in homes):
        return None
    found = [
        vars(module).get(name) for module, (_, name) in zip(homes, imports, strict=True)
    ]
    context_class, span = found[0], found[1]
    # `Context()` and `Context(values)` are dict's own construction; `copy` returns a plain dict.
    if context_class is not context_type or type(context_type) is not type:
        return None
    if any(
        _class_attribute(context_type, name) is not vars(dict)[name]
        for name in ("__new__", "__init__", "copy")
    ):
        return None
    set_value = names.get("set_value")
    if (
        not _same(set_value, *reference.SET_VALUE, (None,))
        or set_value.__globals__ is not names
    ):
        return None
    if not _same(span, *reference.SET_SPAN_IN_CONTEXT, (None,)):
        return None
    span_globals = span.__globals__
    span_key = span_globals.get("_SPAN_KEY")
    if type(span_key) is not str or key == span_key:
        return None
    if span_globals.get("set_value") is not set_value:
        return None
    functions: list[object] = [set_value, span]
    dicts: list[tuple[object, list[str]]] = [
        (modules, [_BRIDGE] + [name for name, _ in imports]),
        (builtins, ["__import__"]),
        *(
            (vars(module), [name])
            for module, (_, name) in zip(homes, imports, strict=True)
        ),
        (names, ["set_value", "Context"]),
        (span_globals, ["set_value", "_SPAN_KEY"]),
    ]
    if carries:
        baggage = found[2]
        if not _same(baggage, *reference.SET_BAGGAGE, (None,)):
            return None
        baggage_globals = baggage.__globals__
        value = baggage_globals.get("_get_baggage_value")
        if (
            not _same(value, *reference.BAGGAGE_VALUE, (None,))
            or value.__globals__ is not baggage_globals
        ):
            return None
        baggage_key = baggage_globals.get("_BAGGAGE_KEY")
        if type(baggage_key) is not str or key == baggage_key:
            return None
        if baggage_globals.get("set_value") is not set_value or baggage_globals.get(
            "get_value"
        ) is not names.get("get_value"):
            return None
        functions += [baggage, value]
        dicts.append(
            (
                baggage_globals,
                ["_get_baggage_value", "set_value", "_BAGGAGE_KEY", "get_value"],
            )
        )
    return functions, [home, *homes], dicts, builtins


def prove(policy: object) -> tuple[object, ...] | None:
    """The plan for `policy`, or `None` when its answers cannot be reproduced natively."""
    from . import lifecycle

    if (
        type(policy) is not FunctionType
        or policy.__code__ is not lifecycle._CAPTURE_POLICY_CODE
        or policy.__globals__ is not vars(lifecycle)
        or policy.__defaults__ is not None
        or policy.__kwdefaults__ is not None
        or policy.__closure__ is not None
    ):
        return None
    module_globals = policy.__globals__
    sys_module = module_globals.get("sys")
    if type(sys_module) is not ModuleType:
        return None
    modules = vars(sys_module).get("modules")
    if type(modules) is not dict:
        return None

    functions: list[object] = [policy]
    exact_modules: list[object] = [sys_module]
    pinned: list[tuple[object, object]] = []
    dicts: list[tuple[object, list[str]]] = [
        (module_globals, ["sys"]),
        (vars(sys_module), ["modules"]),
        (modules, [_OTEL, _TEMPORAL]),
    ]
    types: list[object] = []
    otel: tuple[object, ...] | None = None
    temporal: tuple[object, ...] | None = None
    bridge: object = None

    context = modules.get(_OTEL)
    if context is not None:
        if type(context) is not ModuleType:
            return None
        names = vars(context)
        get_value = names.get("get_value")
        current = names.get("get_current")
        runtime = names.get("_RUNTIME_CONTEXT")
        key = names.get("_SUPPRESS_INSTRUMENTATION_KEY")
        if not _same(get_value, _get_value, _get_value_documented, (None,)):
            return None
        if not _same(current, _get_current, _get_current_documented, None):
            return None
        if get_value.__globals__ is not names or current.__globals__ is not names:
            return None
        if type(key) is not str:
            return None
        runtime_type = type(runtime)
        method = _class_attribute(runtime_type, "get_current")
        context_type = names.get("Context")
        if type(context_type) is not type or not issubclass(context_type, dict):
            return None
        if _class_attribute(context_type, "get") is not vars(dict)["get"]:
            return None
        functions += [get_value, current, method]
        exact_modules.append(context)
        pinned.append((runtime, runtime_type))
        dicts += [
            (
                names,
                [
                    "get_value",
                    "get_current",
                    "_RUNTIME_CONTEXT",
                    "_SUPPRESS_INSTRUMENTATION_KEY",
                ],
            ),
        ]
        types += [runtime_type, context_type]
        if _same(method, _runtime_get_current, _runtime_get_current_documented, None):
            if _class_attribute(runtime_type, "_current_context") is not _MISSING:
                return None
            # Plain attribute reads: fetching `runtime.__dict__` would slow the host's own lookups.
            variable = getattr(runtime, "_current_context", None)
            if type(variable) is not ContextVar:
                return None
            otel = (runtime, method, variable, context_type, key, context_type())
        else:
            route = _bridge(modules, names, runtime_type, method, context_type, key)
            if route is None:
                return None
            functions += route[0]
            exact_modules += route[1]
            dicts += route[2]
            bridge = (runtime, context_type, route[3])

    workflow = modules.get(_TEMPORAL)
    if workflow is not None:
        if type(workflow) is not ModuleType:
            return None
        in_workflow = vars(workflow).get("in_workflow")
        # Imported here: its references need `import asyncio`, which Temporal has already paid for.
        from . import _policy_proof_temporal as reference

        if not _same(
            in_workflow, reference._in_workflow, reference._in_workflow_documented, None
        ):
            return None
        workflow_globals = in_workflow.__globals__
        runtime_class = workflow_globals.get("_Runtime")
        if not isinstance(runtime_class, type):
            return None
        meta = type(runtime_class)
        if _class_attribute(meta, "maybe_current") is not _MISSING:
            return None
        # `_Runtime.maybe_current` is looked up through the metaclass's lookup: it must be type's own.
        if (
            _class_attribute(meta, "__getattribute__")
            is not vars(type)["__getattribute__"]
        ):
            return None
        marker = _class_attribute(runtime_class, "maybe_current")
        if type(marker) is not staticmethod:
            return None
        maybe_current = marker.__func__
        if not isinstance(maybe_current, FunctionType):
            return None
        # Temporal 1.13 and later return None with no running loop; 1.11 and 1.12 raise there,
        # which the policy refuses, and the native read is told which.
        if _same(
            maybe_current,
            reference._maybe_current,
            reference._maybe_current_documented,
            None,
        ):
            guarded = True
        elif _same(
            maybe_current,
            reference._maybe_current_unguarded,
            reference._maybe_current_unguarded_documented,
            None,
        ):
            guarded = False
        else:
            return None
        reader_globals = maybe_current.__globals__
        builtins = maybe_current.__builtins__
        loops = reader_globals.get("asyncio")
        accelerated = modules.get("_asyncio")
        if type(loops) is not ModuleType or type(accelerated) is not ModuleType:
            return None
        if type(builtins) is not dict or type(reader_globals) is not dict:
            return None
        if "getattr" in reader_globals or "RuntimeError" in reader_globals:
            return None
        running = vars(loops).get("get_running_loop")
        reader = vars(accelerated).get("_get_running_loop")
        if running is not vars(accelerated).get("get_running_loop"):
            return None
        # Owned by `_asyncio` is not enough: another of its builtins (`get_event_loop`, say) bound
        # under these names would run the host's loop policy. Each must be the one its name says.
        for builtin, name in (
            (running, "get_running_loop"),
            (reader, "_get_running_loop"),
        ):
            if (
                type(builtin) is not BuiltinFunctionType
                or builtin.__self__ is not accelerated
                or builtin.__name__ != name
            ):
                return None
        lookup = builtins.get("getattr")
        # `isinstance` equals an exact check here: builtin functions cannot be subclassed.
        if (
            not isinstance(lookup, BuiltinFunctionType)
            or lookup.__name__ != "getattr"
            or lookup.__self__ is not modules.get("builtins")
        ):
            return None
        functions += [in_workflow, maybe_current]
        exact_modules += [workflow, loops, accelerated]
        pinned.append((runtime_class, meta))
        dicts += [
            (vars(workflow), ["in_workflow"]),
            (workflow_globals, ["_Runtime"]),
            (reader_globals, ["asyncio", "getattr", "RuntimeError"]),
            (builtins, ["getattr", "RuntimeError"]),
            (vars(loops), ["get_running_loop"]),
            (vars(accelerated), ["get_running_loop", "_get_running_loop"]),
        ]
        types += [runtime_class, meta]
        temporal = (reader, builtins.get("RuntimeError"), guarded)

    return (
        policy,
        functions,
        exact_modules,
        pinned,
        dicts,
        types,
        otel,
        temporal,
        bridge,
    )
