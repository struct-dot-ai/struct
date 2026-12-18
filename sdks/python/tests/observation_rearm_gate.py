"""Fork re-arm: a repaired child of a live process re-arms on
its own bootstrap thread, captures and delivers.

Run as ``python -m tests.observation_rearm_gate --case <case>`` from ``sdks/python``
with the compiled native module on CPython 3.12. Prints one JSON result and exits 0 only if the
case passes. ``test_observation_rearm_native.py`` runs every case: in CI with glibc, again with
jemalloc preloaded, and in the musl Linux and Intel macOS qualification.

The parent initialises the real SDK with its controller running (no configuration poller: the
parent's configuration is applied by hand), installs one compact Observation and a span around
another function, captures and lets Rust deliver to a local receiver, so a delivery connection is
open when it forks. Cases:

- ``rearm``: ``os.fork()`` on the main thread. The child's re-arm is held until the child has
  captured once (refused, counted ``fork_rearming``) and checked that the fork handler already
  closed its copy of the parent's delivery connection; released, it re-arms and its captures
  reach the receiver on the child's own stream, with its own instance ID.
- ``thread_fork`` forks on a worker while the main thread holds the controller lock. The child
  must see no inherited bindings and publish its own snapshot after re-arming.
- ``grandchild``: a re-armed child forks again; the grandchild re-arms and delivers too.
- ``fork_while_rearming``: a child refuses a capture, then forks before its own held re-arm has
  started its build; each re-arms once, and the grandchild counts only its own refusal.
- ``fork_in_span``: forked inside the observed span; the child keeps the inherited hooks for
  Context cleanup, re-arms on the other tool ID, captures while that cleanup is pending (none of
  its events names the parent's span), and the cleanup completes when the span ends.
- ``fork_while_child_builds``: the child's bootstrap thread forks a grandchild after the child's
  runtime is built and before it starts; the grandchild re-arms from the parent's runtime.
- ``shutdown_while_building``: the host shuts the child down while its re-arm builds; shutdown
  returns within its deadline, the built runtime is stopped and closed, the re-arm is marked
  failed, and a child forked afterwards does not re-arm.
- ``two_sdks``: a second ``StructSDK`` instance is live too, with an Observation of its own. A
  child re-arms both, and its re-arm stays open while the second's first pass is held; each
  instance delivers its own values once. Once the parent shuts the second down, the first stays
  live and a later child re-arms it alone.
- ``one_of_two_fails``: the same, but the child's rebuild of the second instance fails: the first
  re-arms, stays live and finishes the re-arm, and a child of that child re-arms it alone.
- ``second_configure_fails``: the same, but the second instance's configuration fails only after
  its services are built: that runtime is on its shutdown job, stopped, holds no re-arm open and
  is closed at shutdown, while the first re-arms as above.
- ``withdrawn_before_reconcile``: the parent's configuration client accepts a policy withdrawal
  and the parent forks while its controller is still reconciling it. The child keeps the
  withdrawal, so its re-arm seeds nothing: with no poll answering, it re-arms with nothing
  installed and none of its calls is captured or delivered.
- ``start_fails``: the bootstrap thread cannot start. Nothing is printed, the child's captures
  are refused and counted ``fork_rearm_failed``, it delivers nothing, and its ``init()`` declines.

Pass: every child exits before its deadline; the receiver holds exactly each process's own values,
each once, on that process's own stream; and the parent still sends on the connection it had
before forking (children close their copies with ``close(2)`` alone).
"""

from __future__ import annotations

import argparse
import gzip
import json
import os
import select
import signal
import socket
import stat
import sys
import tempfile
import threading
import time
import types
from typing import Any

DEADLINE_S = 20.0
PARENT_VALUES = range(1, 6)


def _app() -> types.ModuleType:
    module = types.ModuleType("_observation_rearm_gate_app")
    exec(
        compile(
            "def run(value):\n    return value\n\n\ndef other(value):\n    return value\n\n\ndef outer(body):\n    body()\n    return 0\n",
            "/app/rearm_gate.py",
            "exec",
        ),
        module.__dict__,
    )
    sys.modules[module.__name__] = module
    return module


def _wait(predicate: Any, what: str, timeout: float = DEADLINE_S) -> None:
    ends = time.monotonic() + timeout
    while not predicate():
        if time.monotonic() > ends:
            # Every thread's stack to stderr first, so a hang says where it is stuck.
            import faulthandler

            print(
                f"== pid {os.getpid()} timed out waiting for {what}; its threads:",
                file=sys.stderr,
                flush=True,
            )
            faulthandler.dump_traceback(file=sys.stderr, all_threads=True)
            raise AssertionError(f"timed out waiting for {what}")
        time.sleep(0.01)


class _Gate:
    """Holds every re-arm started from now on until released in that process."""

    def __init__(self) -> None:
        from struct_sdk._observations import runtime
        from struct_sdk_native import _native

        self.released = threading.Event()
        self.started = threading.Event()

        def held(generation: int) -> None:
            self.started.set()
            self.released.wait(DEADLINE_S)
            runtime._rearm(generation)

        _native.register_rearm(held)

    def release(self) -> None:
        self.released.set()


