"""Fault-isolation tests — SDK failures must never break client code."""

from __future__ import annotations

import asyncio
import concurrent.futures
import logging
import threading
import time
import uuid
from typing import Any, Callable, Sequence, cast
from unittest.mock import MagicMock

import pytest
from opentelemetry import trace
from opentelemetry.sdk.trace import TracerProvider
from opentelemetry.sdk.trace.export import (
    BatchSpanProcessor,
    ReadableSpan,
    SimpleSpanProcessor,
    SpanExporter,
    SpanExportResult,
)

import struct_sdk.anthropic as anthropic_mod
import struct_sdk.core as core
import struct_sdk.langchain as langchain_mod
from struct_sdk.core import ContentCaptureMode, StructSDK, _patched_integrations
from struct_sdk.langchain import StructCallbackHandler
from tests.fault_injection import (
    HangingLogExporter,
    HangingSpanExporter,
    ThrowingSpan,
    ThrowingSpanExporter,
    make_throwing_tracer,
)
from tests.mock_anthropic import MockAnthropicResponse, _MockUsage


@pytest.fixture(autouse=True)
def _reset_safe_state() -> Any:
    """Reset the per-site warn-once set between tests so log-level assertions are deterministic."""
    core._first_failure_logged.clear()
    yield
    core._first_failure_logged.clear()


@pytest.fixture()
def sdk() -> StructSDK:
    _patched_integrations.clear()
    return StructSDK()


def _expect_disabled(sdk: StructSDK) -> None:
    """Common assertions for an SDK whose init() failed."""
    assert sdk._initialized is False
    assert sdk._tracer_provider is None
    assert sdk._logger_provider is None


def _expect_decorators_passthrough(sdk: StructSDK) -> None:
    """A disabled SDK's decorators must let user functions run normally."""
    @sdk.agent()
    def f() -> int:
        return 7

    @sdk.tool()
    def g(x: int) -> int:
        return x * 2

    assert f() == 7
    assert g(3) == 6


# ---------------------------------------------------------------------------
# Init failure tests — SDK must stay disabled, never raise from init()
# ---------------------------------------------------------------------------


class TestInitNeverRaises:
    def test_init_otlp_span_exporter_raises(
        self, sdk: StructSDK, monkeypatch: pytest.MonkeyPatch, caplog: pytest.LogCaptureFixture
    ) -> None:
        def boom(*args: Any, **kwargs: Any) -> Any:
            raise RuntimeError("span exporter boom")
        monkeypatch.setattr(core, "_StructSpanExporter", boom)

        with caplog.at_level(logging.WARNING, logger="struct_sdk"):
            sdk.init(ingest_key="pk-test", endpoint="http://localhost:4318")

        _expect_disabled(sdk)
        _expect_decorators_passthrough(sdk)
        warns = [r for r in caplog.records if r.levelno == logging.WARNING]
        assert len(warns) == 1, f"expected 1 WARN, got {len(warns)}: {warns}"
        assert "Struct SDK init failed" in warns[0].getMessage()

    def test_init_otlp_log_exporter_raises(
        self, sdk: StructSDK, monkeypatch: pytest.MonkeyPatch, caplog: pytest.LogCaptureFixture
    ) -> None:
        def boom(*args: Any, **kwargs: Any) -> Any:
            raise RuntimeError("log exporter boom")
        monkeypatch.setattr(core, "_StructLogExporter", boom)

        with caplog.at_level(logging.WARNING, logger="struct_sdk"):
            sdk.init(ingest_key="pk-test", endpoint="http://localhost:4318")

        _expect_disabled(sdk)
        _expect_decorators_passthrough(sdk)
        warns = [r for r in caplog.records if r.levelno == logging.WARNING]
        assert len(warns) == 1

    def test_init_batch_span_processor_raises(
        self, sdk: StructSDK, monkeypatch: pytest.MonkeyPatch, caplog: pytest.LogCaptureFixture
    ) -> None:
        def boom(*args: Any, **kwargs: Any) -> Any:
            raise RuntimeError("batch span processor boom")
        monkeypatch.setattr(core, "_StructBatchSpanProcessor", boom)

        with caplog.at_level(logging.WARNING, logger="struct_sdk"):
            sdk.init(ingest_key="pk-test", endpoint="http://localhost:4318")

        _expect_disabled(sdk)
        _expect_decorators_passthrough(sdk)
        warns = [r for r in caplog.records if r.levelno == logging.WARNING]
        assert len(warns) == 1

    def test_init_batch_log_record_processor_raises(
        self, sdk: StructSDK, monkeypatch: pytest.MonkeyPatch, caplog: pytest.LogCaptureFixture
    ) -> None:
        def boom(*args: Any, **kwargs: Any) -> Any:
            raise RuntimeError("batch log processor boom")
        monkeypatch.setattr(core, "_StructBatchLogRecordProcessor", boom)

        with caplog.at_level(logging.WARNING, logger="struct_sdk"):
            sdk.init(ingest_key="pk-test", endpoint="http://localhost:4318")

        _expect_disabled(sdk)
        _expect_decorators_passthrough(sdk)
        warns = [r for r in caplog.records if r.levelno == logging.WARNING]
        assert len(warns) == 1

    def test_init_tracer_provider_raises(
        self, sdk: StructSDK, monkeypatch: pytest.MonkeyPatch, caplog: pytest.LogCaptureFixture
    ) -> None:
        def boom(*args: Any, **kwargs: Any) -> Any:
            raise RuntimeError("tracer provider boom")
        monkeypatch.setattr(core, "TracerProvider", boom)

        with caplog.at_level(logging.WARNING, logger="struct_sdk"):
            sdk.init(ingest_key="pk-test", endpoint="http://localhost:4318")

        _expect_disabled(sdk)
        _expect_decorators_passthrough(sdk)
        warns = [r for r in caplog.records if r.levelno == logging.WARNING]
        assert len(warns) == 1

    def test_init_logger_provider_raises(
        self, sdk: StructSDK, monkeypatch: pytest.MonkeyPatch, caplog: pytest.LogCaptureFixture
    ) -> None:
        def boom(*args: Any, **kwargs: Any) -> Any:
            raise RuntimeError("logger provider boom")
        monkeypatch.setattr(core, "LoggerProvider", boom)

        with caplog.at_level(logging.WARNING, logger="struct_sdk"):
            sdk.init(ingest_key="pk-test", endpoint="http://localhost:4318")

        _expect_disabled(sdk)
        _expect_decorators_passthrough(sdk)
        warns = [r for r in caplog.records if r.levelno == logging.WARNING]
        assert len(warns) == 1

    def test_init_resource_create_raises(
        self, sdk: StructSDK, monkeypatch: pytest.MonkeyPatch, caplog: pytest.LogCaptureFixture
    ) -> None:
        def boom(*args: Any, **kwargs: Any) -> Any:
            raise RuntimeError("resource create boom")
        monkeypatch.setattr(core.Resource, "create", staticmethod(boom))

        with caplog.at_level(logging.WARNING, logger="struct_sdk"):
            sdk.init(ingest_key="pk-test", endpoint="http://localhost:4318")

        _expect_disabled(sdk)
        _expect_decorators_passthrough(sdk)
        warns = [r for r in caplog.records if r.levelno == logging.WARNING]
        assert len(warns) == 1

    def test_init_add_span_processor_raises(
        self, sdk: StructSDK, monkeypatch: pytest.MonkeyPatch, caplog: pytest.LogCaptureFixture
    ) -> None:
        # Patch TracerProvider.add_span_processor on the class — monkeypatch
        # restores it after the test so other tests are unaffected.
        def boom(*args: Any, **kwargs: Any) -> None:
            raise RuntimeError("add_span_processor boom")

        monkeypatch.setattr(core.TracerProvider, "add_span_processor", boom)

        with caplog.at_level(logging.WARNING, logger="struct_sdk"):
            sdk.init(ingest_key="pk-test", endpoint="http://localhost:4318")

        _expect_disabled(sdk)
        _expect_decorators_passthrough(sdk)
        warns = [r for r in caplog.records if r.levelno == logging.WARNING]
        assert len(warns) == 1

    def test_init_called_twice_is_idempotent(
        self, sdk: StructSDK, caplog: pytest.LogCaptureFixture
    ) -> None:
        sdk.init(ingest_key="pk-first", endpoint="http://localhost:4318")
        first_provider = sdk._tracer_provider
        with caplog.at_level(logging.DEBUG, logger="struct_sdk"):
            sdk.init(ingest_key="pk-second", endpoint="http://localhost:4318")
        # Provider unchanged, original key unchanged.
        assert sdk._tracer_provider is first_provider
        assert sdk._ingest_key == "pk-first"
        duplicate = [r for r in caplog.records if "called multiple times" in r.getMessage()]
        assert len(duplicate) == 1 and duplicate[0].levelno == logging.DEBUG

    def test_init_with_unreachable_endpoint_does_not_connect(
        self, sdk: StructSDK, monkeypatch: pytest.MonkeyPatch
    ) -> None:
        import socket

        connect = MagicMock(side_effect=AssertionError("init attempted network I/O"))
        monkeypatch.setattr(socket.socket, "connect", connect)
        monkeypatch.setattr(socket.socket, "connect_ex", connect)
        try:
            sdk.init(ingest_key="pk-test", endpoint="http://127.0.0.1:1")
            connect.assert_not_called()
            assert sdk._initialized is True
        finally:
            sdk._shutdown()


class TestDecoratorsWhenDisabled:
    def test_decorator_works_when_init_never_called(self, sdk: StructSDK) -> None:
        # Fresh SDK, no init.
        @sdk.agent()
        def my_agent() -> str:
            return "ran"

        @sdk.tool()
        def my_tool(x: int) -> int:
            return x + 1

        assert my_agent() == "ran"
        assert my_tool(4) == 5

    @pytest.mark.asyncio()
    async def test_decorator_works_when_init_failed(
        self, sdk: StructSDK, monkeypatch: pytest.MonkeyPatch
    ) -> None:
        def boom(*args: Any, **kwargs: Any) -> Any:
            raise RuntimeError("boom")
        monkeypatch.setattr(core, "_StructSpanExporter", boom)

        sdk.init(ingest_key="pk-test", endpoint="http://localhost:4318")
        assert sdk._initialized is False

        @sdk.agent()
        def sync_agent() -> str:
            return "sync-ok"

        @sdk.tool()
        def sync_tool(x: int) -> int:
            return x * 3

        @sdk.agent()
        async def async_agent() -> str:
            return "async-ok"

        @sdk.tool()
        async def async_tool(x: int) -> int:
            return x * 4

        assert sync_agent() == "sync-ok"
        assert sync_tool(2) == 6
        assert await async_agent() == "async-ok"
        assert await async_tool(3) == 12


# ---------------------------------------------------------------------------
# _safe() helper tests
# ---------------------------------------------------------------------------


class TestSafeHelper:
    def test_safe_swallows_exception(self) -> None:
        def raises() -> None:
            raise RuntimeError("nope")
        # Must not propagate.
        core._safe(raises, site="t1")

    def test_safe_logs_debug_first_with_traceback_then_terse(
        self, caplog: pytest.LogCaptureFixture
    ) -> None:
        def raises() -> None:
            raise RuntimeError("kaboom")

        with caplog.at_level(logging.DEBUG, logger="struct_sdk"):
            core._safe(raises, site="my-site")
            core._safe(raises, site="my-site")
            core._safe(raises, site="my-site")

        records = [r for r in caplog.records if r.name == "struct_sdk"]
        # 3 calls, all logged — but at DEBUG, never WARN (silent fault isolation).
        assert len(records) == 3
        levels = [r.levelno for r in records]
        assert levels == [logging.DEBUG, logging.DEBUG, logging.DEBUG]
        # First failure per site carries the traceback; repeats are terse.
        assert records[0].exc_info is not None
        assert records[1].exc_info is None
        assert records[2].exc_info is None

    def test_safe_different_sites_each_get_one_traceback(
        self, caplog: pytest.LogCaptureFixture
    ) -> None:
        def raises() -> None:
            raise RuntimeError("x")

        with caplog.at_level(logging.DEBUG, logger="struct_sdk"):
            core._safe(raises, site="alpha")
            core._safe(raises, site="beta")
            core._safe(raises, site="alpha")

        records = [r for r in caplog.records if r.name == "struct_sdk"]
        levels = [r.levelno for r in records]
        # All DEBUG (never WARN); first-per-site has the traceback, repeat is terse.
        assert levels == [logging.DEBUG, logging.DEBUG, logging.DEBUG]
        assert [r.exc_info is not None for r in records] == [True, True, False]

    def test_safe_contains_a_log_handler_that_raises(self, failing_log_handler: Callable[..., None]) -> None:
        def raises() -> None:
            raise RuntimeError("nope")

        failing_log_handler("struct_sdk")
        core._safe(raises, site="t2")  # The first report, with its traceback.
        core._safe(raises, site="t2")

    def test_each_of_structs_loggers_contains_a_handle_the_app_sets_at_any_time(
        self, failing_log_handler: Callable[..., None], own_log_handle: Callable[..., list[str]]
    ) -> None:
        core._filter_exporter_loggers()
        known = list(logging.Logger.manager.loggerDict.values())
        own = [x for x in known if isinstance(x, logging.Logger) and x.name.startswith("struct_sdk")]
        assert core.logger in own
        failing_log_handler("struct_sdk")
        for source in own:
            seen = own_log_handle(source)
            source.warning("a message")
            assert seen == ["a message"]

    def test_a_logger_class_of_the_apps_stays_in_use_and_is_contained(self) -> None:
        seen: list[str] = []

        class AppLogger(logging.Logger):
            def handle(self, record: logging.LogRecord) -> None:
                seen.append(record.getMessage())
                raise RuntimeError("the app's logger class failed")

        source = AppLogger("struct_sdk.with_a_class_of_the_apps")
        core._own(source)
        source.warning("a message")

        assert seen == ["a message"]
        assert isinstance(source, AppLogger)

    def test_a_logger_class_of_the_apps_that_cannot_be_extended_stays_as_it_is(self) -> None:
        class AppLogger(logging.Logger):
            def __init_subclass__(cls, *, team: str) -> None:
                """A subclass has to name its team."""

        source = AppLogger("struct_sdk.with_a_class_that_cannot_be_extended")
        core._own(source)

        assert type(source) is AppLogger

    def test_structs_loggers_contain_a_record_factory_that_raises(self) -> None:
        def needs_a_request(*args: Any, **kwargs: Any) -> logging.LogRecord:
            raise RuntimeError("outside a request")

        factory = logging.getLogRecordFactory()
        logging.setLogRecordFactory(needs_a_request)
        try:
            core.logger.warning("a message")
        finally:
            logging.setLogRecordFactory(factory)

    def test_a_record_of_structs_names_the_code_that_logged_it(self, caplog: pytest.LogCaptureFixture) -> None:
        core.logger.warning("a message")

        [record] = caplog.records
        assert record.pathname == __file__
        assert record.funcName == "test_a_record_of_structs_names_the_code_that_logged_it"

    def test_safe_no_exception_no_log(self, caplog: pytest.LogCaptureFixture) -> None:
        called: list[int] = []

        def ok() -> None:
            called.append(1)

        with caplog.at_level(logging.DEBUG, logger="struct_sdk"):
            core._safe(ok, site="happy-path")
            core._safe(ok, site="happy-path")

        assert called == [1, 1]
        records = [r for r in caplog.records if r.name == "struct_sdk"]
        assert len(records) == 0


# ---------------------------------------------------------------------------
# T2: messages.create wrapper — pre/post-call telemetry must not leak
# ---------------------------------------------------------------------------


class _InMemorySpanExporter(SpanExporter):
    """Minimal in-memory exporter (lifted from test_core.py)."""

    def __init__(self) -> None:
        self._spans: list[ReadableSpan] = []
        self._lock = threading.Lock()

    def export(self, spans: Sequence[ReadableSpan]) -> SpanExportResult:
        with self._lock:
            self._spans.extend(spans)
        return SpanExportResult.SUCCESS

    def get_finished_spans(self) -> list[ReadableSpan]:
        with self._lock:
            return list(self._spans)

    def shutdown(self) -> None:
        pass


def _build_sdk(
    *, content_capture: ContentCaptureMode = ContentCaptureMode.EVENT_ONLY
) -> tuple[StructSDK, _InMemorySpanExporter]:
    """Build a real initialised SDK with an in-memory exporter attached."""
    _patched_integrations.clear()
    sdk = StructSDK()
    sdk.init(
        ingest_key="pk-test",
        service_name="test-agent",
        endpoint="http://localhost:4318",
        content_capture=content_capture,
    )
    exporter = _InMemorySpanExporter()
    sdk._tracer_provider.add_span_processor(SimpleSpanProcessor(exporter))  # type: ignore[union-attr]
    return sdk, exporter


def _wrap(
    sdk: StructSDK,
    original: Any,
    *,
    tracer: Any = None,
    is_async: bool = False,
) -> Any:
    """Build a wrapped messages.create exactly the way patch() does."""
    real_tracer = tracer if tracer is not None else sdk.get_tracer("struct-sdk-anthropic")
    otel_logger = sdk.get_logger("struct-sdk-anthropic") if sdk.emit_events else None
    return anthropic_mod._wrap_create(
        original, real_tracer, sdk, otel_logger, is_async=is_async
    )


