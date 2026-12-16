"""Public initialization and lifetime contracts for Observations."""

import pytest

from struct_sdk import core


def test_public_init_resolves_api_and_owns_one_observation_lifetime(monkeypatch):
    from struct_sdk._observations import runtime

    created = []

    class Owner:
        def __init__(self, sdk):
            self.stopped = False
            created.append(self)

        def _configure(self, sdk, api_url):
            self.api_url = api_url

        def start(self):
            pass

        def shutdown(self, deadline):
            self.stopped = True

    monkeypatch.setattr(runtime, "ObservationRuntime", Owner)
    monkeypatch.setattr(core.StructSDK, "_auto_instrument", lambda *args: None)
    monkeypatch.setenv("STRUCT_API_URL", "https://api.example.test/")
    sdk = core.StructSDK()
    sdk.init("rk-test", auto_instrument=False, endpoint="http://127.0.0.1:1")
    sdk.init("rk-test", auto_instrument=False)
    assert len(created) == 1
    assert created[0].api_url == "https://api.example.test"
    sdk.shutdown()
    sdk.shutdown()
    assert created[0].stopped


def test_failed_init_retains_cleanup_after_zero_budget(monkeypatch):
    from threading import Event

    entered, resume = Event(), Event()
    original = core.TracerProvider.shutdown

    def slow_shutdown(provider):
        entered.set()
        assert resume.wait(3)
        original(provider)

    def fail(*args, **kwargs):
        raise RuntimeError("synthetic log exporter failure")

    monkeypatch.setattr(core.TracerProvider, "shutdown", slow_shutdown)
    monkeypatch.setattr(core, "_StructLogExporter", fail)
    sdk = core.StructSDK()
    try:
        sdk.init("pk-test", auto_instrument=False, shutdown_timeout_seconds=0)
        assert not sdk._initialized
        assert sdk._tracer_provider is sdk._logger_provider is None
        assert entered.wait(3)
    finally:
        resume.set()
    assert sdk._shutdown_finished.wait(3)


def test_observation_setup_failure_preserves_ordinary_sdk(monkeypatch):
    from struct_sdk._observations import runtime

    def fail(*args, **kwargs):
        raise RuntimeError("synthetic capture setup fault")

    monkeypatch.setattr(runtime, "ObservationRuntime", fail)
    monkeypatch.setattr(core.StructSDK, "_auto_instrument", lambda *args: None)
    sdk = core.StructSDK()
    sdk.init(
        "rk-test",
        api_url="https://api.example.test",
        auto_instrument=False,
        endpoint="http://127.0.0.1:1",
    )
    assert sdk._initialized
    with sdk.get_tracer().start_as_current_span("still usable") as span:
        assert span.is_recording()
    sdk.shutdown()


def test_retry_cannot_redirect_failed_attempt_cleanup(monkeypatch):
    from threading import Event

    entered, resume = Event(), Event()
    closed = []
    original_drain = core.StructSDK._do_shutdown
    original_shutdown = core.TracerProvider.shutdown
    original_log = core._log_processor
    failed = []
    sdk = core.StructSDK()

    def drain(self, *args):
        if not entered.is_set():
            entered.set()
            assert resume.wait(3)
        original_drain(self, *args)

    def close(provider):
        closed.append(provider)
        original_shutdown(provider)

    def log(*args):
        if not failed:
            failed.append(sdk._tracer_provider)
            raise RuntimeError("first attempt fails")
        return original_log(*args)

    monkeypatch.setattr(core.StructSDK, "_do_shutdown", drain)
    monkeypatch.setattr(core.StructSDK, "_auto_instrument", lambda *args: None)
    monkeypatch.setattr(core.TracerProvider, "shutdown", close)
    monkeypatch.setattr(core, "_log_processor", log)
    try:
        sdk.init("pk-test", auto_instrument=False, shutdown_timeout_seconds=0)
        finished = sdk._shutdown_finished
        assert entered.wait(3)
        sdk.init("pk-test", auto_instrument=False)
        current = sdk._tracer_provider
        owner = sdk._observation_runtime
        resume.set()
        assert finished.wait(3)
        assert failed[0] in closed
        assert current not in closed
        assert owner.accepting
    finally:
        resume.set()
        sdk.shutdown()