def _connections_to(port: int) -> list[tuple[int, int]]:
    """This process's open TCP connections to ``port``: (descriptor, local port)."""
    found = []
    for name in os.listdir("/dev/fd"):
        try:
            descriptor = int(name)
            if not stat.S_ISSOCK(os.fstat(descriptor).st_mode):
                continue
            wrapped = socket.socket(fileno=descriptor)
        except (ValueError, OSError):
            continue
        try:
            peer, local = wrapped.getpeername(), wrapped.getsockname()
        except OSError:
            continue
        finally:
            wrapped.detach()
        if isinstance(peer, tuple) and peer[1] == port:
            found.append((descriptor, local[1]))
    return sorted(found)


def _child_work(
    sdk: Any, app: types.ModuleType, gate: _Gate | None, values: range, port: int
) -> dict[str, Any]:
    from struct_sdk_native import _native

    result: dict[str, Any] = {"pid": os.getpid()}
    if gate is not None:
        # The re-arm is held: a capture now hits the inherited hooks.
        app.run(-1)
        result["counts_before"] = _native.fork_counts()
        result["state_before"] = _native.rearm_state()
        # The parent's delivery connections at the fork, and what of them is open here: the fork
        # handler closed them before any of this child's code ran.
        result["sockets_at_fork"] = list(_INHERITED)
        result["sockets_before"] = _connections_to(port)
        gate.release()
    _wait(lambda: _native.rearm_state() == "armed", "re-arm")
    owner = sdk._observation_runtime
    # A worker hook calling init() and start() again finds the SDK active here: nothing changes.
    sdk.init("rk-synthetic", api_url="http://127.0.0.1:2", auto_instrument=False)
    sdk.start()
    result["state"] = _native.rearm_state()
    result["own_runtime"] = (
        owner is not None
        and owner.pid == os.getpid()
        and sdk._observation_runtime is owner
    )
    result["sockets_after"] = _connections_to(port)
    for value in values:
        assert app.run(value) == value
    result["counts"] = _native.fork_counts()
    result["header"] = owner._native_events.delivery_header()
    result["threads"] = sorted(
        thread.name
        for thread in threading.enumerate()
        if thread.name.startswith("struct")
    )
    return result


# The receiver's port, once known; this process's connections to it at its last fork; and, in a
# child, its parent's connections at the fork that made it: what it inherited, which the fork
# handler must already have closed.
_PORT: int | None = None
_AT_FORK: list[tuple[int, int]] = []
_INHERITED: list[tuple[int, int]] = []


def _run_child(body: Any) -> int:
    """Forked here: runs ``body`` in the child, whose result comes back over a pipe. Returns the
    child's pid with the pipe's read end kept on it."""
    global _AT_FORK
    _AT_FORK = _connections_to(_PORT) if _PORT is not None else []
    read_fd, write_fd = os.pipe()
    pid = os.fork()
    if pid == 0:
        global _INHERITED
        _INHERITED = list(_AT_FORK)
        os.close(read_fd)
        try:
            outcome = {"ok": body()}
        except BaseException as error:  # the child reports, never raises
            outcome = {"error": repr(error)}
        os.write(write_fd, json.dumps(outcome).encode())
        os._exit(0)
    os.close(write_fd)
    _children[pid] = read_fd
    return pid


_children: dict[int, int] = {}


def _exit_status(status: int) -> str:
    if os.WIFSIGNALED(status):
        number = os.WTERMSIG(status)
        try:
            name = signal.Signals(number).name
        except ValueError:
            name = "unknown"
        return f"killed by signal {number} ({name})"
    if os.WIFEXITED(status):
        return f"exited with status {os.WEXITSTATUS(status)}"
    return f"wait status {status}"


def _why_killed(pid: int, status: int) -> str:
    """On macOS, what the system recorded about a child the kernel killed (a guarded-descriptor
    violation, memory pressure, a code-signing kill): its log lines and any crash report naming
    the pid. Nothing elsewhere, or for a child that ended any other way."""
    if sys.platform != "darwin" or not (
        os.WIFSIGNALED(status) and os.WTERMSIG(status) == signal.SIGKILL
    ):
        return ""
    import glob
    import subprocess

    found = []
    try:
        log = subprocess.run(
            [
                "log",
                "show",
                "--style",
                "compact",
                "--last",
                "3m",
                "--predicate",
                f'eventMessage CONTAINS "{pid}"',
            ],
            capture_output=True,
            text=True,
            timeout=60,
            check=False,
        )
        found.append("system log:\n" + "\n".join(log.stdout.splitlines()[-30:]))
    except (OSError, subprocess.SubprocessError) as error:
        found.append(f"system log unavailable: {error!r}")
    for path in glob.glob(os.path.expanduser("~/Library/Logs/DiagnosticReports/*")):
        try:
            with open(path, errors="replace") as report:
                text = report.read(200_000)
        except OSError:
            continue
        if f"[{pid}]" in text or f'"pid":{pid},' in text or f'"pid" : {pid},' in text:
            found.append(f"crash report {path}:\n{text[:4000]}")
    return "\n" + "\n".join(found)