def _expect_quiet(caplog: pytest.LogCaptureFixture, *, contains: str = "") -> None:
    """Assert the SDK stayed SILENT at WARN+ for a self-suppressed fault.

    Fault isolation must be invisible: a runtime self-fault the SDK swallows is
    logged at DEBUG only, never WARN/ERROR (see core._safe). This is the inverse
    of the old contract (which expected a one-time WARN). ``contains`` is retained
    for signature compatibility but unused by callers.
    """
    loud = [
        r for r in caplog.records
        if r.levelno >= logging.WARNING and r.name.startswith("struct_sdk")
    ]
    assert not loud, (
        "SDK emitted WARN/ERROR on a self-suppressed fault (must stay silent): "
        f"{[(r.name, r.levelname, r.getMessage()) for r in loud]}"
    )


class TestLoggingCitizenship:
    """D3: the SDK must be a quiet logging citizen — a NullHandler on its top-level
    logger, and self-suppressed runtime faults logged at DEBUG, never WARN+."""

    def test_top_level_logger_has_null_handler(self) -> None:
        from struct_sdk import core
        assert any(isinstance(h, logging.NullHandler) for h in core.logger.handlers), (
            "struct_sdk logger must carry a NullHandler so its records don't force "
            "themselves onto an unconfigured host"
        )

    def test_self_fault_logs_debug_not_warn(self, caplog: pytest.LogCaptureFixture) -> None:
        from struct_sdk.core import _safe

        caplog.set_level(logging.DEBUG, logger="struct_sdk")

        def boom() -> None:
            raise RuntimeError("kaboom")

        _safe(boom, site="test.d3.unique_site")

        loud = [
            r for r in caplog.records
            if r.levelno >= logging.WARNING and r.name.startswith("struct_sdk")
        ]
        debugs = [
            r for r in caplog.records
            if r.levelno == logging.DEBUG and "test.d3.unique_site" in r.getMessage()
        ]
        assert not loud, f"self-fault must not WARN/ERROR: {[r.getMessage() for r in loud]}"
        assert debugs, "self-fault should still leave a DEBUG breadcrumb"


class TestAnthropicCreatePreCall:
    """Pre-call telemetry must never block the user's API call."""

    def test_set_attribute_raises_during_pre_call(self, caplog: pytest.LogCaptureFixture) -> None:
        sdk, _ = _build_sdk()
        real_tracer = sdk.get_tracer("struct-sdk-anthropic")
        throwing_tracer = make_throwing_tracer(
            real_tracer,
            lambda real_span: ThrowingSpan(real_span, method_to_break="set_attribute"),
        )

        response = MockAnthropicResponse()
        original = lambda **kwargs: response  # noqa: E731
        wrapped = _wrap(sdk, original, tracer=throwing_tracer)

        with caplog.at_level(logging.WARNING, logger="struct_sdk"):
            result = wrapped(model="claude-3-5-sonnet", messages=[{"role": "user", "content": "hi"}])

        assert result is response
        _expect_quiet(caplog)

    def test_record_content_raises_during_pre_call(
        self, monkeypatch: pytest.MonkeyPatch, caplog: pytest.LogCaptureFixture
    ) -> None:
        sdk, _ = _build_sdk()

        def boom(*args: Any, **kwargs: Any) -> None:
            raise RuntimeError("record boom")

        monkeypatch.setattr(anthropic_mod, "record_content", boom)

        response = MockAnthropicResponse()
        original = lambda **kwargs: response  # noqa: E731
        wrapped = _wrap(sdk, original)

        with caplog.at_level(logging.WARNING, logger="struct_sdk"):
            result = wrapped(model="claude-3-5-sonnet", messages=[{"role": "user", "content": "hi"}])

        assert result is response
        _expect_quiet(caplog)

    def test_propagate_user_prompt_to_parent_raises(
        self, monkeypatch: pytest.MonkeyPatch, caplog: pytest.LogCaptureFixture
    ) -> None:
        sdk, _ = _build_sdk()

        def boom(*args: Any, **kwargs: Any) -> None:
            raise RuntimeError("propagate boom")

        monkeypatch.setattr(anthropic_mod, "_propagate_user_prompt_to_parent", boom)

        response = MockAnthropicResponse()
        original = lambda **kwargs: response  # noqa: E731
        wrapped = _wrap(sdk, original)

        with caplog.at_level(logging.WARNING, logger="struct_sdk"):
            result = wrapped(model="claude-3-5-sonnet", messages=[{"role": "user", "content": "hi"}])

        assert result is response
        # _propagate_user_prompt_to_parent has its own try/except — but if the helper
        # itself is replaced with a top-level raise, the new outer _safe wrapper catches it.
        _expect_quiet(caplog)

    def test_to_input_messages_raises(
        self, monkeypatch: pytest.MonkeyPatch, caplog: pytest.LogCaptureFixture
    ) -> None:
        sdk, _ = _build_sdk(content_capture=ContentCaptureMode.SPAN_AND_EVENT)

        def boom(*args: Any, **kwargs: Any) -> str:
            raise RuntimeError("to_input boom")

        monkeypatch.setattr(anthropic_mod, "_to_input_messages", boom)

        response = MockAnthropicResponse()
        original = lambda **kwargs: response  # noqa: E731
        wrapped = _wrap(sdk, original)

        with caplog.at_level(logging.WARNING, logger="struct_sdk"):
            result = wrapped(model="claude-3-5-sonnet", messages=[{"role": "user", "content": "hi"}])

        assert result is response
        _expect_quiet(caplog)

    def test_safe_json_raises_on_tools_definition(
        self, monkeypatch: pytest.MonkeyPatch, caplog: pytest.LogCaptureFixture
    ) -> None:
        sdk, _ = _build_sdk(content_capture=ContentCaptureMode.SPAN_AND_EVENT)

        def boom(obj: Any) -> str:
            raise RuntimeError("safe_json boom")

        monkeypatch.setattr(anthropic_mod, "_safe_json", boom)

        response = MockAnthropicResponse()
        original = lambda **kwargs: response  # noqa: E731
        wrapped = _wrap(sdk, original)

        with caplog.at_level(logging.WARNING, logger="struct_sdk"):
            result = wrapped(
                model="claude-3-5-sonnet",
                messages=[{"role": "user", "content": "hi"}],
                tools=[{"name": "search"}],
            )

        assert result is response
        _expect_quiet(caplog)

    def test_to_system_instructions_raises(
        self, monkeypatch: pytest.MonkeyPatch, caplog: pytest.LogCaptureFixture
    ) -> None:
        sdk, _ = _build_sdk(content_capture=ContentCaptureMode.SPAN_AND_EVENT)

        def boom(system: Any) -> str:
            raise RuntimeError("system boom")

        monkeypatch.setattr(anthropic_mod, "_to_system_instructions", boom)

        response = MockAnthropicResponse()
        original = lambda **kwargs: response  # noqa: E731
        wrapped = _wrap(sdk, original)

        with caplog.at_level(logging.WARNING, logger="struct_sdk"):
            result = wrapped(
                model="claude-3-5-sonnet",
                system="be helpful",
                messages=[{"role": "user", "content": "hi"}],
            )

        assert result is response
        _expect_quiet(caplog)

    def test_session_contextvar_get_raises(
        self, monkeypatch: pytest.MonkeyPatch, caplog: pytest.LogCaptureFixture
    ) -> None:
        sdk, _ = _build_sdk()

        class _BoomVar:
            def get(self, *args: Any, **kwargs: Any) -> Any:
                raise RuntimeError("session ctx boom")

            def set(self, *args: Any, **kwargs: Any) -> Any:
                # Required so other code paths that touch the var don't blow up here.
                raise RuntimeError("session ctx set boom")

        monkeypatch.setattr(core, "_current_session_id", _BoomVar())

        response = MockAnthropicResponse()
        original = lambda **kwargs: response  # noqa: E731
        wrapped = _wrap(sdk, original)

        with caplog.at_level(logging.WARNING, logger="struct_sdk"):
            result = wrapped(model="claude-3-5-sonnet", messages=[{"role": "user", "content": "hi"}])

        assert result is response
        _expect_quiet(caplog)

    def test_tracer_start_as_current_span_raises(self, caplog: pytest.LogCaptureFixture) -> None:
        """Catastrophic case: tracer itself raises — wrapper falls through to original call."""
        sdk, _ = _build_sdk()

        class _BoomTracer:
            def start_as_current_span(self, *args: Any, **kwargs: Any) -> Any:
                raise RuntimeError("start span boom")

            def start_span(self, *args: Any, **kwargs: Any) -> Any:
                raise RuntimeError("start span boom")

        response = MockAnthropicResponse()
        original = lambda **kwargs: response  # noqa: E731
        wrapped = _wrap(sdk, original, tracer=_BoomTracer())

        with caplog.at_level(logging.WARNING, logger="struct_sdk"):
            result = wrapped(model="claude-3-5-sonnet", messages=[{"role": "user", "content": "hi"}])

        assert result is response


class TestAnthropicCreatePostCall:
    """Post-call telemetry must NEVER replace the user's response with a telemetry exception."""

    def test_post_call_telemetry_exception_does_not_replace_user_result(
        self, caplog: pytest.LogCaptureFixture
    ) -> None:
        """Headline test — `response.usage` raises mid-attribute-extraction.

        Today this re-raises as if the user's API call failed; the fix moves
        post-call telemetry out of the try-block and into _safe.
        """
        sdk, _ = _build_sdk()

        class _BoomUsage:
            @property
            def input_tokens(self) -> int:
                raise RuntimeError("boom")

            @property
            def output_tokens(self) -> int:
                raise RuntimeError("boom")

        response = MockAnthropicResponse(usage=_BoomUsage())
        original = lambda **kwargs: response  # noqa: E731
        wrapped = _wrap(sdk, original)

        with caplog.at_level(logging.WARNING, logger="struct_sdk"):
            # Must not raise. Must return the EXACT response object.
            result = wrapped(model="claude-3-5-sonnet", messages=[{"role": "user", "content": "hi"}])

        assert result is response
        _expect_quiet(caplog)

    def test_set_response_attrs_raises_during_set_attribute(
        self, caplog: pytest.LogCaptureFixture
    ) -> None:
        sdk, _ = _build_sdk()
        real_tracer = sdk.get_tracer("struct-sdk-anthropic")
        # Break set_attribute — the post-call branch sets gen_ai.usage.* etc.
        # Pre-call also sets attrs, but that's already covered; this test mostly
        # verifies the post-call branch doesn't bubble its set_attribute raise.
        throwing_tracer = make_throwing_tracer(
            real_tracer,
            lambda real_span: ThrowingSpan(real_span, method_to_break="set_attribute"),
        )

        response = MockAnthropicResponse()
        original = lambda **kwargs: response  # noqa: E731
        wrapped = _wrap(sdk, original, tracer=throwing_tracer)

        with caplog.at_level(logging.WARNING, logger="struct_sdk"):
            result = wrapped(model="claude-3-5-sonnet", messages=[{"role": "user", "content": "hi"}])

        assert result is response
        _expect_quiet(caplog)

    def test_record_pending_tool_calls_raises(
        self, monkeypatch: pytest.MonkeyPatch, caplog: pytest.LogCaptureFixture
    ) -> None:
        sdk, _ = _build_sdk()

        def boom(content_blocks: Any) -> None:
            raise RuntimeError("record boom")

        monkeypatch.setattr(anthropic_mod, "_record_pending_tool_calls", boom)

        # Need a response with a `content` attribute so the branch fires.
        response = MockAnthropicResponse(content=[])
        original = lambda **kwargs: response  # noqa: E731
        wrapped = _wrap(sdk, original)

        with caplog.at_level(logging.WARNING, logger="struct_sdk"):
            result = wrapped(model="claude-3-5-sonnet", messages=[{"role": "user", "content": "hi"}])

        assert result is response
        _expect_quiet(caplog)

    def test_record_output_content_raises(
        self, monkeypatch: pytest.MonkeyPatch, caplog: pytest.LogCaptureFixture
    ) -> None:
        sdk, _ = _build_sdk(content_capture=ContentCaptureMode.SPAN_AND_EVENT)
        real_record = anthropic_mod.record_content

        def boom(sdk_: Any, span: Any, key: str, value: Any) -> None:
            if key == "gen_ai.output.messages":
                raise RuntimeError("output boom")
            real_record(sdk_, span, key, value)

        monkeypatch.setattr(anthropic_mod, "record_content", boom)

        response = MockAnthropicResponse(content=[])
        original = lambda **kwargs: response  # noqa: E731
        wrapped = _wrap(sdk, original)

        with caplog.at_level(logging.WARNING, logger="struct_sdk"):
            result = wrapped(model="claude-3-5-sonnet", messages=[{"role": "user", "content": "hi"}])

        assert result is response
        _expect_quiet(caplog)

    def test_to_output_messages_raises(
        self, monkeypatch: pytest.MonkeyPatch, caplog: pytest.LogCaptureFixture
    ) -> None:
        sdk, _ = _build_sdk(content_capture=ContentCaptureMode.SPAN_AND_EVENT)

        def boom(*args: Any, **kwargs: Any) -> str:
            raise RuntimeError("output boom")

        monkeypatch.setattr(anthropic_mod, "_to_output_messages", boom)

        response = MockAnthropicResponse(content=[])
        original = lambda **kwargs: response  # noqa: E731
        wrapped = _wrap(sdk, original)

        with caplog.at_level(logging.WARNING, logger="struct_sdk"):
            result = wrapped(model="claude-3-5-sonnet", messages=[{"role": "user", "content": "hi"}])

        assert result is response
        _expect_quiet(caplog)

    def test_operation_details_emit_raises_at_span_end(
        self, monkeypatch: pytest.MonkeyPatch, caplog: pytest.LogCaptureFixture
    ) -> None:
        # The buffered content is written as one log record when the chat span
        # ends; a logger that faults there must not reach the host's call.
        sdk, exporter = _build_sdk()
        response = MockAnthropicResponse(content=[])
        original = lambda **kwargs: response  # noqa: E731
        wrapped = _wrap(sdk, original)

        broken_logger = MagicMock()
        broken_logger.emit.side_effect = RuntimeError("emit boom")
        monkeypatch.setattr(sdk, "get_logger", lambda *a, **k: broken_logger)

        with caplog.at_level(logging.WARNING, logger="struct_sdk"):
            result = wrapped(model="claude-3-5-sonnet", messages=[{"role": "user", "content": "hi"}])

        assert result is response
        assert broken_logger.emit.called, "the processor never tried to emit"
        assert [s.name for s in exporter.get_finished_spans()] == ["chat claude-3-5-sonnet"]
        _expect_quiet(caplog)

    def test_response_with_no_usage_attribute(self) -> None:
        sdk, _ = _build_sdk()

        class _StrippedResponse:
            # Deliberately lacks `usage`, `content`, `model`, etc. _set_response_attrs
            # short-circuits on the first `if not hasattr(response, "usage"): return`.
            pass

        response = _StrippedResponse()
        original = lambda **kwargs: response  # noqa: E731
        wrapped = _wrap(sdk, original)

        result = wrapped(model="claude-3-5-sonnet", messages=[{"role": "user", "content": "hi"}])
        assert result is response


class TestAnthropicCreateUserError:
    """User exceptions must always propagate unchanged."""

    def test_user_api_exception_propagates(self) -> None:
        sdk, _ = _build_sdk()

        api_err = RuntimeError("api dead")

        def original(**kwargs: Any) -> Any:
            raise api_err

        wrapped = _wrap(sdk, original)

        with pytest.raises(RuntimeError) as excinfo:
            wrapped(model="claude-3-5-sonnet", messages=[{"role": "user", "content": "hi"}])
        assert excinfo.value is api_err

    def test_user_api_exception_when_error_attrs_also_raise(self) -> None:
        """Telemetry exceptions during error recording must NOT mask the user's API error."""
        sdk, _ = _build_sdk()
        real_tracer = sdk.get_tracer("struct-sdk-anthropic")
        # Break set_attribute — error path calls span.set_attribute("error.type", ...)
        # Even worse: also break set_status and record_exception in turn (they all
        # need to be wrapped in _safe so none of them mask the user error).
        throwing_tracer = make_throwing_tracer(
            real_tracer,
            lambda real_span: ThrowingSpan(real_span, method_to_break="set_attribute"),
        )

        api_err = RuntimeError("api dead")

        def original(**kwargs: Any) -> Any:
            raise api_err

        wrapped = _wrap(sdk, original, tracer=throwing_tracer)

        with pytest.raises(RuntimeError) as excinfo:
            wrapped(model="claude-3-5-sonnet", messages=[{"role": "user", "content": "hi"}])
        assert excinfo.value is api_err

    def test_user_api_exception_when_set_status_also_raises(self) -> None:
        sdk, _ = _build_sdk()
        real_tracer = sdk.get_tracer("struct-sdk-anthropic")
        throwing_tracer = make_throwing_tracer(
            real_tracer,
            lambda real_span: ThrowingSpan(real_span, method_to_break="set_status"),
        )

        api_err = RuntimeError("api dead")

        def original(**kwargs: Any) -> Any:
            raise api_err

        wrapped = _wrap(sdk, original, tracer=throwing_tracer)

        with pytest.raises(RuntimeError) as excinfo:
            wrapped(model="claude-3-5-sonnet", messages=[{"role": "user", "content": "hi"}])
        assert excinfo.value is api_err

    def test_user_api_exception_when_record_exception_also_raises(self) -> None:
        sdk, _ = _build_sdk()
        real_tracer = sdk.get_tracer("struct-sdk-anthropic")
        throwing_tracer = make_throwing_tracer(
            real_tracer,
            lambda real_span: ThrowingSpan(real_span, method_to_break="record_exception"),
        )

        api_err = RuntimeError("api dead")

        def original(**kwargs: Any) -> Any:
            raise api_err

        wrapped = _wrap(sdk, original, tracer=throwing_tracer)

        with pytest.raises(RuntimeError) as excinfo:
            wrapped(model="claude-3-5-sonnet", messages=[{"role": "user", "content": "hi"}])
        assert excinfo.value is api_err