def test_shutdown_during_provider_construction_retains_later_allocations(monkeypatch):
    import time
    from threading import Event, Thread

    entered, resume = Event(), Event()
    original = core._span_processor
    original_shutdown = core.TracerProvider.shutdown
    closed = []

    def processor(*args):
        entered.set()
        assert resume.wait(3)
        return original(*args)

    def close(provider):
        closed.append(provider)
        original_shutdown(provider)

    monkeypatch.setattr(core, "_span_processor", processor)
    monkeypatch.setattr(core.StructSDK, "_auto_instrument", lambda *args: None)
    monkeypatch.setattr(core.TracerProvider, "shutdown", close)
    sdk = core.StructSDK()
    worker = Thread(
        target=lambda: sdk.init(
            "pk-test", auto_instrument=False, shutdown_timeout_seconds=0.01
        )
    )
    try:
        worker.start()
        assert entered.wait(3)
        started = time.monotonic()
        sdk.shutdown()
        assert time.monotonic() - started < 0.3
        resume.set()
        worker.join(3)
        assert not worker.is_alive()
        sdk.shutdown()
        assert sdk._shutdown_finished.wait(3)
        assert sdk._tracer_provider in closed
        assert sdk._observation_runtime is None
    finally:
        resume.set()
        worker.join(3)
        sdk.shutdown()


def test_controller_thread_start_refusal_still_releases_export_owners(monkeypatch):
    from threading import Thread
    from struct_sdk._observations.poller import ObservationConfigClient

    original = Thread.start

    def start(thread):
        if thread.name == "struct-observations":
            raise RuntimeError("host rejected thread startup")
        original(thread)

    monkeypatch.setattr(Thread, "start", start)
    monkeypatch.setattr(ObservationConfigClient, "start", lambda self: None)
    monkeypatch.setattr(core.StructSDK, "_auto_instrument", lambda *args: None)
    sdk = core.StructSDK()
    sdk.init("pk-test", auto_instrument=False)
    owner = sdk._observation_runtime
    with sdk.get_tracer().start_as_current_span("controller-refusal-host") as span:
        assert span.is_recording()
    sdk.shutdown()
    assert owner._closed and not owner.accepting
    # A key Observations refuse makes no native owner: nothing of Observations is left to close.
    assert owner._native_events is None and owner.lifecycle is None


