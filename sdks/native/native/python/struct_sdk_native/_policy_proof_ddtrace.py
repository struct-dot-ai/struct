"""Reference bytecode for ddtrace's OpenTelemetry bridge, for the native capture-policy proof.

With `DD_TRACE_OTEL_ENABLED`, ddtrace sets OpenTelemetry's runtime context to its own
`DDRuntimeContext`, whose `get_current` builds a new `Context` from nothing on every call and adds
only the span key (`set_span_in_context`) and the baggage key (`set_baggage`). So the suppress flag
is never in it, and `_capture_allowed`'s OpenTelemetry half always answers "not suppressed". The
proof checks every function on that route against these references, so the native read can give
the same answer without calling anything.

The references are compiled from source here rather than written as functions: they import
modules this package does not depend on (and one relative to ddtrace's package), which only ever
have to compile, never run. Only imported once ddtrace's bridge is OpenTelemetry's runtime context.
"""

from __future__ import annotations

from types import CodeType, FunctionType


def _compile(source: str) -> tuple[FunctionType, FunctionType]:
    """The function `source` defines, without and with a docstring (whose text is not compared).

    Only its code is used: the proof compares bytecode and the names it loads, never globals.
    """
    head, rest = source.split("\n", 1)
    documented = f'{head}\n    """Reference."""\n{rest}'
    pair = []
    for text in (source, documented):
        module = compile(text, "<reference>", "exec", dont_inherit=True)
        code = next(c for c in module.co_consts if type(c) is CodeType)
        pair.append(FunctionType(code, {}))
    return pair[0], pair[1]


