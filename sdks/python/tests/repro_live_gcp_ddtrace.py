"""gcp.instrument() under a real ddtrace-run.

Manual script (not collected by pytest). From sdks/python:

    uv run --with ddtrace ddtrace-run python tests/repro_live_gcp_ddtrace.py

ddtrace patches grpc itself, so Struct must leave Google's gRPC clients to it:
gcp.instrument() returns False with one INFO line, the real Cloud Monitoring
client still works against a local TLS fake, the service receives ddtrace's
trace headers and at most one ``traceparent``, and Struct exports no gRPC span.
Every check prints PASS/FAIL; the process exits non-zero on any FAIL.
"""

from __future__ import annotations

import asyncio
import logging
import sys
from pathlib import Path
from typing import Any, Sequence

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from opentelemetry import trace  # noqa: E402
from opentelemetry.sdk.trace.export import SpanExportResult  # noqa: E402

from struct_sdk import core, gcp  # noqa: E402
from struct_sdk.core import StructSDK  # noqa: E402
from tests.test_gcp import _FakeMonitoring, _list_time_series, _self_signed_localhost  # noqa: E402

failures: list[str] = []


def check(name: str, ok: bool, detail: Any = "") -> None:
    print(f"{'PASS' if ok else 'FAIL'}: {name}{'' if ok else f' -> {detail}'}", flush=True)
    if not ok:
        failures.append(name)


def main() -> int:
    check("running under ddtrace-run", "ddtrace.bootstrap.sitecustomize" in sys.modules)
    exported: list[Any] = []

    def capture(self: Any, spans: Sequence[Any], *args: Any, **kwargs: Any) -> SpanExportResult:
        exported.extend(spans)
        return SpanExportResult.SUCCESS

    core.OTLPSpanExporter.export = capture  # type: ignore[method-assign]
    records: list[logging.LogRecord] = []

    class Capture(logging.Handler):
        def emit(self, record: logging.LogRecord) -> None:
            records.append(record)

    sdk_logger = logging.getLogger("struct_sdk")
    sdk_logger.addHandler(Capture())
    sdk_logger.setLevel(logging.DEBUG)

    sdk = StructSDK()
    sdk.init(ingest_key="pk-local", service_name="monitor-worker", endpoint="http://127.0.0.1:9")
    check("gcp.instrument() steps aside", gcp.instrument() is False)
    notes = [r.getMessage() for r in records if r.name == "struct_sdk.gcp" and r.levelno >= logging.INFO]
    check(
        "one INFO says why",
        notes == [
            "Struct left Google Cloud gRPC clients to Datadog ddtrace, which instruments grpc, "
            "to avoid duplicate spans and conflicting trace headers."
        ],
        notes,
    )

    fake = _FakeMonitoring(*_self_signed_localhost())
    try:
        with trace.get_tracer("monitor.app").start_as_current_span("evaluate-monitor"):
            result = _list_time_series(fake.client())

        async def async_call() -> int:
            pager = await fake.async_client().list_time_series(
                request={"name": "projects/acme-prod", "filter": "x", "interval": {"end_time": {"seconds": 1}}}
            )
            return len([s async for s in pager])

        async_result = asyncio.run(async_call())
    finally:
        fake.stop()
    check("sync call result unchanged", result == ["custom.googleapis.com/queue_depth"], result)
    check("async call result unchanged", async_result == 1, async_result)
    for index, received in enumerate(fake.raw_metadata):
        keys = [key for key, _ in received]
        check(f"call {index}: ddtrace's headers reached the service", "x-datadog-trace-id" in keys, keys)
        check(f"call {index}: at most one traceparent", keys.count("traceparent") <= 1, keys)
    sdk._shutdown()
    grpc_spans = [s for s in exported if (s.attributes or {}).get("rpc.system") == "grpc"]
    check("Struct exported no gRPC span", grpc_spans == [], [s.name for s in grpc_spans])
    # struct.init() itself warns, by design, that full-app mode leaves AI
    # libraries to ddtrace; this lane checks the Google Cloud helper.
    warnings = [r.getMessage() for r in records if r.levelno >= logging.WARNING and r.name == "struct_sdk.gcp"]
    check("no WARNING from struct_sdk.gcp", warnings == [], warnings)
    return 1 if failures else 0


if __name__ == "__main__":
    raise SystemExit(main())
