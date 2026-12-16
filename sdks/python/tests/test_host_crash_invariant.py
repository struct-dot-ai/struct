"""HOST-CRASH-ON-SUCCESS invariant — the generic guarantee (Python analog).

Python twin of ``sdks/node/test/fault-isolation/
host-crash-invariant.test.ts``.

The SDK's #1 rule: instrumentation must NEVER turn a successful host call into an
exception. If the customer's provider/framework call (or the iterator / context
manager / return value it produces) would have succeeded WITHOUT our SDK, it must
still succeed WITH it — same return value, same yielded items. Telemetry may
silently degrade; it may never raise into the host's call path.

Unlike the per-helper fault tests in ``test_fault_isolation.py`` (which make OUR
telemetry helpers throw via monkeypatch), this suite drives every WRAPPED HOST
SURFACE with a maximally HOSTILE but host-VALID object — throwing property
getters, un-serializable values — the shapes a real provider proxy / lazy field
can take. The hostile object still satisfies the host's own contract (so the
HOST itself accepts it and iterates/returns fine), so any failure here is OURS.

Each surface asserts: (1) the customer's call / context-manager exit / return
value does NOT raise, and (2) the host's value / yielded items are returned
UNCHANGED.

Why throwing GETTERS (not ``AttributeError``): ``getattr(o, k, default)`` and
``hasattr(o, k)`` swallow ONLY ``AttributeError``. A getter raising
``RuntimeError``/``ValueError``/etc. still escapes — so it is exactly the shape
that finds an unguarded read. Every fixture below therefore raises
``RuntimeError`` from its getters.

LOAD-BEARING EVIDENCE: each test names, in its docstring, the exact guard in the
SDK source whose removal turns the test RED. Verified by mutation during
authoring (revert after) — recorded in the PR notes, not left applied.
"""

from __future__ import annotations

import threading
import uuid
from typing import Any

import pytest

import struct_sdk.anthropic as anthropic_mod
import struct_sdk.openai as openai_mod
from struct_sdk.core import ContentCaptureMode, StructSDK, _patched_integrations
import struct_sdk.core as core
from tests.mock_anthropic import _MockUsage


# ---------------------------------------------------------------------------
# Hostile-object toolkit (Python analog of the TS harness helpers)
# ---------------------------------------------------------------------------


def _raising_property(name: str) -> property:
    """A read-only ``@property`` that raises ``RuntimeError`` when read.

    Models a provider proxy / lazy field whose getter raises something OTHER
    than ``AttributeError`` — so ``getattr(o, k, default)`` / ``hasattr(o, k)``
    do NOT swallow it.
    """

    def getter(self: Any) -> Any:
        raise RuntimeError(f"hostile getter: {name}")

    return property(getter)


def _hostile_obj(keys: list[str], **instance_attrs: Any) -> Any:
    """Build a fresh object whose every key in ``keys`` raises when READ.

    ``instance_attrs`` become ordinary (non-throwing) instance attributes, so a
    field can be made *eager and valid* (e.g. a real ``usage``) while its
    siblings stay hostile — modeling a partially-lazy provider object.
    """
    ns = {k: _raising_property(k) for k in keys}

    def __init__(self: Any) -> None:
        for attr, value in instance_attrs.items():
            object.__setattr__(self, attr, value)

    ns["__init__"] = __init__
    return type("HostileObject", (), ns)()


# Fields the Anthropic response reader (`_set_response_attrs`) probes.
_ANTHROPIC_RESPONSE_FIELDS = ["usage", "content", "stop_reason", "id", "model", "role", "type"]
# Fields the OpenAI response reader probes.
_OPENAI_RESPONSE_FIELDS = ["usage", "model", "id", "output", "status", "incomplete_details"]


def _hostile_event_stream(events: list[Any], throwing_keys: list[str]) -> Any:
    """A raw stream object that iterates cleanly (yielding ``events`` unchanged)
    but whose telemetry-relevant field getters raise — the Python analog of the
    TS ``hostileEventStream``. The HOST iterates it fine; only OUR field reads
    (``hasattr(stream, "usage")`` in ``_set_response_attrs``) would fault.
    """
    ns = {k: _raising_property(k) for k in throwing_keys}

    def __init__(self: Any) -> None:
        object.__setattr__(self, "_events", list(events))

    def __iter__(self: Any) -> Any:
        return iter(object.__getattribute__(self, "_events"))

    ns["__init__"] = __init__
    ns["__iter__"] = __iter__
    return type("HostileEventStream", (), ns)()


def _hostile_stream_manager(events: list[Any]) -> Any:
    """A sync stream context-manager whose ``get_final_message()`` returns a
    message with throwing field getters — the accessor ``_finish_stream_span``
    probes on block exit. Iterates its events cleanly.
    """
    final_message = _hostile_obj(_ANTHROPIC_RESPONSE_FIELDS)

    class _HostileStream:
        def __iter__(self) -> Any:
            return iter(events)

        def get_final_message(self) -> Any:
            return final_message

    class _HostileStreamManager:
        def __init__(self) -> None:
            self._stream = _HostileStream()

        def __enter__(self) -> Any:
            return self._stream

        def __exit__(self, *exc: Any) -> bool:
            return False

    return _HostileStreamManager()


# ---------------------------------------------------------------------------
# Harness
# ---------------------------------------------------------------------------


_OTEL_WORKER_PREFIXES = ("OtelBatchSpanRecordProcessor", "OtelBatchLogRecordProcessor")


def _otel_worker_threads() -> set[threading.Thread]:
    return {
        t
        for t in threading.enumerate()
        if t.is_alive() and t.name.startswith(_OTEL_WORKER_PREFIXES)
    }


@pytest.fixture(scope="module", autouse=True)
def _otel_worker_baseline() -> Any:
    """Batch-worker threads alive BEFORE this module ran (other modules'
    business); the leak test at the end of the file asserts this module
    added none."""
    return _otel_worker_threads()


@pytest.fixture(autouse=True)
def _reset_first_failure() -> Any:
    core._first_failure_logged.clear()
    yield
    core._first_failure_logged.clear()


