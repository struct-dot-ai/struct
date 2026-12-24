"""Configuration is inert; activation and cleanup belong to the worker process."""

import gzip
import os
import threading
import logging
import time

import pytest

from struct_sdk import core


def test_deferred_init_has_no_telemetry_side_effects(monkeypatch):
    sdk = core.StructSDK()
    workers = tuple(threading.enumerate())

    def forbidden(*args, **kwargs):
        raise AssertionError("configuration activated telemetry")

    monkeypatch.setattr(core, "_span_processor", forbidden)
    monkeypatch.setattr(core, "_build_resource", forbidden)
    monkeypatch.setattr(core.StructSDK, "_prepare_shutdown_job", forbidden)
    monkeypatch.setattr(core.StructSDK, "_ensure_shutdown_worker", forbidden)
    sdk.init("rk-first", auto_instrument=False, defer_start=True)
    sdk.init("rk-second", auto_instrument=False, defer_start=True)
    assert not sdk._initialized
    assert sdk._observation_runtime is None
    assert sdk._shutdown_job is None
    assert tuple(threading.enumerate()) == workers


def test_deferred_start_uses_snapshot_and_is_idempotent(monkeypatch):
    from struct_sdk._observations import runtime

    seen = []
    monkeypatch.setattr(
        core.StructSDK, "_auto_instrument", lambda self, options: seen.append(options)
    )
    monkeypatch.setattr(runtime.ObservationRuntime, "start", lambda self: None)
    options = {"openai": {"enabled": False}}
    sdk = core.StructSDK()
    sdk.init(
        "rk-first",
        auto_instrument=False,
        instrumentation_options=options,
        defer_start=True,
    )
    options["openai"]["enabled"] = True
    sdk.init("rk-second", auto_instrument=False)
    assert not sdk._initialized  # An accidental duplicate cannot activate the master.
    sdk.start()
    owner = sdk._observation_runtime
    sdk.start()
    assert sdk._initialized and owner is sdk._observation_runtime
    assert sdk._ingest_key == "rk-first"
    assert seen == [{"openai": {"enabled": False}}]
    sdk.shutdown()
    assert not owner.accepting


def test_shutdown_before_activation_cancels_start(monkeypatch):
    sdk = core.StructSDK()
    sdk.init("pk-test", auto_instrument=False, defer_start=True)
    sdk.shutdown()
    sdk.start()
    assert not sdk._initialized
    assert sdk._shutdown_worker is None


def test_preloaded_decorators_activate_with_the_worker(monkeypatch):
    from opentelemetry.sdk.trace.export import SimpleSpanProcessor
    from opentelemetry.sdk.trace.export.in_memory_span_exporter import (
        InMemorySpanExporter,
    )

    monkeypatch.setattr(core.StructSDK, "_auto_instrument", lambda *args: None)
    sdk = core.StructSDK()
    sdk.init("pk-test", auto_instrument=False, defer_start=True)

    @sdk.agent(name="preloaded-agent")
    def agent():
        return tool()

    @sdk.tool(name="preloaded-tool")
    def tool():
        return 42

    assert agent() == 42
    sdk.start()
    exported = InMemorySpanExporter()
    sdk._tracer_provider.add_span_processor(SimpleSpanProcessor(exported))
    assert agent() == 42
    spans = exported.get_finished_spans()
    assert [span.name for span in spans] == [
        "execute_tool preloaded-tool",
        "invoke_agent preloaded-agent",
    ]
    assert spans[0].parent.span_id == spans[1].context.span_id
    sdk.shutdown()


def test_activation_base_exception_releases_partial_providers(monkeypatch):
    monkeypatch.setattr(core.StructSDK, "_auto_instrument", lambda *args: None)
    original = core._log_processor
    sdk = core.StructSDK()

    def fail(*args, **kwargs):
        raise KeyboardInterrupt("synthetic exporter construction fault")

    monkeypatch.setattr(core, "_log_processor", fail)
    sdk.init("pk-test", auto_instrument=False)
    assert not sdk._initialized
    assert sdk._shutdown_finished.wait(3)
    assert sdk._tracer_provider is None
    monkeypatch.setattr(core, "_log_processor", original)
    sdk.init("pk-test", auto_instrument=False)
    assert sdk._initialized
    sdk.shutdown()


