"""A request's finished spans wait for upload as encoded bytes, and Struct gets what an upload of
the spans themselves would send: late spans, failed steps, changes by the app's own span
processors, redaction, flush, shutdown and fork included.

Needs the compiled struct-sdk-native module. CI's native job sets
STRUCT_SDK_NATIVE_REQUIRE_ADAPTER, where a skip would hide a failure.
"""

from __future__ import annotations

import builtins
import copy
import gc
import os
import subprocess
import sys
import textwrap
import threading
import weakref
from collections import deque
from typing import Any, Callable, Iterator

import pytest
from opentelemetry import trace
from opentelemetry.context import Context
from opentelemetry.proto.collector.trace.v1.trace_service_pb2 import ExportTraceServiceRequest
from opentelemetry.sdk.resources import Resource
from opentelemetry.sdk.trace import ReadableSpan, SpanProcessor, TracerProvider
from opentelemetry.trace import SpanContext, SpanKind, TraceFlags

from struct_sdk import core
from struct_sdk._auto import _HostAttachedSpanProcessor

from ._loopback import LoopbackServer

try:
    from struct_sdk_native._native import WaitingSpans
except ImportError:
    if os.environ.get("STRUCT_SDK_NATIVE_REQUIRE_ADAPTER") == "1":
        raise
    pytest.skip("needs the compiled struct-sdk-native module", allow_module_level=True)

pytestmark = pytest.mark.usefixtures("real_otlp_export")


def _nothing(span: Any) -> None:
    pass


class _Calls(SpanProcessor):
    """A span processor of the app's."""

    def __init__(self, on_end: Callable[[Any], None]) -> None:
        self._on_end = on_end

    def on_end(self, span: ReadableSpan) -> None:
        self._on_end(span)


class _App:
    """Struct's span processor between two of the app's, sending to a loopback receiver. It uploads
    when asked, or once 100 spans wait. `ended` holds each span as it was when Struct got it."""

    def __init__(
        self, before: Callable[[Any], None] = _nothing, after: Callable[[Any], None] = _nothing, *, host: bool = False
    ) -> None:
        self.server = LoopbackServer()
        self.ended: list[ReadableSpan] = []
        self.exporter = core._StructSpanExporter(endpoint=f"{self.server.url}/v1/traces")
        self.processor = core._StructBatchSpanProcessor(
            self.exporter, max_export_batch_size=100, schedule_delay_millis=60_000
        )
        resource = Resource({"service.name": "checkout"})
        if host:
            self.provider = TracerProvider(resource=resource, shutdown_on_exit=False)
            sender: SpanProcessor = _HostAttachedSpanProcessor(self.processor, 5, exports=True)
        else:
            self.provider = TracerProvider(
                resource=resource, active_span_processor=core._FaultIsolatedSpanProcessors(), shutdown_on_exit=False
            )
            sender = self.processor
        capture = _Calls(lambda span: self.ended.append(copy.copy(span)))
        for processor in (_Calls(before), sender, _Calls(after), capture):
            self.provider.add_span_processor(processor)
        self.tracer = self.provider.get_tracer("app", "1.0")

    def warm(self) -> "_App":
        """Upload once. The spans that end from then on are encoded while they wait."""
        self.tracer.start_span("first").end()
        assert self.processor.force_flush()
        assert self.sent_names() == ["first"]
        self.ended.clear()
        self.server.clear()
        return self

    def serve(self, name: str, *steps: str, fails: bool = False) -> Any:
        caller = SpanContext(len(self.ended) + 1, 7, is_remote=True, trace_flags=TraceFlags(1))
        context = trace.set_span_in_context(trace.NonRecordingSpan(caller))
        attributes = {"http.method": "GET", "user.token": "t"}
        with self.tracer.start_as_current_span(name, context, SpanKind.SERVER, attributes) as span:
            for step in steps:
                try:
                    with self.tracer.start_as_current_span(step, attributes={"rows": 3}) as child:
                        child.add_event("read", {"card.token": "c", "ms": 1.5})
                        if fails:
                            raise ValueError(f"{step} failed")
                except ValueError:
                    pass
        return span

    def waiting(self) -> list[str]:
        """What each queue entry holds, oldest first: a span's name, or that it is bytes."""
        queue = self.processor._batch_processor._queue
        spans = [getattr(entry, "span", entry) for entry in reversed(queue)]
        return ["bytes" if span is None else span.name for span in spans]

    def sent(self) -> list[Any]:
        return [item for _, body in self.server.bodies for item in _spans(ExportTraceServiceRequest.FromString(body))]

    def sent_names(self) -> list[str]:
        return [span.name for _, _, span in self.sent()]