@pytest.mark.parametrize("host_logs", [False, True], ids=["struct-logger-provider", "host-logger-provider"])
def test_an_unsupported_interpreter_reports_why_with_its_runtime(monkeypatch, real_otlp_export, host_logs):
    """No Observations on this interpreter: one health record names the native reason, and its
    resource the Python version and platform, so the product can say which service gets none.
    Health without a native owner goes out through Struct's OpenTelemetry log exporter; the test
    records what that exporter would send, encoded exactly as OTLP encodes it."""
    import threading
    import time

    import struct_sdk_native
    from opentelemetry.proto.collector.logs.v1.logs_service_pb2 import ExportLogsServiceRequest

    from opentelemetry.exporter.otlp.proto.common._log_encoder import encode_logs
    from struct_sdk._otel_logs import LogRecordExportResult

    sent: list[bytes] = []
    lock = threading.Lock()

    def capture(self, batch, *args, **kwargs):
        with lock:
            sent.append(encode_logs(batch).SerializeToString())
        return LogRecordExportResult.SUCCESS

    def capture_encoded(self, count, native, fallback):
        data = native()
        with lock:
            sent.append(data if data is not None else fallback())
        return LogRecordExportResult.SUCCESS

    monkeypatch.setattr(core.OTLPLogExporter, "export", capture)
    # Where the compiled module encodes the batch, record those bytes instead.
    monkeypatch.setattr(core._NativeEncodedExport, "_export_encoded", capture_encoded)
    monkeypatch.setattr(
        struct_sdk_native,
        "capability_report",
        lambda: struct_sdk_native.CapabilityReport(False, "unsupported_platform", False, "0.1.15", None),
    )
    monkeypatch.setattr(core.StructSDK, "_auto_instrument", lambda *args: None)
    monkeypatch.setenv("STRUCT_API_URL", "https://api.example.test")
    service = "checkout-api"
    if host_logs:
        # A host logger provider exists, but startup health without a native owner still goes
        # through Struct's private logger provider, so its resource is Struct's
        # (service "checkout-api"), with the runtime keys, and never the host's.
        from opentelemetry import _logs
        from opentelemetry.sdk._logs import LoggerProvider
        from opentelemetry.sdk.resources import Resource

        _logs.set_logger_provider(LoggerProvider(resource=Resource({"service.name": "host-svc"})))
    sdk = core.StructSDK()
    sdk.init("rk-test", service_name="checkout-api", environment="production", auto_instrument=host_logs,
             endpoint="http://127.0.0.1:1")

    def capability():
        with lock:
            bodies = list(sent)
        for body in bodies:
            for resource_logs in ExportLogsServiceRequest.FromString(body).resource_logs:
                resource = {kv.key: kv.value.string_value for kv in resource_logs.resource.attributes}
                for scope_logs in resource_logs.scope_logs:
                    for record in scope_logs.log_records:
                        attributes = {kv.key: kv.value.string_value for kv in record.attributes}
                        if attributes.get("struct.observations.condition_key") == "capability":
                            return resource, attributes
        return None

    try:
        deadline = time.monotonic() + 10
        while capability() is None and time.monotonic() < deadline:
            time.sleep(0.05)
        found = capability()
        assert found is not None
        resource, attributes = found
        assert sdk._observation_runtime.client._thread is None  # no configuration poll
        assert attributes["struct.observations.code"] == "unsupported_platform"
        assert attributes["struct.observations.reason"] == "incompatible"
        assert resource["process.runtime.name"] == "cpython"
        assert resource["process.runtime.version"]
        assert resource["os.type"] and resource["host.arch"]
        assert resource["service.name"] == service
    finally:
        sdk.shutdown()


def test_observations_controller_collects_health_without_separate_health_thread(monkeypatch):
    import threading
    import time

    from struct_sdk._observations.poller import ObservationConfigClient

    emitted_on = []
    seen = threading.Event()

    def sink(conditions, ids):
        emitted_on.append(threading.current_thread().name)
        seen.set()
        return (len(conditions) + len(ids), 0)

    monkeypatch.setattr(ObservationConfigClient, "start", lambda self: None)
    monkeypatch.setattr(core.StructSDK, "_auto_instrument", lambda *args: None)
    sdk = core.StructSDK()
    sdk.init("pk-test", auto_instrument=False, shutdown_timeout_seconds=0.5)
    try:
        owner = sdk._observation_runtime
        assert owner is not None and owner.health is not None
        owner.health.attach(sink)
        owner.health.report("custom", code="install_failed")
        owner._wake.set()
        assert seen.wait(3)
        deadline = time.monotonic() + 1.0
        while not emitted_on and time.monotonic() < deadline:
            time.sleep(0.01)
        assert "struct-observations" in emitted_on
        assert not any(t.name == "struct-observation-health" for t in threading.enumerate())
    finally:
        sdk.shutdown()