def test_failed_exit_hook_registration_does_not_strand_lifecycle(monkeypatch):
    monkeypatch.setattr(core.StructSDK, "_auto_instrument", lambda *args: None)

    def fail(*args, **kwargs):
        raise RuntimeError("host rejected exit hook")

    monkeypatch.setattr(core.atexit, "register", fail)
    sdk = core.StructSDK()
    sdk.init("pk-test", auto_instrument=False, shutdown_timeout_seconds=0.1)
    sdk.shutdown()
    assert sdk._shutdown_finished.wait(3)


@pytest.mark.parametrize("fault", ["resource", "tracer", "logger", "attachment"])
def test_partial_startup_leaves_no_unowned_export_workers(monkeypatch, fault):
    processors = []
    for name in ("_span_processor", "_log_processor"):
        original = getattr(core, name)

        def track(*args, factory=original):
            processor = factory(*args)
            processors.append(processor)
            return processor

        monkeypatch.setattr(core, name, track)

    def fail(*args, **kwargs):
        raise RuntimeError("synthetic partial construction failure")

    if fault == "attachment":
        original_add = core.TracerProvider.add_span_processor

        def add(provider, processor):
            if isinstance(processor, core.BatchSpanProcessor):
                fail()
            original_add(provider, processor)

        monkeypatch.setattr(core.TracerProvider, "add_span_processor", add)
    else:
        monkeypatch.setattr(
            core,
            {
                "resource": "_build_resource",
                "tracer": "TracerProvider",
                "logger": "LoggerProvider",
            }[fault],
            fail,
        )
    sdk = core.StructSDK()
    try:
        sdk.init("pk-test", auto_instrument=False)
        assert sdk._shutdown_finished.wait(3)
        assert not any(p._batch_processor._worker_thread.is_alive() for p in processors)
    finally:
        # Reap the workers even when running this regression against broken code.
        for processor in processors:
            processor.shutdown()


def test_active_inheritance_does_not_touch_host_providers(monkeypatch):
    from struct_sdk._observations import runtime

    monkeypatch.setattr(core.StructSDK, "_auto_instrument", lambda *args: None)
    monkeypatch.setattr(runtime.ObservationRuntime, "start", lambda self: None)
    sdk = core.StructSDK()
    sdk.init("pk-test", auto_instrument=False)
    original_pid = os.getpid()
    owner = sdk._observation_runtime
    job = sdk._shutdown_job
    releases = []
    monkeypatch.setattr(owner, "release_after_fork", lambda: releases.append(True))

    def forbidden(*args, **kwargs):
        raise AssertionError("inherited activation attempted provider recovery")

    monkeypatch.setattr(sdk, "_prepare_shutdown_job", forbidden)
    monkeypatch.setattr(sdk, "_ensure_shutdown_worker", forbidden)
    monkeypatch.setattr(sdk, "_start_observations", forbidden)
    with monkeypatch.context() as child:
        child.setattr(os, "getpid", lambda: original_pid + 1)
        sdk.init("pk-test", auto_instrument=False)
        sdk.start()
        sdk.shutdown()
        assert sdk._pid == original_pid
        assert not owner.accepting
        assert sdk._shutdown_job is job
    assert releases == [True]
    sdk.shutdown()


@pytest.mark.parametrize("failure", ["configure", "controller"])
def test_failed_observation_cleanup_cannot_block_init(monkeypatch, failure):
    from struct_sdk._observations import runtime

    blocked, release, returned = threading.Event(), threading.Event(), threading.Event()
    cleanup_threads = []

    def block_health(conditions, ids):
        cleanup_threads.append(threading.current_thread().name)
        blocked.set()
        assert release.wait(5)
        return (len(conditions) + len(ids), 0)

    configure = runtime.ObservationRuntime._configure
    start_thread = threading.Thread.start

    def prepare(owner, *args, **kwargs):
        configure(owner, *args, **kwargs)
        owner.health.attach(block_health)
        owner.health.report("startup", code="installation_failed")
        if failure == "configure":
            raise RuntimeError("configuration construction failed")

    def start(thread):
        if thread.name == "struct-observations":
            raise RuntimeError("controller thread rejected")
        start_thread(thread)

    monkeypatch.setattr(runtime.ObservationRuntime, "_configure", prepare)
    monkeypatch.setattr(threading.Thread, "start", start)
    monkeypatch.setattr(core.StructSDK, "_auto_instrument", lambda *args: None)
    sdk = core.StructSDK()

    def initialize():
        sdk.init("pk-test", auto_instrument=False, shutdown_timeout_seconds=0.01)
        returned.set()

    initializer = threading.Thread(target=initialize, name="test-initializer", daemon=True)
    try:
        initializer.start()
        assert blocked.wait(3)
        assert returned.wait(0.3), "Observation cleanup blocked public init"
        assert sdk._shutdown_job.ready.is_set()
        assert sdk._initialized
        with sdk.get_tracer().start_as_current_span("ordinary-telemetry-still-enabled") as span:
            assert span.is_recording()
        started = time.monotonic()
        sdk.shutdown()
        assert time.monotonic() - started < 0.3
        assert not sdk._shutdown_finished.is_set()
    finally:
        release.set()
        initializer.join(3)
        sdk.shutdown()
    assert sdk._shutdown_finished.wait(3)
    assert set(cleanup_threads) == {"struct-sdk-shutdown"}
    owner = sdk._observation_runtime
    assert owner._closed and not owner.accepting