def _build_sdk() -> StructSDK:
    """A real, initialised SDK (SPAN_AND_EVENT so every content read path fires).

    The OTLP exporter is lazy on the network, so init() and span emission never
    touch it synchronously — these tests assert on RETURN VALUES, not spans.
    """
    _patched_integrations.clear()
    sdk = StructSDK()
    sdk.init(
        ingest_key="pk-test",
        service_name="host-crash-invariant",
        endpoint="http://localhost:4318",
        content_capture=ContentCaptureMode.SPAN_AND_EVENT,
    )
    return sdk


def _drain(iterable: Any) -> list[Any]:
    return list(iterable)


# ---------------------------------------------------------------------------
# Anthropic — messages.create() (non-stream)
# ---------------------------------------------------------------------------


_PROVIDER_WRAP_PARAMS = [
    pytest.param(
        lambda sdk, original, is_async: anthropic_mod._wrap_create(
            original, sdk.get_tracer("t"), sdk, None, is_async=is_async
        ),
        {"model": "m", "messages": [{"role": "user", "content": "hi"}]},
        id="anthropic",
    ),
    pytest.param(
        lambda sdk, original, is_async: openai_mod._wrap_create(
            original, sdk.get_tracer("t"), sdk, None, is_async=is_async
        ),
        {"model": "m", "input": "hi"},
        id="openai",
    ),
]


def test_anthropic_create_nonstream_hostile_response_returns_same_object() -> None:
    """A response whose ``content``/``model``/``stop_reason``/``id`` getters raise
    (while ``usage`` is eager+valid) must still resolve to the SAME response.

    Drives the read PAST the usage block: after the eager usage attrs are set,
    ``_set_response_attrs`` does ``hasattr(response, "model")`` → the hostile
    getter raises ``RuntimeError`` (not ``AttributeError``, so ``hasattr`` does
    NOT swallow it).

    GUARD: ``anthropic.py`` — ``_safe(lambda: _set_response_attrs(...),
    site="anthropic.create.set_response_attrs")`` in ``_create_common``.
    MUTATION (RED): replace that ``_safe(...)`` with a bare
    ``_set_response_attrs(...)`` — the hostile ``model`` getter then escapes
    ``gen.send(result)`` and re-raises out of the wrapper into the caller.
    """
    sdk = _build_sdk()
    hostile = _hostile_obj(
        ["content", "stop_reason", "id", "model", "role", "type"],
        usage=_MockUsage(input_tokens=11, output_tokens=22),
    )
    original = lambda **kwargs: hostile  # noqa: E731
    wrapped = anthropic_mod._wrap_create(
        original, sdk.get_tracer("struct-sdk-anthropic"),
        sdk, sdk.get_logger("struct-sdk-anthropic"), is_async=False,
    )

    out = wrapped(model="m", messages=[{"role": "user", "content": "hi"}])

    assert out is hostile  # identity preserved, no exception


@pytest.mark.asyncio()
async def test_anthropic_create_async_hostile_response_returns_same_object() -> None:
    """Async twin: the awaited create() must resolve to the SAME hostile response.

    GUARD: same ``_safe`` as the sync case, reached via the async wrapper's
    ``gen.send(result)``.
    """
    sdk = _build_sdk()
    hostile = _hostile_obj(_ANTHROPIC_RESPONSE_FIELDS)

    async def original(**kwargs: Any) -> Any:
        return hostile

    wrapped = anthropic_mod._wrap_create(
        original, sdk.get_tracer("struct-sdk-anthropic"),
        sdk, sdk.get_logger("struct-sdk-anthropic"), is_async=True,
    )

    out = await wrapped(model="m", messages=[{"role": "user", "content": "hi"}])

    assert out is hostile


# ---------------------------------------------------------------------------
# Anthropic — messages.create(stream=True)
# ---------------------------------------------------------------------------


def test_anthropic_create_stream_hostile_stream_yields_unchanged() -> None:
    """create(stream=True): a raw stream whose field getters raise but which
    iterates cleanly must be returned AS-IS and yield the SAME items.

    Python's Anthropic integration (unlike the TS ``instrumentRawStream``) never
    wraps or consumes the create() stream — it only calls ``_set_response_attrs``
    on the returned object, which begins with ``hasattr(response, "usage")``. Our
    hostile ``usage`` getter fires there. So:
      * "no exception" is LOAD-BEARING on the create ``_safe`` (same guard as the
        non-stream case — the ``hasattr`` read escapes it if removed);
      * "items unchanged" is safe-by-construction (we never touch the iterator).

    MUTATION (RED): strip ``_safe`` around ``_set_response_attrs`` — the hostile
    ``usage`` getter then escapes ``gen.send(result)`` into the caller.
    """
    sdk = _build_sdk()
    ev1, ev2 = object(), object()
    hostile_stream = _hostile_event_stream([ev1, ev2], _ANTHROPIC_RESPONSE_FIELDS)
    original = lambda **kwargs: hostile_stream  # noqa: E731
    wrapped = anthropic_mod._wrap_create(
        original, sdk.get_tracer("struct-sdk-anthropic"),
        sdk, sdk.get_logger("struct-sdk-anthropic"), is_async=False,
    )

    returned = wrapped(model="m", messages=[{"role": "user", "content": "hi"}], stream=True)

    assert returned is hostile_stream  # observe-don't-replace
    assert _drain(returned) == [ev1, ev2]  # hostile events delivered unchanged


# ---------------------------------------------------------------------------
# Anthropic — messages.stream() context manager
# ---------------------------------------------------------------------------