@pytest.fixture()
def make_app() -> Iterator[Callable[..., _App]]:
    apps: list[_App] = []

    def make(*args: Any, **kwargs: Any) -> _App:
        apps.append(_App(*args, **kwargs))
        return apps[-1]

    core._set_export_identity()
    core._set_redaction([])
    yield make
    core._set_redaction([])
    for app in apps:
        app.provider.shutdown()
        app.server.close()


def _spans(message: Any) -> list[Any]:
    return [(r.resource, s.scope, span) for r in message.resource_spans for s in r.scope_spans for span in s.spans]


def _as_spans(spans: list[ReadableSpan]) -> list[Any]:
    """What an upload of the spans themselves sends."""
    assert core._encode_spans is not None
    return _spans(core._encode_spans(core._span_views(spans)))


def test_every_span_arrives_as_it_ended(make_app: Any) -> None:
    app = make_app().warm()
    app.serve("GET /plain")
    request = app.serve("GET /steps", "query", "render")
    app.serve("GET /fails", "query", fails=True)
    # Work that goes on after its request: a background task, and a thread of its own.
    after_request = trace.set_span_in_context(request)
    with app.tracer.start_as_current_span("background task", after_request):
        app.tracer.start_span("query").end()
    thread = threading.Thread(target=lambda: app.tracer.start_span("thread", after_request).end())
    thread.start()
    thread.join()
    app.serve("GET /last", "query")
    assert app.waiting() == ["bytes"] * 8 + ["thread", "bytes", "GET /last"]

    assert app.processor.force_flush()
    assert app.waiting() == []
    assert app.sent() == _as_spans(app.ended)
    assert len(app.sent()) == 11 and len(app.server.bodies) == 1


def test_a_redacted_value_never_leaves(make_app: Any) -> None:
    core._set_redaction(["*.token"])
    app = make_app().warm()
    app.serve("GET /", "query")
    app.serve("GET /", "query")
    assert app.waiting() == ["bytes"] * 3 + ["GET /"]
    assert app.processor.force_flush()
    assert app.sent() == _as_spans(app.ended)
    [body] = [body for _, body in app.server.bodies]
    values = {a.value.string_value for _, _, span in app.sent() for a in span.attributes if a.key == "user.token"}
    assert values == {"[REDACTED]"} and body.count(b"card.token") == 2


@pytest.mark.parametrize("host", [False, True], ids=["struct", "app"])
def test_a_change_by_a_processor_that_runs_after_structs_arrives(make_app: Any, host: bool) -> None:
    """With Struct's own tracer provider, an app's processors always run after Struct's."""

    def scrub(span: Any) -> None:
        span._attributes = {**span._attributes, "user.token": "scrubbed", "rows": 0}

    app = make_app(after=scrub, host=host).warm()
    for _ in range(3):
        app.serve("GET /", "query")
    assert app.waiting() == ["bytes"] * 5 + ["GET /"]
    assert app.processor.force_flush()
    assert app.sent() == _as_spans(app.ended)
    for _, _, span in app.sent():
        attributes = {a.key: a.value for a in span.attributes}
        assert attributes["user.token"].string_value == "scrubbed" and attributes["rows"].int_value == 0