class TestAnthropicCreateAsync:
    """Async parity for the headline cases."""

    @pytest.mark.asyncio()
    async def test_async_post_call_telemetry_exception_does_not_replace_user_result(
        self, caplog: pytest.LogCaptureFixture
    ) -> None:
        sdk, _ = _build_sdk()

        class _BoomUsage:
            @property
            def input_tokens(self) -> int:
                raise RuntimeError("boom")

            @property
            def output_tokens(self) -> int:
                raise RuntimeError("boom")

        response = MockAnthropicResponse(usage=_BoomUsage())

        async def original(**kwargs: Any) -> Any:
            return response

        wrapped = _wrap(sdk, original, is_async=True)

        with caplog.at_level(logging.WARNING, logger="struct_sdk"):
            result = await wrapped(model="claude-3-5-sonnet", messages=[{"role": "user", "content": "hi"}])

        assert result is response
        _expect_quiet(caplog)

    @pytest.mark.asyncio()
    async def test_async_user_api_exception_propagates(self) -> None:
        sdk, _ = _build_sdk()
        api_err = RuntimeError("api dead")

        async def original(**kwargs: Any) -> Any:
            raise api_err

        wrapped = _wrap(sdk, original, is_async=True)

        with pytest.raises(RuntimeError) as excinfo:
            await wrapped(model="claude-3-5-sonnet", messages=[{"role": "user", "content": "hi"}])
        assert excinfo.value is api_err

    @pytest.mark.asyncio()
    async def test_async_user_api_exception_when_error_attrs_also_raise(self) -> None:
        sdk, _ = _build_sdk()
        real_tracer = sdk.get_tracer("struct-sdk-anthropic")
        throwing_tracer = make_throwing_tracer(
            real_tracer,
            lambda real_span: ThrowingSpan(real_span, method_to_break="set_attribute"),
        )

        api_err = RuntimeError("api dead")

        async def original(**kwargs: Any) -> Any:
            raise api_err

        wrapped = _wrap(sdk, original, tracer=throwing_tracer, is_async=True)

        with pytest.raises(RuntimeError) as excinfo:
            await wrapped(model="claude-3-5-sonnet", messages=[{"role": "user", "content": "hi"}])
        assert excinfo.value is api_err

    @pytest.mark.asyncio()
    async def test_async_pre_call_set_attribute_raises(
        self, caplog: pytest.LogCaptureFixture
    ) -> None:
        sdk, _ = _build_sdk()
        real_tracer = sdk.get_tracer("struct-sdk-anthropic")
        throwing_tracer = make_throwing_tracer(
            real_tracer,
            lambda real_span: ThrowingSpan(real_span, method_to_break="set_attribute"),
        )

        response = MockAnthropicResponse()

        async def original(**kwargs: Any) -> Any:
            return response

        wrapped = _wrap(sdk, original, tracer=throwing_tracer, is_async=True)

        with caplog.at_level(logging.WARNING, logger="struct_sdk"):
            result = await wrapped(model="claude-3-5-sonnet", messages=[{"role": "user", "content": "hi"}])

        assert result is response
        _expect_quiet(caplog)


class TestAnthropicCreateHealthyPath:
    """Ensure the wrapper still emits the same telemetry on the happy path after T2."""

    def test_healthy_path_sets_expected_span_attrs(self) -> None:
        sdk, exporter = _build_sdk(content_capture=ContentCaptureMode.SPAN_AND_EVENT)
        response = MockAnthropicResponse(
            usage=_MockUsage(input_tokens=11, output_tokens=22),
            stop_reason="end_turn",
            id="msg_abc",
            content=[],
        )
        original = lambda **kwargs: response  # noqa: E731
        wrapped = _wrap(sdk, original)

        result = wrapped(
            model="claude-3-5-sonnet",
            messages=[{"role": "user", "content": "hi"}],
            max_tokens=100,
        )
        assert result is response

        spans = exporter.get_finished_spans()
        chat = [s for s in spans if s.name.startswith("chat ")]
        assert len(chat) == 1
        attrs = dict(chat[0].attributes or {})
        assert attrs["gen_ai.operation.name"] == "chat"
        assert attrs["gen_ai.provider.name"] == "anthropic"
        assert attrs["gen_ai.request.model"] == "claude-3-5-sonnet"
        assert attrs["gen_ai.request.max_tokens"] == 100
        assert attrs["gen_ai.usage.input_tokens"] == 11
        assert attrs["gen_ai.usage.output_tokens"] == 22
        assert attrs["gen_ai.response.id"] == "msg_abc"
        assert chat[0].status.status_code.name == "OK"

    @pytest.mark.asyncio()
    async def test_async_healthy_path_returns_response(self) -> None:
        sdk, exporter = _build_sdk()
        response = MockAnthropicResponse(content=[])

        async def original(**kwargs: Any) -> Any:
            return response

        wrapped = _wrap(sdk, original, is_async=True)
        result = await wrapped(
            model="claude-3-5-sonnet",
            messages=[{"role": "user", "content": "hi"}],
        )
        assert result is response
        spans = exporter.get_finished_spans()
        chat = [s for s in spans if s.name.startswith("chat ")]
        assert len(chat) == 1
        assert chat[0].status.status_code.name == "OK"


# ---------------------------------------------------------------------------
# T3: messages.stream wrapper — pre-call telemetry must not leak
# ---------------------------------------------------------------------------


class FakeStreamManager:
    """Stand-in for an Anthropic stream context manager.

    The real one is rich; tests only need an object whose attributes can be
    set (or overridden to reject assignment, for the stash-attrs fault test).
    """


def _wrap_stream(
    sdk: StructSDK,
    original: Any,
    *,
    tracer: Any = None,
    is_async: bool = False,
) -> Any:
    """Build a wrapped messages.stream exactly the way patch() does."""
    real_tracer = tracer if tracer is not None else sdk.get_tracer("struct-sdk-anthropic")
    otel_logger = sdk.get_logger("struct-sdk-anthropic") if sdk.emit_events else None
    return anthropic_mod._wrap_stream(
        original, real_tracer, sdk, otel_logger, is_async=is_async
    )


def _unwrap_manager(result: Any) -> Any:
    """The user always receives a USABLE stream manager: either the raw manager
    (when span creation fell through, so there's nothing to end) or a
    ``_Traced*StreamManager`` that delegates ``__enter__``/``__exit__``/attribute
    access to it while ending the chat span exactly once on exit. Return the
    underlying manager either way so fault-isolation assertions are agnostic to
    whether wrapping happened."""
    if isinstance(
        result,
        (anthropic_mod._TracedStreamManager, anthropic_mod._TracedAsyncStreamManager),
    ):
        return result._inner
    return result


class TestAnthropicStreamPreCall:
    """Pre-call telemetry must never block the user's stream call."""

    def test_stream_pre_call_set_attribute_raises(self, caplog: pytest.LogCaptureFixture) -> None:
        sdk, _ = _build_sdk()
        real_tracer = sdk.get_tracer("struct-sdk-anthropic")
        throwing_tracer = make_throwing_tracer(
            real_tracer,
            lambda real_span: ThrowingSpan(real_span, method_to_break="set_attribute"),
        )

        manager = FakeStreamManager()
        original = lambda **kwargs: manager  # noqa: E731
        wrapped = _wrap_stream(sdk, original, tracer=throwing_tracer)

        with caplog.at_level(logging.WARNING, logger="struct_sdk"):
            result = wrapped(model="claude-3-5-sonnet", messages=[{"role": "user", "content": "hi"}])

        assert _unwrap_manager(result) is manager
        _expect_quiet(caplog)

    def test_stream_record_content_raises(
        self, monkeypatch: pytest.MonkeyPatch, caplog: pytest.LogCaptureFixture
    ) -> None:
        sdk, _ = _build_sdk()

        def boom(*args: Any, **kwargs: Any) -> None:
            raise RuntimeError("record boom")

        monkeypatch.setattr(anthropic_mod, "record_content", boom)

        manager = FakeStreamManager()
        original = lambda **kwargs: manager  # noqa: E731
        wrapped = _wrap_stream(sdk, original)

        with caplog.at_level(logging.WARNING, logger="struct_sdk"):
            result = wrapped(model="claude-3-5-sonnet", messages=[{"role": "user", "content": "hi"}])

        assert _unwrap_manager(result) is manager
        _expect_quiet(caplog)

    def test_stream_propagate_user_prompt_raises(
        self, monkeypatch: pytest.MonkeyPatch, caplog: pytest.LogCaptureFixture
    ) -> None:
        sdk, _ = _build_sdk()

        def boom(*args: Any, **kwargs: Any) -> None:
            raise RuntimeError("propagate boom")

        monkeypatch.setattr(anthropic_mod, "_propagate_user_prompt_to_parent", boom)

        manager = FakeStreamManager()
        original = lambda **kwargs: manager  # noqa: E731
        wrapped = _wrap_stream(sdk, original)

        with caplog.at_level(logging.WARNING, logger="struct_sdk"):
            result = wrapped(model="claude-3-5-sonnet", messages=[{"role": "user", "content": "hi"}])

        assert _unwrap_manager(result) is manager
        _expect_quiet(caplog)

    def test_stream_to_input_messages_raises(
        self, monkeypatch: pytest.MonkeyPatch, caplog: pytest.LogCaptureFixture
    ) -> None:
        sdk, _ = _build_sdk(content_capture=ContentCaptureMode.SPAN_AND_EVENT)

        def boom(*args: Any, **kwargs: Any) -> str:
            raise RuntimeError("to_input boom")

        monkeypatch.setattr(anthropic_mod, "_to_input_messages", boom)

        manager = FakeStreamManager()
        original = lambda **kwargs: manager  # noqa: E731
        wrapped = _wrap_stream(sdk, original)

        with caplog.at_level(logging.WARNING, logger="struct_sdk"):
            result = wrapped(model="claude-3-5-sonnet", messages=[{"role": "user", "content": "hi"}])

        assert _unwrap_manager(result) is manager
        _expect_quiet(caplog)

    def test_stream_session_contextvar_get_raises(
        self, monkeypatch: pytest.MonkeyPatch, caplog: pytest.LogCaptureFixture
    ) -> None:
        sdk, _ = _build_sdk()

        class _BoomVar:
            def get(self, *args: Any, **kwargs: Any) -> Any:
                raise RuntimeError("session ctx boom")

            def set(self, *args: Any, **kwargs: Any) -> Any:
                raise RuntimeError("session ctx set boom")

        monkeypatch.setattr(core, "_current_session_id", _BoomVar())

        manager = FakeStreamManager()
        original = lambda **kwargs: manager  # noqa: E731
        wrapped = _wrap_stream(sdk, original)

        with caplog.at_level(logging.WARNING, logger="struct_sdk"):
            result = wrapped(model="claude-3-5-sonnet", messages=[{"role": "user", "content": "hi"}])

        assert _unwrap_manager(result) is manager
        _expect_quiet(caplog)

    def test_stream_tracer_start_span_raises(self, caplog: pytest.LogCaptureFixture) -> None:
        """Catastrophic: tracer.start_span raises — wrapper falls through, no _struct_span stashed."""
        sdk, _ = _build_sdk()

        class _BoomTracer:
            def start_span(self, *args: Any, **kwargs: Any) -> Any:
                raise RuntimeError("start span boom")

            def start_as_current_span(self, *args: Any, **kwargs: Any) -> Any:
                raise RuntimeError("start span boom")

        manager = FakeStreamManager()
        original = lambda **kwargs: manager  # noqa: E731
        wrapped = _wrap_stream(sdk, original, tracer=_BoomTracer())

        with caplog.at_level(logging.WARNING, logger="struct_sdk"):
            result = wrapped(model="claude-3-5-sonnet", messages=[{"role": "user", "content": "hi"}])

        assert result is manager
        # When span creation fails there's nothing to stash — these attrs must
        # NOT be set on the manager.
        assert not hasattr(manager, "_struct_span")
        assert not hasattr(manager, "_struct_sdk")
        assert not hasattr(manager, "_struct_model")
        assert not hasattr(manager, "_struct_logger")

    def test_stream_locked_manager_still_wrapped(self) -> None:
        """A manager that rejects attribute assignment (``__slots__``) must still be
        wrapped and returned usable. The traced wrapper holds all span state on
        ITSELF and never assigns to the inner manager, so a locked manager is a
        non-issue now (the old design stashed onto the manager and could fail)."""
        sdk, _ = _build_sdk()

        class _LockedManager:
            __slots__ = ()

        manager = _LockedManager()
        original = lambda **kwargs: manager  # noqa: E731
        wrapped = _wrap_stream(sdk, original)

        result = wrapped(model="claude-3-5-sonnet", messages=[{"role": "user", "content": "hi"}])

        assert _unwrap_manager(result) is manager


class TestAnthropicStreamUserError:
    """User exceptions must always propagate from the stream call."""

    def test_stream_user_exception_propagates(self) -> None:
        sdk, _ = _build_sdk()

        api_err = RuntimeError("api dead")

        def original(**kwargs: Any) -> Any:
            raise api_err

        wrapped = _wrap_stream(sdk, original)

        with pytest.raises(RuntimeError) as excinfo:
            wrapped(model="claude-3-5-sonnet", messages=[{"role": "user", "content": "hi"}])
        assert excinfo.value is api_err

    def test_stream_user_exception_when_pre_call_telemetry_also_raises(self) -> None:
        """Even if telemetry blows up, the user's API error is the one that propagates."""
        sdk, _ = _build_sdk()
        real_tracer = sdk.get_tracer("struct-sdk-anthropic")
        throwing_tracer = make_throwing_tracer(
            real_tracer,
            lambda real_span: ThrowingSpan(real_span, method_to_break="set_attribute"),
        )

        api_err = RuntimeError("api dead")

        def original(**kwargs: Any) -> Any:
            raise api_err

        wrapped = _wrap_stream(sdk, original, tracer=throwing_tracer)

        with pytest.raises(RuntimeError) as excinfo:
            wrapped(model="claude-3-5-sonnet", messages=[{"role": "user", "content": "hi"}])
        assert excinfo.value is api_err


class TestAnthropicStreamHealthyPath:
    """The wrapper must still produce identical telemetry on the happy path."""

    def test_healthy_path_attaches_span_to_manager(self) -> None:
        sdk, _ = _build_sdk()
        manager = FakeStreamManager()
        original = lambda **kwargs: manager  # noqa: E731
        wrapped = _wrap_stream(sdk, original)

        result = wrapped(
            model="claude-3-5-sonnet",
            messages=[{"role": "user", "content": "hi"}],
        )
        # The wrapper holds the span state (not the inner manager) and delegates
        # to the inner manager for the actual stream.
        assert _unwrap_manager(result) is manager
        stashed_span = result._struct_span
        assert stashed_span is not None
        assert stashed_span.name == "chat claude-3-5-sonnet"
        assert result._struct_sdk is sdk
        assert result._struct_model == "claude-3-5-sonnet"
        # _struct_logger may be None or a real logger depending on emit_events.
        assert hasattr(result, "_struct_logger")
        # The span is recording (started, not yet ended — it ends on __exit__).
        assert stashed_span.is_recording()


class TestAnthropicStreamAsync:
    """Async parity for the headline cases."""

    @pytest.mark.asyncio()
    async def test_async_pre_call_set_attribute_raises(
        self, caplog: pytest.LogCaptureFixture
    ) -> None:
        sdk, _ = _build_sdk()
        real_tracer = sdk.get_tracer("struct-sdk-anthropic")
        throwing_tracer = make_throwing_tracer(
            real_tracer,
            lambda real_span: ThrowingSpan(real_span, method_to_break="set_attribute"),
        )

        manager = FakeStreamManager()

        # Anthropic's async stream() is a SYNC method returning an async manager,
        # so the wrapper is sync — call `wrapped(...)`, don't await it.
        def original(**kwargs: Any) -> Any:
            return manager

        wrapped = _wrap_stream(sdk, original, tracer=throwing_tracer, is_async=True)

        with caplog.at_level(logging.WARNING, logger="struct_sdk"):
            result = wrapped(
                model="claude-3-5-sonnet", messages=[{"role": "user", "content": "hi"}]
            )

        assert _unwrap_manager(result) is manager
        _expect_quiet(caplog)

    @pytest.mark.asyncio()
    async def test_async_tracer_start_span_raises(self, caplog: pytest.LogCaptureFixture) -> None:
        sdk, _ = _build_sdk()

        class _BoomTracer:
            def start_span(self, *args: Any, **kwargs: Any) -> Any:
                raise RuntimeError("start span boom")

            def start_as_current_span(self, *args: Any, **kwargs: Any) -> Any:
                raise RuntimeError("start span boom")

        manager = FakeStreamManager()

        def original(**kwargs: Any) -> Any:
            return manager

        wrapped = _wrap_stream(sdk, original, tracer=_BoomTracer(), is_async=True)

        with caplog.at_level(logging.WARNING, logger="struct_sdk"):
            result = wrapped(
                model="claude-3-5-sonnet", messages=[{"role": "user", "content": "hi"}]
            )

        assert result is manager
        assert not hasattr(manager, "_struct_span")

    @pytest.mark.asyncio()
    async def test_async_user_exception_propagates(self) -> None:
        sdk, _ = _build_sdk()
        api_err = RuntimeError("api dead")

        def original(**kwargs: Any) -> Any:
            raise api_err

        wrapped = _wrap_stream(sdk, original, is_async=True)

        with pytest.raises(RuntimeError) as excinfo:
            wrapped(model="claude-3-5-sonnet", messages=[{"role": "user", "content": "hi"}])
        assert excinfo.value is api_err

    @pytest.mark.asyncio()
    async def test_async_healthy_path_attaches_span(self) -> None:
        sdk, _ = _build_sdk()
        manager = FakeStreamManager()

        def original(**kwargs: Any) -> Any:
            return manager

        wrapped = _wrap_stream(sdk, original, is_async=True)
        result = wrapped(
            model="claude-3-5-sonnet", messages=[{"role": "user", "content": "hi"}]
        )
        assert _unwrap_manager(result) is manager
        stashed_span = result._struct_span
        assert stashed_span is not None
        assert stashed_span.name == "chat claude-3-5-sonnet"
        assert result._struct_sdk is sdk
        assert result._struct_model == "claude-3-5-sonnet"


