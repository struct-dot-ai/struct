"""Shared test hygiene for the SDK suite.

No test in this suite may reach a real OTLP collector: many tests run a real
``StructSDK.init()`` against a dead endpoint (``localhost:4318``), and every
such SDK wires real batch processors. Without the stub below, their worker
threads retry connection-refused in the background for the rest of the suite
(poisoning socket-level assertions in other tests), and the atexit-registered
provider shutdowns drain queued records into that same retry backoff — which
can wedge interpreter exit for minutes after the last test passes.

Tests that need exporter behavior use the fault-injection / in-memory exporter
classes, which are unaffected by stubbing the OTLP classes.
"""

from __future__ import annotations

import os

# LiteLLM fetches its model cost map from GitHub at import unless told to use
# the bundled copy; the LiteLLM tests import it, as do their subprocesses,
# which inherit this environment.
os.environ.setdefault("LITELLM_LOCAL_MODEL_COST_MAP", "True")

import atexit
import logging
import threading
from typing import Any, Callable, Iterator, Optional

import pytest
from opentelemetry.sdk.metrics import MeterProvider
from opentelemetry.sdk.metrics.export import MetricExportResult
from opentelemetry.sdk.trace.export import SpanExportResult

from struct_sdk import core
from struct_sdk._otel_logs import LogRecordExportResult

# Suites for libraries that need openai below 3 live in the openai2 dependency
# group (pyproject.toml), which cannot share the default environment with
# openai 3's frameworks. Their modules import those libraries at the top, so
# they are left out of collection where the library is absent; CI runs them in
# the openai2 environment (`pnpm run test:openai2`), and that run fails here if
# a library it exists for is missing.
_OPENAI2_SUITES = {"test_litellm.py": "litellm", "test_llamaindex.py": "llama_index.llms.openai"}


def _installed(module: str) -> bool:
    import importlib.util

    try:
        return importlib.util.find_spec(module) is not None
    except ModuleNotFoundError:
        return False


if os.environ.get("STRUCT_SDK_OPENAI2_SUITES") == "1":
    _missing = [module for module in _OPENAI2_SUITES.values() if not _installed(module)]
    if _missing:
        raise RuntimeError(f"openai2 suites need {_missing}; run with --group openai2")
collect_ignore = [name for name, module in _OPENAI2_SUITES.items() if not _installed(module)]


# Captured at import time, BEFORE the session stub below patches the classes —
# the `real_otlp_export` opt-out fixture restores these for tests whose point
# is a genuine wire attempt.
_REAL_OTLP_EXPORTS = {
    "span": core.OTLPSpanExporter.export,
    "log": core.OTLPLogExporter.export,
    "metric": core.OTLPMetricExporter.export,
}


@pytest.fixture(scope="session", autouse=True)
def _stub_otlp_export() -> Any:
    """Instant-SUCCESS OTLP export for the whole suite (class-level patch)."""
    mp = pytest.MonkeyPatch()
    mp.setattr(
        core.OTLPSpanExporter, "export", lambda self, *a, **k: SpanExportResult.SUCCESS
    )
    mp.setattr(
        core.OTLPLogExporter, "export", lambda self, *a, **k: LogRecordExportResult.SUCCESS
    )
    mp.setattr(
        core.OTLPMetricExporter,
        "export",
        lambda self, *a, **k: MetricExportResult.SUCCESS,
    )
    # Native OTLP encoding sends past the stubbed export methods: OpenTelemetry's encoder path
    # everywhere the stub is in force.
    mp.setattr(core, "_native_encoders", ())
    yield
    mp.undo()


@pytest.fixture()
def real_otlp_export(monkeypatch: pytest.MonkeyPatch) -> None:
    """Opt OUT of the session export stub for one test — restores the real
    OTLP export methods so a genuinely unreachable endpoint genuinely fails.
    The per-test reaper still runs (with the stub back in force by then), so
    the opted-out test cannot reintroduce the exit wedge."""
    monkeypatch.setattr(core.OTLPSpanExporter, "export", _REAL_OTLP_EXPORTS["span"])
    monkeypatch.setattr(core.OTLPLogExporter, "export", _REAL_OTLP_EXPORTS["log"])
    monkeypatch.setattr(core.OTLPMetricExporter, "export", _REAL_OTLP_EXPORTS["metric"])
    # Resolved again on the first export: native where the compiled module is installed.
    monkeypatch.setattr(core, "_native_encoders", None)