@pytest.mark.parametrize("host", [False, True], ids=["struct", "app"])
def test_a_later_processor_can_end_an_independent_root_before_scrubbing(make_app: Any, host: bool) -> None:
    def scrub(span: Any) -> None:
        if span.name == "outer":
            app.tracer.start_span("nested", context=Context()).end()
            span._attributes = {"user.token": "scrubbed"}

    app = make_app(after=scrub, host=host).warm()
    app.serve("outer", "query")
    assert app.waiting() == ["bytes", "outer", "nested"]
    assert app.processor.force_flush()
    assert app.sent_names() == ["query", "outer", "nested"]
    _, _, outer = app.sent()[1]
    assert [(a.key, a.value.string_value) for a in outer.attributes] == [("user.token", "scrubbed")]


class _Route(str):
    """A value only Python can encode."""


def test_a_span_the_encoder_refuses_arrives_with_the_encoded_ones(make_app: Any) -> None:
    def add_route(span: Any) -> None:
        if span.name == "odd":
            span._attributes = {**span._attributes, "route": _Route("/items")}

    app = make_app(before=add_route).warm()
    app.serve("GET /", "query", "odd")
    app.serve("GET /", "odd", "query")
    assert app.waiting() == ["bytes", "odd", "bytes", "odd", "bytes", "GET /"]
    assert app.processor.force_flush()
    assert len(app.server.bodies) == 1
    assert app.sent() == _as_spans(app.ended)


@pytest.mark.parametrize("evict", [False, True], ids=["flush", "evict"])
def test_a_processor_cannot_leave_a_cycle_after_the_queue_drops_a_span(make_app: Any, evict: bool) -> None:
    originals: list[weakref.ReferenceType[Any]] = []

    def cycle(span: Any) -> None:
        if span.name != "first":
            originals.append(weakref.ref(span))
            span._attributes = {"entry": batch._queue[0]}

    app = make_app(after=cycle).warm()
    batch = app.processor._batch_processor
    if evict:
        batch._queue = deque(maxlen=4)
    for _ in range(3):
        for i in range(12):
            app.tracer.start_span(str(i)).end()
        app.ended.clear()
        gc.collect()
        assert sum(ref() is not None for ref in originals) == (4 if evict else 12)
        assert app.processor.force_flush()
        assert app.sent_names() == [str(i) for i in range(8 if evict else 0, 12)]
        app.server.clear()
        gc.collect()
        assert not any(ref() is not None for ref in originals)


@pytest.mark.parametrize("fail_on_extra_call", [False, True])
def test_fallback_groups_custom_resources_only_once(make_app: Any, fail_on_extra_call: bool) -> None:
    class Counted(Resource):
        calls = 0
        limit: int | None = None

        def __hash__(self) -> int:
            Counted.calls += 1
            if Counted.limit is not None and Counted.calls > Counted.limit:
                raise RuntimeError("resource grouped twice")
            return super().__hash__()

    resource = Counted({"service.name": "other", **core._export_identity})

    def customize(span: Any) -> None:
        if span.name == "custom":
            span._resource = resource

    app = make_app(before=customize).warm()
    app.serve("checkout", "query", "custom")
    app.provider.get_tracer("other").start_span("task").end()
    app.serve("last", "read")
    assert app.waiting() == ["bytes", "custom", "bytes", "bytes", "bytes", "last"]
    core._with_identity.cache_clear()
    Counted.calls = 0
    assert app.exporter.export(app.ended).name == "SUCCESS"
    expected = app.sent()
    app.server.clear()
    assert Counted.calls > 0
    expected_calls = Counted.calls
    if fail_on_extra_call:
        Counted.limit = expected_calls
    Counted.calls = 0
    core._with_identity.cache_clear()
    assert app.processor.force_flush()
    assert Counted.calls == expected_calls
    assert app.sent() == expected
    assert app.sent_names() == ["query", "checkout", "read", "last", "task", "custom"]