def test_anthropic_messages_stream_hostile_final_message_iterates() -> None:
    """messages.stream(): a manager whose ``get_final_message()`` returns a
    message with throwing field getters must still let the customer's ``with``
    block complete and yield its events unchanged.

    On block exit ``_finish_stream_span`` calls ``_set_response_attrs`` on that
    hostile final message; ``hasattr(final_msg, "usage")`` raises ``RuntimeError``.

    GUARD: ``anthropic.py`` — ``_safe(body, site="anthropic.stream.finish")`` in
    ``_finish_stream_span``.
    MUTATION (RED): replace ``_safe(body, ...)`` with a bare ``body()`` — the
    hostile ``usage`` getter then escapes ``__exit__`` and raises out of the
    customer's ``with`` block.
    """
    sdk = _build_sdk()
    ev1, ev2 = object(), object()
    manager = _hostile_stream_manager([ev1, ev2])
    original = lambda **kwargs: manager  # noqa: E731
    wrapped = anthropic_mod._wrap_stream(
        original, sdk.get_tracer("struct-sdk-anthropic"),
        sdk, sdk.get_logger("struct-sdk-anthropic"), is_async=False,
    )

    traced = wrapped(model="m", messages=[{"role": "user", "content": "hi"}])
    with traced as stream:  # must NOT raise on enter, iterate, or (crucially) exit
        items = _drain(stream)

    assert items == [ev1, ev2]  # host events delivered unchanged


# ---------------------------------------------------------------------------
# OpenAI — responses.create() (non-stream)
# ---------------------------------------------------------------------------


def test_openai_create_nonstream_hostile_response_returns_same_object() -> None:
    """A Responses object whose ``usage``/``model``/``id``/``output``/``status``/
    ``incomplete_details`` getters raise must still resolve to the SAME response.

    ``_set_response_attrs`` opens with ``getattr(response, "usage", None)`` — the
    hostile getter raises ``RuntimeError`` (which ``getattr(..., default)`` does
    NOT swallow, only ``AttributeError``).

    GUARD: ``openai.py`` — ``_safe(lambda: _set_response_attrs(...),
    site="openai.create.set_response_attrs")`` in ``_create_common``.
    MUTATION (RED): replace that ``_safe(...)`` with a bare
    ``_set_response_attrs(...)`` — the hostile ``usage`` getter then escapes into
    the caller.
    """
    sdk = _build_sdk()
    hostile = _hostile_obj(_OPENAI_RESPONSE_FIELDS)
    original = lambda **kwargs: hostile  # noqa: E731
    wrapped = openai_mod._wrap_create(
        original, sdk.get_tracer("struct-sdk-openai"),
        sdk, sdk.get_logger("struct-sdk-openai"), is_async=False,
    )

    out = wrapped(model="m", input="hi")

    assert out is hostile


# ---------------------------------------------------------------------------
# OpenAI — responses.create(stream=True)
# ---------------------------------------------------------------------------


def test_openai_create_stream_passthrough_unchanged() -> None:
    """create(stream=True) with a result that is not an ``openai.Stream``:
    only real Streams are wrapped (``_hand_off_stream``), so a hostile
    stream-like object is returned untouched, yields its items unchanged, and
    no response attribute is ever read from it.

    NOT LOAD-BEARING (safe-by-construction / observe-don't-replace): there is no
    read path to fault, so this passes even with every guard removed. Included to
    pin the passthrough contract. Real-stream fault isolation lives in
    ``test_openai_streaming.py``.
    """
    sdk = _build_sdk()
    ev1, ev2 = object(), object()
    hostile_stream = _hostile_event_stream([ev1, ev2], _OPENAI_RESPONSE_FIELDS)
    original = lambda **kwargs: hostile_stream  # noqa: E731
    wrapped = openai_mod._wrap_create(
        original, sdk.get_tracer("struct-sdk-openai"),
        sdk, sdk.get_logger("struct-sdk-openai"), is_async=False,
    )

    returned = wrapped(model="m", input="hi", stream=True)

    assert returned is hostile_stream
    assert _drain(returned) == [ev1, ev2]


# ---------------------------------------------------------------------------
# LangChain — CallbackManager.configure wrapper
# ---------------------------------------------------------------------------


@pytest.mark.parametrize("make_wrapped,call_kwargs", _PROVIDER_WRAP_PARAMS)
def test_create_hostile_span_processor_on_end_returns_result(
    make_wrapped: Any, call_kwargs: dict
) -> None:
    """A customer-added SpanProcessor whose ``on_end`` raises must not replace
    the host's successful result — for EVERY provider emitter (parametrized so
    the shared invariant cannot drift between them). ``add_span_processor`` is
    public, encouraged API — a broken processor is host-controllable code on
    the exact path where the SDK ends the chat span.

    GUARD: ``guarded_client_span`` finalizes via ``_safe`` (explicit
    ``start_span`` + guarded ``end``), NOT ``start_as_current_span``'s exit.
    """
    from opentelemetry.sdk.trace import SpanProcessor

    sdk = _build_sdk()

    class _BoomProcessor(SpanProcessor):
        def on_end(self, span: Any) -> None:
            raise RuntimeError("hostile on_end")

    sdk._tracer_provider.add_span_processor(_BoomProcessor())  # type: ignore[union-attr]

    response = object()

    def original(**kwargs: Any) -> Any:
        return response

    wrapped = make_wrapped(sdk, original, False)
    result = wrapped(**call_kwargs)
    assert result is response


@pytest.mark.asyncio()
@pytest.mark.parametrize("make_wrapped,call_kwargs", _PROVIDER_WRAP_PARAMS)
async def test_async_create_hostile_span_processor_on_end_returns_result(
    make_wrapped: Any, call_kwargs: dict
) -> None:
    """Async twin of the hostile-``on_end`` matrix: the guard runs across an
    ``await`` on the async create paths and must preserve the same
    invariant — successful result identity, span finalized via ``_safe``."""
    from opentelemetry.sdk.trace import SpanProcessor

    sdk = _build_sdk()

    class _BoomProcessor(SpanProcessor):
        def on_end(self, span: Any) -> None:
            raise RuntimeError("hostile on_end")

    sdk._tracer_provider.add_span_processor(_BoomProcessor())  # type: ignore[union-attr]

    response = object()

    async def original(**kwargs: Any) -> Any:
        return response

    wrapped = make_wrapped(sdk, original, True)
    result = await wrapped(**call_kwargs)
    assert result is response