@pytest.fixture()
def failing_log_handler(monkeypatch: pytest.MonkeyPatch) -> Iterator[Callable[..., None]]:
    """Call it to give a logger (the root one for None) a log handler of the app's own that raises
    on every record from ``level`` up. The logger is as it was again after the test."""
    from opentelemetry.sdk._shared_internal import DuplicateFilter

    # OpenTelemetry drops a message that repeats its last one within 20 s: an earlier test could
    # keep the one a test is about from ever reaching the handler.
    monkeypatch.setattr(DuplicateFilter, "filter", lambda self, record: True)
    added: list[tuple[logging.Logger, int, logging.Handler]] = []

    def add(name: Optional[str], level: int = logging.DEBUG, error: type[BaseException] = RuntimeError) -> None:
        class Failing(logging.Handler):
            def emit(self, record: logging.LogRecord) -> None:
                raise error("the app's log handler failed")

        target, handler = logging.getLogger(name), Failing()
        added.append((target, target.level, handler))
        target.addHandler(handler)
        target.setLevel(level)

    yield add
    for target, level, handler in reversed(added):
        target.removeHandler(handler)
        target.setLevel(level)


@pytest.fixture()
def own_log_handle(monkeypatch: pytest.MonkeyPatch) -> Callable[[logging.Logger], list[str]]:
    """Call it to give a logger a ``handle`` of the app's own, which passes every record on. The
    list it returns gets each message."""

    def give(source: logging.Logger) -> list[str]:
        seen: list[str] = []

        def handle(record: logging.LogRecord) -> None:
            seen.append(record.getMessage())
            logging.Logger.handle(source, record)

        monkeypatch.setattr(source, "handle", handle)
        return seen

    return give


@pytest.fixture(autouse=True)
def _stub_observation_runtime_transport(monkeypatch: pytest.MonkeyPatch, request: pytest.FixtureRequest) -> None:
    """Public init gets the same network isolation as the ordinary OTLP exporters.

    Rust delivery sends Observation batches to the SDK's endpoint itself, past the OTLP stubs: an
    endpoint that isn't a local receiver becomes a closed local port. Wire tests explicitly opt
    out through real_otlp_export, including subprocess verification scripts outside pytest.
    """
    if "real_otlp_export" in request.fixturenames:
        return
    from struct_sdk._observations import native_events

    original = native_events.NativeEvents.start_rust_delivery

    def local_delivery(self: Any, endpoint: str, headers: Any) -> bool:
        if not endpoint.startswith(("http://127.0.0.1:", "http://localhost:", "https://localhost:")):
            endpoint = "http://127.0.0.1:1"
        return original(self, endpoint, headers)

    monkeypatch.setattr(native_events.NativeEvents, "start_rust_delivery", local_delivery)


_INITED_SDKS: list[core.StructSDK] = []
_CREATED_PROVIDERS: list[Any] = []


@pytest.fixture(scope="session", autouse=True)
def _track_leakable_telemetry() -> Any:
    """Record every ``StructSDK.init()`` call AND every raw
    ``TracerProvider``/``LoggerProvider``/``MeterProvider`` construction (some
    tests build providers directly, bypassing init) so the per-test reaper
    below can find everything tests leave behind."""
    from opentelemetry.sdk._logs import LoggerProvider
    from opentelemetry.sdk.metrics import MeterProvider
    from opentelemetry.sdk.trace import TracerProvider

    orig_init = core.StructSDK.init

    def tracking_init(self: core.StructSDK, *args: Any, **kwargs: Any) -> Any:
        _INITED_SDKS.append(self)
        return orig_init(self, *args, **kwargs)

    mp = pytest.MonkeyPatch()
    mp.setattr(core.StructSDK, "init", tracking_init)
    for cls in (TracerProvider, LoggerProvider, MeterProvider):
        orig_ctor = cls.__init__

        def tracking_ctor(
            self: Any, *args: Any, _orig: Any = orig_ctor, **kwargs: Any
        ) -> None:
            _orig(self, *args, **kwargs)
            _CREATED_PROVIDERS.append(self)

        mp.setattr(cls, "__init__", tracking_ctor)
    yield
    mp.undo()


_FULL_APP_TEST_INSTRUMENTORS = (
    "requests", "fastapi", "starlette", "structlog", "system_metrics", "threading", "exceptions", "sqlite3",
    "grpc_client", "grpc_server", "grpc_aio_client", "grpc_aio_server",
    "botocore", "aiobotocore", "urllib3", "aiohttp-client", "psycopg2",
)


def _reset_otel_globals() -> None:
    # Same reset OpenTelemetry's own test utilities perform: the API's
    # set-once globals cannot be cleared through public API.
    from opentelemetry import trace
    try:
        from opentelemetry.logs import _internal as logs_internal
    except ImportError:
        from opentelemetry._logs import _internal as logs_internal
    from opentelemetry.metrics import _internal as metrics_internal
    from opentelemetry.util._once import Once

    trace._TRACER_PROVIDER_SET_ONCE = Once()
    trace._TRACER_PROVIDER = None
    trace._PROXY_TRACER_PROVIDER = trace.ProxyTracerProvider()
    metrics_internal._METER_PROVIDER_SET_ONCE = Once()
    metrics_internal._METER_PROVIDER = None
    metrics_internal._PROXY_METER_PROVIDER = metrics_internal._ProxyMeterProvider()
    logs_internal._LOGGER_PROVIDER_SET_ONCE = Once()
    logs_internal._LOGGER_PROVIDER = None
    logs_internal._PROXY_LOGGER_PROVIDER = logs_internal.ProxyLoggerProvider()