@pytest.mark.parametrize("fault", ["missing", "duplicate"])
def test_fallback_never_sends_an_unrestored_placeholder(
    make_app: Any, monkeypatch: pytest.MonkeyPatch, fault: str
) -> None:
    app = make_app().warm()
    app.serve("checkout", "query")
    assert app.waiting() == ["bytes", "checkout"]
    encode = core._encode_spans

    def broken(views: Any) -> Any:
        assert encode is not None
        request = encode(views)
        spans = request.resource_spans[0].scope_spans[0].spans
        if fault == "missing":
            spans[0].name = ""
        else:
            spans.append(spans[0])
        return request

    core._set_redaction(["*.token"])
    monkeypatch.setattr(core, "_encode_spans", broken)
    assert app.processor.force_flush()
    assert not app.server.bodies


@pytest.mark.parametrize("failure", ["encoder", "redaction"])
def test_fallback_keeps_the_encoded_spans_in_place(make_app: Any, monkeypatch: pytest.MonkeyPatch, failure: str) -> None:
    app = make_app().warm()
    app.serve("GET /", "query")
    app.provider.get_tracer("other").start_span("task").end()
    app.serve("GET /", "read")
    assert app.waiting() == ["bytes"] * 4 + ["GET /"]
    if failure == "encoder":
        def broken(*args: Any, **kwargs: Any) -> bytes:
            raise ValueError("cannot encode")

        monkeypatch.setattr(core, "_native_encoders", (broken, broken))
    else:
        core._set_redaction(["*.token"])
    assert app.processor.force_flush()
    assert app.sent() == _as_spans(app.ended)


class _HostSpan:
    """A span another processor hands on in a class of its own."""

    def __init__(self, span: ReadableSpan) -> None:
        self._wrapped = span

    def __getattr__(self, name: str) -> Any:
        return getattr(self._wrapped, name)


@pytest.mark.parametrize("warm", [False, True], ids=["first upload", "later upload"])
def test_a_span_of_another_class_arrives(make_app: Any, warm: bool) -> None:
    app = make_app()
    if warm:
        app.warm()
    app.serve("GET /", "query")
    app.processor.on_end(_HostSpan(app.ended[-1]))
    assert app.processor.force_flush()
    assert app.sent_names() == ["query", "GET /", "GET /"]


def test_shutdown_sends_what_waits(make_app: Any) -> None:
    app = make_app().warm()
    app.serve("GET /", "query")
    app.tracer.start_span("still open")
    app.provider.shutdown()
    assert app.sent_names() == ["query", "GET /"]


def test_the_worker_uploads_and_the_request_only_encodes(make_app: Any) -> None:
    app = make_app().warm()
    threads: list[str] = []
    done = threading.Event()
    export = app.exporter._client.export

    def recorded(data: bytes) -> Any:
        threads.append(threading.current_thread().name)
        try:
            return export(data)
        finally:
            done.set()

    app.exporter._client.export = recorded
    for _ in range(50):
        app.serve("GET /", "query")
    assert done.wait(10)
    assert app.processor.force_flush()
    assert threads[0] == app.processor._batch_processor._worker_thread.name != threading.current_thread().name
    assert app.sent() == _as_spans(app.ended)


def test_encoding_while_spans_wait_imports_nothing(make_app: Any, monkeypatch: pytest.MonkeyPatch) -> None:
    """A Temporal workflow's sandbox refuses imports in the app's calls."""
    app = make_app().warm()
    app.serve("GET /", "query")

    def refuse(name: str, *args: Any, **kwargs: Any) -> Any:
        raise AssertionError(f"import in the app's call: {name}")

    with monkeypatch.context() as patch:
        patch.setattr(builtins, "__import__", refuse)
        app.serve("GET /", "query")
    assert app.waiting() == ["bytes"] * 3 + ["GET /"]