def _collect(pid: int, timeout: float = DEADLINE_S * 2) -> Any:
    read_fd = _children.pop(pid)
    status = 0
    try:
        if not select.select([read_fd], [], [], timeout)[0]:
            os.kill(pid, signal.SIGKILL)
            raise AssertionError(f"child {pid} missed its deadline and was killed")
        data = b""
        while chunk := os.read(read_fd, 65536):
            data += chunk
    finally:
        os.close(read_fd)
        _, status = os.waitpid(pid, 0)
    if not data:
        # The child ended without reporting: say how, so a crash on one platform is named.
        raise AssertionError(
            f"child {pid} wrote nothing: {_exit_status(status)}{_why_killed(pid, status)}"
        )
    outcome = json.loads(data)
    if "error" in outcome:
        raise AssertionError(f"child {pid}: {outcome['error']}")
    return outcome["ok"]


def _delivered(collector: Any, known: list[bytes]) -> dict[bytes, dict[str, Any]]:
    """Each compact stream's values and instance IDs, from what the receiver holds."""
    from opentelemetry.proto.collector.logs.v1.logs_service_pb2 import (
        ExportLogsServiceRequest,
    )
    from struct_sdk._observations.native_events import SIGNAL_OBSERVATION_BATCHES
    from struct_sdk_native import _native

    from tests.test_observation_compact_events import flat

    streams: dict[bytes, dict[str, Any]] = {}
    for signal_name, body in list(collector.sent):
        if signal_name != SIGNAL_OBSERVATION_BATCHES:
            continue
        otlp, _, stream, _ = _native.decode_observation_batch(
            gzip.decompress(body), known
        )
        for record in flat(ExportLogsServiceRequest.FromString(otlp)):
            if "value" not in record["attributes"]:
                # Not an Observation's event: a health record, which its own batches carry. A
                # process that captured nothing (a re-armed grandchild) may send only those.
                continue
            entry = streams.setdefault(
                bytes(stream), {"values": [], "instances": set(), "spans": set()}
            )
            entry["values"].append(record["attributes"]["value"][1])
            entry["instances"].add(record["resource"]["service.instance.id"][1])
            # The spans an event names: its enclosing Observation span, and its trace context's.
            enclosing = record["attributes"].get("struct.capture.enclosing_span_id")
            if enclosing is not None:
                named = enclosing[1]
                entry["spans"].add(named.hex() if isinstance(named, bytes) else str(named).lower())
            if record["trace"][1]:
                entry["spans"].add(record["trace"][1].hex())
    return streams


