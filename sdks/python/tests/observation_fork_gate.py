"""Fork gate, part 1: forks while capture and delivery run.

Run as ``python -m tests.observation_fork_gate --case <case>`` from ``sdks/python``
with the compiled native module on CPython 3.12. Prints one JSON result and exits 0 only if
the gate passes. ``test_observation_fork_gate_native.py`` runs it; the Linux matrix (glibc,
musl, a preloaded jemalloc) runs the same command under each environment.

The parent initialises the real SDK with one native return-triggered event, starts capture
threads, and lets Rust delivery send every compact batch to a local HTTP receiver, which decodes
each with the codec as the consumer does. While they run it forks repeatedly:

- ``c_fork``: ``fork()`` called from C on the main thread, the way uWSGI's default pre-fork
  does. Python's ``os.register_at_fork`` hooks and CPython's own after-fork repair do not run.
  The forking thread keeps the GIL across the call, and the child never releases it: every C
  call it makes goes through ``ctypes.PyDLL``, never ``os.close`` or ``os.write``, which would
  retake the GIL through a mutex a parent thread may have held at fork. So the child's Python
  stays safe without CPython's repair; the switch interval is raised so no waiting thread leaves
  a GIL drop request for the child to act on.
- ``thread_fork``: ``os.fork()`` from a thread other than the main thread.

Pass: every child exits before its deadline; every child call to the observed function is
refused and counted once (the function's only hook is its return), as ``fork_unrepaired`` in a
``c_fork`` child, which CPython did not repair, and as ``fork_unarmed`` in a ``thread_fork``
child, with the other count unmoved; the child's inherited event queue reports itself inherited without taking its
lock; and the parent delivers exactly the values it captured, each once, with no counted loss.
"""

from __future__ import annotations

import argparse
import ctypes
import gc
import gzip
import json
import os
import signal
import sys
import threading
import time
import types
import warnings
from typing import Any

CALLS_PER_CHILD = 100
CHILD_DEADLINE_S = 10.0


def _app() -> types.ModuleType:
    module = types.ModuleType("_observation_fork_gate_app")
    # A real function for sys.monitoring to observe.
    exec(
        compile("def run(value):\n    return value\n", "/app/fork_gate.py", "exec"),
        module.__dict__,
    )
    sys.modules[module.__name__] = module
    return module


def _receiver(delivered: dict[int, int], losses: list[str], known: list[bytes]) -> Any:
    """A local HTTP receiver that answers every request 200 and counts each event value Rust
    delivers in a compact batch, decoded with the codec."""
    from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

    from opentelemetry.proto.collector.logs.v1.logs_service_pb2 import (
        ExportLogsServiceRequest,
    )
    from struct_sdk_native import _native

    lock = threading.Lock()

    class Handler(BaseHTTPRequestHandler):
        protocol_version = "HTTP/1.1"

        def log_message(self, *args: Any) -> None:
            pass

        def do_POST(self) -> None:
            body = self.rfile.read(int(self.headers.get("Content-Length", "0")))
            time.sleep(0.0002)  # keep a send in flight across forks
            if self.path == "/v1/observations/batches":
                otlp, _, _, _ = _native.decode_observation_batch(gzip.decompress(body), known)
                request = ExportLogsServiceRequest.FromString(otlp)
                with lock:
                    for resource in request.resource_logs:
                        for scope in resource.scope_logs:
                            for record in scope.log_records:
                                attrs = {a.key: a.value for a in record.attributes}
                                if record.event_name != "point" or "value" not in attrs:
                                    continue
                                value = attrs["value"].int_value
                                delivered[value] = delivered.get(value, 0) + 1
            elif self.path not in ("/v1/logs", "/v1/metrics", "/v1/traces"):
                # Health records may take the logs route, and the SDK's own metrics theirs.
                with lock:
                    losses.append(f"unexpected route {self.path}")
            self.send_response(200)
            self.send_header("Content-Length", "0")
            self.end_headers()

    server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    server.daemon_threads = True
    threading.Thread(target=server.serve_forever, daemon=True).start()
    return server


