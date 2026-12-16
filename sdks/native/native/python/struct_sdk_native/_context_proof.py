"""The proof the native read of the current trace context is armed with.

The SDK's context callable ends with

    span = trace.get_current_span().get_span_context()
    return span.trace_id, span.span_id, int(span.trace_flags)

`prove` walks the chain those two lines walk (module attributes, functions, the `Span` ABC check,
the span's own class, the `SpanContext` properties), checks every link is the one whose behaviour
the native read reproduces, and returns the objects the native side pins: what to watch for
changes and what to read at each event. Anything unexpected returns `None`, and events are sent
without trace context, counted `context_unproven`, until a proof stands. A span class is accepted
only when its `get_span_context` is one of two reference bodies that return the instance's own
`_context`; every other class is left out, and an event under a span of such a class is read
through the context callable instead, one Python call that runs the span's own
`get_span_context()`. Only a failed call is unproven.

It runs on the controller thread only: when the output arms, and on a tick when no proof stands,
its route changed, or an event met a span class not seen before. Never inside the native read.
"""

from __future__ import annotations

import sys
from abc import ABCMeta
from contextvars import ContextVar
from types import BuiltinFunctionType, FunctionType, ModuleType
from typing import Any

from . import _context_proof_imported as _imported
from ._policy_proof import (
    _MISSING,
    _class_attribute,
    _get_current,
    _get_current_documented,
    _get_value,
    _get_value_documented,
    _mro,
    _runtime_get_current,
    _runtime_get_current_documented,
    _same,
)

_SDK_SPANS = "opentelemetry.sdk.trace"

# Stand-ins so the reference functions below compile the same global loads as the originals.
trace: Any = None
get_value: Any = None
_SPAN_KEY: Any = None
Span: Any = None
INVALID_SPAN: Any = None
typing: Any = None
trace_api: Any = None
_abc_instancecheck: Any = None
_abc_subclasscheck: Any = None


def _trace_context() -> Any:
    span = trace.get_current_span().get_span_context()
    return span.trace_id, span.span_id, int(span.trace_flags)


def _trace_context_documented() -> Any:
    """Reference."""
    span = trace.get_current_span().get_span_context()
    return span.trace_id, span.span_id, int(span.trace_flags)


def _get_current_span(context: Any = None) -> Any:
    span = get_value(_SPAN_KEY, context=context)
    if span is None or not isinstance(span, Span):
        return INVALID_SPAN
    return span


def _get_current_span_documented(context: Any = None) -> Any:
    """Reference."""
    span = get_value(_SPAN_KEY, context=context)
    if span is None or not isinstance(span, Span):
        return INVALID_SPAN
    return span


def _span_context(self: Any) -> Any:
    return self._context


def _span_context_documented(self: Any) -> Any:
    """Reference."""
    return self._context


def _span_context_cast(self: Any) -> Any:
    return typing.cast(trace_api.SpanContext, self._context)


def _span_context_cast_documented(self: Any) -> Any:
    """Reference."""
    return typing.cast(trace_api.SpanContext, self._context)


def _cast(typ: Any, val: Any) -> Any:
    return val


def _cast_documented(typ: Any, val: Any) -> Any:
    """Reference."""
    return val


def _instancecheck(cls: Any, instance: Any) -> Any:
    return _abc_instancecheck(cls, instance)


def _instancecheck_documented(cls: Any, instance: Any) -> Any:
    """Reference."""
    return _abc_instancecheck(cls, instance)


def _subclasscheck(cls: Any, subclass: Any) -> Any:
    return _abc_subclasscheck(cls, subclass)


def _subclasscheck_documented(cls: Any, subclass: Any) -> Any:
    """Reference."""
    return _abc_subclasscheck(cls, subclass)


def _item0(self: Any) -> Any:
    return self[0]


def _item1(self: Any) -> Any:
    return self[1]


def _item2(self: Any) -> Any:
    return self[2]


def _item3(self: Any) -> Any:
    return self[3]


def _item4(self: Any) -> Any:
    return self[4]


_PROPERTIES = (
    ("trace_id", _item0),
    ("span_id", _item1),
    ("is_remote", _item2),
    ("trace_flags", _item3),
    ("trace_state", _item4),
)


def _builtin(namespace: dict[str, object], name: str, owner: str) -> bool:
    """Whether `namespace[name]` is the C function of that name from the module named `owner`."""
    found = namespace.get(name)
    return (
        type(found) is BuiltinFunctionType
        and found.__name__ == name
        and found.__self__ is sys.modules.get(owner)
    )