def run(case: str) -> dict[str, Any]:
    import faulthandler

    # Forked children inherit it: a native crash in any of them prints its stacks to stderr.
    faulthandler.enable()
    from struct_sdk import core
    from struct_sdk._observations.poller import ObservationConfigClient
    from struct_sdk_native import _native, sil

    from tests.test_observation_compact_events import (
        Collector,
        canonical,
        encoding_block,
        one_int,
    )
    from tests.test_observation_init_native import configuration
    from tests.test_observation_spans_native import span_items
    from struct_sdk._observations.native_events import otel_span_current

    # No configuration poller and no network but the local receiver; the controller runs.
    setattr(core.StructSDK, "_auto_instrument", lambda *a: None)
    setattr(ObservationConfigClient, "start", lambda self: None)
    app = _app()
    collector = Collector()
    sdk = core.StructSDK()
    sdk.init(
        "rk-synthetic",
        endpoint=collector.endpoint,
        api_url="http://127.0.0.1:2",
        service_name="acme-api",
        environment="production",
        auto_instrument=False,
        shutdown_timeout_seconds=10,
    )
    owner = sdk._observation_runtime
    artifact = one_int(app)
    block = encoding_block(artifact)
    known = [canonical(block["definition"]).encode()]
    # A span around `outer`, for the case that forks inside it.
    span = json.loads(
        sil.compile_definition(
            json.dumps(
                {
                    "target": {"module": app.__name__, "symbol": "outer"},
                    "start": {"at": {"event": "enter"}, "capture": {}},
                    "end": {"events": ["return", "unwind"]},
                    "emit": {
                        "span": {
                            "name": "observed.outer",
                            "kind": "internal",
                            "parent": "current",
                        },
                        "event": {"name": "started"},
                    },
                }
            ).encode()
        )
        .new_artifact()
        .artifact_json
    )

    def member(definition: dict[str, Any]) -> dict[str, Any]:
        return {
            "definitionId": definition["definition_id"],
            "token": "member-" + definition["definition_id"],
            "owner": {"kind": "baseline"},
            "retirementGeneration": 0,
        }

    # One Observation per definition: the compact one is "work", the span its own.
    span_observation = {
        "kind": "observation",
        "observationId": "span",
        "incarnation": "inc",
        "enabled": True,
        "stopSerial": 0,
        "baselineRevision": 1,
        "memberships": [member(span)],
    }
    # The span is native (its encoding beside it), and made current in OpenTelemetry's context
    # as when Struct is the only tracer, so the fork happens inside a real Observation span.
    found = otel_span_current()
    assert found is not None and owner._native_events.native.set_span_current(*found)
    owner.client._current = configuration(
        [artifact, span],
        encodings={artifact["definition_id"]: block, span["definition_id"]: span_items(span)},
        memberships=[member(artifact)],
        overlays=[span_observation],
    )
    _wait(lambda: owner._settled is not None, "the parent's first plan")
    for value in PARENT_VALUES:
        assert app.run(value) == value
    _wait(lambda: len(collector.sent) > 0, "the parent's first delivery")
    global _PORT
    port = collector.http.server_address[1]
    _PORT = port
    parent_connections = _connections_to(port)
    assert parent_connections, "the parent holds no delivery connection to fork with"

    expected: dict[str, list[int]] = {"parent": list(PARENT_VALUES)}
    reports: dict[str, Any] = {}

    if case == "withdrawn_before_reconcile":
        return _withdrawn_before_reconcile(sdk, owner, app, collector, known, parent_connections)

    if case in ("rearm", "thread_fork"):
        gate = _Gate()
        values = range(100, 110)

        def child() -> Any:
            assert owner._bindings == []
            report = _child_work(sdk, app, gate, values, port)
            assert sdk._observation_runtime._bindings
            sdk.shutdown()
            return report

        if case == "thread_fork":
            pids: list[int] = []
            forker = threading.Thread(target=lambda: pids.append(_run_child(child)))
            # Only the forking thread survives in the child. Reading the inherited
            # runtime must never wait on the vanished main thread's lock.
            with owner._passing:
                forker.start()
                forker.join()
                reports["child"] = _collect(pids[0], timeout=10)
        else:
            reports["child"] = _collect(_run_child(child))
        assert owner._bindings
        expected["child"] = list(values)
    elif case in ("two_sdks", "one_of_two_fails", "second_configure_fails"):
        from struct_sdk._observations import runtime as runtime_module
        from struct_sdk._observations.runtime import ObservationRuntime

        # The second instance captures `other`, with its own Observation and encoding.
        other = json.loads(
            sil.compile_definition(
                json.dumps(
                    {
                        "target": {"module": app.__name__, "symbol": "other"},
                        "at": {"event": "return"},
                        "capture": {"value": {"read": "result", "type": "int"}},
                        "emit": {
                            "event": {
                                "name": "compact.other",
                                "attributes": {"value": {"field": "value"}},
                            }
                        },
                    }
                ).encode()
            )
            .new_artifact()
            .artifact_json
        )
        other_block = encoding_block(other)
        known.append(canonical(other_block["definition"]).encode())
        second = core.StructSDK()
        second.init(
            "rk-synthetic",
            endpoint=collector.endpoint,
            api_url="http://127.0.0.1:2",
            service_name="acme-worker",
            environment="production",
            auto_instrument=False,
            shutdown_timeout_seconds=10,
        )
        second_owner = second._observation_runtime
        second_owner.client._current = configuration(
            [other],
            encodings={other["definition_id"]: other_block},
            memberships=[member(other)],
        )
        _wait(lambda: second_owner._settled is not None, "the second instance's first plan")
        _wait(
            lambda: owner in runtime_module._live and second_owner in runtime_module._live,
            "both runtimes live",
        )
        parent = os.getpid()
        hold = threading.Event()
        reconcile = ObservationRuntime._reconcile
        rearm = ObservationRuntime.rearm.__func__

        def held(runtime: Any, config: Any) -> Any:
            # In a child, the second instance's first pass waits: the re-arm must wait with it.
            if os.getpid() != parent and runtime._sdk() is second:
                hold.wait(DEADLINE_S)
            return reconcile(runtime, config)

        def failing(cls: Any, sdk_: Any, *args: Any) -> Any:
            if os.getpid() != parent and sdk_ is second:
                raise RuntimeError("the second instance's rebuild fails")
            return rearm(cls, sdk_, *args)

        configure = ObservationRuntime._configure

        def configure_fails(runtime: Any, sdk_: Any, *args: Any, **kwargs: Any) -> Any:
            # Fails only after its services are built: what the shutdown job must close.
            configure(runtime, sdk_, *args, **kwargs)
            if os.getpid() != parent and sdk_ is second:
                raise RuntimeError("the second instance's configuration fails")

        if case == "two_sdks":
            setattr(ObservationRuntime, "_reconcile", held)
        elif case == "one_of_two_fails":
            setattr(ObservationRuntime, "rearm", classmethod(failing))
        else:
            setattr(ObservationRuntime, "_configure", configure_fails)
        values, other_values, later = range(100, 110), range(300, 310), range(200, 210)

        def both() -> Any:
            report: dict[str, Any] = {}
            if case == "two_sdks":
                # Read on every poll: until the bootstrap publishes the child's runtime, the SDK
                # still holds the inherited one.
                _wait(
                    lambda: (first := sdk._observation_runtime) is not None
                    and first.pid == os.getpid()
                    and first._rearm_generation is None,
                    "the first instance's settled plan",
                )
                # The first has settled; the second's pass is held: the re-arm is still open.
                report["state_while_held"] = _native.rearm_state()
                hold.set()
            report.update(_child_work(sdk, app, None, values, port))
            rebuilt = second._observation_runtime
            report["second_own"] = (
                rebuilt is not None
                and rebuilt.pid == os.getpid()
                and rebuilt.accepting
                and rebuilt in runtime_module._live
            )
            report["live"] = len(runtime_module._live)
            if report["second_own"]:
                for value in other_values:
                    assert app.other(value) == value
            if case == "second_configure_fails":
                partial = second._observation_runtime
                job = second._shutdown_job
                report["partial"] = {
                    "built_here": partial is not None and partial.pid == os.getpid(),
                    "on_its_job": job is not None and job.runtime is partial,
                    "stopped": partial is not None and partial._stop.is_set(),
                    "hold_released": partial is not None
                    and partial._rearm_token not in runtime_module._rearm_pending,
                }
            if case in ("one_of_two_fails", "second_configure_fails"):
                # A child of this child re-arms the instance that is live here, and only it.
                report["grandchild"] = _collect(
                    _run_child(
                        lambda: {
                            "state": (
                                _wait(lambda: _native.rearm_state() == "armed", "re-arm"),
                                _native.rearm_state(),
                            )[1],
                            "first_own": sdk._observation_runtime.pid == os.getpid(),
                            "second_own": second._observation_runtime is not None
                            and second._observation_runtime.pid == os.getpid(),
                        }
                    )
                )
            second.shutdown()
            if case == "second_configure_fails":
                report["partial"]["closed"] = bool(partial is not None and partial._closed)
            sdk.shutdown()
            return report

        reports["child"] = _collect(_run_child(both))
        expected["child"] = list(values)
        if case == "two_sdks":
            expected["child_second"] = list(other_values)
            # The second instance stops here: the first is still live, and a later child
            # re-arms it alone.
            second.shutdown()
            live_after = [runtime is owner for runtime in runtime_module._live]

            def first_only() -> Any:
                report = _child_work(sdk, app, None, later, port)
                rebuilt = second._observation_runtime
                report["second_rearmed"] = rebuilt is not None and rebuilt.pid == os.getpid()
                sdk.shutdown()
                return report

            reports["later"] = _collect(_run_child(first_only))
            reports["later"]["live_after_second_stops"] = live_after
            expected["later"] = list(later)
        else:
            second.shutdown()
    elif case == "grandchild":
        values, grand = range(100, 110), range(200, 210)

        def grandchild() -> Any:
            report = _child_work(sdk, app, None, grand, port)
            sdk.shutdown()
            return report

        def child() -> Any:
            report = _child_work(sdk, app, None, values, port)
            report["grandchild"] = _collect(_run_child(grandchild))
            sdk.shutdown()
            return report

        reports["child"] = _collect(_run_child(child))
        reports["grandchild"] = reports["child"].pop("grandchild")
        expected["child"], expected["grandchild"] = list(values), list(grand)
    elif case == "fork_while_rearming":
        gate = _Gate()
        values, grand = range(100, 110), range(200, 210)

        def grandchild() -> Any:
            report = _child_work(sdk, app, gate, grand, port)
            sdk.shutdown()
            return report

        def child() -> Any:
            # Refused before the fork: the grandchild must not count it.
            app.run(-2)
            # Forked while this child's own re-arm is held.
            inner = _run_child(grandchild)
            report = _child_work(sdk, app, gate, values, port)
            report["refused_before_fork"] = 1
            report["grandchild"] = _collect(inner)
            sdk.shutdown()
            return report

        reports["child"] = _collect(_run_child(child))
        reports["grandchild"] = reports["child"].pop("grandchild")
        expected["child"], expected["grandchild"] = list(values), list(grand)
    elif case == "fork_in_span":
        # Forked inside `outer`, whose span is current on the forking thread: the child keeps the
        # inherited hooks to restore that thread's Context and installs on the other tool ID.
        values = range(100, 110)
        forked: dict[str, Any] = {}
        read_fd, write_fd = os.pipe()

        def body() -> None:
            from opentelemetry import trace

            # The Observation span is current here, in OpenTelemetry's context too.
            current = trace.get_current_span().get_span_context()
            forked["in_span"] = int(current.is_valid)
            forked["inherited_span"] = "%016x" % current.span_id
            forked["pid"] = os.fork()
            if forked["pid"] == 0:
                # Re-armed while the inherited span is still open here.
                _wait(lambda: _native.rearm_state() == "armed", "re-arm")
                # The inherited hooks are kept for the cleanup, which the return below runs.
                forked["retained"] = int(owner.lifecycle._fork_cleanup is not None)
                # The child's own captures while that cleanup is still pending: none may take the
                # parent's span (its table is the parent's) as its enclosing span or parent.
                for value in values[:3]:
                    assert app.run(value) == value

        app.outer(body)
        if forked["pid"] == 0:
            os.close(read_fd)
            try:
                from opentelemetry import trace

                inherited = owner.lifecycle
                report = _child_work(sdk, app, None, values[3:], port)
                report["inherited_span"] = forked["inherited_span"]
                report["context_restored"] = (
                    trace.get_current_span() is trace.INVALID_SPAN
                )
                report["cleanup_complete"] = bool(inherited._cleanup_complete)
                report["retained"] = bool(forked["retained"]) and bool(forked["in_span"])
                sdk.shutdown()
                outcome: dict[str, Any] = {"ok": report}
            except BaseException as error:  # the child reports, never raises
                outcome = {"error": repr(error)}
            os.write(write_fd, json.dumps(outcome).encode())
            os._exit(0)
        os.close(write_fd)
        _children[forked["pid"]] = read_fd
        reports["child"] = _collect(forked["pid"])
        expected["child"] = list(values)
    elif case == "fork_while_child_builds":
        # A grandchild forked on the child's bootstrap thread after the child's runtime is built,
        # before it starts: the grandchild re-arms from the parent's runtime.
        from struct_sdk._observations.runtime import ObservationRuntime

        gate = _Gate()
        values, grand = range(100, 110), range(200, 210)
        original_start = ObservationRuntime.start
        forked: dict[str, int] = {}

        def grandchild() -> Any:
            report = _child_work(sdk, app, None, grand, port)
            sdk.shutdown()
            return report

        def start_after_forking(self: Any) -> None:
            if "pid" not in forked and self.pid == os.getpid():
                # Set before forking, so the grandchild's own start does not fork again.
                forked["pid"] = 0
                forked["pid"] = _run_child(grandchild)
            original_start(self)

        def child() -> Any:
            setattr(ObservationRuntime, "start", start_after_forking)
            report = _child_work(sdk, app, gate, values, port)
            report["grandchild"] = _collect(forked["pid"])
            sdk.shutdown()
            return report

        reports["child"] = _collect(_run_child(child))
        reports["grandchild"] = reports["child"].pop("grandchild")
        expected["child"], expected["grandchild"] = list(values), list(grand)
    elif case == "shutdown_while_building":
        # The host shuts the child down while its re-arm builds the runtime.
        from struct_sdk._observations.runtime import ObservationRuntime

        gate = _Gate()

        def child() -> Any:
            building, release = threading.Event(), threading.Event()
            original = ObservationRuntime.rearm.__func__

            def held(cls: Any, *args: Any) -> Any:
                building.set()
                release.wait(DEADLINE_S)
                return original(cls, *args)

            setattr(ObservationRuntime, "rearm", classmethod(held))
            gate.release()
            _wait(building.is_set, "the child's build")
            started = time.monotonic()
            stopper = threading.Thread(target=sdk.shutdown)
            stopper.start()
            _wait(
                lambda: (
                    sdk._shutdown_job is not None
                    and sdk._shutdown_job.requested.is_set()
                ),
                "the shutdown request",
            )
            release.set()
            stopper.join(DEADLINE_S)
            elapsed = time.monotonic() - started
            _wait(
                lambda: _native.rearm_state() == "failed",
                "the re-arm to be marked failed",
            )
            owner = sdk._observation_runtime
            for value in range(300, 305):
                assert app.run(value) == value
            # Not live: a child forked from here does not re-arm.
            grandchild = _collect(_run_child(lambda: {"state": _native.rearm_state()}))
            return {
                "elapsed": elapsed,
                "deadline": sdk._shutdown_timeout_seconds,
                "shutdown_returned": not stopper.is_alive(),
                "state": _native.rearm_state(),
                "built_and_closed": owner is not None
                and owner.pid == os.getpid()
                and owner._closed
                and not owner.accepting,
                "grandchild_state": grandchild["state"],
            }

        reports["child"] = _collect(_run_child(child))
    elif case == "start_fails":

        def refuse(*args: Any) -> Any:
            raise RuntimeError("can't start new thread")

        from struct_sdk._observations import runtime

        _native.register_rearm(runtime._rearm, start=refuse)

        def child() -> Any:
            for value in range(100, 105):
                assert app.run(value) == value
            inherited = sdk._observation_runtime
            # A child that could not re-arm declines init() as before.
            sdk.init(
                "rk-synthetic", api_url="http://127.0.0.1:2", auto_instrument=False
            )
            sdk.start()
            return {
                "state": _native.rearm_state(),
                "counts": _native.fork_counts(),
                "own_runtime": sdk._observation_runtime.pid == os.getpid(),
                "declined": sdk._observation_runtime is inherited
                and sdk._shutdown_job is None
                and not inherited.accepting,
            }

        # Whatever the hook printed would land on this file.
        with tempfile.TemporaryFile() as printed:
            sys.stderr.flush()
            saved = os.dup(2)
            os.dup2(printed.fileno(), 2)
            try:
                pid = _run_child(child)
            finally:
                os.dup2(saved, 2)
                os.close(saved)
            reports["child"] = _collect(pid)
            printed.seek(0)
            reports["printed"] = printed.read().decode(errors="replace")
    else:
        raise ValueError(case)

    sent = len(collector.sent)
    for value in range(6, 9):
        assert app.run(value) == value
    expected["parent"] += list(range(6, 9))
    _wait(
        lambda: len(collector.sent) > sent, "the parent's delivery after the children"
    )
    # The children closed their copies of the parent's connection with close(2) alone: the
    # parent still sends on the same one (a shutdown would have broken it and made it reconnect).
    kept = set(parent_connections) <= set(_connections_to(port))
    sdk.shutdown()
    streams = _delivered(collector, known)
    collector.close()
    return {
        "case": case,
        "reports": reports,
        "expected": expected,
        "streams": streams,
        "parent_connection_kept": kept,
    }