# `ddtrace/internal/opentelemetry/context.py:DDRuntimeContext.get_current`, one entry per shape
# it has had since the bridge began (2.8), each with whether it adds baggage through `set_baggage`.
# Every shape starts from an empty `Context()` and adds to it only through `set_span_in_context`
# and `set_baggage`; they differ in how they build the span, which never reaches the context.
BRIDGE_SHAPES = (
    # ddtrace 2.8 to 2.11 (checked against 2.8.7).
    (
        _compile(
            """\
def f(self):
# Inline opentelemetry imports to avoid circular imports.
    from opentelemetry.context.context import Context as OtelContext
    from opentelemetry.trace import NonRecordingSpan as OtelNonRecordingSpan
    from opentelemetry.trace import SpanContext as OtelSpanContext
    from opentelemetry.trace import set_span_in_context
    from opentelemetry.trace.span import TraceFlags
    from opentelemetry.trace.span import TraceState

    from ddtrace.opentelemetry._span import Span

    ddactive = self._ddcontext_provider.active()
    context = OtelContext()
    if isinstance(ddactive, DDSpan):
        span = Span(ddactive)
        context = set_span_in_context(span, context)
    elif isinstance(ddactive, DDContext):
        tf = TraceFlags.SAMPLED if ddactive._traceflags == "01" else TraceFlags.DEFAULT
        ts = TraceState.from_header([ddactive._tracestate])
        span_context = OtelSpanContext(ddactive.trace_id or 0, ddactive.span_id or 0, True, tf, ts)
        span = OtelNonRecordingSpan(span_context)
        context = set_span_in_context(span, context)
    return context
"""
        ),
        False,
    ),
    # ddtrace 2.12 to 2.17 (checked against 2.12.4).
    (
        _compile(
            """\
def f(self):
# Inline opentelemetry imports to avoid circular imports.
    from opentelemetry.context.context import Context as OtelContext
    from opentelemetry.trace import NonRecordingSpan as OtelNonRecordingSpan
    from opentelemetry.trace import SpanContext as OtelSpanContext
    from opentelemetry.trace import set_span_in_context
    from opentelemetry.trace.span import TraceFlags
    from opentelemetry.trace.span import TraceState

    from .span import Span

    ddactive = self._ddcontext_provider.active()
    context = OtelContext()
    if isinstance(ddactive, DDSpan):
        span = Span(ddactive)
        context = set_span_in_context(span, context)
    elif isinstance(ddactive, DDContext):
        tf = TraceFlags.SAMPLED if ddactive._traceflags == "01" else TraceFlags.DEFAULT
        ts = TraceState.from_header([ddactive._tracestate])
        span_context = OtelSpanContext(ddactive.trace_id or 0, ddactive.span_id or 0, True, tf, ts)
        span = OtelNonRecordingSpan(span_context)
        context = set_span_in_context(span, context)
    return context
"""
        ),
        False,
    ),
    # ddtrace 2.18 to 4.0 (checked against 3.19.9).
    (
        _compile(
            """\
def f(self):
# Inline opentelemetry imports to avoid circular imports.
    from opentelemetry.baggage import set_baggage
    from opentelemetry.context.context import Context as OtelContext
    from opentelemetry.trace import NonRecordingSpan as OtelNonRecordingSpan
    from opentelemetry.trace import SpanContext as OtelSpanContext
    from opentelemetry.trace import set_span_in_context
    from opentelemetry.trace.span import TraceFlags
    from opentelemetry.trace.span import TraceState

    from .span import Span

    ddactive = self._ddcontext_provider.active()
    context = OtelContext()
    if isinstance(ddactive, DDSpan):
        span = Span(ddactive)
        context = set_span_in_context(span, context)
    elif isinstance(ddactive, DDContext):
        tf = TraceFlags.SAMPLED if ddactive._traceflags == "01" else TraceFlags.DEFAULT
        ts = TraceState.from_header([ddactive._tracestate])
        span_context = OtelSpanContext(ddactive.trace_id or 0, ddactive.span_id or 0, True, tf, ts)
        span = OtelNonRecordingSpan(span_context)
        context = set_span_in_context(span, context)

    if isinstance(ddactive, DDSpan):
        dd_baggage = ddactive.context._baggage
    elif isinstance(ddactive, DDContext):
        dd_baggage = ddactive._baggage
    else:
        dd_baggage = {}

    for key, value in dd_baggage.items():
        context = set_baggage(key, value, context)

    return context
"""
        ),
        True,
    ),
    # ddtrace 4.1 to 4.14 (checked against 4.14.2).
    (
        _compile(
            """\
def f(self):
# Inline opentelemetry imports to avoid circular imports.
    from opentelemetry.baggage import set_baggage
    from opentelemetry.context.context import Context as OtelContext
    from opentelemetry.trace import NonRecordingSpan as OtelNonRecordingSpan
    from opentelemetry.trace import SpanContext as OtelSpanContext
    from opentelemetry.trace import set_span_in_context
    from opentelemetry.trace.span import TraceState

    from .span import Span
    from .span import _get_trace_flags

    ddactive = self._ddcontext_provider.active()
    context = OtelContext()
    if isinstance(ddactive, DDSpan):
        span = Span(ddactive)
        context = set_span_in_context(span, context)
    elif isinstance(ddactive, DDContext):
        ts = TraceState.from_header([ddactive._tracestate])
        tf = _get_trace_flags(ddactive.sampling_priority)
        sc = OtelSpanContext(ddactive.trace_id or 0, ddactive.span_id or 0, ddactive._is_remote, tf, ts)
        span = OtelNonRecordingSpan(sc)
        context = set_span_in_context(span, context)

    if isinstance(ddactive, DDSpan):
        dd_baggage = ddactive.context._baggage
    elif isinstance(ddactive, DDContext):
        dd_baggage = ddactive._baggage
    else:
        dd_baggage = {}

    for key, value in dd_baggage.items():
        context = set_baggage(key, value, context)

    return context
"""
        ),
        True,
    ),
    # ddtrace 4.15 (checked against 4.15.7).
    (
        _compile(
            """\
def f(self):
# Inline opentelemetry imports to avoid circular imports.
    from opentelemetry.baggage import set_baggage
    from opentelemetry.context.context import Context as OtelContext
    from opentelemetry.trace import NonRecordingSpan as OtelNonRecordingSpan
    from opentelemetry.trace import SpanContext as OtelSpanContext
    from opentelemetry.trace import set_span_in_context
    from opentelemetry.trace.span import TraceFlags
    from opentelemetry.trace.span import TraceState

    from .span import Span

    ddactive = self._ddcontext_provider.active()
    context = OtelContext()
    if isinstance(ddactive, DDSpan):
        span = Span(ddactive)
        context = set_span_in_context(span, context)
    elif isinstance(ddactive, DDContext):
        ts = TraceState(ddactive._tracestate_entries())
        tf = TraceFlags(ddactive._trace_flags)
        sc = OtelSpanContext(ddactive.trace_id or 0, ddactive.span_id or 0, ddactive._is_remote, tf, ts)
        span = OtelNonRecordingSpan(sc)
        context = set_span_in_context(span, context)

    if isinstance(ddactive, DDSpan):
        dd_baggage = ddactive.context._baggage
    elif isinstance(ddactive, DDContext):
        dd_baggage = ddactive._baggage
    else:
        dd_baggage = {}

    for key, value in dd_baggage.items():
        context = set_baggage(key, value, context)

    return context
"""
        ),
        True,
    ),
    # ddtrace 4.16 and later (checked against 4.17.0).
    (
        _compile(
            """\
def f(self):
# Inline opentelemetry imports to avoid circular imports.
    from opentelemetry.baggage import set_baggage
    from opentelemetry.context.context import Context as OtelContext
    from opentelemetry.trace import NonRecordingSpan as OtelNonRecordingSpan
    from opentelemetry.trace import SpanContext as OtelSpanContext
    from opentelemetry.trace import set_span_in_context
    from opentelemetry.trace.span import TraceFlags
    from opentelemetry.trace.span import TraceState

    from .span import Span

    ddactive = self._ddcontext_provider.active()
    context = OtelContext()
    if isinstance(ddactive, DDSpanData):
        span = Span(cast(Any, ddactive))
        context = set_span_in_context(span, context)
    elif isinstance(ddactive, DDContext):
        ts = TraceState(ddactive._tracestate_entries())
        tf = TraceFlags(ddactive._trace_flags)
        sc = OtelSpanContext(ddactive.trace_id or 0, ddactive.span_id or 0, ddactive._is_remote, tf, ts)
        span = OtelNonRecordingSpan(sc)
        context = set_span_in_context(span, context)

    if isinstance(ddactive, DDSpanData):
        dd_baggage = cast(Any, ddactive).context._baggage
    elif isinstance(ddactive, DDContext):
        dd_baggage = ddactive._baggage
    else:
        dd_baggage = {}

    for key, value in dd_baggage.items():
        context = set_baggage(key, value, context)

    return context
"""
        ),
        True,
    ),
)


# OpenTelemetry: `opentelemetry/context/__init__.py:set_value`.
SET_VALUE = _compile(
    """\
def f(key, value, context=None):
    if context is None:
        context = get_current()
    new_values = context.copy()
    new_values[key] = value
    return Context(new_values)
"""
)

# `opentelemetry/trace/propagation/__init__.py:set_span_in_context`.
SET_SPAN_IN_CONTEXT = _compile(
    """\
def f(span, context=None):
    ctx = set_value(_SPAN_KEY, span, context=context)
    return ctx
"""
)

# `opentelemetry/baggage/__init__.py:set_baggage` and `_get_baggage_value`.
SET_BAGGAGE = _compile(
    """\
def f(name, value, context=None):
    baggage = _get_baggage_value(context=context).copy()
    baggage[name] = value
    return set_value(_BAGGAGE_KEY, baggage, context=context)
"""
)

BAGGAGE_VALUE = _compile(
    """\
def f(context=None):
    baggage = get_value(_BAGGAGE_KEY, context=context)
    if isinstance(baggage, dict):
        return baggage
    return {}
"""
)