@pytest.mark.asyncio()
@pytest.mark.parametrize("make_wrapped,call_kwargs", _PROVIDER_WRAP_PARAMS)
async def test_async_create_host_exception_identity_and_span_ends_once(
    make_wrapped: Any, call_kwargs: dict
) -> None:
    """Async create: a host exception with broken ``__str__`` surfaces AS
    ITSELF (identity), and exactly one chat span is exported (ended once via
    the guarded lifecycle, not leaked across the await)."""
    from opentelemetry.sdk.trace import ReadableSpan, SpanProcessor

    sdk = _build_sdk()
    captured: list[ReadableSpan] = []

    class _Capture(SpanProcessor):
        def on_end(self, span: ReadableSpan) -> None:
            captured.append(span)

    sdk._tracer_provider.add_span_processor(_Capture())  # type: ignore[union-attr]

    class _EvilStr(RuntimeError):
        def __str__(self) -> str:
            raise ValueError("str bomb")

    expected = _EvilStr()

    async def original(**kwargs: Any) -> Any:
        raise expected

    wrapped = make_wrapped(sdk, original, True)
    with pytest.raises(_EvilStr) as exc_info:
        await wrapped(**call_kwargs)
    assert exc_info.value is expected
    chats = [s2 for s2 in captured if s2.name.startswith("chat ")]
    assert len(chats) == 1, "async error path must end the chat span exactly once"


@pytest.mark.asyncio()
@pytest.mark.parametrize("make_wrapped,call_kwargs", _PROVIDER_WRAP_PARAMS)
async def test_async_create_downstream_span_parents_under_chat(
    make_wrapped: Any, call_kwargs: dict
) -> None:
    """Async twin of the downstream-parentage test: ambient propagation holds
    across the awaited host call (task-aware attach/detach from core)."""
    from opentelemetry.sdk.trace import ReadableSpan, SpanProcessor

    sdk = _build_sdk()
    captured: list[ReadableSpan] = []

    class _Capture(SpanProcessor):
        def on_end(self, span: ReadableSpan) -> None:
            captured.append(span)

    sdk._tracer_provider.add_span_processor(_Capture())  # type: ignore[union-attr]
    customer_tracer = sdk._tracer_provider.get_tracer("customer-http")  # type: ignore[union-attr]

    async def original(**kwargs: Any) -> Any:
        with customer_tracer.start_as_current_span("customer http"):
            pass
        return object()

    wrapped = make_wrapped(sdk, original, True)
    await wrapped(**call_kwargs)

    chat = next(s2 for s2 in captured if s2.name.startswith("chat "))
    http = next(s2 for s2 in captured if s2.name == "customer http")
    assert http.parent is not None
    assert http.parent.span_id == chat.context.span_id


@pytest.mark.asyncio()
async def test_guarded_span_cross_task_exit_ends_once_without_detach_error(
    caplog: pytest.LogCaptureFixture,
) -> None:
    """Package lifecycle policy: enter on task A, exit on task B. The span must
    end exactly once and NO ``Failed to detach context`` ERROR may be logged —
    the shared core helper skips the unsafe foreign-task detach. (Task A's
    ambient context is deliberately NOT asserted reset; see
    ``_detach_current_span``'s documented limitation.)"""
    import asyncio
    import logging as _logging

    from opentelemetry.sdk.trace import ReadableSpan, SpanProcessor

    from struct_sdk._genai_content import guarded_client_span

    sdk = _build_sdk()
    captured: list[ReadableSpan] = []

    class _Capture(SpanProcessor):
        def on_end(self, span: ReadableSpan) -> None:
            captured.append(span)

    sdk._tracer_provider.add_span_processor(_Capture())  # type: ignore[union-attr]
    tracer = sdk.get_tracer("t")

    cm = guarded_client_span(tracer, "chat cross-task")

    async def enter() -> Any:
        return cm.__enter__()

    async def exit_elsewhere() -> None:
        cm.__exit__(None, None, None)

    caplog.set_level(_logging.ERROR)
    await asyncio.create_task(enter())
    await asyncio.create_task(exit_elsewhere())

    chats = [s2 for s2 in captured if s2.name == "chat cross-task"]
    assert len(chats) == 1, "cross-task exit must still end the span exactly once"
    detach_errors = [
        r for r in caplog.records
        if r.levelno >= _logging.ERROR and "Failed to detach context" in r.getMessage()
    ]
    assert not detach_errors, "foreign-task detach must be skipped, not attempted"


@pytest.mark.parametrize("make_wrapped,call_kwargs", _PROVIDER_WRAP_PARAMS)
@pytest.mark.parametrize("hook", ["on_start", "on_end"])
def test_create_survives_baseexception_raising_processor(
    hook: str, make_wrapped: Any, call_kwargs: dict
) -> None:
    """A host-installed SpanProcessor raising a BASE exception
    (KeyboardInterrupt/SystemExit) from on_start or on_end must not replace
    the provider's successful result — ``_safe`` contains only ``Exception``,
    so the CM's host-boundary satellites need BaseException containment."""
    from opentelemetry.sdk.trace import SpanProcessor

    sdk = _build_sdk()

    class _KIProcessor(SpanProcessor):
        def on_start(self, span: Any, parent_context: Any = None) -> None:
            if hook == "on_start":
                raise KeyboardInterrupt("hostile on_start")

        def on_end(self, span: Any) -> None:
            if hook == "on_end":
                raise KeyboardInterrupt("hostile on_end")

    sdk._tracer_provider.add_span_processor(_KIProcessor())  # type: ignore[union-attr]

    response = object()

    def original(**kwargs: Any) -> Any:
        return response

    wrapped = make_wrapped(sdk, original, False)
    try:
        result = wrapped(**call_kwargs)
    except BaseException as e:  # noqa: BLE001 — the assertion IS that nothing escapes
        pytest.fail(f"BaseException escaped into the host path: {type(e).__name__}")
    assert result is response