def _withdrawn_before_reconcile(
    sdk: Any,
    owner: Any,
    app: types.ModuleType,
    collector: Any,
    known: list[bytes],
    parent_connections: list[tuple[int, int]],
) -> dict[str, Any]:
    from datetime import datetime, timezone

    from struct_sdk._observations.config import Disabled
    from struct_sdk._observations.runtime import ObservationRuntime
    from struct_sdk_native import _native

    parent = os.getpid()
    entered, release = threading.Event(), threading.Event()
    reconcile = ObservationRuntime._retire_disabled

    def held(runtime: Any, disabled: Any) -> None:
        # The parent's controller has picked the withdrawal up and not yet reconciled it.
        if os.getpid() == parent:
            entered.set()
            release.wait(DEADLINE_S)
        reconcile(runtime, disabled)

    setattr(ObservationRuntime, "_retire_disabled", held)
    client = owner.client
    client._commit_disabled(
        client._generation,
        Disabled("tenant", "client_not_approved", "below minimum", datetime.now(timezone.utc)),
        None,
    )
    _wait(entered.is_set, "the parent's controller to take up the withdrawal")
    seeded_in_parent = owner._settled is not None and owner._disabled_reported is None
    values = range(100, 110)

    def child() -> Any:
        _wait(lambda: _native.rearm_state() in ("armed", "failed"), "re-arm")
        runtime = sdk._observation_runtime
        for value in values:
            assert app.run(value) == value
        report = {
            "state": _native.rearm_state(),
            "own_runtime": runtime is not None and runtime.pid == os.getpid(),
            "withdrawal_kept": client.disabled is not None,
            "configuration": runtime.client.current is not None,
            "installed": sorted(runtime._bindings) if runtime._native_events is not None else [],
        }
        sdk.shutdown()
        return report

    pid = _run_child(child)
    release.set()
    reports = {"child": _collect(pid), "seeded_in_parent": seeded_in_parent}
    _wait(lambda: owner._disabled_reported is not None, "the parent's reconciliation")
    kept = set(parent_connections) <= set(_connections_to(_PORT or 0))
    sdk.shutdown()
    streams = _delivered(collector, known)
    collector.close()
    return {
        "case": "withdrawn_before_reconcile",
        "reports": reports,
        "expected": {"parent": list(PARENT_VALUES), "child": []},
        "streams": streams,
        "parent_connection_kept": kept,
    }