# ---------------------------------------------------------------------------
# T4: @struct.agent() / @struct.tool() decorators — telemetry faults must
# never block the user's function from running and returning its real value.
# ---------------------------------------------------------------------------


def _install_throwing_tracer(
    monkeypatch: pytest.MonkeyPatch, sdk: StructSDK, throwing_tracer: Any
) -> None:
    """Force every ``sdk.get_tracer(...)`` call to return ``throwing_tracer``.

    Both _AgentContext and _ToolContext call ``self._sdk.get_tracer("struct-sdk")``;
    monkeypatching the bound method routes them through the fault-injecting tracer.
    """
    monkeypatch.setattr(sdk, "get_tracer", lambda name="struct-sdk": throwing_tracer)


class _BoomTracer:
    """Tracer whose start_span raises — exercises the very first call in _start_span."""

    def start_span(self, *args: Any, **kwargs: Any) -> Any:
        raise RuntimeError("start span boom")

    def start_as_current_span(self, *args: Any, **kwargs: Any) -> Any:
        raise RuntimeError("start span boom")


class TestAgentStartSpanFaults:
    """If the tracer or attribute calls fault during _start_span, the user's
    function must still run and its return value must be preserved.
    """

    def test_agent_start_span_tracer_raises_user_function_still_runs(
        self, monkeypatch: pytest.MonkeyPatch, caplog: pytest.LogCaptureFixture
    ) -> None:
        sdk, _ = _build_sdk()
        _install_throwing_tracer(monkeypatch, sdk, _BoomTracer())

        @sdk.agent(name="checkout")
        def my_agent() -> str:
            return "ran"

        with caplog.at_level(logging.WARNING, logger="struct_sdk"):
            result = my_agent()

        assert result == "ran"
        _expect_quiet(caplog)

    def test_agent_start_span_set_attribute_raises_user_function_still_runs(
        self, monkeypatch: pytest.MonkeyPatch, caplog: pytest.LogCaptureFixture
    ) -> None:
        sdk, _ = _build_sdk()
        real_tracer = sdk.get_tracer("struct-sdk")
        throwing_tracer = make_throwing_tracer(
            real_tracer,
            lambda real_span: ThrowingSpan(real_span, method_to_break="set_attribute"),
        )
        _install_throwing_tracer(monkeypatch, sdk, throwing_tracer)

        @sdk.agent(name="checkout")
        def my_agent() -> int:
            return 7

        with caplog.at_level(logging.WARNING, logger="struct_sdk"):
            result = my_agent()

        assert result == 7
        _expect_quiet(caplog)

    def test_agent_start_span_contextvar_set_raises(
        self, monkeypatch: pytest.MonkeyPatch, caplog: pytest.LogCaptureFixture
    ) -> None:
        sdk, _ = _build_sdk()

        class _BoomVar:
            def get(self, *args: Any, **kwargs: Any) -> Any:
                return None

            def set(self, *args: Any, **kwargs: Any) -> Any:
                raise RuntimeError("session ctx set boom")

            def reset(self, *args: Any, **kwargs: Any) -> None:
                pass

        monkeypatch.setattr(core, "_current_session_id", _BoomVar())

        @sdk.agent(name="ctxvar-fail")
        def my_agent() -> str:
            return "ok"

        with caplog.at_level(logging.WARNING, logger="struct_sdk"):
            result = my_agent()

        assert result == "ok"
        _expect_quiet(caplog)

    def test_agent_start_span_no_partial_state_leak(
        self, monkeypatch: pytest.MonkeyPatch
    ) -> None:
        """When _start_span fails, the contextvars must not leak beyond the call."""
        sdk, _ = _build_sdk()
        _install_throwing_tracer(monkeypatch, sdk, _BoomTracer())

        outer_session_before = core._current_session_id.get(None)
        outer_conversation_before = core._current_conversation_id.get(None)
        outer_agent_span_before = core._current_agent_span.get(None)
        outer_pending_before = core._pending_tool_calls.get(None)

        captured: dict[str, Any] = {}

        @sdk.agent(name="leak-test")
        def my_agent() -> tuple[Any, Any, Any, Any]:
            # Inside the function, contextvars must reflect the OUTER scope —
            # the failing _start_span must not have set them.
            return (
                core._current_session_id.get(None),
                core._current_conversation_id.get(None),
                core._current_agent_span.get(None),
                core._pending_tool_calls.get(None),
            )

        # Capture the live _AgentContext so we can assert all four token attrs
        # are None after rollback (in addition to contextvar values being clean).
        from struct_sdk.core import _AgentContext as _AgentCtxCls
        real_aenter = _AgentCtxCls.__enter__

        def spy_enter(ctx: _AgentCtxCls) -> _AgentCtxCls:
            result = real_aenter(ctx)
            captured["ctx"] = ctx
            return result

        monkeypatch.setattr(_AgentCtxCls, "__enter__", spy_enter)

        inside = my_agent()
        assert inside == (
            outer_session_before,
            outer_conversation_before,
            outer_agent_span_before,
            outer_pending_before,
        )

        # And after the call returns, the outer scope is unchanged.
        assert core._current_session_id.get(None) == outer_session_before
        assert core._current_conversation_id.get(None) == outer_conversation_before
        assert core._current_agent_span.get(None) == outer_agent_span_before
        assert core._pending_tool_calls.get(None) == outer_pending_before

        # All four contextvar tokens were rolled back to None on the failed ctx.
        ctx = captured["ctx"]
        assert ctx._session_token is None
        assert ctx._conversation_token is None
        assert ctx._agent_span_token is None
        assert ctx._pending_tool_token is None
        # And the span / ctx_manager handles were dropped too.
        assert ctx._span is None
        assert ctx._otel_token is None

    def test_agent_start_span_partial_state_rolls_back_cleanly(
        self, monkeypatch: pytest.MonkeyPatch, caplog: pytest.LogCaptureFixture
    ) -> None:
        """Mid-flight failure: span started, ctx pushed, contextvars partially set.

        Force the SECOND contextvar set in _start_span to raise. By that point
        the body has already (a) created the span, (b) pushed it onto the OTel
        context stack via use_span().__enter__, and (c) set the first
        contextvar. The rollback path must:
          - reset the one contextvar token that was set
          - pop the OTel context stack
          - end the leaked span
          - clear all token / span / ctx_manager refs to None

        Crucially, after this test runs ``trace.get_current_span()`` must return
        the SAME span as before the failed entry — proving the OTel context
        stack was correctly unwound rather than leaving the started span as
        "current" until GC.
        """
        sdk, _ = _build_sdk()

        # Real ContextVar. We swap the conversation contextvar (the SECOND .set
        # call inside _start_span body) for a wrapper whose .set raises while
        # .get/.reset still delegate to the original. This simulates a fault
        # AFTER the first contextvar was successfully set, the span was started,
        # and the OTel context stack was pushed.
        real_conversation_var = core._current_conversation_id

        class _BoomOnSet:
            def get(self, *args: Any, **kwargs: Any) -> Any:
                return real_conversation_var.get(*args, **kwargs)

            def set(self, value: Any) -> Any:
                raise RuntimeError("conversation ctx set boom")

            def reset(self, token: Any) -> None:
                real_conversation_var.reset(token)

        monkeypatch.setattr(core, "_current_conversation_id", _BoomOnSet())

        # Snapshot pre-call state. ``trace.get_current_span()`` is the
        # load-bearing one — proves the OTel context stack returns to where it
        # started after rollback.
        outer_current_span_before = trace.get_current_span()
        outer_session_before = core._current_session_id.get(None)
        outer_agent_span_before = core._current_agent_span.get(None)
        outer_pending_before = core._pending_tool_calls.get(None)

        captured: dict[str, Any] = {}
        _AgentCtxCls = core._AgentContext
        real_enter = _AgentCtxCls.__enter__

        def spy_enter(ctx: Any) -> Any:
            result = real_enter(ctx)
            captured["ctx"] = ctx
            return result

        monkeypatch.setattr(_AgentCtxCls, "__enter__", spy_enter)

        with caplog.at_level(logging.WARNING, logger="struct_sdk"):
            with sdk.agent(name="partial-rollback"):
                # Body must still execute — _start_span swallowed the fault
                # via _safe(), so __enter__ returned cleanly.
                captured["body_ran"] = True

        assert captured["body_ran"] is True
        _expect_quiet(caplog)

        # Outer scope contextvars are unchanged. (We read _current_session_id,
        # _current_agent_span, _pending_tool_calls through ``core`` to pick up
        # the originals; conversation reads through the _BoomOnSet wrapper but
        # delegates ``get`` to the real ContextVar so the value is correct.)
        assert core._current_session_id.get(None) == outer_session_before
        assert core._current_agent_span.get(None) == outer_agent_span_before
        assert core._pending_tool_calls.get(None) == outer_pending_before
        # The wrapped conversation contextvar's get() reads the underlying real
        # ContextVar, so even if a token was leaked the value should be back to
        # the pre-call state — meaning the rollback successfully reset it.
        assert real_conversation_var.get(None) is None

        # Load-bearing: the OTel current-span is the same instance as before.
        # If rollback hadn't called ctx_manager.__exit__, the started-then-
        # abandoned span would still be current here.
        assert trace.get_current_span() is outer_current_span_before

        # The _AgentContext instance has all token / span / ctx_manager refs
        # cleared — _end_span will be a clean no-op when __exit__ runs.
        ctx = captured["ctx"]
        assert ctx._span is None
        assert ctx._otel_token is None
        assert ctx._session_token is None
        assert ctx._conversation_token is None
        assert ctx._agent_span_token is None
        assert ctx._pending_tool_token is None


class TestAgentEndSpanFaults:
    """Faults during _end_span must not corrupt the user's return value or
    replace the user's exception with a telemetry exception.
    """

    def test_agent_end_span_set_status_raises_user_value_still_returned(
        self, monkeypatch: pytest.MonkeyPatch, caplog: pytest.LogCaptureFixture
    ) -> None:
        sdk, _ = _build_sdk()
        real_tracer = sdk.get_tracer("struct-sdk")
        throwing_tracer = make_throwing_tracer(
            real_tracer,
            lambda real_span: ThrowingSpan(real_span, method_to_break="set_status"),
        )
        _install_throwing_tracer(monkeypatch, sdk, throwing_tracer)

        @sdk.agent(name="set-status-fail")
        def my_agent() -> str:
            return "value"

        with caplog.at_level(logging.WARNING, logger="struct_sdk"):
            result = my_agent()

        assert result == "value"
        _expect_quiet(caplog)

    def test_agent_end_span_record_exception_raises_with_user_exception(
        self, monkeypatch: pytest.MonkeyPatch
    ) -> None:
        sdk, _ = _build_sdk()
        real_tracer = sdk.get_tracer("struct-sdk")
        throwing_tracer = make_throwing_tracer(
            real_tracer,
            lambda real_span: ThrowingSpan(real_span, method_to_break="record_exception"),
        )
        _install_throwing_tracer(monkeypatch, sdk, throwing_tracer)

        user_err = RuntimeError("oops")

        @sdk.agent(name="record-exception-fail")
        def my_agent() -> None:
            raise user_err

        with pytest.raises(RuntimeError) as excinfo:
            my_agent()
        assert excinfo.value is user_err

    def test_agent_end_span_detach_raises(
        self, monkeypatch: pytest.MonkeyPatch, caplog: pytest.LogCaptureFixture
    ) -> None:
        # Teardown detaches the OTel context via _detach_current_span ->
        # _otel_context.detach. If detach faults (a cross-context edge the task
        # guard didn't catch), _end_span's _safe wrapper must swallow it: the
        # user's return value is preserved and a WARN is logged, NOT a raise.
        sdk, _ = _build_sdk()

        real_detach = core._otel_context.detach

        def faulty_detach(token: Any) -> Any:
            real_detach(token)
            raise RuntimeError("detach boom")

        monkeypatch.setattr(core._otel_context, "detach", faulty_detach)

        @sdk.agent(name="detach-fail")
        def my_agent() -> str:
            return "value"

        with caplog.at_level(logging.WARNING, logger="struct_sdk"):
            result = my_agent()

        assert result == "value"
        _expect_quiet(caplog)

    def test_agent_end_span_span_end_raises(
        self, monkeypatch: pytest.MonkeyPatch, caplog: pytest.LogCaptureFixture
    ) -> None:
        sdk, _ = _build_sdk()
        real_tracer = sdk.get_tracer("struct-sdk")
        throwing_tracer = make_throwing_tracer(
            real_tracer,
            lambda real_span: ThrowingSpan(real_span, method_to_break="end"),
        )
        _install_throwing_tracer(monkeypatch, sdk, throwing_tracer)

        @sdk.agent(name="end-fail")
        def my_agent() -> str:
            return "value"

        with caplog.at_level(logging.WARNING, logger="struct_sdk"):
            result = my_agent()

        assert result == "value"
        _expect_quiet(caplog)

    def test_agent_end_span_contextvars_always_reset(
        self, monkeypatch: pytest.MonkeyPatch, caplog: pytest.LogCaptureFixture
    ) -> None:
        """A failing _end_span (after a successful _start_span) must still reset contextvars."""
        sdk, _ = _build_sdk()
        real_tracer = sdk.get_tracer("struct-sdk")
        throwing_tracer = make_throwing_tracer(
            real_tracer,
            # Break ``end`` so _start_span succeeds, _end_span fails on span.end()
            lambda real_span: ThrowingSpan(real_span, method_to_break="end"),
        )
        _install_throwing_tracer(monkeypatch, sdk, throwing_tracer)

        outer_session = core._current_session_id.get(None)
        outer_agent_span = core._current_agent_span.get(None)
        outer_pending = core._pending_tool_calls.get(None)

        @sdk.agent(name="reset-test", session_id="sess-xyz")
        def my_agent() -> str:
            # Inside, contextvars are set.
            assert core._current_session_id.get(None) == "sess-xyz"
            return "ran"

        with caplog.at_level(logging.WARNING, logger="struct_sdk"):
            assert my_agent() == "ran"

        # After the call, the outer scope is restored.
        assert core._current_session_id.get(None) == outer_session
        assert core._current_agent_span.get(None) == outer_agent_span
        assert core._pending_tool_calls.get(None) == outer_pending


class TestToolStartSpanFaults:
    def test_tool_start_span_tracer_raises_user_function_still_runs(
        self, monkeypatch: pytest.MonkeyPatch, caplog: pytest.LogCaptureFixture
    ) -> None:
        sdk, _ = _build_sdk()
        _install_throwing_tracer(monkeypatch, sdk, _BoomTracer())

        @sdk.tool(name="search")
        def search(query: str) -> list[str]:
            return [f"result for {query}"]

        with caplog.at_level(logging.WARNING, logger="struct_sdk"):
            result = search(query="hi")

        assert result == ["result for hi"]
        _expect_quiet(caplog)

    def test_tool_start_span_set_attribute_raises_user_function_still_runs(
        self, monkeypatch: pytest.MonkeyPatch, caplog: pytest.LogCaptureFixture
    ) -> None:
        sdk, _ = _build_sdk()
        real_tracer = sdk.get_tracer("struct-sdk")
        throwing_tracer = make_throwing_tracer(
            real_tracer,
            lambda real_span: ThrowingSpan(real_span, method_to_break="set_attribute"),
        )
        _install_throwing_tracer(monkeypatch, sdk, throwing_tracer)

        @sdk.tool(name="multiply")
        def multiply(x: int, y: int) -> int:
            return x * y

        with caplog.at_level(logging.WARNING, logger="struct_sdk"):
            result = multiply(x=3, y=4)

        assert result == 12
        _expect_quiet(caplog)


class TestToolEndSpanFaults:
    def test_tool_end_span_set_status_raises_user_value_still_returned(
        self, monkeypatch: pytest.MonkeyPatch, caplog: pytest.LogCaptureFixture
    ) -> None:
        sdk, _ = _build_sdk()
        real_tracer = sdk.get_tracer("struct-sdk")
        throwing_tracer = make_throwing_tracer(
            real_tracer,
            lambda real_span: ThrowingSpan(real_span, method_to_break="set_status"),
        )
        _install_throwing_tracer(monkeypatch, sdk, throwing_tracer)

        @sdk.tool(name="echo")
        def echo(value: str) -> str:
            return value

        with caplog.at_level(logging.WARNING, logger="struct_sdk"):
            result = echo(value="hello")

        assert result == "hello"
        _expect_quiet(caplog)

    def test_tool_end_span_record_exception_raises_with_user_exception(
        self, monkeypatch: pytest.MonkeyPatch
    ) -> None:
        sdk, _ = _build_sdk()
        real_tracer = sdk.get_tracer("struct-sdk")
        throwing_tracer = make_throwing_tracer(
            real_tracer,
            lambda real_span: ThrowingSpan(real_span, method_to_break="record_exception"),
        )
        _install_throwing_tracer(monkeypatch, sdk, throwing_tracer)

        user_err = ValueError("tool blew up")

        @sdk.tool(name="failing")
        def failing() -> None:
            raise user_err

        with pytest.raises(ValueError) as excinfo:
            failing()
        assert excinfo.value is user_err


