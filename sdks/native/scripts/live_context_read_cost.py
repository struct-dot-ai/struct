"""Manual benchmark: what reading the trace context adds to one Observation event, by current span.

This script measures context read overhead. It needs
the compiled module built with the test surface, which exposes the native read on its own:

    uv run --no-sync --with maturin==1.16.0 maturin develop --manifest-path native/Cargo.toml \\
        --release --features adapter-test-surface

and a venv with opentelemetry-sdk 1.45.1, logfire, openinference-instrumentation and ddtrace, plus
the SDK's source on the path. From this package's folder:

    PYTHONPATH=../python/src .venv/bin/python scripts/live_context_read_cost.py

Prints best-of-7 nanoseconds per read over 20,000 reads, for each current span: an OpenTelemetry
SDK span (read natively), logfire's and OpenInference's wrapper spans (read through their own
`get_span_context()`), a ddtrace span through the ddtrace source's reader, and, for comparison,
starting and ending one manual OpenTelemetry span, with a plain provider and with logfire's.
"""

import platform
import timeit

import logfire
from ddtrace.trace import tracer as dd_tracer
from openinference.instrumentation import OITracer, TraceConfig
from opentelemetry import trace
from opentelemetry.sdk.trace import TracerProvider
from struct_sdk._observations.native_events import ddtrace_reader
from struct_sdk_native import _context_proof
from struct_sdk_native import _native as native

READS = 20_000


def reference() -> tuple[int, int, int]:
    span = trace.get_current_span().get_span_context()
    return span.trace_id, span.span_id, int(span.trace_flags)


def main() -> None:
    assert native._context_native_arm(_context_proof.prove, reference)
    rows = []

    def native_read(label: str, manager: object) -> None:
        with manager:  # type: ignore[attr-defined]
            for _ in range(3):  # met first, a class is offered to the proof
                native._context_native_ask(_context_proof.prove, reference)
            kind = native._context_native_read(reference)[0]
            natively, through_python = native._context_native_bench(reference, READS)
            cost = natively if kind == "value" else natively + through_python
            rows.append(
                (label, type(trace.get_current_span()).__name__, kind, round(cost))
            )

    def manual_span(label: str, tracer: object) -> None:
        def manual() -> None:
            with tracer.start_as_current_span("m"):  # type: ignore[attr-defined]
                pass

        spans = READS // 4
        per_span = min(timeit.repeat(manual, number=spans, repeat=7)) / spans * 1e9
        rows.append((label, "-", "-", round(per_span)))

    # A plain SDK provider first, before logfire sets its own as the global one.
    plain = TracerProvider().get_tracer("bench")
    native_read("OpenTelemetry SDK span", plain.start_as_current_span("s"))
    # OpenInference's wrapper over a plain SDK span, as it is used without logfire.
    native_read(
        "OpenInference span",
        OITracer(plain, config=TraceConfig()).start_as_current_span("s"),
    )
    manual_span("manual OpenTelemetry span, start and end", plain)
    logfire.configure(send_to_logfire=False, console=False, inspect_arguments=False)
    tracer = trace.get_tracer("bench")
    native_read("logfire span", logfire.span("s"))
    manual_span("manual span with logfire's processors", tracer)
    reader = ddtrace_reader()
    assert reader is not None
    with dd_tracer.trace("s"):
        # Called from Rust and its IDs taken, as an event does.
        per_read = native._context_native_bench(reader, READS)[1]
    rows.append(("ddtrace span, ddtrace source", "Span", "python", round(per_read)))
    print(platform.platform(), platform.python_version())
    for row in rows:
        print(" | ".join(map(str, row)))


if __name__ == "__main__":
    main()