@pytest.mark.parametrize("kind", ["agent", "tool"])
@pytest.mark.parametrize("shutdown_in_scope", [False, True])
def test_reused_scope_after_shutdown_is_inert(monkeypatch, caplog, kind, shutdown_in_scope):
    monkeypatch.setattr(core.StructSDK, "_auto_instrument", lambda *args: None)
    sdk = core.StructSDK()
    sdk.init("pk-test", auto_instrument=False)
    scope = getattr(sdk, kind)(name="reused")
    with scope:
        original = scope._span
        if shutdown_in_scope:
            sdk.shutdown()
    assert original.end_time is not None  # An admitted scope still ends after shutdown.
    sdk.shutdown()
    caplog.clear()
    host_error = ValueError("unchanged host error")
    with pytest.raises(ValueError) as raised:
        with scope:
            raise host_error
    assert raised.value is host_error
    assert not [record for record in caplog.records if record.levelno >= logging.WARNING]


def test_init_spawns_no_shutdown_thread_and_shutdown_spawns_it_lazily(monkeypatch):
    monkeypatch.setattr(core.StructSDK, "_auto_instrument", lambda *args: None)
    seen_threads = []
    original_do_shutdown = core.StructSDK._do_shutdown

    def record_do_shutdown(self, job):
        seen_threads.append(threading.current_thread().name)
        original_do_shutdown(self, job)

    monkeypatch.setattr(core.StructSDK, "_do_shutdown", record_do_shutdown)
    sdk = core.StructSDK()
    sdk.init("pk-test", auto_instrument=False, observations=False)
    try:
        assert sdk._shutdown_worker is None
        assert sdk._shutdown_job is not None
        assert sdk._shutdown_job.worker is None
        assert not any(t.name == "struct-sdk-shutdown" for t in threading.enumerate())
    finally:
        sdk.shutdown()
    assert sdk._shutdown_finished.is_set()
    assert seen_threads == ["struct-sdk-shutdown"]
    sdk.shutdown()
    assert seen_threads == ["struct-sdk-shutdown"]


def test_failed_observation_cleanup_exits_shutdown_worker_without_idle_thread(monkeypatch):
    from struct_sdk._observations import runtime

    cleaned = threading.Event()
    original_shutdown = runtime.ObservationRuntime.shutdown

    def failing_configure(owner, *args, **kwargs):
        raise RuntimeError("synthetic observation configure failure")

    def track_shutdown(owner, deadline):
        original_shutdown(owner, deadline)
        cleaned.set()

    monkeypatch.setattr(runtime.ObservationRuntime, "_configure", failing_configure)
    monkeypatch.setattr(runtime.ObservationRuntime, "shutdown", track_shutdown)
    monkeypatch.setattr(core.StructSDK, "_auto_instrument", lambda *args: None)
    sdk = core.StructSDK()
    try:
        sdk.init("pk-test", auto_instrument=False)
        assert cleaned.wait(3)
        deadline = time.monotonic() + 3
        while sdk._shutdown_worker is not None and time.monotonic() < deadline:
            time.sleep(0.01)
        assert sdk._shutdown_worker is None
        assert sdk._shutdown_job is not None and sdk._shutdown_job.worker is None
    finally:
        sdk.shutdown()
    assert sdk._shutdown_finished.wait(3)