@pytest.mark.asyncio()
@pytest.mark.parametrize("make_wrapped,call_kwargs", _PROVIDER_WRAP_PARAMS)
async def test_async_create_cancellation_finalizes_span_promptly(
    make_wrapped: Any, call_kwargs: dict
) -> None:
    """``CancelledError`` from the host call is a ``BaseException`` — the
    wrappers' ``except Exception`` used to let it bypass the generator, so
    the chat span ended only at GC with UNSET status. It must be finalized
    PROMPTLY, exactly once, with the cancellation recorded (error.type), and
    the ``CancelledError`` must keep propagating as itself."""
    import asyncio

    from opentelemetry.sdk.trace import ReadableSpan, SpanProcessor

    sdk = _build_sdk()
    captured: list[ReadableSpan] = []

    class _Capture(SpanProcessor):
        def on_end(self, span: ReadableSpan) -> None:
            captured.append(span)

    sdk._tracer_provider.add_span_processor(_Capture())  # type: ignore[union-attr]

    expected = asyncio.CancelledError()

    async def original(**kwargs: Any) -> Any:
        raise expected

    wrapped = make_wrapped(sdk, original, True)
    with pytest.raises(asyncio.CancelledError) as exc_info:
        await wrapped(**call_kwargs)
    assert exc_info.value is expected
    chats = [s2 for s2 in captured if s2.name.startswith("chat ")]
    assert len(chats) == 1, (
        "cancelled create must finalize its chat span promptly (not at GC), "
        f"got {len(chats)} exported"
    )
    attrs = dict(chats[0].attributes or {})
    assert attrs.get("error.type") == "CancelledError"


@pytest.mark.parametrize("make_wrapped,call_kwargs", _PROVIDER_WRAP_PARAMS)
def test_success_survives_baseexception_during_telemetry_extraction(
    make_wrapped: Any, call_kwargs: dict
) -> None:
    """CLASS: after the provider call SUCCEEDS, nothing raised during
    telemetry completion (``gen.send``) may replace the result — including a
    BaseException from a lazy response property, which ``_safe`` (Exception-
    only) does not contain. The wrapper must separate provider-error
    forwarding from generator completion."""
    sdk = _build_sdk()

    class _KIOnUsage:
        """Host-valid response whose lazy ``usage`` getter raises
        KeyboardInterrupt during telemetry extraction."""

        model = "m"
        id = "resp_1"

        @property
        def usage(self) -> Any:
            raise KeyboardInterrupt("lazy telemetry bomb")

        @property
        def output(self) -> Any:  # openai path
            raise KeyboardInterrupt("lazy telemetry bomb")

        @property
        def content(self) -> Any:  # anthropic path
            raise KeyboardInterrupt("lazy telemetry bomb")

    response = _KIOnUsage()

    def original(**kwargs: Any) -> Any:
        return response

    wrapped = make_wrapped(sdk, original, False)
    try:
        result = wrapped(**call_kwargs)
    except BaseException as e:  # noqa: BLE001 — the assertion IS that nothing escapes
        pytest.fail(f"BaseException escaped after a successful call: {type(e).__name__}")
    assert result is response


@pytest.mark.asyncio()
@pytest.mark.parametrize("make_wrapped,call_kwargs", _PROVIDER_WRAP_PARAMS)
async def test_async_success_survives_baseexception_during_telemetry_extraction(
    make_wrapped: Any, call_kwargs: dict
) -> None:
    """Async twin — the async wrappers carry their own copy of the
    gen.send containment, so it needs its own killer."""
    sdk = _build_sdk()

    class _KIOnUsage:
        model = "m"
        id = "resp_1"

        @property
        def usage(self) -> Any:
            raise KeyboardInterrupt("lazy telemetry bomb")

        @property
        def output(self) -> Any:  # openai path
            raise KeyboardInterrupt("lazy telemetry bomb")

        @property
        def content(self) -> Any:  # anthropic path
            raise KeyboardInterrupt("lazy telemetry bomb")

    response = _KIOnUsage()

    async def original(**kwargs: Any) -> Any:
        return response

    wrapped = make_wrapped(sdk, original, True)
    try:
        result = await wrapped(**call_kwargs)
    except BaseException as e:  # noqa: BLE001 — the assertion IS that nothing escapes
        pytest.fail(f"BaseException escaped after a successful call: {type(e).__name__}")
    assert result is response


@pytest.mark.parametrize("make_wrapped,call_kwargs", _PROVIDER_WRAP_PARAMS)
def test_cancellation_forwarding_is_warning_clean(
    make_wrapped: Any, call_kwargs: dict
) -> None:
    """The wrapper's error forwarding must use single-arg ``gen.throw(exc)``
    — the 3-arg form is deprecated since 3.12, and a host running with
    warnings-as-errors would see the DeprecationWarning REPLACE the original
    cancellation/interrupt. Each of the four wrappers (provider × sync/async)
    carries its own ``gen.throw`` call."""
    import warnings

    sdk = _build_sdk()

    class _Boom(RuntimeError):
        pass

    expected = _Boom()

    def original(**kwargs: Any) -> Any:
        raise expected

    wrapped = make_wrapped(sdk, original, False)
    with warnings.catch_warnings():
        warnings.simplefilter("error", DeprecationWarning)
        with pytest.raises(_Boom) as exc_info:
            wrapped(**call_kwargs)
    assert exc_info.value is expected


@pytest.mark.asyncio()
@pytest.mark.parametrize("make_wrapped,call_kwargs", _PROVIDER_WRAP_PARAMS)
async def test_async_cancellation_forwarding_is_warning_clean(
    make_wrapped: Any, call_kwargs: dict
) -> None:
    """Async twin of the single-arg ``gen.throw`` deprecation guard."""
    import warnings

    sdk = _build_sdk()

    class _Boom(RuntimeError):
        pass

    expected = _Boom()

    async def original(**kwargs: Any) -> Any:
        raise expected

    wrapped = make_wrapped(sdk, original, True)
    with warnings.catch_warnings():
        warnings.simplefilter("error", DeprecationWarning)
        with pytest.raises(_Boom) as exc_info:
            await wrapped(**call_kwargs)
    assert exc_info.value is expected