class TestAgentToolNested:
    def test_nested_agent_under_failing_outer_agent(
        self, monkeypatch: pytest.MonkeyPatch, caplog: pytest.LogCaptureFixture
    ) -> None:
        """Outer @sdk.agent() has a failing _start_span; inner @sdk.agent() still runs."""
        sdk, _ = _build_sdk()
        _install_throwing_tracer(monkeypatch, sdk, _BoomTracer())

        @sdk.agent(name="inner")
        def inner_agent() -> int:
            return 99

        @sdk.agent(name="outer")
        def outer_agent() -> int:
            return inner_agent()

        with caplog.at_level(logging.WARNING, logger="struct_sdk"):
            result = outer_agent()

        assert result == 99

    def test_tool_inside_failing_agent_runs(
        self, monkeypatch: pytest.MonkeyPatch, caplog: pytest.LogCaptureFixture
    ) -> None:
        """Outer @sdk.agent() has failing _start_span; tool inside still runs and returns real value."""
        sdk, _ = _build_sdk()
        _install_throwing_tracer(monkeypatch, sdk, _BoomTracer())

        @sdk.tool(name="lookup")
        def lookup(key: str) -> str:
            return f"value-of-{key}"

        @sdk.agent(name="outer")
        def outer_agent() -> str:
            return lookup(key="abc")

        with caplog.at_level(logging.WARNING, logger="struct_sdk"):
            result = outer_agent()

        assert result == "value-of-abc"


class TestAgentToolAsync:
    @pytest.mark.asyncio()
    async def test_async_agent_start_span_raises_user_coroutine_still_runs(
        self, monkeypatch: pytest.MonkeyPatch, caplog: pytest.LogCaptureFixture
    ) -> None:
        sdk, _ = _build_sdk()
        _install_throwing_tracer(monkeypatch, sdk, _BoomTracer())

        @sdk.agent(name="async-agent")
        async def my_agent() -> str:
            return "async-ran"

        with caplog.at_level(logging.WARNING, logger="struct_sdk"):
            result = await my_agent()

        assert result == "async-ran"
        _expect_quiet(caplog)

    @pytest.mark.asyncio()
    async def test_async_tool_aenter_raises_user_coroutine_still_runs(
        self, monkeypatch: pytest.MonkeyPatch, caplog: pytest.LogCaptureFixture
    ) -> None:
        sdk, _ = _build_sdk()
        _install_throwing_tracer(monkeypatch, sdk, _BoomTracer())

        @sdk.tool(name="async-tool")
        async def my_tool(x: int) -> int:
            return x * 2

        with caplog.at_level(logging.WARNING, logger="struct_sdk"):
            result = await my_tool(x=21)

        assert result == 42
        _expect_quiet(caplog)

    @pytest.mark.asyncio()
    async def test_async_agent_end_span_failures_dont_leak_user_exception(
        self, monkeypatch: pytest.MonkeyPatch
    ) -> None:
        sdk, _ = _build_sdk()
        real_tracer = sdk.get_tracer("struct-sdk")
        throwing_tracer = make_throwing_tracer(
            real_tracer,
            lambda real_span: ThrowingSpan(real_span, method_to_break="record_exception"),
        )
        _install_throwing_tracer(monkeypatch, sdk, throwing_tracer)

        user_err = RuntimeError("async oops")

        @sdk.agent(name="async-record-fail")
        async def my_agent() -> None:
            raise user_err

        with pytest.raises(RuntimeError) as excinfo:
            await my_agent()
        assert excinfo.value is user_err


class TestAgentToolHealthyPath:
    """No regression — healthy path emits the same telemetry T1-T3 left in place."""

    def test_healthy_path_agent_decorator_creates_span_with_expected_attrs(self) -> None:
        sdk, exporter = _build_sdk()

        observed_inside: dict[str, Any] = {}

        @sdk.agent(name="healthy-agent", session_id="sess-healthy")
        def my_agent() -> str:
            observed_inside["session_id"] = core._current_session_id.get(None)
            observed_inside["conversation_id"] = core._current_conversation_id.get(None)
            observed_inside["agent_span"] = core._current_agent_span.get(None)
            return "ok"

        outer_session_before = core._current_session_id.get(None)

        assert my_agent() == "ok"

        # Inside the agent, contextvars were set.
        assert observed_inside["session_id"] == "sess-healthy"
        assert observed_inside["conversation_id"] == "sess-healthy"
        assert observed_inside["agent_span"] is not None

        # After the call, contextvars are reset.
        assert core._current_session_id.get(None) == outer_session_before

        spans = exporter.get_finished_spans()
        agent_spans = [s for s in spans if s.name == "invoke_agent healthy-agent"]
        assert len(agent_spans) == 1
        attrs = dict(agent_spans[0].attributes or {})
        assert attrs["gen_ai.operation.name"] == "invoke_agent"
        # No chat call ran inside this agent, so no provider is known — the
        # attribute is omitted (never a framework name like "struct").
        assert "gen_ai.provider.name" not in attrs
        assert attrs["gen_ai.agent.name"] == "healthy-agent"
        assert attrs["gen_ai.conversation.id"] == "sess-healthy"
        assert agent_spans[0].status.status_code.name == "OK"

    def test_healthy_path_tool_decorator_creates_span_with_expected_attrs(self) -> None:
        sdk, exporter = _build_sdk()

        @sdk.tool(name="healthy-tool", tool_call_id="call-xyz")
        def my_tool(value: str) -> str:
            return value.upper()

        assert my_tool(value="hi") == "HI"

        spans = exporter.get_finished_spans()
        tool_spans = [s for s in spans if s.name == "execute_tool healthy-tool"]
        assert len(tool_spans) == 1
        attrs = dict(tool_spans[0].attributes or {})
        assert attrs["gen_ai.operation.name"] == "execute_tool"
        # The spec's execute_tool span defines no gen_ai.provider.name.
        assert "gen_ai.provider.name" not in attrs
        assert attrs["gen_ai.tool.name"] == "healthy-tool"
        assert attrs["gen_ai.tool.call.id"] == "call-xyz"
        assert tool_spans[0].status.status_code.name == "OK"


# ---------------------------------------------------------------------------
# T5: LangChain StructCallbackHandler fault isolation
# ---------------------------------------------------------------------------


def _serialized(class_name: str, module_path: str = "langchain_core") -> dict[str, Any]:
    """Minimal Serialized dict as LangChain would pass it."""
    return {"lc": 1, "type": "constructor", "id": [module_path, class_name]}


def _make_message(cls_name: str, **kwargs: Any) -> Any:
    """Build a dummy LangChain message object with the expected class name."""
    attrs = {
        "content": kwargs.get("content", ""),
        "tool_calls": kwargs.get("tool_calls", []),
        "usage_metadata": kwargs.get("usage_metadata", {}),
        "response_metadata": kwargs.get("response_metadata", {}),
        "tool_call_id": kwargs.get("tool_call_id", ""),
        "id": kwargs.get("id", None),
    }
    klass = type(cls_name, (), {})
    m = klass()
    for k, v in attrs.items():
        setattr(m, k, v)
    return m


def _make_llm_result(message: Any) -> Any:
    """Build a dummy LLMResult with one ChatGeneration carrying `message`."""
    gen = MagicMock()
    gen.message = message
    gen.text = getattr(message, "content", "")
    result = MagicMock()
    result.generations = [[gen]]
    result.llm_output = None
    return result


def _build_handler(
    *,
    tracer: Any = None,
) -> tuple[StructCallbackHandler, _InMemorySpanExporter, StructSDK]:
    """Build a StructCallbackHandler against a real SDK + in-memory exporter.

    If ``tracer`` is None, the handler uses the SDK's real tracer. Otherwise
    the supplied tracer (typically a ThrowingTracer) is used so a chosen
    method on every span faults.
    """
    sdk, exporter = _build_sdk(content_capture=ContentCaptureMode.SPAN_AND_EVENT)
    real_tracer = tracer if tracer is not None else sdk.get_tracer("struct-sdk-langchain")
    handler = StructCallbackHandler(
        sdk,
        real_tracer,
        sdk.get_logger("struct-sdk-langchain") if sdk.emit_events else None,
    )
    return handler, exporter, sdk


def _start_chain(handler: StructCallbackHandler, *, name: str = "Orchestrator") -> uuid.UUID:
    """Fire on_chain_start for an agent-class chain. Returns the run_id."""
    run_id = uuid.uuid4()
    handler.on_chain_start(
        _serialized("CompiledStateGraph"),
        {"messages": []},
        run_id=run_id,
        name=name,
    )
    return run_id


def _start_chat(handler: StructCallbackHandler) -> uuid.UUID:
    run_id = uuid.uuid4()
    handler.on_chat_model_start(
        _serialized("ChatOpenAI", module_path="langchain_openai"),
        [[_make_message("HumanMessage", content="hi")]],
        run_id=run_id,
        invocation_params={"model": "gpt-4o", "temperature": 0.7},
    )
    return run_id


def _start_llm(handler: StructCallbackHandler) -> uuid.UUID:
    run_id = uuid.uuid4()
    handler.on_llm_start(
        _serialized("ChatOpenAI", module_path="langchain_openai"),
        ["hello"],
        run_id=run_id,
        invocation_params={"model": "gpt-4o"},
    )
    return run_id


def _start_tool(handler: StructCallbackHandler) -> uuid.UUID:
    run_id = uuid.uuid4()
    handler.on_tool_start(
        _serialized("search"),
        "query=hi",
        run_id=run_id,
        name="search",
    )
    return run_id


def _start_retriever(handler: StructCallbackHandler) -> uuid.UUID:
    run_id = uuid.uuid4()
    handler.on_retriever_start(
        _serialized("Chroma"),
        "what is x?",
        run_id=run_id,
        name="vector-search",
    )
    return run_id


class TestLangchainOnChainStartFaults:
    """on_chain_start telemetry faults must not propagate to LangChain."""

    def test_on_chain_start_create_span_raises_does_not_propagate(
        self, caplog: pytest.LogCaptureFixture
    ) -> None:
        handler, _, _ = _build_handler(tracer=_BoomTracer())

        run_id = uuid.uuid4()
        with caplog.at_level(logging.WARNING, logger="struct_sdk"):
            handler.on_chain_start(
                _serialized("CompiledStateGraph"),
                {"messages": []},
                run_id=run_id,
                name="Orchestrator",
            )

        # Run state was still recorded (so on_chain_end can pop it).
        state = handler._runs.get(str(run_id))
        assert state is not None
        assert state.span is None
        # End must not raise either.
        handler.on_chain_end({}, run_id=run_id)
        assert str(run_id) not in handler._runs
        _expect_quiet(caplog)

    def test_on_chain_start_set_attribute_raises_does_not_propagate(
        self, caplog: pytest.LogCaptureFixture
    ) -> None:
        sdk, exporter = _build_sdk(content_capture=ContentCaptureMode.SPAN_AND_EVENT)
        real_tracer = sdk.get_tracer("struct-sdk-langchain")
        throwing_tracer = make_throwing_tracer(
            real_tracer,
            lambda real_span: ThrowingSpan(real_span, method_to_break="set_attribute"),
        )
        handler = StructCallbackHandler(
            sdk, throwing_tracer, sdk.get_logger("struct-sdk-langchain"),
        )

        run_id = uuid.uuid4()
        with caplog.at_level(logging.WARNING, logger="struct_sdk"):
            handler.on_chain_start(
                _serialized("CompiledStateGraph"),
                {"messages": []},
                run_id=run_id,
                name="Orchestrator",
            )

        # The span was created — it just couldn't accept attributes.
        # Run state IS recorded so the end callback can clean up.
        state = handler._runs.get(str(run_id))
        assert state is not None
        assert state.span is not None
        # End must run cleanly.
        handler.on_chain_end({}, run_id=run_id)
        _expect_quiet(caplog)

    def test_on_chain_start_helper_raises_does_not_propagate(
        self, monkeypatch: pytest.MonkeyPatch, caplog: pytest.LogCaptureFixture
    ) -> None:
        # ``on_chain_start`` doesn't call ``_set_request_attrs``; the equivalent
        # internal helper here is the bookkeeping that builds the agent_name.
        # Patch ``_extract_class_name`` to raise — it's invoked from within the
        # set_attrs block when computing the agent name fallback.
        handler, _, _ = _build_handler()

        def boom(*args: Any, **kwargs: Any) -> Any:
            raise RuntimeError("extract class name boom")

        monkeypatch.setattr(langchain_mod, "_extract_class_name", boom)

        run_id = uuid.uuid4()
        with caplog.at_level(logging.WARNING, logger="struct_sdk"):
            # Pass an empty run_name + serialized that triggers the lookup.
            handler.on_chain_start(
                _serialized("CompiledStateGraph"),
                {"messages": []},
                run_id=run_id,
                run_type="agent",  # forces agent path, name fallback uses _extract_class_name
            )

        # End must still work without raising.
        handler.on_chain_end({}, run_id=run_id)
        _expect_quiet(caplog)


class TestLangchainOnChainEndFaults:
    """on_chain_end telemetry faults must end the span and not propagate."""

    def test_on_chain_end_set_status_raises_no_leaked_span(
        self, caplog: pytest.LogCaptureFixture
    ) -> None:
        sdk, exporter = _build_sdk(content_capture=ContentCaptureMode.SPAN_AND_EVENT)
        real_tracer = sdk.get_tracer("struct-sdk-langchain")
        throwing_tracer = make_throwing_tracer(
            real_tracer,
            lambda real_span: ThrowingSpan(real_span, method_to_break="set_status"),
        )
        handler = StructCallbackHandler(
            sdk, throwing_tracer, sdk.get_logger("struct-sdk-langchain"),
        )

        run_id = _start_chain(handler)

        with caplog.at_level(logging.WARNING, logger="struct_sdk"):
            handler.on_chain_end({}, run_id=run_id)

        # span.end() must have been called, so the span gets exported.
        agent_spans = [
            s for s in exporter.get_finished_spans()
            if s.name.startswith("invoke_agent ")
        ]
        assert len(agent_spans) == 1
        _expect_quiet(caplog)

    def test_on_chain_end_record_pending_tool_calls_raises_span_still_ended(
        self, monkeypatch: pytest.MonkeyPatch, caplog: pytest.LogCaptureFixture
    ) -> None:
        # on_chain_end doesn't currently record tool calls — but if any
        # helper invoked from end-path raises, the span still ends.
        # Use set_attribute fault as a proxy for "auxiliary helper raises";
        # then verify the span still got exported.
        sdk, exporter = _build_sdk(content_capture=ContentCaptureMode.SPAN_AND_EVENT)
        real_tracer = sdk.get_tracer("struct-sdk-langchain")
        throwing_tracer = make_throwing_tracer(
            real_tracer,
            lambda real_span: ThrowingSpan(real_span, method_to_break="set_attribute"),
        )
        handler = StructCallbackHandler(
            sdk, throwing_tracer, sdk.get_logger("struct-sdk-langchain"),
        )

        run_id = _start_chain(handler)

        with caplog.at_level(logging.WARNING, logger="struct_sdk"):
            handler.on_chain_end({}, run_id=run_id)

        agent_spans = [
            s for s in exporter.get_finished_spans()
            if s.name.startswith("invoke_agent ")
        ]
        assert len(agent_spans) == 1

    def test_on_chain_end_span_end_raises_does_not_propagate(
        self, caplog: pytest.LogCaptureFixture
    ) -> None:
        sdk, _ = _build_sdk(content_capture=ContentCaptureMode.SPAN_AND_EVENT)
        real_tracer = sdk.get_tracer("struct-sdk-langchain")
        throwing_tracer = make_throwing_tracer(
            real_tracer,
            lambda real_span: ThrowingSpan(real_span, method_to_break="end"),
        )
        handler = StructCallbackHandler(
            sdk, throwing_tracer, sdk.get_logger("struct-sdk-langchain"),
        )

        run_id = _start_chain(handler)

        with caplog.at_level(logging.WARNING, logger="struct_sdk"):
            # No exception must propagate.
            handler.on_chain_end({}, run_id=run_id)

        _expect_quiet(caplog)


class TestLangchainOnChainErrorFaults:
    def test_on_chain_error_record_exception_raises_span_still_ended(
        self, caplog: pytest.LogCaptureFixture
    ) -> None:
        sdk, exporter = _build_sdk(content_capture=ContentCaptureMode.SPAN_AND_EVENT)
        real_tracer = sdk.get_tracer("struct-sdk-langchain")
        throwing_tracer = make_throwing_tracer(
            real_tracer,
            lambda real_span: ThrowingSpan(real_span, method_to_break="record_exception"),
        )
        handler = StructCallbackHandler(
            sdk, throwing_tracer, sdk.get_logger("struct-sdk-langchain"),
        )

        run_id = _start_chain(handler)

        with caplog.at_level(logging.WARNING, logger="struct_sdk"):
            handler.on_chain_error(RuntimeError("oops"), run_id=run_id)

        agent_spans = [
            s for s in exporter.get_finished_spans()
            if s.name.startswith("invoke_agent ")
        ]
        assert len(agent_spans) == 1
        _expect_quiet(caplog)

    def test_on_chain_error_set_status_raises_does_not_propagate(
        self, caplog: pytest.LogCaptureFixture
    ) -> None:
        sdk, exporter = _build_sdk(content_capture=ContentCaptureMode.SPAN_AND_EVENT)
        real_tracer = sdk.get_tracer("struct-sdk-langchain")
        throwing_tracer = make_throwing_tracer(
            real_tracer,
            lambda real_span: ThrowingSpan(real_span, method_to_break="set_status"),
        )
        handler = StructCallbackHandler(
            sdk, throwing_tracer, sdk.get_logger("struct-sdk-langchain"),
        )

        run_id = _start_chain(handler)

        with caplog.at_level(logging.WARNING, logger="struct_sdk"):
            handler.on_chain_error(RuntimeError("boom"), run_id=run_id)

        agent_spans = [
            s for s in exporter.get_finished_spans()
            if s.name.startswith("invoke_agent ")
        ]
        assert len(agent_spans) == 1
        _expect_quiet(caplog)