def test_atexit_lazily_spawns_shutdown_worker_in_fresh_process():
    import http.server
    import json
    import subprocess
    import sys

    from opentelemetry.proto.collector.logs.v1.logs_service_pb2 import ExportLogsServiceRequest
    from opentelemetry.proto.collector.trace.v1.trace_service_pb2 import ExportTraceServiceRequest

    def run_exit(stall: bool) -> tuple[subprocess.CompletedProcess[str], float, list[str], list[str]]:
        spans: list[str] = []
        logs: list[str] = []
        release = threading.Event()
        lock = threading.Lock()

        class Handler(http.server.BaseHTTPRequestHandler):
            def log_message(self, *args):
                pass

            def do_POST(self):
                body = self.rfile.read(int(self.headers.get("Content-Length", "0")))
                if self.headers.get("Content-Encoding") == "gzip":
                    body = gzip.decompress(body)
                if stall:
                    release.wait(10)
                with lock:
                    if self.path == "/v1/traces":
                        req = ExportTraceServiceRequest.FromString(body)
                        for rs in req.resource_spans:
                            for ss in rs.scope_spans:
                                spans.extend(s.name for s in ss.spans)
                    elif self.path == "/v1/logs":
                        req = ExportLogsServiceRequest.FromString(body)
                        for rl in req.resource_logs:
                            for sl in rl.scope_logs:
                                logs.extend(r.body.string_value for r in sl.log_records)
                self.send_response(200)
                self.send_header("Content-Length", "0")
                self.end_headers()

        server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        serving = threading.Thread(target=server.serve_forever, daemon=True)
        serving.start()
        endpoint = f"http://127.0.0.1:{server.server_port}"
        budget = 0.4 if stall else 3.0
        script = f"""
import json, threading
from struct_sdk import struct

struct.init(
    "pk-test",
    endpoint={endpoint!r},
    auto_instrument=False,
    observations=False,
    shutdown_timeout_seconds={budget!r},
)
names = [t.name for t in threading.enumerate()]
with struct.get_tracer().start_as_current_span("atexit-span"):
    pass
struct.get_logger().emit(body="atexit-log")
print(json.dumps({{
    "has_shutdown_thread_at_init": "struct-sdk-shutdown" in names,
    "worker_at_init": struct._shutdown_worker is not None,
}}))
"""
        env = {k: v for k, v in os.environ.items() if not k.startswith(("OTEL_", "STRUCT_"))}
        started = time.monotonic()
        try:
            result = subprocess.run(
                [sys.executable, "-c", script],
                env=env,
                capture_output=True,
                text=True,
                timeout=15,
            )
            elapsed = time.monotonic() - started
        finally:
            release.set()
            server.shutdown()
            server.server_close()
            serving.join(3)
        return result, elapsed, spans, logs

    result, elapsed, spans, logs = run_exit(stall=False)
    assert result.returncode == 0, result.stderr
    assert result.stderr == ""
    assert json.loads(result.stdout) == {
        "has_shutdown_thread_at_init": False,
        "worker_at_init": False,
    }
    assert "atexit-span" in spans
    assert "atexit-log" in logs
    assert elapsed < 3.0

    stalled_result, stalled_elapsed, _, _ = run_exit(stall=True)
    assert stalled_result.returncode == 0, stalled_result.stderr
    assert stalled_result.stderr == ""
    assert stalled_elapsed < 2.5


def test_shutdown_worker_start_failure_before_launch_allows_retry(monkeypatch):
    monkeypatch.setattr(core.StructSDK, "_auto_instrument", lambda *args: None)
    original_start = threading.Thread.start
    refused = []

    def fail_first_before_launch(thread):
        if thread.name == "struct-sdk-shutdown" and not refused:
            refused.append(True)
            raise RuntimeError("host denied shutdown thread")
        return original_start(thread)

    monkeypatch.setattr(threading.Thread, "start", fail_first_before_launch)
    sdk = core.StructSDK()
    sdk.init("pk-test", auto_instrument=False, observations=False, shutdown_timeout_seconds=1.0)
    sdk.shutdown()
    assert refused == [True]
    assert not sdk._shutdown_finished.is_set()
    assert sdk._shutdown_worker is None
    sdk.shutdown()
    assert sdk._shutdown_finished.wait(3)