@pytest.mark.parametrize("mode", ["param", "env"])
@pytest.mark.parametrize("defer_start", [False, True])
def test_observations_false_skips_runtime_threads_and_fork_hooks(mode, defer_start):
    import json
    import os
    import subprocess
    import sys

    obs_arg = "observations=False," if mode == "param" else ""
    script = f"""
import json, os, sys, threading

fork_hooks = []
orig_register = getattr(os, "register_at_fork", None)
if orig_register is not None:
    def tracking_register(*args, **kwargs):
        fork_hooks.append({{
            k: f"{{getattr(v, '__module__', '')}}:{{getattr(v, '__qualname__', repr(v))}}"
            for k, v in kwargs.items()
        }})
        return orig_register(*args, **kwargs)
    os.register_at_fork = tracking_register

from struct_sdk import struct
before_hooks = len(fork_hooks)
struct.init(
    "pk-v2.synthetic-key",
    endpoint="http://127.0.0.1:1",
    api_url="http://127.0.0.1:2",
    auto_instrument=False,
    defer_start={defer_start!r},
    {obs_arg}
    shutdown_timeout_seconds=0.2,
)
if {defer_start!r}:
    struct.start()
# Repeat init() and start() after activation; neither may import native or register hooks.
struct.init(
    "pk-v2.synthetic-key",
    endpoint="http://127.0.0.1:1",
    api_url="http://127.0.0.1:2",
    auto_instrument=False,
    {obs_arg}
    shutdown_timeout_seconds=0.2,
)
struct.start()

child_result = None
if hasattr(os, "fork"):
    r_fd, w_fd = os.pipe()
    pid = os.fork()
    if pid == 0:
        os.close(r_fd)
        try:
            child_before = len(fork_hooks)
            struct.init(
                "pk-v2.synthetic-key",
                endpoint="http://127.0.0.1:1",
                api_url="http://127.0.0.1:2",
                auto_instrument=False,
                {obs_arg}
                shutdown_timeout_seconds=0.2,
            )
            struct.start()
            child_hooks = [
                entry for entry in fork_hooks[child_before:]
                if any("observations" in v or "struct_sdk_native" in v for v in entry.values())
            ]
            payload = {{
                "obs_modules": [m for m in sys.modules if m.startswith(("struct_sdk._observations", "struct_sdk_native"))],
                "obs_hooks": child_hooks,
                "runtime_is_none": struct._observation_runtime is None,
            }}
        except BaseException as exc:
            payload = {{"error": repr(exc)}}
        os.write(w_fd, json.dumps(payload).encode())
        os._exit(0)
    os.close(w_fd)
    _, status = os.waitpid(pid, 0)
    assert os.WIFEXITED(status) and os.WEXITSTATUS(status) == 0
    child_result = json.loads(os.read(r_fd, 65536))
    os.close(r_fd)

init_hooks = fork_hooks[before_hooks:]
obs_hooks = [
    entry for entry in init_hooks
    if any("observations" in v or "struct_sdk_native" in v for v in entry.values())
]
thread_names = [t.name for t in threading.enumerate()]
obs_modules = [m for m in sys.modules if m.startswith(("struct_sdk._observations", "struct_sdk_native"))]
result = {{
    "initialized": struct._initialized,
    "runtime_is_none": struct._observation_runtime is None,
    "obs_modules": obs_modules,
    "obs_hooks": obs_hooks,
    "bad_threads": [
        n for n in thread_names
        if n in ("struct-observations", "struct-sdk-observation-config", "struct-observation-health", "struct-sdk-shutdown")
        or n.startswith("struct-obs-")
    ],
    "child": child_result,
}}
with struct.get_tracer().start_as_current_span("still-traced") as span:
    result["span_recording"] = span.is_recording()
struct.shutdown()
print(json.dumps(result))
"""
    env = {k: v for k, v in os.environ.items() if not k.startswith(("OTEL_", "STRUCT_"))}
    if mode == "env":
        env["STRUCT_OBSERVATIONS"] = "off"
    completed = subprocess.run(
        [sys.executable, "-W", "ignore::DeprecationWarning", "-c", script],
        env=env,
        capture_output=True,
        text=True,
        timeout=30,
    )
    assert completed.returncode == 0, completed.stderr
    assert completed.stderr == ""
    data = json.loads(completed.stdout)
    expected_child = (
        {"obs_modules": [], "obs_hooks": [], "runtime_is_none": True}
        if hasattr(os, "fork")
        else None
    )
    assert data == {
        "initialized": True,
        "runtime_is_none": True,
        "obs_modules": [],
        "obs_hooks": [],
        "bad_threads": [],
        "child": expected_child,
        "span_recording": True,
    }