def test_attach_failure_never_leaks_ambient_context() -> None:
    """The ambient attach must be transactional: if anything after the OTel
    ``attach`` fails inside the helper, the token must not be lost — an
    ended chat span left ambient would reparent all subsequent host work."""
    from opentelemetry import trace as otel_trace

    import struct_sdk.core as core_mod

    sdk = _build_sdk()

    def raising_task_query() -> Any:
        raise RuntimeError("task query kaboom")

    original_query = core_mod._current_task_or_none
    core_mod._current_task_or_none = raising_task_query  # type: ignore[assignment]
    try:
        before = otel_trace.get_current_span()
        response = object()

        def original(**kwargs: Any) -> Any:
            return response

        wrapped = anthropic_mod._wrap_create(
            original, sdk.get_tracer("t"), sdk, None, is_async=False
        )
        result = wrapped(model="m", messages=[{"role": "user", "content": "hi"}])
        assert result is response
        after = otel_trace.get_current_span()
        assert after is before, (
            "ambient context leaked: a chat span stayed current after the call"
        )
    finally:
        core_mod._current_task_or_none = original_query  # type: ignore[assignment]


@pytest.mark.parametrize("make_wrapped,call_kwargs", _PROVIDER_WRAP_PARAMS)
def test_create_host_exception_with_broken_str_surfaces_unchanged(
    make_wrapped: Any, call_kwargs: dict
) -> None:
    """A host exception whose ``__str__`` raises must surface to the customer
    AS ITSELF — never replaced by an SDK-path exception. Our own error-attr
    writes are ``_safe``-wrapped, but ``use_span``'s exit runs its OWN
    ``record_exception``/``set_status`` (which stringify the exception)
    unguarded on the ``gen.throw`` host path.

    GUARD: same as above — no ``use_span`` between the host call and the
    customer; error finalization runs under ``_safe``.
    """
    sdk = _build_sdk()

    class _EvilStr(RuntimeError):
        def __str__(self) -> str:
            raise ValueError("str bomb")

    expected = _EvilStr()

    def original(**kwargs: Any) -> Any:
        raise expected

    wrapped = make_wrapped(sdk, original, False)
    with pytest.raises(_EvilStr) as exc_info:
        wrapped(**call_kwargs)
    # Identity, not just type: a same-typed replacement raised by SDK
    # machinery must not pass.
    assert exc_info.value is expected


class _BaseExcStr(RuntimeError):
    """Host exception whose ``__str__`` raises a BASE exception. ``_safe`` is
    Exception-only, so an ordinary provider error carrying this ``__str__``
    finds any error satellite that stringifies it (``set_status`` message,
    ``record_exception``'s internal formatting) on the ``gen.throw`` host
    path — and would REPLACE the original exception mid-flight."""

    def __str__(self) -> str:
        raise KeyboardInterrupt("str bomb (base exception)")


@pytest.mark.parametrize("make_wrapped,call_kwargs", _PROVIDER_WRAP_PARAMS)
def test_create_host_exception_with_baseexception_str_surfaces_unchanged(
    make_wrapped: Any, call_kwargs: dict
) -> None:
    """Same invariant as above, one level harsher: the hostile ``__str__``
    raises ``KeyboardInterrupt``, which ``_safe`` does NOT catch. The error
    satellites inside ``_create_common``'s except block run on the
    ``gen.throw`` host path, so they must contain BaseException — the
    provider's original exception must keep propagating AS ITSELF."""
    sdk = _build_sdk()

    expected = _BaseExcStr()

    def original(**kwargs: Any) -> Any:
        raise expected

    wrapped = make_wrapped(sdk, original, False)
    with pytest.raises(_BaseExcStr) as exc_info:
        wrapped(**call_kwargs)
    assert exc_info.value is expected


@pytest.mark.asyncio()
@pytest.mark.parametrize("make_wrapped,call_kwargs", _PROVIDER_WRAP_PARAMS)
async def test_async_create_host_exception_with_baseexception_str_surfaces_unchanged(
    make_wrapped: Any, call_kwargs: dict
) -> None:
    """Async twin — the async wrappers forward provider errors through the
    same generator except-block satellites."""
    sdk = _build_sdk()

    expected = _BaseExcStr()

    async def original(**kwargs: Any) -> Any:
        raise expected

    wrapped = make_wrapped(sdk, original, True)
    with pytest.raises(_BaseExcStr) as exc_info:
        await wrapped(**call_kwargs)
    assert exc_info.value is expected


@pytest.mark.parametrize("make_wrapped,call_kwargs", _PROVIDER_WRAP_PARAMS)
def test_create_downstream_span_parents_under_chat(
    make_wrapped: Any, call_kwargs: dict
) -> None:
    """A span the CUSTOMER's own instrumentation starts DURING the host call
    (their HTTP-layer tracing) must nest under our ``chat`` span — ambient
    propagation is preserved, just GUARDED. Twin of struct-sdk-typescript's
    ``downstream-parentage.test.ts`` (the round-2 regression there: removing
    ``otelContext.with`` entirely made downstream spans siblings of chat).

    GUARD: ``guarded_client_span`` must ``_safe``-attach the chat span to the
    ambient context across the sandwich (and ``_safe``-detach on exit) — not
    drop propagation to avoid ``use_span``.
    """
    from opentelemetry.sdk.trace import ReadableSpan, SpanProcessor

    sdk = _build_sdk()

    captured: list[ReadableSpan] = []

    class _Capture(SpanProcessor):
        def on_end(self, span: ReadableSpan) -> None:
            captured.append(span)

    sdk._tracer_provider.add_span_processor(_Capture())  # type: ignore[union-attr]
    customer_tracer = sdk._tracer_provider.get_tracer("customer-http")  # type: ignore[union-attr]

    def original(**kwargs: Any) -> Any:
        # Customer's own instrumentation firing inside the provider call.
        with customer_tracer.start_as_current_span("customer http"):
            pass
        return object()

    wrapped = make_wrapped(sdk, original, False)
    wrapped(**call_kwargs)

    chat = next(s for s in captured if s.name.startswith("chat "))
    http = next(s for s in captured if s.name == "customer http")
    assert http.parent is not None, "downstream span must not be a root"
    assert http.parent.span_id == chat.context.span_id, (
        "customer's downstream span must parent under the chat span "
        f"(got parent {http.parent.span_id:x}, chat is {chat.context.span_id:x})"
    )