def test_shutdown_worker_start_failure_after_launch_preserves_single_owner(monkeypatch):
    from struct_sdk._observations import runtime

    drain_entered = threading.Event()
    release_drain = threading.Event()
    events: list[str] = []
    do_shutdown_calls = []

    original_runtime_shutdown = runtime.ObservationRuntime.shutdown
    original_tracer_shutdown = core.TracerProvider.shutdown
    original_do_shutdown = core.StructSDK._do_shutdown
    original_start = threading.Thread.start

    def blocked_runtime_shutdown(owner, deadline):
        events.append("runtime.start")
        drain_entered.set()
        assert release_drain.wait(5)
        original_runtime_shutdown(owner, deadline)
        events.append("runtime.end")

    def tracked_tracer_shutdown(provider):
        events.append("tracer.shutdown")
        original_tracer_shutdown(provider)

    def tracked_do_shutdown(self, job):
        do_shutdown_calls.append(threading.current_thread().ident)
        original_do_shutdown(self, job)

    raised_after_launch = []

    def raise_after_real_launch(thread):
        original_start(thread)
        if thread.name == "struct-sdk-shutdown" and not raised_after_launch:
            raised_after_launch.append(True)
            assert drain_entered.wait(3)
            raise KeyboardInterrupt("interrupted during Thread.start wait")

    monkeypatch.setattr(core.StructSDK, "_auto_instrument", lambda *args: None)
    monkeypatch.setattr(runtime.ObservationRuntime, "start", lambda self: None)
    monkeypatch.setattr(runtime.ObservationRuntime, "shutdown", blocked_runtime_shutdown)
    monkeypatch.setattr(core.TracerProvider, "shutdown", tracked_tracer_shutdown)
    monkeypatch.setattr(core.StructSDK, "_do_shutdown", tracked_do_shutdown)
    monkeypatch.setattr(threading.Thread, "start", raise_after_real_launch)

    sdk = core.StructSDK()
    sdk.init("pk-test", auto_instrument=False, shutdown_timeout_seconds=0.1)
    retry = threading.Thread(target=sdk.shutdown, name="concurrent-retry", daemon=True)
    try:
        sdk.shutdown()
        assert raised_after_launch == [True]
        assert not sdk._shutdown_finished.is_set()
        assert sdk._shutdown_worker is not None and sdk._shutdown_worker.is_alive()
        retry.start()
        retry.join(3)
        assert not sdk._shutdown_finished.is_set()
        assert "tracer.shutdown" not in events
    finally:
        release_drain.set()
        retry.join(3)
    assert sdk._shutdown_finished.wait(3)
    assert len(do_shutdown_calls) == 1
    assert events.index("runtime.end") < events.index("tracer.shutdown")