class TestLangchainOnChatModelStartFaults:
    def test_on_chat_model_start_set_attribute_raises_does_not_propagate(
        self, caplog: pytest.LogCaptureFixture
    ) -> None:
        sdk, _ = _build_sdk(content_capture=ContentCaptureMode.SPAN_AND_EVENT)
        real_tracer = sdk.get_tracer("struct-sdk-langchain")
        throwing_tracer = make_throwing_tracer(
            real_tracer,
            lambda real_span: ThrowingSpan(real_span, method_to_break="set_attribute"),
        )
        handler = StructCallbackHandler(
            sdk, throwing_tracer, sdk.get_logger("struct-sdk-langchain"),
        )

        run_id = uuid.uuid4()
        with caplog.at_level(logging.WARNING, logger="struct_sdk"):
            handler.on_chat_model_start(
                _serialized("ChatOpenAI", module_path="langchain_openai"),
                [[_make_message("HumanMessage", content="hi")]],
                run_id=run_id,
                invocation_params={"model": "gpt-4o", "temperature": 0.7},
            )

        # Run state recorded so end can pop it.
        assert handler._runs.get(str(run_id)) is not None
        # End must not raise.
        handler.on_llm_end(
            _make_llm_result(_make_message("AIMessage", content="ok")), run_id=run_id
        )
        _expect_quiet(caplog)


class TestLangchainOnLLMStartFaults:
    def test_on_llm_start_helper_raises_does_not_propagate(
        self, monkeypatch: pytest.MonkeyPatch, caplog: pytest.LogCaptureFixture
    ) -> None:
        handler, _, _ = _build_handler()

        def boom(span: Any, invocation: dict[str, Any]) -> None:
            raise RuntimeError("set request attrs boom")

        monkeypatch.setattr(langchain_mod, "_set_request_attrs", boom)

        run_id = uuid.uuid4()
        with caplog.at_level(logging.WARNING, logger="struct_sdk"):
            handler.on_llm_start(
                _serialized("ChatOpenAI", module_path="langchain_openai"),
                ["hello"],
                run_id=run_id,
                invocation_params={"model": "gpt-4o"},
            )

        # Run state still present.
        assert handler._runs.get(str(run_id)) is not None
        # End must work cleanly.
        handler.on_llm_end(
            _make_llm_result(_make_message("AIMessage", content="ok")), run_id=run_id
        )
        _expect_quiet(caplog)

    def test_on_llm_start_record_content_raises(
        self, monkeypatch: pytest.MonkeyPatch, caplog: pytest.LogCaptureFixture
    ) -> None:
        # ``on_llm_start`` calls ``on_chat_model_start`` which hands the input
        # messages to ``record_content``. Patch that to raise; the callback must
        # swallow.
        handler, _, _ = _build_handler()

        def boom(*args: Any, **kwargs: Any) -> None:
            raise RuntimeError("record boom")

        monkeypatch.setattr(langchain_mod, "record_content", boom)

        run_id = uuid.uuid4()
        with caplog.at_level(logging.WARNING, logger="struct_sdk"):
            handler.on_llm_start(
                _serialized("ChatOpenAI", module_path="langchain_openai"),
                ["hello"],
                run_id=run_id,
                invocation_params={"model": "gpt-4o"},
            )

        assert handler._runs.get(str(run_id)) is not None
        handler.on_llm_end(
            _make_llm_result(_make_message("AIMessage", content="ok")), run_id=run_id
        )
        _expect_quiet(caplog)


class TestLangchainOnLLMEndFaults:
    def test_on_llm_end_set_response_attrs_raises_span_still_ended(
        self, monkeypatch: pytest.MonkeyPatch, caplog: pytest.LogCaptureFixture
    ) -> None:
        sdk, exporter = _build_sdk(content_capture=ContentCaptureMode.SPAN_AND_EVENT)
        handler = StructCallbackHandler(
            sdk,
            sdk.get_tracer("struct-sdk-langchain"),
            sdk.get_logger("struct-sdk-langchain"),
        )

        def boom(*args: Any, **kwargs: Any) -> None:
            raise RuntimeError("set response attrs boom")

        monkeypatch.setattr(langchain_mod, "_set_llm_response_attrs", boom)

        run_id = _start_chat(handler)

        with caplog.at_level(logging.WARNING, logger="struct_sdk"):
            handler.on_llm_end(
                _make_llm_result(_make_message("AIMessage", content="ok")),
                run_id=run_id,
            )

        chat_spans = [
            s for s in exporter.get_finished_spans()
            if s.name.startswith("chat ")
        ]
        assert len(chat_spans) == 1
        _expect_quiet(caplog)

    def test_on_llm_end_record_pending_tool_calls_raises(
        self, monkeypatch: pytest.MonkeyPatch, caplog: pytest.LogCaptureFixture
    ) -> None:
        sdk, exporter = _build_sdk(content_capture=ContentCaptureMode.SPAN_AND_EVENT)
        handler = StructCallbackHandler(
            sdk,
            sdk.get_tracer("struct-sdk-langchain"),
            sdk.get_logger("struct-sdk-langchain"),
        )

        def boom(pairs: Any) -> None:
            raise RuntimeError("push pending boom")

        monkeypatch.setattr(langchain_mod, "_push_pending_tool_calls", boom)

        run_id = _start_chat(handler)

        with caplog.at_level(logging.WARNING, logger="struct_sdk"):
            handler.on_llm_end(
                _make_llm_result(
                    _make_message(
                        "AIMessage",
                        content="",
                        tool_calls=[{"name": "search", "id": "call_abc", "args": {}}],
                        response_metadata={"finish_reason": "tool_calls"},
                    )
                ),
                run_id=run_id,
            )

        chat_spans = [
            s for s in exporter.get_finished_spans()
            if s.name.startswith("chat ")
        ]
        assert len(chat_spans) == 1
        _expect_quiet(caplog)

    def test_on_llm_end_set_status_raises_span_still_ended(
        self, caplog: pytest.LogCaptureFixture
    ) -> None:
        sdk, exporter = _build_sdk(content_capture=ContentCaptureMode.SPAN_AND_EVENT)
        real_tracer = sdk.get_tracer("struct-sdk-langchain")
        throwing_tracer = make_throwing_tracer(
            real_tracer,
            lambda real_span: ThrowingSpan(real_span, method_to_break="set_status"),
        )
        handler = StructCallbackHandler(
            sdk, throwing_tracer, sdk.get_logger("struct-sdk-langchain"),
        )

        run_id = _start_chat(handler)

        with caplog.at_level(logging.WARNING, logger="struct_sdk"):
            handler.on_llm_end(
                _make_llm_result(_make_message("AIMessage", content="ok")),
                run_id=run_id,
            )

        chat_spans = [
            s for s in exporter.get_finished_spans()
            if s.name.startswith("chat ")
        ]
        assert len(chat_spans) == 1
        _expect_quiet(caplog)

    def test_on_llm_end_span_end_raises_does_not_propagate(
        self, caplog: pytest.LogCaptureFixture
    ) -> None:
        sdk, _ = _build_sdk(content_capture=ContentCaptureMode.SPAN_AND_EVENT)
        real_tracer = sdk.get_tracer("struct-sdk-langchain")
        throwing_tracer = make_throwing_tracer(
            real_tracer,
            lambda real_span: ThrowingSpan(real_span, method_to_break="end"),
        )
        handler = StructCallbackHandler(
            sdk, throwing_tracer, sdk.get_logger("struct-sdk-langchain"),
        )

        run_id = _start_chat(handler)

        with caplog.at_level(logging.WARNING, logger="struct_sdk"):
            handler.on_llm_end(
                _make_llm_result(_make_message("AIMessage", content="ok")),
                run_id=run_id,
            )
        _expect_quiet(caplog)


class TestLangchainOnLLMErrorFaults:
    """on_llm_error telemetry faults must end the span and not propagate.

    The implementation calls ``_record_error`` (which itself calls
    ``set_attribute``, ``set_status``, and ``record_exception`` on the span)
    inside ``_safe``, then calls ``span.end()`` inside another ``_safe``. The
    tests below break each underlying span method to verify the callback
    completes cleanly and the span is still ended.
    """

    def test_on_llm_error_record_exception_raises_span_still_ended(
        self, caplog: pytest.LogCaptureFixture
    ) -> None:
        sdk, exporter = _build_sdk(content_capture=ContentCaptureMode.SPAN_AND_EVENT)
        real_tracer = sdk.get_tracer("struct-sdk-langchain")
        throwing_tracer = make_throwing_tracer(
            real_tracer,
            lambda real_span: ThrowingSpan(real_span, method_to_break="record_exception"),
        )
        handler = StructCallbackHandler(
            sdk, throwing_tracer, sdk.get_logger("struct-sdk-langchain"),
        )

        run_id = _start_chat(handler)

        with caplog.at_level(logging.WARNING, logger="struct_sdk"):
            handler.on_llm_error(RuntimeError("llm boom"), run_id=run_id)

        chat_spans = [
            s for s in exporter.get_finished_spans()
            if s.name.startswith("chat ")
        ]
        assert len(chat_spans) == 1
        # Run state must be popped so a subsequent end/error is a no-op.
        assert str(run_id) not in handler._runs
        _expect_quiet(caplog)

    def test_on_llm_error_set_status_raises_span_still_ended(
        self, caplog: pytest.LogCaptureFixture
    ) -> None:
        sdk, exporter = _build_sdk(content_capture=ContentCaptureMode.SPAN_AND_EVENT)
        real_tracer = sdk.get_tracer("struct-sdk-langchain")
        throwing_tracer = make_throwing_tracer(
            real_tracer,
            lambda real_span: ThrowingSpan(real_span, method_to_break="set_status"),
        )
        handler = StructCallbackHandler(
            sdk, throwing_tracer, sdk.get_logger("struct-sdk-langchain"),
        )

        run_id = _start_chat(handler)

        with caplog.at_level(logging.WARNING, logger="struct_sdk"):
            handler.on_llm_error(RuntimeError("llm boom"), run_id=run_id)

        chat_spans = [
            s for s in exporter.get_finished_spans()
            if s.name.startswith("chat ")
        ]
        assert len(chat_spans) == 1
        assert str(run_id) not in handler._runs
        _expect_quiet(caplog)

    def test_on_llm_error_span_end_raises_does_not_propagate(
        self, caplog: pytest.LogCaptureFixture
    ) -> None:
        sdk, _ = _build_sdk(content_capture=ContentCaptureMode.SPAN_AND_EVENT)
        real_tracer = sdk.get_tracer("struct-sdk-langchain")
        throwing_tracer = make_throwing_tracer(
            real_tracer,
            lambda real_span: ThrowingSpan(real_span, method_to_break="end"),
        )
        handler = StructCallbackHandler(
            sdk, throwing_tracer, sdk.get_logger("struct-sdk-langchain"),
        )

        run_id = _start_chat(handler)

        with caplog.at_level(logging.WARNING, logger="struct_sdk"):
            # No exception must propagate.
            handler.on_llm_error(RuntimeError("llm boom"), run_id=run_id)

        # Run state was still popped before the span.end() fault.
        assert str(run_id) not in handler._runs
        _expect_quiet(caplog)


class TestLangchainOnToolFaults:
    def test_on_tool_start_set_attribute_raises_does_not_propagate(
        self, caplog: pytest.LogCaptureFixture
    ) -> None:
        sdk, _ = _build_sdk(content_capture=ContentCaptureMode.SPAN_AND_EVENT)
        real_tracer = sdk.get_tracer("struct-sdk-langchain")
        throwing_tracer = make_throwing_tracer(
            real_tracer,
            lambda real_span: ThrowingSpan(real_span, method_to_break="set_attribute"),
        )
        handler = StructCallbackHandler(
            sdk, throwing_tracer, sdk.get_logger("struct-sdk-langchain"),
        )

        run_id = uuid.uuid4()
        with caplog.at_level(logging.WARNING, logger="struct_sdk"):
            handler.on_tool_start(
                _serialized("search"),
                "query=hi",
                run_id=run_id,
                name="search",
            )

        assert handler._runs.get(str(run_id)) is not None
        handler.on_tool_end("ok", run_id=run_id)
        _expect_quiet(caplog)

    def test_on_tool_end_set_status_raises_span_still_ended(
        self, caplog: pytest.LogCaptureFixture
    ) -> None:
        sdk, exporter = _build_sdk(content_capture=ContentCaptureMode.SPAN_AND_EVENT)
        real_tracer = sdk.get_tracer("struct-sdk-langchain")
        throwing_tracer = make_throwing_tracer(
            real_tracer,
            lambda real_span: ThrowingSpan(real_span, method_to_break="set_status"),
        )
        handler = StructCallbackHandler(
            sdk, throwing_tracer, sdk.get_logger("struct-sdk-langchain"),
        )

        run_id = _start_tool(handler)

        with caplog.at_level(logging.WARNING, logger="struct_sdk"):
            handler.on_tool_end("ok", run_id=run_id)

        tool_spans = [
            s for s in exporter.get_finished_spans()
            if s.name.startswith("execute_tool ")
        ]
        assert len(tool_spans) == 1
        _expect_quiet(caplog)

    def test_on_tool_error_record_exception_raises_span_still_ended(
        self, caplog: pytest.LogCaptureFixture
    ) -> None:
        sdk, exporter = _build_sdk(content_capture=ContentCaptureMode.SPAN_AND_EVENT)
        real_tracer = sdk.get_tracer("struct-sdk-langchain")
        throwing_tracer = make_throwing_tracer(
            real_tracer,
            lambda real_span: ThrowingSpan(real_span, method_to_break="record_exception"),
        )
        handler = StructCallbackHandler(
            sdk, throwing_tracer, sdk.get_logger("struct-sdk-langchain"),
        )

        run_id = _start_tool(handler)

        with caplog.at_level(logging.WARNING, logger="struct_sdk"):
            handler.on_tool_error(RuntimeError("tool boom"), run_id=run_id)

        tool_spans = [
            s for s in exporter.get_finished_spans()
            if s.name.startswith("execute_tool ")
        ]
        assert len(tool_spans) == 1
        _expect_quiet(caplog)