@pytest.mark.parametrize("older", ["module", "exporter"])
def test_without_support_for_waiting_spans_the_queue_holds_the_spans(
    make_app: Any, monkeypatch: pytest.MonkeyPatch, older: str
) -> None:
    core._native_otlp_encoders()
    app = make_app()
    if older == "module":
        monkeypatch.setattr(core, "_native_waiting_spans", None)
    else:
        app.exporter.__dict__["_struct_sends_encoded"] = False
    app.warm()
    app.serve("GET /", "query")
    assert all(isinstance(entry, ReadableSpan) for entry in app.processor._batch_processor._queue)
    assert app.processor.force_flush()
    assert app.sent() == _as_spans(app.ended)


@pytest.mark.parametrize("fault", ["queue", "entry"])
def test_a_failure_to_make_an_entry_queues_the_span(make_app: Any, monkeypatch: pytest.MonkeyPatch, fault: str) -> None:
    class Broken:
        def add(self, *_args: Any, **_kwargs: Any) -> Any:
            raise MemoryError

    core._native_otlp_encoders()
    if fault == "queue":
        monkeypatch.setattr(core, "_native_waiting_spans", Broken().add)
    app = make_app().warm()
    if fault == "entry":
        app.exporter.waiting_spans = Broken()
    app.serve("GET /", "query")
    assert app.waiting() == ["query", "GET /"]
    assert app.processor.force_flush()
    assert app.sent() == _as_spans(app.ended)


@pytest.mark.skipif(not hasattr(os, "fork"), reason="needs os.fork")
def test_a_forked_child_sends_its_own_spans_and_the_parent_the_rest() -> None:
    server = LoopbackServer()
    script = textwrap.dedent("""
        import os, sys, time
        from opentelemetry.context import Context
        from opentelemetry.sdk.trace import TracerProvider
        from struct_sdk.core import _StructBatchSpanProcessor, _StructSpanExporter

        exporter = _StructSpanExporter(endpoint=sys.argv[1] + "/v1/traces")
        processor = _StructBatchSpanProcessor(exporter, schedule_delay_millis=60_000, max_export_batch_size=100)
        provider = TracerProvider(shutdown_on_exit=False)
        provider.add_span_processor(processor)
        tracer = provider.get_tracer("app")

        def serve(name):
            with tracer.start_as_current_span(name, Context()):
                tracer.start_span(name + " step").end()

        serve("first")
        assert processor.force_flush() and exporter.waiting_spans is not None
        serve("parent 1")
        with tracer.start_as_current_span("parent 2"):
            tracer.start_span("parent 2 step").end()
            pid = os.fork()
            if pid == 0:
                serve("child 1")
                serve("child 2")
                held = [entry.span is None for entry in processor._batch_processor._queue]
                assert held == [False, True, True, True], held
                assert processor.force_flush()
                os._exit(0)
        deadline = time.monotonic() + 30
        done, status = 0, 0
        while not done and time.monotonic() < deadline:
            done, status = os.waitpid(pid, os.WNOHANG)
            time.sleep(0.02)
        if not done:
            os.kill(pid, 9)
            os.waitpid(pid, 0)
            sys.exit("the child hung")
        assert processor.force_flush()
        sys.exit(os.waitstatus_to_exitcode(status))
    """)
    try:
        run = subprocess.run(
            [sys.executable, "-W", "ignore", "-c", script, server.url], capture_output=True, text=True, timeout=90
        )
        assert run.returncode == 0, run.stderr
        uploads = [ExportTraceServiceRequest.FromString(body) for _, body in server.bodies]
        sent = [[span.name for _, _, span in _spans(upload)] for upload in uploads]
    finally:
        server.close()
    assert sent == [
        ["first step", "first"],
        ["child 1 step", "child 1", "child 2 step", "child 2"],
        ["parent 1 step", "parent 1", "parent 2 step", "parent 2"],
    ]


def test_the_module_under_test_has_the_class() -> None:
    assert WaitingSpans is not None