def _plain_instances(cls: type) -> bool:
    """Whether an attribute of an instance is found by the default lookup, on the real class."""
    return (
        _class_attribute(cls, "__getattribute__") is vars(object)["__getattribute__"]
        and _class_attribute(cls, "__getattr__") is _MISSING
        and _class_attribute(cls, "__class__") is vars(object)["__class__"]
    )


def _prove_class(
    cls: object, span_abc: type
) -> tuple[list[object], list[object], list[tuple[object, list[str]]]] | None:
    """The functions, modules and namespaces behind `cls().get_span_context()`, or `None`."""
    if type(cls) is not type and type(cls) is not ABCMeta:
        return None
    if span_abc not in _mro(cls) or not _plain_instances(cls):
        return None
    if _class_attribute(cls, "_context") is not _MISSING:
        return None
    # Runs the ABC machinery once and leaves the class in `Span`'s positive cache.
    if issubclass(cls, span_abc) is not True:
        return None
    method = _class_attribute(cls, "get_span_context")
    if _same(method, _span_context, _span_context_documented, None):
        return [method], [], []
    if not _same(
        method, _span_context_cast, _span_context_cast_documented, None
    ) and not _same(
        method,
        _imported._span_context_cast,
        _imported._span_context_cast_documented,
        None,
    ):
        return None
    if not isinstance(method, FunctionType):
        return None
    names = method.__globals__
    typing_module = names.get("typing")
    api = names.get("trace_api")
    if type(typing_module) is not ModuleType or type(api) is not ModuleType:
        return None
    cast = vars(typing_module).get("cast")
    if not _same(cast, _cast, _cast_documented, None):
        return None
    if "SpanContext" not in vars(api):
        return None
    return (
        [method, cast],
        [typing_module, api],
        [
            (names, ["typing", "trace_api"]),
            (vars(typing_module), ["cast"]),
            (vars(api), ["SpanContext"]),
        ],
    )


def _function(candidate: object) -> FunctionType | None:
    """The function whose body the native read reproduces, or `None`."""
    if isinstance(candidate, FunctionType) and (
        _same(candidate, _trace_context, _trace_context_documented, None)
        or _same(
            candidate,
            _imported._trace_context,
            _imported._trace_context_documented,
            None,
        )
    ):
        return candidate
    return None