class TestLangchainOnRetrieverFaults:
    """Retriever callback faults must not propagate to LangChain.

    Mirrors ``TestLangchainOnToolFaults``. The retriever callbacks at
    ``langchain.py:953-1063`` follow the same shape as the tool callbacks:
    ``on_retriever_start`` creates the span, populates attributes via
    ``set_attribute`` (operation name, provider, data_source.id, conversation
    id, optionally the query text); ``on_retriever_end`` sets a doc-count
    attribute, calls ``set_status(OK)``, then ``span.end()``;
    ``on_retriever_error`` calls ``_record_error`` (which uses
    ``set_attribute`` + ``set_status`` + ``record_exception``) then
    ``span.end()``. The tests below break each operation to verify the
    callback returns cleanly and the span is still ended where it should be.
    """

    def test_on_retriever_start_create_span_raises_does_not_propagate(
        self, caplog: pytest.LogCaptureFixture
    ) -> None:
        handler, _, _ = _build_handler(tracer=_BoomTracer())

        run_id = uuid.uuid4()
        with caplog.at_level(logging.WARNING, logger="struct_sdk"):
            handler.on_retriever_start(
                _serialized("Chroma"),
                "what is x?",
                run_id=run_id,
                name="vector-search",
            )

        # Run state was still recorded with span=None so end can pop it.
        state = handler._runs.get(str(run_id))
        assert state is not None
        assert state.span is None
        # End must not raise either.
        handler.on_retriever_end([MagicMock(), MagicMock()], run_id=run_id)
        assert str(run_id) not in handler._runs
        _expect_quiet(caplog)

    def test_on_retriever_start_set_attribute_raises_does_not_propagate(
        self, caplog: pytest.LogCaptureFixture
    ) -> None:
        sdk, _ = _build_sdk(content_capture=ContentCaptureMode.SPAN_AND_EVENT)
        real_tracer = sdk.get_tracer("struct-sdk-langchain")
        throwing_tracer = make_throwing_tracer(
            real_tracer,
            lambda real_span: ThrowingSpan(real_span, method_to_break="set_attribute"),
        )
        handler = StructCallbackHandler(
            sdk, throwing_tracer, sdk.get_logger("struct-sdk-langchain"),
        )

        run_id = uuid.uuid4()
        with caplog.at_level(logging.WARNING, logger="struct_sdk"):
            handler.on_retriever_start(
                _serialized("Chroma"),
                "what is x?",
                run_id=run_id,
                name="vector-search",
            )

        # The span was created — it just couldn't accept attributes.
        # Run state IS recorded so on_retriever_end can clean up.
        state = handler._runs.get(str(run_id))
        assert state is not None
        assert state.span is not None
        # End must run cleanly.
        handler.on_retriever_end([MagicMock()], run_id=run_id)
        _expect_quiet(caplog)

    def test_on_retriever_end_set_status_raises_span_still_ended(
        self, caplog: pytest.LogCaptureFixture
    ) -> None:
        sdk, exporter = _build_sdk(content_capture=ContentCaptureMode.SPAN_AND_EVENT)
        real_tracer = sdk.get_tracer("struct-sdk-langchain")
        throwing_tracer = make_throwing_tracer(
            real_tracer,
            lambda real_span: ThrowingSpan(real_span, method_to_break="set_status"),
        )
        handler = StructCallbackHandler(
            sdk, throwing_tracer, sdk.get_logger("struct-sdk-langchain"),
        )

        run_id = _start_retriever(handler)

        with caplog.at_level(logging.WARNING, logger="struct_sdk"):
            handler.on_retriever_end([MagicMock(), MagicMock()], run_id=run_id)

        retrieval_spans = [
            s for s in exporter.get_finished_spans()
            if s.name.startswith("retrieval ")
        ]
        assert len(retrieval_spans) == 1
        assert str(run_id) not in handler._runs
        _expect_quiet(caplog)

    def test_on_retriever_end_set_doc_count_raises_span_still_ended(
        self, caplog: pytest.LogCaptureFixture
    ) -> None:
        # ``set_doc_count`` calls ``span.set_attribute("gen_ai.retrieval.documents", n)``.
        # Break ``set_attribute`` on the span — the start callback also uses
        # ``set_attribute``, so we start the retriever via the real tracer
        # first, then swap in the throwing tracer just for the end span. The
        # easier path: install the throwing tracer up front. ``on_retriever_start``
        # will already swallow the set_attribute fault, leaving the span alive
        # but without attributes. ``on_retriever_end`` then hits the same fault
        # in ``set_doc_count`` and must still end the span.
        sdk, exporter = _build_sdk(content_capture=ContentCaptureMode.SPAN_AND_EVENT)
        real_tracer = sdk.get_tracer("struct-sdk-langchain")
        throwing_tracer = make_throwing_tracer(
            real_tracer,
            lambda real_span: ThrowingSpan(real_span, method_to_break="set_attribute"),
        )
        handler = StructCallbackHandler(
            sdk, throwing_tracer, sdk.get_logger("struct-sdk-langchain"),
        )

        run_id = _start_retriever(handler)

        with caplog.at_level(logging.WARNING, logger="struct_sdk"):
            handler.on_retriever_end([MagicMock(), MagicMock(), MagicMock()], run_id=run_id)

        retrieval_spans = [
            s for s in exporter.get_finished_spans()
            if s.name.startswith("retrieval ")
        ]
        assert len(retrieval_spans) == 1
        assert str(run_id) not in handler._runs
        _expect_quiet(caplog)

    def test_on_retriever_end_span_end_raises_does_not_propagate(
        self, caplog: pytest.LogCaptureFixture
    ) -> None:
        sdk, _ = _build_sdk(content_capture=ContentCaptureMode.SPAN_AND_EVENT)
        real_tracer = sdk.get_tracer("struct-sdk-langchain")
        throwing_tracer = make_throwing_tracer(
            real_tracer,
            lambda real_span: ThrowingSpan(real_span, method_to_break="end"),
        )
        handler = StructCallbackHandler(
            sdk, throwing_tracer, sdk.get_logger("struct-sdk-langchain"),
        )

        run_id = _start_retriever(handler)

        with caplog.at_level(logging.WARNING, logger="struct_sdk"):
            # No exception must propagate.
            handler.on_retriever_end([MagicMock()], run_id=run_id)

        # Run state still popped even though span.end() faulted.
        assert str(run_id) not in handler._runs
        _expect_quiet(caplog)

    def test_on_retriever_error_record_exception_raises_span_still_ended(
        self, caplog: pytest.LogCaptureFixture
    ) -> None:
        sdk, exporter = _build_sdk(content_capture=ContentCaptureMode.SPAN_AND_EVENT)
        real_tracer = sdk.get_tracer("struct-sdk-langchain")
        throwing_tracer = make_throwing_tracer(
            real_tracer,
            lambda real_span: ThrowingSpan(real_span, method_to_break="record_exception"),
        )
        handler = StructCallbackHandler(
            sdk, throwing_tracer, sdk.get_logger("struct-sdk-langchain"),
        )

        run_id = _start_retriever(handler)

        with caplog.at_level(logging.WARNING, logger="struct_sdk"):
            handler.on_retriever_error(RuntimeError("retriever boom"), run_id=run_id)

        retrieval_spans = [
            s for s in exporter.get_finished_spans()
            if s.name.startswith("retrieval ")
        ]
        assert len(retrieval_spans) == 1
        assert str(run_id) not in handler._runs
        _expect_quiet(caplog)

    def test_on_retriever_error_span_end_raises_does_not_propagate(
        self, caplog: pytest.LogCaptureFixture
    ) -> None:
        sdk, _ = _build_sdk(content_capture=ContentCaptureMode.SPAN_AND_EVENT)
        real_tracer = sdk.get_tracer("struct-sdk-langchain")
        throwing_tracer = make_throwing_tracer(
            real_tracer,
            lambda real_span: ThrowingSpan(real_span, method_to_break="end"),
        )
        handler = StructCallbackHandler(
            sdk, throwing_tracer, sdk.get_logger("struct-sdk-langchain"),
        )

        run_id = _start_retriever(handler)

        with caplog.at_level(logging.WARNING, logger="struct_sdk"):
            handler.on_retriever_error(RuntimeError("retriever boom"), run_id=run_id)

        assert str(run_id) not in handler._runs
        _expect_quiet(caplog)


class TestLangchainStateConsistency:
    def test_callback_handler_with_missing_run_state(self) -> None:
        handler, _, _ = _build_handler()
        # End/error callbacks for a run_id that was never started must not raise.
        bogus = uuid.uuid4()
        handler.on_chain_end({}, run_id=bogus)
        handler.on_chain_error(RuntimeError("nope"), run_id=bogus)
        handler.on_llm_end(
            _make_llm_result(_make_message("AIMessage", content="ok")), run_id=bogus,
        )
        handler.on_llm_error(RuntimeError("nope"), run_id=bogus)
        handler.on_tool_end("x", run_id=bogus)
        handler.on_tool_error(RuntimeError("nope"), run_id=bogus)
        handler.on_retriever_end([], run_id=bogus)
        handler.on_retriever_error(RuntimeError("nope"), run_id=bogus)

    def test_callback_handler_under_concurrent_chains_one_failing(
        self, caplog: pytest.LogCaptureFixture
    ) -> None:
        """Two concurrent chains: one's start_span faults (no span). End/error
        callbacks for both run cleanly without affecting each other.
        """
        sdk, exporter = _build_sdk(content_capture=ContentCaptureMode.SPAN_AND_EVENT)
        # First handler: works normally.
        ok_handler = StructCallbackHandler(
            sdk,
            sdk.get_tracer("struct-sdk-langchain"),
            sdk.get_logger("struct-sdk-langchain"),
        )
        # Second handler: tracer raises on start_span.
        bad_handler = StructCallbackHandler(
            sdk, cast(trace.Tracer, _BoomTracer()), sdk.get_logger("struct-sdk-langchain"),
        )

        ok_run = _start_chain(ok_handler, name="GoodChain")
        bad_run = uuid.uuid4()

        with caplog.at_level(logging.WARNING, logger="struct_sdk"):
            bad_handler.on_chain_start(
                _serialized("CompiledStateGraph"),
                {"messages": []},
                run_id=bad_run,
                name="BadChain",
            )

        # Bad chain has no span but a recorded run state.
        bad_state = bad_handler._runs.get(str(bad_run))
        assert bad_state is not None
        assert bad_state.span is None
        # Good chain has its span.
        ok_state = ok_handler._runs.get(str(ok_run))
        assert ok_state is not None
        assert ok_state.span is not None

        # End both — neither should raise.
        bad_handler.on_chain_end({}, run_id=bad_run)
        ok_handler.on_chain_end({}, run_id=ok_run)

        good_spans = [
            s for s in exporter.get_finished_spans()
            if s.name == "invoke_agent GoodChain"
        ]
        bad_spans = [
            s for s in exporter.get_finished_spans()
            if s.name == "invoke_agent BadChain"
        ]
        # Good chain's span exported. Bad chain has no span at all.
        assert len(good_spans) == 1
        assert len(bad_spans) == 0


class TestLangchainHealthyPath:
    def test_healthy_path_chain_start_end_creates_and_ends_span(self) -> None:
        sdk, exporter = _build_sdk(content_capture=ContentCaptureMode.SPAN_AND_EVENT)
        handler = StructCallbackHandler(
            sdk,
            sdk.get_tracer("struct-sdk-langchain"),
            sdk.get_logger("struct-sdk-langchain"),
        )

        run_id = uuid.uuid4()
        handler.on_chain_start(
            _serialized("CompiledStateGraph"),
            {"messages": []},
            run_id=run_id,
            metadata={"thread_id": "session-xyz"},
            name="HealthyChain",
        )
        handler.on_chain_end({}, run_id=run_id)

        agent_spans = [
            s for s in exporter.get_finished_spans()
            if s.name == "invoke_agent HealthyChain"
        ]
        assert len(agent_spans) == 1
        attrs = dict(agent_spans[0].attributes or {})
        assert attrs["gen_ai.operation.name"] == "invoke_agent"
        # No chat run occurred under this chain, so no provider is known —
        # omitted rather than the framework name "langchain".
        assert "gen_ai.provider.name" not in attrs
        assert attrs["gen_ai.agent.name"] == "HealthyChain"
        assert attrs["gen_ai.conversation.id"] == "session-xyz"
        assert agent_spans[0].status.status_code.name == "OK"

    def test_healthy_path_llm_start_end_creates_and_ends_span(self) -> None:
        sdk, exporter = _build_sdk(content_capture=ContentCaptureMode.SPAN_AND_EVENT)
        handler = StructCallbackHandler(
            sdk,
            sdk.get_tracer("struct-sdk-langchain"),
            sdk.get_logger("struct-sdk-langchain"),
        )

        run_id = uuid.uuid4()
        handler.on_chat_model_start(
            _serialized("ChatAnthropic", module_path="langchain_anthropic"),
            [[_make_message("HumanMessage", content="hi")]],
            run_id=run_id,
            invocation_params={
                "model": "claude-3-5-sonnet",
                "temperature": 0.5,
                "max_tokens": 256,
            },
        )
        handler.on_llm_end(
            _make_llm_result(
                _make_message(
                    "AIMessage",
                    content="hello",
                    usage_metadata={"input_tokens": 4, "output_tokens": 2},
                    response_metadata={"finish_reason": "end_turn"},
                )
            ),
            run_id=run_id,
        )

        chat_spans = [
            s for s in exporter.get_finished_spans()
            if s.name == "chat claude-3-5-sonnet"
        ]
        assert len(chat_spans) == 1
        attrs = dict(chat_spans[0].attributes or {})
        assert attrs["gen_ai.operation.name"] == "chat"
        assert attrs["gen_ai.provider.name"] == "anthropic"
        assert attrs["gen_ai.request.model"] == "claude-3-5-sonnet"
        assert attrs["gen_ai.request.temperature"] == 0.5
        assert attrs["gen_ai.request.max_tokens"] == 256
        assert attrs["gen_ai.usage.input_tokens"] == 4
        assert attrs["gen_ai.usage.output_tokens"] == 2
        assert chat_spans[0].status.status_code.name == "OK"


# ---------------------------------------------------------------------------
# T6: shutdown timeout — must never hang the user's process at exit.
#
# The SDK registers ``_shutdown`` via atexit. OTel's provider.shutdown() can
# block for up to 30s per provider when the ingest endpoint is dead, so the
# wrapper must enforce its own timeout and swallow any exception.
# ---------------------------------------------------------------------------


def _make_sdk_with_exporters(
    *,
    span_exporter: SpanExporter | None = None,
    log_exporter: Any = None,
    shutdown_timeout_seconds: float = 5.0,
) -> StructSDK:
    """Build a StructSDK with providers wired directly to the given exporters.

    Bypasses ``init()`` so tests can drive ``_shutdown`` against fault-injection
    exporters without (a) reaching the unreachable real OTLP endpoint or
    (b) patching OTel's private processor lists. The constructed providers
    have only the requested exporter attached, so ``provider.shutdown()``
    deterministically delegates to that exporter and nothing else.
    """
    from opentelemetry.sdk._logs.export import SimpleLogRecordProcessor
    from opentelemetry.sdk.trace.export import SimpleSpanProcessor

    sdk = StructSDK()
    sdk._initialized = True
    sdk._shutdown_timeout_seconds = shutdown_timeout_seconds
    sdk._prepare_shutdown_job()
    if span_exporter is not None:
        # SimpleSpanProcessor delegates shutdown synchronously — keeps the
        # test timing tight against the SDK-level timeout assertion rather
        # than introducing a second internal join in BatchSpanProcessor.
        from opentelemetry.sdk.trace import TracerProvider

        sdk._tracer_provider = TracerProvider()
        sdk._tracer_provider.add_span_processor(SimpleSpanProcessor(span_exporter))
    if log_exporter is not None:
        from opentelemetry.sdk._logs import LoggerProvider

        sdk._logger_provider = LoggerProvider()
        sdk._logger_provider.add_log_record_processor(
            SimpleLogRecordProcessor(log_exporter)
        )
    sdk._finish_shutdown_setup()
    return sdk


class TestShutdown:
    """Shutdown must never hang the host process or propagate exceptions."""

    def test_shutdown_with_hanging_exporter_returns_within_timeout(self) -> None:
        hanging = HangingSpanExporter(delay=60)
        sdk = _make_sdk_with_exporters(span_exporter=hanging)

        start = time.monotonic()
        sdk._shutdown()
        elapsed = time.monotonic() - start
        # 5s default timeout + epsilon for thread scheduling.
        assert elapsed < 6.0, f"shutdown took {elapsed:.2f}s (expected < 6s)"

    def test_shutdown_with_hanging_log_exporter_returns_within_timeout(self) -> None:
        hanging = HangingLogExporter(delay=60)
        sdk = _make_sdk_with_exporters(log_exporter=hanging)

        start = time.monotonic()
        sdk._shutdown()
        elapsed = time.monotonic() - start
        assert elapsed < 6.0, f"shutdown took {elapsed:.2f}s (expected < 6s)"

    def test_shutdown_with_throwing_exporter_does_not_raise(
        self, caplog: pytest.LogCaptureFixture
    ) -> None:
        throwing = ThrowingSpanExporter(
            shutdown_raises=RuntimeError("exporter shutdown boom")
        )
        sdk = _make_sdk_with_exporters(span_exporter=throwing)

        with caplog.at_level(logging.DEBUG, logger="struct_sdk"):
            sdk._shutdown()

        # Exception must not propagate. Log at DEBUG only — no WARN/ERROR.
        assert throwing.shutdown_calls >= 1
        warns = [r for r in caplog.records if r.levelno >= logging.WARNING]
        assert warns == [], f"unexpected WARN/ERROR records: {[r.getMessage() for r in warns]}"

    def test_shutdown_reaches_every_provider_when_the_log_handler_raises_too(
        self, failing_log_handler: Callable[..., None]
    ) -> None:
        spans = ThrowingSpanExporter()
        sdk = _make_sdk_with_exporters(span_exporter=spans)
        # Metrics shut down first. Reporting their failure must not leave the spans unsent.
        broken = MagicMock(_shutdown=False)
        broken.shutdown.side_effect = RuntimeError("provider shutdown boom")
        sdk._meter_provider = broken
        sdk._finish_shutdown_setup()
        failing_log_handler("struct_sdk")

        sdk.shutdown()

        assert broken.shutdown.call_count == 1
        assert spans.shutdown_calls == 1

    def test_shutdown_with_custom_timeout(self) -> None:
        hanging = HangingSpanExporter(delay=60)
        sdk = _make_sdk_with_exporters(
            span_exporter=hanging, shutdown_timeout_seconds=1.0
        )

        start = time.monotonic()
        sdk._shutdown()
        elapsed = time.monotonic() - start
        assert elapsed < 1.5, f"shutdown took {elapsed:.2f}s (expected < 1.5s)"

    def test_shutdown_when_init_failed_is_noop(
        self, sdk: StructSDK, monkeypatch: pytest.MonkeyPatch
    ) -> None:
        def boom(*args: Any, **kwargs: Any) -> Any:
            raise RuntimeError("span exporter boom")
        monkeypatch.setattr(core, "_StructSpanExporter", boom)

        sdk.init(ingest_key="pk-test", endpoint="http://localhost:4318")
        _expect_disabled(sdk)

        # Must not raise even though init failed and providers are None.
        sdk._shutdown()

    def test_shutdown_when_init_never_called_is_noop(self) -> None:
        fresh = StructSDK()
        # Default attribute exists so _shutdown can read it.
        assert isinstance(fresh._shutdown_timeout_seconds, float)
        # Must not raise.
        fresh._shutdown()

    def test_atexit_hook_does_not_double_shutdown(self, sdk: StructSDK) -> None:
        sdk.init(ingest_key="pk-test", endpoint="http://localhost:4318")
        # First call shuts down the providers; second call is a no-op at the
        # OTel level (BatchSpanProcessor records a "Shutdown called multiple
        # times" log, but doesn't raise). Our wrapper must not raise either.
        sdk._shutdown()
        sdk._shutdown()

    def test_shutdown_timeout_zero_returns_immediately(self) -> None:
        hanging = HangingSpanExporter(delay=60)
        sdk = _make_sdk_with_exporters(
            span_exporter=hanging, shutdown_timeout_seconds=0.0
        )

        start = time.monotonic()
        sdk._shutdown()
        elapsed = time.monotonic() - start
        # timeout=0 should return essentially instantly — we still wait for
        # thread scheduling but never block.
        assert elapsed < 0.5, f"shutdown took {elapsed:.2f}s (expected < 0.5s)"

    def test_shutdown_logs_debug_on_timeout(
        self, caplog: pytest.LogCaptureFixture
    ) -> None:
        hanging = HangingSpanExporter(delay=60)
        sdk = _make_sdk_with_exporters(
            span_exporter=hanging, shutdown_timeout_seconds=0.5
        )

        with caplog.at_level(logging.DEBUG, logger="struct_sdk"):
            sdk._shutdown()

        debug_records = [
            r for r in caplog.records
            if r.name == "struct_sdk" and r.levelno == logging.DEBUG
        ]
        assert any("timed out" in r.getMessage() for r in debug_records), (
            f"expected DEBUG record about timeout, got: "
            f"{[r.getMessage() for r in debug_records]}"
        )

    def test_shutdown_after_init_with_unreachable_endpoint(
        self, sdk: StructSDK, real_otlp_export: None
    ) -> None:
        # Verify the init+shutdown pair is bounded even when the endpoint is
        # genuinely unreachable (rather than artificially hanging via the
        # fault-injection exporter). Real OTLP exporter, real HTTP attempt
        # (`real_otlp_export` opts out of the suite-wide success stub, which
        # would otherwise reduce this to the healthy-path test above), but
        # the SDK timeout still applies.
        sdk.init(
            ingest_key="pk-test",
            endpoint="http://127.0.0.1:1",
            shutdown_timeout_seconds=1.0,
        )
        start = time.monotonic()
        sdk._shutdown()
        elapsed = time.monotonic() - start
        assert elapsed < 2.0, f"shutdown took {elapsed:.2f}s (expected < 2s)"

    def test_init_accepts_shutdown_timeout_parameter(self, sdk: StructSDK) -> None:
        sdk.init(
            ingest_key="pk-test",
            endpoint="http://localhost:4318",
            shutdown_timeout_seconds=10.0,
        )
        assert sdk._shutdown_timeout_seconds == 10.0

    def test_shutdown_with_healthy_exporter_succeeds(
        self, caplog: pytest.LogCaptureFixture
    ) -> None:
        in_mem = _InMemorySpanExporter()
        sdk = _make_sdk_with_exporters(span_exporter=in_mem)

        start = time.monotonic()
        with caplog.at_level(logging.DEBUG, logger="struct_sdk"):
            sdk._shutdown()
        elapsed = time.monotonic() - start

        # Healthy shutdown is essentially free.
        assert elapsed < 1.0, f"shutdown took {elapsed:.2f}s (expected < 1s)"
        # No timeout-debug message: shutdown completed.
        debug_records = [
            r for r in caplog.records
            if r.name == "struct_sdk" and r.levelno == logging.DEBUG
        ]
        assert not any("timed out" in r.getMessage() for r in debug_records)