def test_langchain_configure_survives_hostile_handler_name_getter() -> None:
    """CallbackManager.configure runs on the host's invoke/stream/batch path and,
    unlike the ``on_*`` callbacks, has NO ``raise_error=False`` net. Our
    ``_inject_handler`` / ``_strip_struct`` read ``h.name`` via
    ``getattr(h, "name", None)``, which swallows only ``AttributeError`` — a name
    getter raising ``RuntimeError`` would abort a host ``configure()`` that
    LangChain's own (which never reads ``.name``) would have completed.

    GUARD: ``langchain.py`` — the ``try/except`` around ``_inject_handler`` /
    ``_strip_struct`` in the ``configure`` wrapper.
    MUTATION (RED): remove that ``try/except`` — ``configure`` then raises
    ``RuntimeError`` into the host.

    (Mirrors ``test_langchain.py::TestHandlerRegistrationDedup::
    test_configure_survives_hostile_handler_name_getter``, kept here so the whole
    host-crash invariant lives in one file.)
    """
    pytest.importorskip("langchain_core")
    from langchain_core.callbacks.base import BaseCallbackHandler
    from langchain_core.callbacks.manager import CallbackManager

    from struct_sdk.langchain import patch, unpatch

    class HostileHandler(BaseCallbackHandler):  # type: ignore[misc]
        @property
        def name(self) -> str:  # type: ignore[override]
            raise RuntimeError("hostile name getter")

    sdk = _build_sdk()
    patch(sdk)
    try:
        cm = CallbackManager.configure(
            inheritable_callbacks=None, local_callbacks=[HostileHandler()]
        )
        assert cm is not None  # host configure completed despite hostile handler
    finally:
        unpatch()


# ---------------------------------------------------------------------------
# LangChain — StructCallbackHandler.on_* callback (on_llm_end)
# ---------------------------------------------------------------------------


def test_langchain_on_llm_end_hostile_response_does_not_raise() -> None:
    """The ``on_*`` callbacks read host-provided objects. ``on_llm_end`` reads
    ``getattr(response, "generations", None)`` — a hostile ``generations`` getter
    raising ``RuntimeError`` would escape were the read not wrapped.

    GUARD: ``langchain.py`` — ``_safe(set_response_attrs, ...)`` /
    ``_safe(push_pending_tool_calls, ...)`` in ``on_llm_end`` (both read
    ``response.generations``).
    MUTATION (RED): replace ``_safe(set_response_attrs, ...)`` with a bare
    ``set_response_attrs()`` — the hostile ``generations`` getter then escapes
    ``on_llm_end`` into the caller.

    (The handler also declares ``raise_error = False``, LangChain's own net; this
    test targets OUR ``_safe`` guard directly by invoking the callback, so it
    holds regardless of that net.)
    """
    from struct_sdk.langchain import StructCallbackHandler

    sdk = _build_sdk()
    handler = StructCallbackHandler(
        sdk,
        sdk.get_tracer("struct-sdk-langchain"),
        sdk.get_logger("struct-sdk-langchain") if sdk.emit_events else None,
    )

    run_id = uuid.uuid4()
    # Register a chat-model run so on_llm_end finds a live span to finalize
    # (otherwise it returns early before reading the response).
    handler.on_chat_model_start(
        {}, [[]], run_id=run_id, invocation_params={"model": "m"}
    )

    hostile_response = _hostile_obj(["generations", "llm_output"])
    # Must NOT raise: the hostile generations getter is read only inside _safe.
    handler.on_llm_end(hostile_response, run_id=run_id)


# ---------------------------------------------------------------------------
# core — @struct.tool() result capture
# ---------------------------------------------------------------------------


def test_struct_tool_hostile_return_value_returned_unchanged() -> None:
    """@struct.tool() captures the tool's return value via
    ``json.dumps(result, default=str)``. A return value whose ``__str__`` raises
    (an un-serializable object) makes ``json.dumps`` invoke ``default=str`` →
    ``str(result)`` → ``RuntimeError``. The decorated call must still return the
    EXACT object.

    GUARD: ``core.py`` — the ``try/except Exception`` inside
    ``_ToolContext._set_result``.
    MUTATION (RED): remove that ``try/except`` — the hostile ``__str__`` then
    escapes the tool wrapper into the caller.

    (``_set_arguments`` shares the identical guard for the arg-capture path.)
    """
    sdk = _build_sdk()

    class _Unserializable:
        __slots__ = ()

        def __str__(self) -> str:
            raise RuntimeError("hostile __str__")

    sentinel = _Unserializable()

    @sdk.tool()
    def my_tool() -> Any:
        return sentinel

    out = my_tool()

    assert out is sentinel  # host return value preserved, no exception


@pytest.mark.asyncio()
async def test_struct_tool_async_hostile_return_value_returned_unchanged() -> None:
    """Async twin of the tool result-capture invariant."""
    sdk = _build_sdk()

    class _Unserializable:
        __slots__ = ()

        def __str__(self) -> str:
            raise RuntimeError("hostile __str__")

    sentinel = _Unserializable()

    @sdk.tool()
    async def my_tool() -> Any:
        return sentinel

    out = await my_tool()

    assert out is sentinel


# ---------------------------------------------------------------------------
# Driver choke point — the host boundary is structural, not per-site
# ---------------------------------------------------------------------------
#
# These tests drive the shared generator drivers through a HOSTILE
# _create_common: telemetry generators that raise BaseException at each
# interaction point (prime / error-forwarding). The drivers must contain the
# fault — the host call runs raw on prime failure, and the host's original
# exception survives a fault in the generator's error handling. This is the
# guarantee that makes per-site _safe/_contain choices inside the generators
# quality concerns rather than correctness concerns.