def prove(candidate: object, classes: list[object]) -> tuple[object, ...] | None:
    """The plan for `candidate`, or `None` when its answers cannot be reproduced natively.

    `classes` are span classes the native side has met; those that pass join the plan.
    """
    function = _function(candidate)
    if function is None:
        return None
    names = function.__globals__
    builtins = function.__builtins__
    if type(builtins) is not dict or "int" in names or builtins.get("int") is not int:
        return None
    trace_module = names.get("trace")
    if type(trace_module) is not ModuleType:
        return None
    trace_names = vars(trace_module)
    current_span = trace_names.get("get_current_span")
    if not _same(
        current_span, _get_current_span, _get_current_span_documented, (None,)
    ):
        return None
    span_names = current_span.__globals__
    span_builtins = current_span.__builtins__
    if type(span_builtins) is not dict or "isinstance" in span_names:
        return None
    if not _builtin(span_builtins, "isinstance", "builtins"):
        return None

    # The route to the current context: the one the capture policy's proof walks.
    get_value_function = span_names.get("get_value")
    if not _same(get_value_function, _get_value, _get_value_documented, (None,)):
        return None
    context_names = get_value_function.__globals__
    current = context_names.get("get_current")
    if not _same(current, _get_current, _get_current_documented, None):
        return None
    if current.__globals__ is not context_names:
        return None
    key = span_names.get("_SPAN_KEY")
    if type(key) is not str:
        return None
    runtime = context_names.get("_RUNTIME_CONTEXT")
    runtime_type = type(runtime)
    runtime_method = _class_attribute(runtime_type, "get_current")
    if not _same(
        runtime_method, _runtime_get_current, _runtime_get_current_documented, None
    ):
        return None
    if _class_attribute(runtime_type, "_current_context") is not _MISSING:
        return None
    variable = getattr(runtime, "_current_context", None)
    if type(variable) is not ContextVar:
        return None
    context_type = context_names.get("Context")
    if type(context_type) is not type or not issubclass(context_type, dict):
        return None
    if _class_attribute(context_type, "get") is not vars(dict)["get"]:
        return None

    # `isinstance(span, Span)`: the ABC's own check, with no hook that could answer otherwise.
    span_abc = span_names.get("Span")
    meta = type(span_abc)
    if meta is not ABCMeta or not isinstance(span_abc, type):
        return None
    instance_check = vars(meta).get("__instancecheck__")
    subclass_check = vars(meta).get("__subclasscheck__")
    if not _same(instance_check, _instancecheck, _instancecheck_documented, None):
        return None
    if not _same(subclass_check, _subclasscheck, _subclasscheck_documented, None):
        return None
    if not isinstance(instance_check, FunctionType) or not isinstance(subclass_check, FunctionType):
        return None
    abc_names = instance_check.__globals__
    if subclass_check.__globals__ is not abc_names:
        return None
    if not _builtin(abc_names, "_abc_instancecheck", "_abc"):
        return None
    if not _builtin(abc_names, "_abc_subclasscheck", "_abc"):
        return None
    if not _builtin(abc_names, "get_cache_token", "_abc"):
        return None
    hook = vars(object)["__subclasshook__"]
    if _class_attribute(span_abc, "__subclasshook__") is not hook:
        return None

    functions: list[object] = [
        function,
        current_span,
        get_value_function,
        current,
        runtime_method,
        instance_check,
        subclass_check,
    ]
    modules: list[object] = [trace_module]
    dicts: list[tuple[object, list[str]]] = [
        (names, ["trace", "int"]),
        (builtins, ["int"]),
        (trace_names, ["get_current_span"]),
        (
            span_names,
            ["get_value", "_SPAN_KEY", "isinstance", "Span", "INVALID_SPAN"],
        ),
        (span_builtins, ["isinstance"]),
        (context_names, ["get_current", "_RUNTIME_CONTEXT"]),
        (abc_names, ["_abc_instancecheck", "_abc_subclasscheck"]),
    ]

    # Span classes: the placeholder's, the OpenTelemetry SDK's when loaded, and those met so far.
    invalid = span_names.get("INVALID_SPAN")
    offered: list[object] = [type(invalid)]
    sdk = sys.modules.get(_SDK_SPANS)
    if type(sdk) is ModuleType:
        offered += [vars(sdk).get("_Span"), vars(sdk).get("Span")]
    accepted: list[object] = []
    for cls in offered + list(classes):
        if cls is None or any(cls is seen for seen in accepted):
            continue
        proof = _prove_class(cls, span_abc)
        if proof is None:
            continue
        accepted.append(cls)
        for found in proof[0]:
            if not any(found is seen for seen in functions):
                functions.append(found)
        for found in proof[1]:
            if not any(found is seen for seen in modules):
                modules.append(found)
        for watched in proof[2]:
            # The same namespace may already be watched for other names: keep both entries.
            if not any(
                watched[0] is seen[0] and watched[1] == seen[1] for seen in dicts
            ):
                dicts.append(watched)
    if not accepted or accepted[0] is not type(invalid):
        return None

    # The span context: a tuple subclass read through five properties, each `self[n]`.
    stored = getattr(invalid, "_context", None)
    span_context = type(stored)
    # Python reads each ID through the span context's attribute lookup: it must be tuple's, or an
    # override could answer differently from the slots the native read takes. Tuple's is found
    # along its MRO: 3.14 no longer gives a type its own slot wrapper for an inherited
    # `__getattribute__`, so it is `object`'s there and tuple's own on 3.12 and 3.13.
    if (
        type(span_context) is not type
        or tuple not in _mro(span_context)
        or not isinstance(stored, tuple)
        or _class_attribute(span_context, "__getattribute__")
        is not _class_attribute(tuple, "__getattribute__")
        or _class_attribute(span_context, "__getattr__") is not _MISSING
    ):
        return None
    if _class_attribute(span_context, "__getitem__") is not vars(tuple)["__getitem__"]:
        return None
    for name, reference in _PROPERTIES:
        descriptor = _class_attribute(span_context, name)
        if type(descriptor) is not property:
            return None
        getter = descriptor.fget
        if not isinstance(getter, FunctionType) or not _same(getter, reference, reference, None):
            return None
        functions.append(getter)
    if tuple.__len__(stored) < 5:
        return None
    flags = type(tuple.__getitem__(stored, 3))
    if type(flags) is not type or flags is int or int not in _mro(flags):
        return None
    if _class_attribute(flags, "__int__") is not vars(int)["__int__"]:
        return None
    state = type(tuple.__getitem__(stored, 4))
    if not isinstance(state, type) or not _plain_instances(state):
        return None
    if _class_attribute(state, "_dict") is not _MISSING:
        return None

    types: list[object] = [runtime_type, context_type, span_abc, meta]
    for found in [span_context, flags, state, *accepted]:
        if not any(found is seen for seen in types):
            types.append(found)
    return (
        candidate,
        function,
        functions,
        modules,
        [(runtime, runtime_type)],
        dicts,
        types,
        (runtime, runtime_method, variable, context_type, key, context_type()),
        (invalid, span_context, flags, state, span_abc),
        accepted,
        abc_names["get_cache_token"],
    )