# ---------------------------------------------------------------------------
# T7: Concurrency, performance, runtime exporter failures, partial init.
#
# These tests lock additional contract dimensions on top of T1-T6:
#   * exporter operations may fail or hang at runtime (after init succeeds);
#   * the SDK is used from many threads and coroutines simultaneously;
#   * the wrap path's overhead stays bounded under healthy and faulting
#     telemetry alike;
#   * a healthy SDK whose provider becomes faulty mid-process keeps user
#     code running.
# ---------------------------------------------------------------------------


class TestExporterRuntimeFailures:
    """After init succeeds, exporter operations may fail at runtime."""

    def test_throwing_exporter_does_not_block_user_call(
        self, caplog: pytest.LogCaptureFixture
    ) -> None:
        """A SimpleSpanProcessor exports synchronously; if export() raises on
        every span, the user's call must still complete normally.
        """
        throwing = ThrowingSpanExporter(export_raises=RuntimeError("export boom"))
        sdk = _make_sdk_with_exporters(span_exporter=throwing)
        # Wire a SimpleSpanProcessor so each finished span exports inline.
        # _make_sdk_with_exporters already attaches the throwing processor.

        @sdk.agent(name="hot-loop")
        def my_agent(i: int) -> int:
            return i * 2

        with caplog.at_level(logging.WARNING, logger="struct_sdk"):
            results = [my_agent(i) for i in range(100)]

        assert results == [i * 2 for i in range(100)]
        # The throwing exporter saw at least one export attempt per finished
        # span; confirms the synchronous failure path was actually exercised.
        assert throwing.export_calls >= 100

    def test_hanging_exporter_does_not_block_user_call(self) -> None:
        """A BatchSpanProcessor enqueues spans and exports asynchronously.
        Even if export() blocks forever, the user's wrapped call must return
        in well under the exporter's delay.
        """
        hanging = HangingSpanExporter(delay=60.0)

        sdk = StructSDK()
        sdk._initialized = True
        sdk._tracer_provider = TracerProvider()
        # max_queue_size large enough to absorb the test's spans; the export
        # itself is blocked, so spans pile up in the worker's batch.
        sdk._tracer_provider.add_span_processor(
            BatchSpanProcessor(hanging, max_queue_size=10000)
        )

        @sdk.agent(name="async-export")
        def my_agent() -> str:
            return "done"

        try:
            start = time.monotonic()
            result = my_agent()
            elapsed = time.monotonic() - start

            assert result == "done"
            # The exporter sleeps 60s; the user call should be orders of
            # magnitude faster. Allow generous headroom for CI variance.
            assert elapsed < 1.0, (
                f"wrapped call took {elapsed:.3f}s; exporter must not block hot path"
            )
        finally:
            # Release the hanging exporter so BatchSpanProcessor's worker
            # thread can exit cleanly and not leak across tests.
            hanging._stop.set()
            try:
                sdk._tracer_provider.shutdown()
            except Exception:
                pass

    def test_queue_overflow_drops_spans_silently(self) -> None:
        """Flood a BatchSpanProcessor whose exporter hangs — its queue fills,
        OTel drops further spans. Drops must never raise into user code.
        """
        hanging = HangingSpanExporter(delay=60.0)

        sdk = StructSDK()
        sdk._initialized = True
        sdk._tracer_provider = TracerProvider()
        # Tiny queue: any sustained activity overflows it within a few spans.
        sdk._tracer_provider.add_span_processor(
            BatchSpanProcessor(
                hanging, max_queue_size=10, max_export_batch_size=5
            )
        )

        @sdk.agent(name="overflow")
        def my_agent(i: int) -> int:
            return i

        try:
            # 500 sequential calls — far more than queue capacity. The first
            # batch starts exporting (and hangs), and every subsequent span
            # piles into the bounded queue until OTel drops them.
            results = [my_agent(i) for i in range(500)]
            assert results == list(range(500))
        finally:
            hanging._stop.set()
            try:
                sdk._tracer_provider.shutdown()
            except Exception:
                pass


class TestConcurrency:
    """Concurrent SDK operations under fault."""

    def test_concurrent_init_calls_only_init_once(
        self, sdk: StructSDK, caplog: pytest.LogCaptureFixture
    ) -> None:
        """Two threads call init() simultaneously. Neither raises, the SDK
        ends up in a consistent initialized state, and the surviving
        ingest_key is one of the two callers' values (i.e. no torn write).

        init() serializes on an internal lock, so the second caller
        observes ``_initialized=True`` and emits exactly one
        "called multiple times" debug message — deterministic, not racy.
        """
        barrier = threading.Barrier(2)
        errors: list[BaseException] = []

        def do_init(key: str) -> None:
            try:
                barrier.wait()
                sdk.init(ingest_key=key, endpoint="http://localhost:4318")
            except BaseException as e:  # noqa: BLE001 — surface any thread fault
                errors.append(e)

        with caplog.at_level(logging.DEBUG, logger="struct_sdk"):
            t1 = threading.Thread(target=do_init, args=("pk-first",))
            t2 = threading.Thread(target=do_init, args=("pk-second",))
            t1.start()
            t2.start()
            t1.join(timeout=5.0)
            t2.join(timeout=5.0)

        assert not t1.is_alive()
        assert not t2.is_alive()
        assert errors == [], f"init raised under concurrency: {errors}"
        # Final state is consistent: initialized, providers wired, and the
        # surviving ingest_key matches one of the two threads' inputs.
        assert sdk._initialized is True
        assert sdk._tracer_provider is not None
        assert sdk._ingest_key in {"pk-first", "pk-second"}
        # Exactly one of the two callers wins the lock and runs init; the
        # other observes _initialized=True and emits only a debug message.
        multi_init_messages = [
            r for r in caplog.records
            if r.name == "struct_sdk"
            and "called multiple times" in r.getMessage()
        ]
        assert len(multi_init_messages) == 1
        assert multi_init_messages[0].levelno == logging.DEBUG

    def test_concurrent_decorated_functions_under_failing_telemetry(
        self, monkeypatch: pytest.MonkeyPatch
    ) -> None:
        """50 threads x 50 calls each, all under a tracer whose every span
        operation throws. Every call must return its real value with no
        deadlock and no swallowed result.
        """
        sdk, _ = _build_sdk()
        real_tracer = sdk.get_tracer("struct-sdk")
        throwing_tracer = make_throwing_tracer(
            real_tracer,
            lambda real_span: ThrowingSpan(real_span, method_to_break="set_attribute"),
        )
        _install_throwing_tracer(monkeypatch, sdk, throwing_tracer)

        @sdk.agent(name="under-load")
        def work(i: int) -> int:
            return i + 1000

        n_threads = 50
        n_calls = 50

        def runner(tid: int) -> list[int]:
            return [work(tid * n_calls + i) for i in range(n_calls)]

        with concurrent.futures.ThreadPoolExecutor(max_workers=n_threads) as pool:
            futures = [pool.submit(runner, tid) for tid in range(n_threads)]
            results: list[list[int]] = [f.result(timeout=30.0) for f in futures]

        # Every call returned its expected value, no swallows.
        flat = [v for sub in results for v in sub]
        assert len(flat) == n_threads * n_calls
        expected = sorted(
            tid * n_calls + i + 1000
            for tid in range(n_threads)
            for i in range(n_calls)
        )
        assert sorted(flat) == expected

    @pytest.mark.asyncio()
    async def test_async_concurrent_decorated_coroutines_under_failing_telemetry(
        self, monkeypatch: pytest.MonkeyPatch
    ) -> None:
        """asyncio.gather over 50 async-decorated coroutines, all under a
        throwing tracer. Each must return its real value.
        """
        sdk, _ = _build_sdk()
        real_tracer = sdk.get_tracer("struct-sdk")
        throwing_tracer = make_throwing_tracer(
            real_tracer,
            lambda real_span: ThrowingSpan(real_span, method_to_break="set_attribute"),
        )
        _install_throwing_tracer(monkeypatch, sdk, throwing_tracer)

        @sdk.agent(name="async-under-load")
        async def work(i: int) -> int:
            await asyncio.sleep(0)
            return i * 3

        results = await asyncio.gather(*(work(i) for i in range(50)))

        assert results == [i * 3 for i in range(50)]

    def test_streaming_concurrent_with_failing_finalize(
        self, caplog: pytest.LogCaptureFixture
    ) -> None:
        """Many concurrent stream-wrapper invocations whose stash_attrs fails
        because the manager rejects assignment via __slots__. Every caller
        must receive its FakeStreamManager with no deadlock.
        """
        sdk, _ = _build_sdk()

        class _LockedManager:
            __slots__ = ()

        # Each call gets its own manager so we can verify identity preservation.
        managers: list[_LockedManager] = [_LockedManager() for _ in range(20)]

        def make_original(idx: int) -> Any:
            mgr = managers[idx]

            def original(**kwargs: Any) -> Any:
                return mgr

            return original

        # Each invocation needs its own wrapped function so the closure binds
        # the matching manager. The wrapper itself is sync, hence ThreadPool.
        wrapped_fns = [_wrap_stream(sdk, make_original(i)) for i in range(20)]

        def call(idx: int) -> Any:
            return wrapped_fns[idx](
                model="claude-3-5-sonnet",
                messages=[{"role": "user", "content": f"hi-{idx}"}],
            )

        with caplog.at_level(logging.WARNING, logger="struct_sdk"):
            with concurrent.futures.ThreadPoolExecutor(max_workers=20) as pool:
                results = list(pool.map(call, range(20), timeout=15.0))

        # Every caller got back a usable manager delegating to the exact manager
        # its `original` returned (wrapped in a traced manager, or raw on fall-through).
        for idx, result in enumerate(results):
            assert _unwrap_manager(result) is managers[idx]


class TestPerformance:
    """Loose performance bounds — intent is detecting blocking regressions,
    not micro-benchmarking. Bounds are >=5x typical observed timings.
    """

    def test_wrapped_call_overhead_under_threshold_when_healthy(self) -> None:
        sdk, _ = _build_sdk()

        @sdk.agent(name="perf-healthy")
        def work() -> int:
            return 42

        # Warm-up: let the first invocation pay any one-shot setup cost.
        for _ in range(10):
            work()

        start = time.monotonic()
        for _ in range(1000):
            assert work() == 42
        elapsed = time.monotonic() - start

        # On healthy hardware this completes well under 1s. 5s is the safety
        # ceiling that catches blocking regressions (e.g. sync I/O on the
        # hot path) without being flaky in slow CI.
        assert elapsed < 5.0, (
            f"1000 healthy wrapped calls took {elapsed:.2f}s (expected <5s)"
        )

    def test_wrapped_call_overhead_under_threshold_when_telemetry_throws(
        self, monkeypatch: pytest.MonkeyPatch
    ) -> None:
        sdk, _ = _build_sdk()
        real_tracer = sdk.get_tracer("struct-sdk")
        throwing_tracer = make_throwing_tracer(
            real_tracer,
            lambda real_span: ThrowingSpan(real_span, method_to_break="set_attribute"),
        )
        _install_throwing_tracer(monkeypatch, sdk, throwing_tracer)

        @sdk.agent(name="perf-throwing")
        def work() -> int:
            return 7

        # Warm-up so the first-failure WARN log doesn't dominate timing.
        for _ in range(10):
            work()

        start = time.monotonic()
        for _ in range(1000):
            assert work() == 7
        elapsed = time.monotonic() - start

        # Exception unwinding inside _safe is heavier than the healthy path,
        # so the bound is looser. 10s still flags any regression that
        # blocks (network, lock contention, deadlock recovery).
        assert elapsed < 10.0, (
            f"1000 faulting wrapped calls took {elapsed:.2f}s (expected <10s)"
        )

    def test_init_never_touches_the_network_synchronously(
        self, monkeypatch: pytest.MonkeyPatch,
    ) -> None:
        """The contract this locks: ``init()`` must never synchronously touch
        the network (exporters are lazy/batched). Tested DIRECTLY by failing
        any socket resolution/connection during init — the previous version
        asserted a <100ms wall clock as a proxy, which flaked on loaded CI
        runners (113-134ms) and on cold processes (~500ms one-time import
        cost), neither of which is the contract. A generous 2s-per-init
        bound remains as a gross-blocking backstop only.
        """
        import socket
        import threading

        network_calls: list = []

        def _no_network(*args: Any, **kwargs: Any) -> Any:
            # Only MAIN-thread calls are init()'s doing — batch-exporter
            # worker threads from EARLIER tests may retry their (dead)
            # endpoints while this patch is live; they get an ordinary
            # OSError, which the exporter path already handles as a normal
            # connection failure. Recording matters because init()'s own
            # guard would swallow the raise.
            if threading.current_thread() is threading.main_thread():
                network_calls.append(args)
                raise AssertionError("network touched during init()")
            raise OSError("no network in tests")

        monkeypatch.setattr(socket, "getaddrinfo", _no_network)
        monkeypatch.setattr(socket, "create_connection", _no_network)
        monkeypatch.setattr(socket.socket, "connect", _no_network, raising=True)

        endpoints = [f"http://127.0.0.1:{port}" for port in range(1, 11)]
        sdks: list[StructSDK] = []
        try:
            for endpoint in endpoints:
                _patched_integrations.clear()
                sdk = StructSDK()
                start = time.perf_counter()
                sdk.init(ingest_key="pk-test", endpoint=endpoint)
                elapsed = time.perf_counter() - start
                assert elapsed < 2.0, (
                    f"init({endpoint}) blocked for {elapsed * 1000:.0f}ms"
                )
                assert sdk._initialized is True
                sdks.append(sdk)
        finally:
            for sdk in sdks:
                try:
                    sdk._shutdown()
                except Exception:
                    pass
        assert network_calls == [], (
            f"init() made {len(network_calls)} network call(s) — exporters must be lazy"
        )

class TestPartialInit:
    """SDK in mixed state — init succeeds, then provider becomes faulty."""

    def test_init_succeeds_then_provider_replaced_to_throwing_one_mid_run(
        self,
    ) -> None:
        """Healthy init, a few successful calls, then the tracer provider is
        swapped for one whose every operation throws. Subsequent calls must
        still return real values with no propagation. Verifies the SDK
        doesn't assume the provider stays healthy for the process lifetime.
        """
        sdk, exporter = _build_sdk()

        @sdk.agent(name="mid-run")
        def work(i: int) -> int:
            return i + 100

        # Phase 1: healthy. 10 calls succeed and produce spans.
        for i in range(10):
            assert work(i) == i + 100
        assert len(exporter.get_finished_spans()) >= 10

        # Phase 2: corrupt the provider so every get_tracer() returns a
        # tracer whose start_span raises. Mimics an OTel internal failure
        # mid-process — for example, a pathological span processor or a
        # bug in a custom exporter that escapes the SDK boundary.
        class _CorruptProvider:
            def get_tracer(self, *args: Any, **kwargs: Any) -> Any:
                return _BoomTracer()

            def shutdown(self) -> None:
                pass

            def add_span_processor(self, *args: Any, **kwargs: Any) -> None:
                pass

        sdk._tracer_provider = cast(Any, _CorruptProvider())

        # Phase 3: more calls. They must all return their real values; the
        # broken provider must not propagate anything to user code.
        for i in range(10, 20):
            assert work(i) == i + 100