@pytest.mark.parametrize(
    ("env_value", "param", "expected_enabled"),
    [
        ("off", None, False),
        ("OFF", None, False),
        (" false ", None, False),
        ("False", None, False),
        ("0", None, False),
        (" 0 ", None, False),
        ("on", None, True),
        ("true", None, True),
        ("1", None, True),
        ("", None, True),
        (None, None, True),
        ("off", True, True),
        ("on", False, False),
        (None, False, False),
    ],
)
@pytest.mark.parametrize("defer_start", [False, True])
def test_observations_switch_and_env_precedence(monkeypatch, env_value, param, expected_enabled, defer_start):
    from struct_sdk._observations import runtime

    created = []

    class Owner:
        def __init__(self, sdk):
            created.append(self)

        def _configure(self, sdk, api_url):
            pass

        def start(self):
            pass

        def shutdown(self, deadline):
            pass

    monkeypatch.setattr(runtime, "ObservationRuntime", Owner)
    monkeypatch.setattr(core.StructSDK, "_auto_instrument", lambda *args: None)
    if env_value is None:
        monkeypatch.delenv("STRUCT_OBSERVATIONS", raising=False)
    else:
        monkeypatch.setenv("STRUCT_OBSERVATIONS", env_value)
    sdk = core.StructSDK()
    sdk.init(
        "rk-test",
        auto_instrument=False,
        observations=param,
        defer_start=defer_start,
        shutdown_timeout_seconds=0.2,
    )
    if defer_start:
        assert created == []
        sdk.start()
    try:
        assert (len(created) == 1) is expected_enabled
        assert (sdk._observation_runtime is not None) is expected_enabled
    finally:
        sdk.shutdown()


@pytest.mark.parametrize(
    ("env_value", "param", "expected"),
    [
        (None, None, 2.0),
        ("15", None, 15.0),
        ("7.5", None, 7.5),
        ("15", 10.0, 10.0),
        (None, 0.1, 0.5),
        (None, 999.0, 300.0),
        ("bad", None, 2.0),
        ("0", None, 2.0),
        ("-3", None, 2.0),
        ("nan", None, 2.0),
        ("inf", None, 2.0),
        (None, True, 2.0),
    ],
)
@pytest.mark.parametrize("defer_start", [False, True])
def test_observations_poll_interval_reaches_config_client(monkeypatch, env_value, param, expected, defer_start):
    from struct_sdk._observations import runtime
    from struct_sdk._observations.poller import ObservationConfigClient

    monkeypatch.setattr(ObservationConfigClient, "start", lambda self: None)
    monkeypatch.setattr(runtime.ObservationRuntime, "start", lambda self: None)
    monkeypatch.setattr(core.StructSDK, "_auto_instrument", lambda *args: None)
    if env_value is None:
        monkeypatch.delenv("STRUCT_OBSERVATIONS_POLL_INTERVAL_SECONDS", raising=False)
    else:
        monkeypatch.setenv("STRUCT_OBSERVATIONS_POLL_INTERVAL_SECONDS", env_value)
    sdk = core.StructSDK()
    sdk.init(
        "rk-test",
        auto_instrument=False,
        observations_poll_interval_seconds=param,
        defer_start=defer_start,
        shutdown_timeout_seconds=0.2,
    )
    if defer_start:
        sdk.start()
    try:
        owner = sdk._observation_runtime
        assert owner is not None
        assert owner.client._interval_seconds == expected
    finally:
        sdk.shutdown()