def test_retry_after_partial_startup_and_refused_shutdown_worker_cleans_up_old_providers():
    import http.server
    import json
    import subprocess
    import sys

    from opentelemetry.proto.collector.trace.v1.trace_service_pb2 import ExportTraceServiceRequest

    spans: list[str] = []
    lock = threading.Lock()

    class Handler(http.server.BaseHTTPRequestHandler):
        def log_message(self, *args):
            pass

        def do_POST(self):
            body = self.rfile.read(int(self.headers.get("Content-Length", "0")))
            if self.path == "/v1/traces":
                req = ExportTraceServiceRequest.FromString(body)
                with lock:
                    for rs in req.resource_spans:
                        for ss in rs.scope_spans:
                            spans.extend(s.name for s in ss.spans)
            self.send_response(200)
            self.send_header("Content-Length", "0")
            self.end_headers()

    server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    serving = threading.Thread(target=server.serve_forever, daemon=True)
    serving.start()
    endpoint = f"http://127.0.0.1:{server.server_port}"
    script = f"""
import json, threading, time
from struct_sdk import core

processors = []
orig_span = core._span_processor
orig_log = core._log_processor
orig_tp_shutdown = core.TracerProvider.shutdown
orig_start = threading.Thread.start

fail_log = [True]
fail_shutdown_worker = [True]
closed_providers = []

def track_span(*args, **kwargs):
    p = orig_span(*args, **kwargs)
    processors.append(p)
    return p

def maybe_fail_log(*args, **kwargs):
    if fail_log[0]:
        raise RuntimeError("synthetic log processor failure")
    p = orig_log(*args, **kwargs)
    processors.append(p)
    return p

def track_tp_shutdown(provider):
    closed_providers.append(id(provider))
    orig_tp_shutdown(provider)

def maybe_refuse_worker(thread):
    if thread.name == "struct-sdk-shutdown" and fail_shutdown_worker[0]:
        fail_shutdown_worker[0] = False
        raise RuntimeError("host denied shutdown worker")
    return orig_start(thread)

core._span_processor = track_span
core._log_processor = maybe_fail_log
core.TracerProvider.shutdown = track_tp_shutdown
threading.Thread.start = maybe_refuse_worker

sdk = core.StructSDK()
sdk.init("pk-test", endpoint={endpoint!r}, auto_instrument=False, observations=False, shutdown_timeout_seconds=2.0)
assert not sdk._initialized
old_job = sdk._shutdown_job
assert old_job is not None and not old_job.finished.is_set()
old_tp_id = id(old_job.providers[3])

fail_log[0] = False
sdk.init("pk-test", endpoint={endpoint!r}, auto_instrument=False, observations=False, shutdown_timeout_seconds=2.0)
assert sdk._initialized
assert old_job.finished.wait(5), "old cleanup job did not finish on retry"
new_tp_id = id(sdk._tracer_provider)
assert new_tp_id != old_tp_id

with sdk.get_tracer().start_as_current_span("replacement-provider-span") as span:
    replacement_recording = span.is_recording()

sdk.shutdown()
assert sdk._shutdown_finished.wait(5)
deadline = time.monotonic() + 3.0
while any(p._batch_processor._worker_thread.is_alive() for p in processors) and time.monotonic() < deadline:
    time.sleep(0.01)

print(json.dumps({{
    "old_closed_count": closed_providers.count(old_tp_id),
    "new_closed_count": closed_providers.count(new_tp_id),
    "replacement_recording": replacement_recording,
    "alive_workers": sum(1 for p in processors if p._batch_processor._worker_thread.is_alive()),
    "total_processors": len(processors),
}}))
"""
    env = {k: v for k, v in os.environ.items() if not k.startswith(("OTEL_", "STRUCT_"))}
    try:
        completed = subprocess.run(
            [sys.executable, "-c", script],
            env=env,
            capture_output=True,
            text=True,
            timeout=20,
        )
    finally:
        server.shutdown()
        server.server_close()
        serving.join(3)
    assert completed.returncode == 0, completed.stderr
    assert completed.stderr == ""
    assert json.loads(completed.stdout) == {
        "old_closed_count": 1,
        "new_closed_count": 1,
        "replacement_recording": True,
        "alive_workers": 0,
        "total_processors": 3,
    }
    assert "replacement-provider-span" in spans