_DRIVER_MODULE_PARAMS = [
    pytest.param(
        anthropic_mod,
        {"model": "m", "messages": [{"role": "user", "content": "hi"}]},
        id="anthropic",
    ),
    pytest.param(openai_mod, {"model": "m", "input": "hi"}, id="openai"),
]


def _prime_bomb_create_common(*a: Any, **k: Any) -> Any:
    raise KeyboardInterrupt("prime bomb")
    yield  # pragma: no cover — makes this a generator function


def _throw_bomb_create_common(
    original: Any, args: Any, kwargs: Any, *rest: Any
) -> Any:
    try:
        yield original, args, kwargs
    except BaseException:
        raise SystemExit("telemetry fault during error handling") from None


@pytest.mark.parametrize("mod,call_kwargs", _DRIVER_MODULE_PARAMS)
def test_prime_baseexception_degrades_to_raw_call(
    mod: Any, call_kwargs: dict, monkeypatch: pytest.MonkeyPatch
) -> None:
    """A BaseException ANYWHERE in telemetry setup (before the host call) must
    degrade to an uninstrumented call — never crash the host before its own
    call has even run."""
    sdk = _build_sdk()
    monkeypatch.setattr(mod, "_create_common", _prime_bomb_create_common)

    response = object()

    def original(**kwargs: Any) -> Any:
        return response

    wrapped = mod._wrap_create(original, sdk.get_tracer("t"), sdk, None, is_async=False)
    assert wrapped(**call_kwargs) is response


@pytest.mark.asyncio()
@pytest.mark.parametrize("mod,call_kwargs", _DRIVER_MODULE_PARAMS)
async def test_async_prime_baseexception_degrades_to_raw_call(
    mod: Any, call_kwargs: dict, monkeypatch: pytest.MonkeyPatch
) -> None:
    sdk = _build_sdk()
    monkeypatch.setattr(mod, "_create_common", _prime_bomb_create_common)

    response = object()

    async def original(**kwargs: Any) -> Any:
        return response

    wrapped = mod._wrap_create(original, sdk.get_tracer("t"), sdk, None, is_async=True)
    assert await wrapped(**call_kwargs) is response


@pytest.mark.parametrize("mod,call_kwargs", _DRIVER_MODULE_PARAMS)
def test_throw_path_generator_fault_reraises_original(
    mod: Any, call_kwargs: dict, monkeypatch: pytest.MonkeyPatch
) -> None:
    """If the generator's ERROR handling itself raises a different
    BaseException, the host's ORIGINAL exception must keep propagating —
    the telemetry fault may not replace it."""
    sdk = _build_sdk()
    monkeypatch.setattr(mod, "_create_common", _throw_bomb_create_common)

    expected = RuntimeError("provider down")

    def original(**kwargs: Any) -> Any:
        raise expected

    wrapped = mod._wrap_create(original, sdk.get_tracer("t"), sdk, None, is_async=False)
    with pytest.raises(RuntimeError) as exc_info:
        wrapped(**call_kwargs)
    assert exc_info.value is expected


@pytest.mark.asyncio()
@pytest.mark.parametrize("mod,call_kwargs", _DRIVER_MODULE_PARAMS)
async def test_async_throw_path_generator_fault_reraises_original(
    mod: Any, call_kwargs: dict, monkeypatch: pytest.MonkeyPatch
) -> None:
    sdk = _build_sdk()
    monkeypatch.setattr(mod, "_create_common", _throw_bomb_create_common)

    expected = RuntimeError("provider down")

    async def original(**kwargs: Any) -> Any:
        raise expected

    wrapped = mod._wrap_create(original, sdk.get_tracer("t"), sdk, None, is_async=True)
    with pytest.raises(RuntimeError) as exc_info:
        await wrapped(**call_kwargs)
    assert exc_info.value is expected


@pytest.mark.parametrize("mod,call_kwargs", _DRIVER_MODULE_PARAMS)
def test_sync_host_stopiteration_surfaces_unchanged(
    mod: Any, call_kwargs: dict
) -> None:
    """A SYNC host call raising ``StopIteration`` (host-valid, if unusual)
    must surface AS ITSELF. Forwarding it via ``gen.throw`` makes the
    generator's re-raise hit PEP 479 (StopIteration leaving a generator
    frame becomes ``RuntimeError: generator raised StopIteration``) — the
    driver's error-forwarding must recognize the conversion and re-raise the
    host's ORIGINAL exception, and must NOT confuse it with the
    generator-returned ``StopIteration`` completion branch (which would
    silently return ``.value``). (Async has no equivalent case: the coroutine
    machinery converts a leaking StopIteration to RuntimeError host-side,
    before instrumentation ever sees it.)"""
    sdk = _build_sdk()

    expected = StopIteration("host value")

    def original(**kwargs: Any) -> Any:
        raise expected

    wrapped = mod._wrap_create(original, sdk.get_tracer("t"), sdk, None, is_async=False)
    with pytest.raises(StopIteration) as exc_info:
        wrapped(**call_kwargs)
    assert exc_info.value is expected


# ---------------------------------------------------------------------------
# Suite hygiene — must stay the LAST test in this file
# ---------------------------------------------------------------------------


def test_module_leaks_no_otel_batch_worker_threads(_otel_worker_baseline: Any) -> None:
    """CLASS: every ``_build_sdk()`` starts real batch processors whose worker
    threads and atexit-registered shutdowns outlive the test. Leaked workers
    retry the dead OTLP endpoint in the background (poisoning other tests'
    socket patches) and the pile-up of atexit shutdowns draining queued spans
    into connection-refused retry backoff can wedge interpreter exit for
    minutes. Each test's SDK must be torn down before the next begins."""
    leaked = _otel_worker_threads() - _otel_worker_baseline
    assert not leaked, (
        "tests in this module leaked OTel batch worker threads: "
        f"{sorted(t.name for t in leaked)}"
    )