def _withdrawal_verdict(outcome: dict[str, Any]) -> list[str]:
    problems: list[str] = []
    child, streams = outcome["reports"]["child"], list(outcome["streams"].values())
    if not outcome["reports"]["seeded_in_parent"]:
        problems.append("the parent had reconciled the withdrawal before the fork")
    if child["state"] != "armed" or not child["own_runtime"]:
        problems.append(f"child: the re-arm did not complete: {child}")
    if not child["withdrawal_kept"] or child["configuration"] or child["installed"]:
        problems.append(f"child: the revoked configuration was seeded: {child}")
    delivered = sorted(value for stream in streams for value in stream["values"])
    if delivered != list(PARENT_VALUES):
        problems.append(f"delivered {delivered}, only the parent's values before the withdrawal")
    if not outcome["parent_connection_kept"]:
        problems.append("the parent's delivery connection did not survive its child")
    return problems


def verdict(outcome: dict[str, Any]) -> list[str]:
    """What failed, if anything."""
    if outcome["case"] == "withdrawn_before_reconcile":
        return _withdrawal_verdict(outcome)
    problems: list[str] = []
    case, reports, expected = outcome["case"], outcome["reports"], outcome["expected"]
    streams = list(outcome["streams"].values())
    by_values = {tuple(sorted(stream["values"])): stream for stream in streams}
    if not outcome["parent_connection_kept"]:
        problems.append("the parent's delivery connection did not survive its children")
    for name, values in expected.items():
        stream = by_values.get(tuple(sorted(values)))
        if stream is None:
            problems.append(
                f"{name}: values {values} not delivered once on one stream: {streams}"
            )
        elif len(stream["instances"]) != 1:
            problems.append(f"{name}: more than one instance ID on its stream")
        elif reports.get(name, {}).get("inherited_span") in stream.get("spans", []):
            problems.append(f"{name}: a capture took the parent's inherited span: {stream}")
    if len(streams) != len(expected):
        problems.append(f"{len(streams)} streams for {len(expected)} processes")
    instances = [
        next(iter(stream["instances"])) for stream in streams if stream["instances"]
    ]
    if len(set(instances)) != len(instances):
        problems.append("two processes share an instance ID")
    if case == "shutdown_while_building":
        child = reports["child"]
        if not (child["shutdown_returned"] and child["elapsed"] < child["deadline"]):
            problems.append(f"shutdown did not return within its deadline: {child}")
        if child["state"] != "failed" or not child["built_and_closed"]:
            problems.append(f"the built runtime was not stopped and closed: {child}")
        if child["grandchild_state"] is not None:
            problems.append(f"a child forked after shutdown re-armed: {child}")
        return problems
    if case == "start_fails":
        child = reports["child"]
        if child["state"] != "failed" or child["counts"]["fork_rearm_failed"] != 5:
            problems.append(f"child: {child}")
        if any(
            child["counts"][name]
            for name in ("fork_unarmed", "fork_unrepaired", "fork_rearming")
        ):
            problems.append(f"child counted another refusal: {child['counts']}")
        if outcome["reports"]["printed"]:
            problems.append(f"the hook printed: {outcome['reports']['printed']!r}")
        if not child["declined"]:
            problems.append("init() in a child that could not re-arm did not decline")
        return problems
    for name, report in reports.items():
        if report["state"] != "armed" or not report["own_runtime"]:
            problems.append(f"{name}: not re-armed: {report}")
        if "counts_before" in report:
            if report["state_before"] != "rearming" or report["counts_before"][
                "fork_rearming"
            ] != 1 + report.get("refused_before_fork", 0):
                problems.append(
                    f"{name}: the held re-arm did not count fork_rearming: {report}"
                )
            at_fork = {tuple(item) for item in report["sockets_at_fork"]}
            before, after = report["sockets_before"], report["sockets_after"]
            # A grandchild forked before its parent re-armed has nothing to inherit.
            if name == "child" and not at_fork:
                problems.append(
                    f"{name}: no delivery connection to inherit at the fork"
                )
            if at_fork & {tuple(item) for item in before}:
                problems.append(
                    f"{name}: an inherited connection survived the fork: {at_fork} {before}"
                )
            if at_fork & {tuple(item) for item in after}:
                problems.append(
                    f"{name}: an inherited connection is still open: {at_fork} {after}"
                )
            refused = 1 + report.get("refused_before_fork", 0)
            if f"fork_rearming:{refused}" not in (report["header"] or ""):
                problems.append(
                    f"{name}: the delivery header does not report it: {report['header']}"
                )
        if "cleanup_complete" in report and not (
            report["retained"]
            and report["cleanup_complete"]
            and report["context_restored"]
        ):
            problems.append(
                f"{name}: the inherited span's Context was not cleaned up: {report}"
            )
        if report["counts"]["fork_unrepaired"] or report["counts"]["fork_rearm_failed"]:
            problems.append(f"{name}: {report['counts']}")
    if case == "two_sdks":
        child, later = reports["child"], reports["later"]
        if not child.get("second_own") or child.get("live") != 2:
            problems.append(f"child: the second instance did not re-arm too: {child}")
        if child.get("state_while_held") != "rearming":
            problems.append(f"child: re-arm finished before the second instance settled: {child}")
        if later.get("second_rearmed") or later.get("live_after_second_stops") != [True]:
            problems.append(f"later child: only the first instance should be live: {later}")
    if case in ("one_of_two_fails", "second_configure_fails"):
        child = reports["child"]
        grandchild = child.get("grandchild", {})
        if child.get("second_own") or child.get("live") != 1 or child.get("state") != "armed":
            problems.append(f"child: the first instance alone should be live and armed: {child}")
        if grandchild != {"state": "armed", "first_own": True, "second_own": False}:
            problems.append(f"grandchild: it should re-arm the first instance alone: {grandchild}")
        partial = child.get("partial")
        if case == "second_configure_fails" and partial != {
            "built_here": True,
            "on_its_job": True,
            "stopped": True,
            "hold_released": True,
            "closed": True,
        }:
            problems.append(f"child: the partly built runtime was not cleaned up: {partial}")
    return problems


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument(
        "--case",
        required=True,
        choices=[
            "rearm",
            "thread_fork",
            "grandchild",
            "fork_while_rearming",
            "start_fails",
            "fork_in_span",
            "fork_while_child_builds",
            "shutdown_while_building",
            "withdrawn_before_reconcile",
            "two_sdks",
            "one_of_two_fails",
            "second_configure_fails",
        ],
    )
    arguments = parser.parse_args()
    outcome = run(arguments.case)
    problems = verdict(outcome)
    outcome["streams"] = {
        stream.hex(): {
            "values": sorted(entry["values"]),
            "instances": sorted(entry["instances"]),
            "spans": sorted(entry["spans"]),
        }
        for stream, entry in outcome["streams"].items()
    }
    print(
        json.dumps(
            {"passed": not problems, "problems": problems, **outcome}, default=str
        )
    )
    return 0 if not problems else 1


if __name__ == "__main__":
    sys.exit(main())