def _start_sdk(
    app: types.ModuleType, delivered: dict[int, int], losses: list[str]
) -> Any:
    from struct_sdk import core
    from struct_sdk._observations.poller import ObservationConfigClient
    from struct_sdk._observations.runtime import ObservationRuntime
    from struct_sdk_native import sil

    from tests._encodings import canonical, encoding_block
    from tests.test_observation_init_native import configuration

    definition = {
        "target": {"module": app.__name__, "symbol": "run"},
        "at": {"event": "return"},
        "capture": {"value": {"read": "result", "type": "int"}},
        "emit": {
            "event": {"name": "point", "attributes": {"value": {"field": "value"}}}
        },
    }
    artifact = json.loads(
        sil.compile_definition(json.dumps(definition).encode())
        .new_artifact()
        .artifact_json
    )
    known = [canonical(encoding_block(artifact)["definition"]).encode()]
    server = _receiver(delivered, losses, known)
    # No poller, no controller thread: configuration is applied by hand below.
    setattr(core.StructSDK, "_auto_instrument", lambda *a: None)
    setattr(ObservationConfigClient, "start", lambda self: None)
    setattr(ObservationRuntime, "start", lambda self: None)
    sdk = core.StructSDK()
    sdk.init(
        "rk-synthetic",
        endpoint="http://127.0.0.1:%d" % server.server_address[1],
        api_url="http://127.0.0.1:2",
        service_name="acme-api",
        environment="production",
        auto_instrument=False,
    )
    owner = sdk._observation_runtime
    owner.client._current = configuration([artifact])
    owner.tick()
    if (
        owner._native_events is None
        or owner.lifecycle.drain()["generation"] != 1
    ):
        raise RuntimeError("the native event path did not arm")
    return sdk, owner, server


def _child(app: types.ModuleType, owner: Any, write_fd: int, write: Any, counted: str) -> None:
    """Runs in the child with the GIL held throughout; never returns."""
    import struct_sdk_native._native as native

    try:
        before = native.fork_counts()
        for i in range(CALLS_PER_CHILD):
            app.run(-1 - i)
        after = native.fork_counts()
        moved = {name: after[name] - before[name] for name in after}
        refused = moved.pop(counted)
        queue = owner._native_events.native.stats()
        payload = json.dumps({"refused": refused if not any(moved.values()) else -1,
                              "queue": queue}).encode()
    except BaseException as error:  # reported to the parent, never raised
        payload = json.dumps({"error": repr(error)}).encode()
    try:
        write(write_fd, payload, len(payload))
    finally:
        os._exit(0)


def _await_child(pid: int, read_fd: int) -> dict[str, Any]:
    deadline = time.monotonic() + CHILD_DEADLINE_S
    while True:
        done, status = os.waitpid(pid, os.WNOHANG)
        if done:
            break
        if time.monotonic() > deadline:
            os.kill(pid, signal.SIGKILL)
            os.waitpid(pid, 0)
            os.close(read_fd)
            return {"hung": True}
        time.sleep(0.005)
    chunks = []
    while chunk := os.read(read_fd, 65536):
        chunks.append(chunk)
    os.close(read_fd)
    result = json.loads(b"".join(chunks) or b"{}")
    result["status"] = status
    return result


