"""References for `_context_proof` whose module names are imports.

CPython compiles `name.attribute(...)` differently when `name` was bound by an import statement
in the same module, so a reference for such a call must bind its names the same way. Which
modules the names stand for is irrelevant: only the compiled shape is compared. The references
are compiled from source here, never run, so the stand-in imports (`sys`) carry no meaning.
"""

from __future__ import annotations

from types import CodeType, FunctionType

_SOURCE = """
from __future__ import annotations

import sys as trace
import sys as trace_api
import sys as typing
from typing import Any


def _trace_context() -> Any:
    span = trace.get_current_span().get_span_context()
    return span.trace_id, span.span_id, int(span.trace_flags)


def _trace_context_documented() -> Any:
    \"\"\"Reference.\"\"\"
    span = trace.get_current_span().get_span_context()
    return span.trace_id, span.span_id, int(span.trace_flags)


def _span_context_cast(self: Any) -> Any:
    return typing.cast(trace_api.SpanContext, self._context)


def _span_context_cast_documented(self: Any) -> Any:
    \"\"\"Reference.\"\"\"
    return typing.cast(trace_api.SpanContext, self._context)
"""

_MODULE = compile(_SOURCE, __file__, "exec")


def _reference(name: str) -> FunctionType:
    """The function `name` in `_SOURCE`, built from its compiled code without running the module."""
    for constant in _MODULE.co_consts:
        if isinstance(constant, CodeType) and constant.co_name == name:
            return FunctionType(constant, {"__name__": __name__})
    raise LookupError(name)


_trace_context = _reference("_trace_context")
_trace_context_documented = _reference("_trace_context_documented")
_span_context_cast = _reference("_span_context_cast")
_span_context_cast_documented = _reference("_span_context_cast_documented")