def _undo_full_app_mode() -> None:
    from importlib.metadata import entry_points

    for ep in entry_points(group="opentelemetry_instrumentor"):
        if ep.name not in _FULL_APP_TEST_INSTRUMENTORS:
            continue
        try:
            instrumentor = ep.load()()
        except ImportError:
            continue
        if instrumentor.is_instrumented_by_opentelemetry:
            instrumentor.uninstrument()
    try:
        import structlog
    except ImportError:
        return
    structlog.reset_defaults()


@pytest.fixture(autouse=True)
def _isolate_otel_global_state() -> Any:
    """Full-app mode is init()'s default, so every test that initializes the
    SDK installs global providers, instrumentors and a root log bridge. Reset
    them around each test; otherwise the next test's init() sees the previous
    test's provider as the host's, attaches to it, and leaks its workers."""
    import logging.config
    from struct_sdk._auto import _LOGGING_MODULE_FUNCTIONS

    _reset_otel_globals()
    root = logging.getLogger()
    handlers_before = list(root.handlers)
    logging_config = (logging.basicConfig, logging.config.dictConfig, logging.config.fileConfig)
    logging_functions = {name: getattr(logging, name) for name in _LOGGING_MODULE_FUNCTIONS}
    yield
    _undo_full_app_mode()
    logging.basicConfig, logging.config.dictConfig, logging.config.fileConfig = logging_config
    for name, function in logging_functions.items():
        setattr(logging, name, function)
    for handler in list(root.handlers):
        if handler not in handlers_before:
            root.removeHandler(handler)
    _reset_otel_globals()


@pytest.fixture(autouse=True)
def _reset_export_identity() -> Any:
    """``init()`` sets the process-wide identity Struct adds to what it exports (host, runtime,
    Container Apps); clear it so a test that builds exporters or branches without ``init()`` sees
    only its own resource."""
    yield
    core._export_identity = {}
    core._with_identity.cache_clear()


@pytest.fixture(autouse=True)
def _isolate_current_otel_context() -> Any:
    """Sync tests share the main thread's context. Tests that drive handler
    callbacks by hand (start without a matching end, or ends out of order)
    leave a span current; start each test from an empty context and restore
    the previous one after, so that never reaches the next test."""
    from opentelemetry import context as otel_context

    token = otel_context.attach(otel_context.Context())
    yield
    otel_context.detach(token)


@pytest.fixture(autouse=True)
def _reap_leaked_telemetry() -> Any:
    """Every ``init()`` atexit-registers ``sdk._shutdown``, and every provider
    atexit-registers its own ``shutdown`` at construction — the latter joins
    batch workers / exporter shutdowns UNBOUNDED, so a single leaked SDK wired
    to a deliberately hanging fault-injection exporter wedges interpreter exit
    on its own, and dozens of leaked dead-endpoint SDKs pile bounded waits
    into a minutes-long crawl. Unregister both hook layers and reap right
    after each test, shutting down on a daemon thread with a short join so a
    hanging exporter can't stall teardown either."""
    yield
    while _INITED_SDKS:
        sdk = _INITED_SDKS.pop()
        atexit.unregister(sdk._shutdown)
        # Public init now owns polling/export workers beyond the OTel providers.
        # Fence those workers before shutting down providers they can still use.
        sdk.shutdown()
    while _CREATED_PROVIDERS:
        provider = _CREATED_PROVIDERS.pop()
        # A hanging exporter never lets provider.shutdown() reach the step
        # that unregisters its own atexit hook, which is why the hook must be
        # unregistered HERE, before the reaper thread can get stuck.
        # (TracerProvider and MeterProvider spell it _atexit_handler;
        # LoggerProvider spells it _at_exit_handler.) Struct's providers opt
        # out of the hook (shutdown_on_exit=False), so its absence says nothing
        # about liveness: shut every provider down again, which is a no-op for
        # tracer and logger providers already shut down. Only MeterProvider
        # warns on a second shutdown, and it has a flag.
        handler_attr = (
            "_atexit_handler"
            if hasattr(provider, "_atexit_handler")
            else "_at_exit_handler"
        )
        has_exit_hook = getattr(provider, handler_attr, None) is not None
        if isinstance(provider, MeterProvider) and provider._shutdown:
            continue
        if has_exit_hook:
            atexit.unregister(provider.shutdown)
            setattr(provider, handler_attr, None)
        reaper = threading.Thread(target=provider.shutdown, daemon=True)
        reaper.start()
        # Long enough for a stubbed-export batch worker to drain and die
        # (milliseconds); a deliberately hanging exporter won't finish in ANY
        # bounded join, so waiting longer only slows the suite.
        reaper.join(1.0)