def run(case: str, forks: int, threads: int) -> dict[str, Any]:
    app = _app()
    delivered: dict[int, int] = {}
    losses: list[str] = []
    sdk, owner, server = _start_sdk(app, delivered, losses)
    stop = threading.Event()
    called: list[list[int]] = [[] for _ in range(threads)]

    def capture(index: int) -> None:
        values = called[index]
        value = index * 10_000_000
        while not stop.is_set():
            value += 1
            app.run(value)
            values.append(value)
            # Give the GIL away voluntarily, so no thread needs a drop request (see c_fork),
            # at a rate delivery keeps up with: a full queue is a counted loss of its own.
            time.sleep(0.0005)

    if case == "c_fork":
        sys.setswitchinterval(1000.0)
    workers = [
        threading.Thread(target=capture, args=(i,), daemon=True) for i in range(threads)
    ]
    for worker in workers:
        worker.start()
    libc = ctypes.PyDLL(None)  # PyDLL: the GIL stays held across the foreign call
    libc.fork.restype = ctypes.c_int
    libc.write.argtypes = [ctypes.c_int, ctypes.c_char_p, ctypes.c_size_t]
    libc.close.argtypes = [ctypes.c_int]
    children: list[dict[str, Any]] = []
    try:
        for _ in range(forks):
            time.sleep(0.01)  # let captures and sends move between forks
            read_fd, write_fd = os.pipe()
            if case == "c_fork":
                gc.disable()  # no finalizer runs in the unrepaired child
                pid = libc.fork()
                if pid == 0:
                    # Never os.close/os.write here: they release the GIL, and retaking it takes
                    # a mutex a parent thread may have held at fork. ctypes.PyDLL keeps it held.
                    libc.close(read_fd)
                    _child(app, owner, write_fd, libc.write, "fork_unrepaired")
                gc.enable()
            else:
                forked: list[int] = []

                def fork_here() -> None:
                    with warnings.catch_warnings():
                        warnings.simplefilter("ignore", DeprecationWarning)
                        pid = os.fork()
                    if pid == 0:
                        os.close(read_fd)
                        _child(
                            app,
                            owner,
                            write_fd,
                            lambda fd, data, _: os.write(fd, data),
                            "fork_unarmed",
                        )
                    forked.append(pid)

                forker = threading.Thread(target=fork_here)
                forker.start()
                forker.join()
                pid = forked[0]
            os.close(write_fd)
            children.append(_await_child(pid, read_fd))
    finally:
        stop.set()
        for worker in workers:
            worker.join(10)
        sys.setswitchinterval(0.005)
    flushed = owner._native_events.native.wait(owner._native_events.native.mark(), 30)
    stats = owner._native_events.native.stats()
    sdk.shutdown()
    server.shutdown()
    server.server_close()
    expected = {value for values in called for value in values}
    duplicates = sorted(v for v, n in delivered.items() if n != 1)[:10]
    missing = sorted(expected - set(delivered))[:10]
    unexpected = sorted(set(delivered) - expected)[:10]
    lost = {
        key: value
        for key, value in stats.items()
        if key
        in (
            "queue_full",
            "queue_bytes_full",
            "queue_unprovisioned",
            "record_too_large",
            "queue_reentrant",
            "oversized",
            "snapshot_failed",
            "encode_failed",
            "compact_off",
        )
        and value
    }
    failures = []
    for index, child in enumerate(children):
        if child.get("hung"):
            failures.append(f"child {index} hung")
        elif "error" in child:
            failures.append(f"child {index}: {child['error']}")
        elif child.get("status") != 0:
            failures.append(f"child {index} exit status {child.get('status')}")
        elif child["refused"] != CALLS_PER_CHILD:
            failures.append(
                f"child {index} counted {child['refused']} of {CALLS_PER_CHILD}"
            )
        elif child["queue"] != {"inherited": 1}:
            failures.append(f"child {index} queue {child['queue']}")
    if not flushed:
        failures.append("parent flush timed out")
    if missing or unexpected or duplicates or lost or losses:
        failures.append(
            f"parent delivery: missing {missing} unexpected {unexpected} "
            f"duplicates {duplicates} lost {lost} {losses}"
        )
    return {
        "case": case,
        "forks": forks,
        "children_passed": sum(
            1
            for c in children
            if not c.get("hung")
            and c.get("refused") == CALLS_PER_CHILD
            and c.get("status") == 0
        ),
        "parent_calls": len(expected),
        "parent_delivered": len(delivered),
        "native_admitted": stats.get("admitted", 0),
        "platform": sys.platform,
        "preload": os.environ.get("LD_PRELOAD", ""),
        "failures": failures,
        "passed": not failures,
    }


def main() -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument("--case", choices=("c_fork", "thread_fork"), required=True)
    parser.add_argument("--forks", type=int, default=30)
    parser.add_argument("--threads", type=int, default=4)
    args = parser.parse_args()
    result = run(args.case, args.forks, args.threads)
    print(json.dumps(result, sort_keys=True))
    sys.stdout.flush()
    os._exit(0 if result["passed"] else 1)


if __name__ == "__main__":
    main()