def test_concurrent_retry_and_shutdown_never_drops_pending_cleanup_jobs():
    import http.server
    import json
    import subprocess
    import sys

    class Handler(http.server.BaseHTTPRequestHandler):
        def log_message(self, *args):
            pass

        def do_POST(self):
            self.rfile.read(int(self.headers.get("Content-Length", "0")))
            self.send_response(200)
            self.send_header("Content-Length", "0")
            self.end_headers()

    server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    serving = threading.Thread(target=server.serve_forever, daemon=True)
    serving.start()
    endpoint = f"http://127.0.0.1:{server.server_port}"
    script = f"""
import json, threading, time
from struct_sdk import core

processors = []
orig_span = core._span_processor
orig_log = core._log_processor
orig_tp_shutdown = core.TracerProvider.shutdown
orig_start = threading.Thread.start
orig_ensure = core.StructSDK._ensure_shutdown_worker

fail_log = [True]
refuse_workers = [True]
closed_providers = []
shutdown_retry_paused = threading.Event()
allow_shutdown_to_continue = threading.Event()
retry_retained_b = threading.Event()
armed_race = [False]

def track_span(*args, **kwargs):
    p = orig_span(*args, **kwargs)
    processors.append(p)
    return p

def maybe_fail_log(*args, **kwargs):
    if fail_log[0]:
        raise RuntimeError("synthetic log processor failure")
    p = orig_log(*args, **kwargs)
    processors.append(p)
    return p

def track_tp_shutdown(provider):
    closed_providers.append(id(provider))
    orig_tp_shutdown(provider)

def maybe_refuse_worker(thread):
    if thread.name == "struct-sdk-shutdown" and refuse_workers[0]:
        raise RuntimeError("host denied shutdown worker")
    return orig_start(thread)

def coordinated_ensure(self, job):
    if armed_race[0] and threading.current_thread().name == "concurrent-shutdown" and job is job_a:
        armed_race[0] = False
        shutdown_retry_paused.set()
        assert allow_shutdown_to_continue.wait(5)
    return orig_ensure(self, job)

core._span_processor = track_span
core._log_processor = maybe_fail_log
core.TracerProvider.shutdown = track_tp_shutdown
threading.Thread.start = maybe_refuse_worker
core.StructSDK._ensure_shutdown_worker = coordinated_ensure

sdk = core.StructSDK()
# Failed attempt A: span worker allocated, log processor fails, shutdown worker refused.
sdk.init("pk-test", endpoint={endpoint!r}, auto_instrument=False, observations=False, shutdown_timeout_seconds=0.3)
job_a = sdk._shutdown_job
tp_a = id(job_a.providers[3])

# Failed attempt B: retains A in _pending_cleanup_jobs, allocates B, shutdown worker still refused.
sdk.init("pk-test", endpoint={endpoint!r}, auto_instrument=False, observations=False, shutdown_timeout_seconds=0.3)
job_b = sdk._shutdown_job
tp_b = id(job_b.providers[3])

# Overlap shutdown() snapshotting [A] with attempt C retaining B and preparing C.
orig_prepare = core.StructSDK._prepare_shutdown_job
def hooked_prepare(self):
    orig_prepare(self)
    if self._shutdown_job is not job_a and self._shutdown_job is not job_b:
        retry_retained_b.set()
core.StructSDK._prepare_shutdown_job = hooked_prepare

armed_race[0] = True
shutdown_elapsed = [0.0]
def run_shutdown():
    t0 = time.monotonic()
    sdk.shutdown()
    shutdown_elapsed[0] = time.monotonic() - t0

stopper = threading.Thread(target=run_shutdown, name="concurrent-shutdown", daemon=True)
stopper.start()
assert shutdown_retry_paused.wait(5)

# Attempt C starts while stopper is mid-_retry_pending_cleanup_jobs with snapshot [A].
# Force activation to proceed past cancellation check just as a racing init() would.
sdk._activation_cancelled = False
fail_log[0] = False
init_c = threading.Thread(
    target=lambda: sdk.init("pk-test", endpoint={endpoint!r}, auto_instrument=False, observations=False, shutdown_timeout_seconds=0.3),
    name="concurrent-init-c",
    daemon=True,
)
init_c.start()
assert retry_retained_b.wait(5)
allow_shutdown_to_continue.set()
stopper.join(5)
init_c.join(5)
job_c = sdk._shutdown_job
tp_c = id(job_c.providers[3])

# Restore worker admission and run final shutdown: A, B, and C must all close once.
refuse_workers[0] = False
t0 = time.monotonic()
sdk.shutdown()
final_elapsed = time.monotonic() - t0

assert job_a.finished.wait(5)
assert job_b.finished.wait(5)
assert job_c.finished.wait(5)
deadline = time.monotonic() + 3.0
while any(p._batch_processor._worker_thread.is_alive() for p in processors) and time.monotonic() < deadline:
    time.sleep(0.01)

print(json.dumps({{
    "closed_a": closed_providers.count(tp_a),
    "closed_b": closed_providers.count(tp_b),
    "closed_c": closed_providers.count(tp_c),
    "alive_workers": sum(1 for p in processors if p._batch_processor._worker_thread.is_alive()),
    "total_processors": len(processors),
    "first_shutdown_bounded": shutdown_elapsed[0] < 1.5,
    "final_shutdown_bounded": final_elapsed < 1.5,
}}))
"""
    env = {k: v for k, v in os.environ.items() if not k.startswith(("OTEL_", "STRUCT_"))}
    try:
        completed = subprocess.run(
            [sys.executable, "-c", script],
            env=env,
            capture_output=True,
            text=True,
            timeout=20,
        )
    finally:
        server.shutdown()
        server.server_close()
        serving.join(3)
    assert completed.returncode == 0, completed.stderr
    assert completed.stderr == ""
    assert json.loads(completed.stdout) == {
        "closed_a": 1,
        "closed_b": 1,
        "closed_c": 1,
        "alive_workers": 0,
        "total_processors": 4,
        "first_shutdown_bounded": True,
        "final_shutdown_bounded": True,
    }
