"""Native event-export ownership contracts; require a release extension in the manual lane."""

import json
import os
import sys

import pytest

try:
    from struct_sdk_native import _native
except ImportError:
    _native = None

if _native is None:
    if os.environ.get("STRUCT_NATIVE_EVENTS_REQUIRED"):
        raise RuntimeError("Native event contracts require the release extension")
    pytest.skip("requires a release native extension", allow_module_level=True)

# Reading batches back (`ObservationEvents.take`) is on the test surface only.
needs_surface = pytest.mark.skipif(
    not hasattr(_native, "_adapter_events_panic") and not os.environ.get("STRUCT_SDK_NATIVE_REQUIRE_ADAPTER"),
    reason="requires the native test surface",
)


def test_python_and_native_exports_share_one_budget():
    budget = _native.EventExportBudget(2, 100)
    first = budget.reserve(1, 60)
    assert first is not None
    assert budget.reserve(1, 41) is None
    second = budget.reserve(1, 40)
    assert second is not None
    assert budget.reserve(1, 1) is None
    first.release()
    first.release()
    assert budget.outstanding() == (1, 40)
    third = budget.reserve(1, 60)
    assert third is not None
    del third
    assert budget.outstanding() == (1, 40)
    second.release()
    assert budget.outstanding() == (0, 0)


def test_inherited_budget_cannot_admit_or_release_parent_ownership():
    if not hasattr(os, "fork"):
        pytest.skip("fork unavailable")
    budget = _native.EventExportBudget(2, 100)
    reservation = budget.reserve(1, 60)
    assert reservation is not None
    child = os.fork()
    if child == 0:
        try:
            reservation.release()
            assert budget.reserve(1, 1) is None
            os._exit(0)
        except BaseException:  # noqa: BLE001 - report any child fault through its exit status
            os._exit(1)
    _, status = os.waitpid(child, 0)
    assert os.waitstatus_to_exitcode(status) == 0
    assert budget.outstanding() == (1, 60)
    reservation.release()


def test_a_forked_child_frees_an_inherited_closed_queue_without_dropping_parent_handles():
    """The parent starts its owner's ring, closes the owner and waits for the ring keeper to exit,
    so only the Python owner keeps the ring alive; then it forks, and the child frees that owner.
    The abort it guards against happened on macOS (CI runs Linux, where the same path runs and
    must not fail). `Ring::drop` runs in the child, which must leak the parent's keeper thread and
    join handles: dropping them destroyed the parent's parker semaphore on the child side of fork,
    which aborts on macOS."""
    import gc
    import time

    events = _events([["service.name", "api"]])
    assert events.offer_health([], []) == (0, 0)  # Starts the ring.
    assert events.stats()["ring_spare_target"] == 1 << 20
    events.close()
    # The keeper exits within one wake-up of `stop` (it is unparked at once); allow generously.
    time.sleep(0.5)
    child = os.fork()
    if child == 0:
        status = 1
        try:
            del events
            gc.collect()
            status = 0
        finally:
            os._exit(status)
    _, status = os.waitpid(child, 0)
    assert os.waitstatus_to_exitcode(status) == 0


def test_a_forked_child_frees_an_owner_whose_senders_ended_without_a_join():
    """As above, with Rust delivery: the parent's senders end at shutdown but their join handles
    stay in the owner. The child frees that owner, and must leak those handles, not drop them."""
    import gc
    import time

    events = _events([["service.name", "api"]])
    assert events.configure_delivery("http://127.0.0.1:1/v1/observations/batches", [])
    assert events.register(1, "obs", "member", _layout(), _encoding())  # Starts the senders.
    events.close()
    events.close_delivery(0.0)
    # The senders end; nothing joins them.
    deadline = time.monotonic() + 5.0
    while events.delivery_stats()["senders"]:
        assert time.monotonic() < deadline, "senders did not stop"
        time.sleep(0.001)
    child = os.fork()
    if child == 0:
        status = 1
        try:
            del events
            gc.collect()
            status = 0
        finally:
            os._exit(status)
    _, status = os.waitpid(child, 0)
    assert os.waitstatus_to_exitcode(status) == 0


def test_a_forked_child_shutting_down_an_inherited_owner_touches_nothing():
    """Shutdown's two halves on an owner armed before the fork return at once in the child (an
    alarm turns a hang into a failure), and the parent's own shutdown still works. They return
    before taking any lock, so a routing lock the parent held at the fork can't block them; that
    case can't be staged from Python, since nothing holds the lock across a fork on demand."""
    import signal

    events = _events([["service.name", "api"]])
    assert events.configure_delivery("http://127.0.0.1:1/v1/observations/batches", [])
    assert events.register(1, "obs", "member", _layout(), _encoding())  # Starts the senders.
    child = os.fork()
    if child == 0:
        status = 1
        try:
            signal.alarm(5)
            events.close_delivery(0.0)
            assert events.finish_delivery() is True
            signal.alarm(0)
            status = 0
        finally:
            os._exit(status)
    _, status = os.waitpid(child, 0)
    assert os.waitstatus_to_exitcode(status) == 0
    # The parent's own shutdown still runs: its senders were never this child's to end.
    events.close()
    events.close_delivery(1.0)
    assert events.finish_delivery() is True


def test_layout_document_and_total_byte_caps_refuse_without_removing_existing_alias():
    budget = _native.EventExportBudget(2, 16384)
    events = _native.ObservationEvents(budget, lambda: (0, 0, 0), json.dumps({
        "resource": [["service.name", "api"]], "schema_url": "", "record_bytes": 8192,
        "batch_records": 2, "batch_bytes": 16384, "delay": 600,
    }).encode())
    document = _layout(padding="x" * 100000)
    assert not events.register(1, "o", "oversize", b" " * (1024 * 1024 + 1), _encoding())
    accepted = []
    for i in range(100):
        if not events.register(1, "o", str(i), document, _encoding()):
            break
        accepted.append(str(i))
    assert 0 < len(accepted) < 100
    events.unregister(1, "o", accepted.pop())
    assert events.register(1, "o", "replacement", document, _encoding())
    events.close()
    assert budget.outstanding() == (0, 0)


def test_a_batch_of_layouts_parses_only_what_the_caps_can_take():
    """Registering 64 layouts of 900 KiB each admits what the 8 MiB cap holds, in order, and
    parses no more: detached staging stays near the cap, not the batch's 56 MiB. Measured in its
    own interpreter, where no earlier test's peak can hide the growth."""
    import subprocess
    import sys
    import textwrap

    script = textwrap.dedent("""
        import json, resource, sys
        from struct_sdk_native import _native
        budget = _native.EventExportBudget(2, 16384)
        events = _native.ObservationEvents(budget, lambda: (0, 0, 0), json.dumps({
            "resource": [["service.name", "api"]], "schema_url": "", "record_bytes": 8192,
            "batch_records": 2, "batch_bytes": 16384, "delay": 600,
        }).encode())
        layout = json.loads(sys.argv[1])
        encoding = sys.argv[2].encode()
        documents = [json.dumps({**layout, "padding": f"{i}" + "x" * 900000}).encode() for i in range(64)]
        scale = 1 if sys.platform == "darwin" else 1024
        before = resource.getrusage(resource.RUSAGE_SELF).ru_maxrss * scale
        admitted = events.register_many([(1, "o", str(i), d, encoding) for i, d in enumerate(documents)])
        grew = resource.getrusage(resource.RUSAGE_SELF).ru_maxrss * scale - before
        events.close()
        print(json.dumps({"admitted": admitted, "grew": grew}))
    """)
    done = subprocess.run([sys.executable, "-c", script, _layout().decode(), _encoding().decode()],
                          capture_output=True, text=True, timeout=120, check=False)
    assert done.returncode == 0, done.stderr[-2000:]
    result = json.loads(done.stdout)
    assert result["admitted"] == [True] * 9 + [False] * 55
    assert result["grew"] < 32 * 1024 * 1024, result["grew"]


@pytest.mark.parametrize("operation", ["construct", "register"])
def test_document_preparation_allows_another_python_thread_to_run(operation):
    import threading

    budget = _native.EventExportBudget(2, 16384)
    config = json.dumps({"resource": [["service.name", "api"]], "schema_url": "", "record_bytes": 8192,
                         "batch_records": 2, "batch_bytes": 16384, "delay": 600,
                         "padding": "x" * 900000}).encode()
    layout = _layout(padding="x" * 900000)
    events = _native.ObservationEvents(budget, lambda: (0, 0, 0), config)
    ready, start, ran = threading.Event(), threading.Event(), threading.Event()

    def peer():
        ready.set()
        start.wait()
        ran.set()

    thread = threading.Thread(target=peer)
    thread.start()
    assert ready.wait(5)
    interval = sys.getswitchinterval()
    try:
        # Normal bytecode timeslicing must not make a GIL-holding native parser pass.
        sys.setswitchinterval(10)
        start.set()
        for _ in range(64):
            if operation == "construct":
                events = _native.ObservationEvents(budget, lambda: (0, 0, 0), config)
            else:
                assert events.register(1, "o", "m", layout, _encoding())
        assert ran.is_set()
    finally:
        sys.setswitchinterval(interval)
        start.set()
        thread.join(5)
        events.close()


def _ring_events():
    """An owner whose compact ring has started, with nothing queued."""
    budget = _native.EventExportBudget(1000, 1 << 20)
    config = json.dumps({
        "resource": [], "schema_url": "", "record_bytes": 65536,
        "batch_records": 1000, "batch_bytes": 1 << 20, "delay": 0.0,
    }).encode()
    events = _native.ObservationEvents(budget, lambda: (0, 0, 0), config)
    assert events.offer_health([], []) == (0, 0)  # Starts the ring.
    return events


def _health(count, start=0):
    """`count` health condition records' values, numbered from `start`."""
    return [("", "k", "incompatible", "c", start + index, 0) for index in range(count)]


def test_the_event_ring_reports_its_keeper_and_retires_spare_headroom():
    # Before the ring starts, the same keys, every count zero.
    idle = _events([["service.name", "api"]]).stats()
    assert idle["ring_spare_target"] == 0 and idle["queued_records"] == 0 and idle["disabled"] == 0
    events = _ring_events()
    stats = events.stats()
    assert stats.keys() == idle.keys()
    # Armed with the quiet spare faulted in; nothing queued, nothing refused.
    assert stats["ring_spare_target"] == 1 << 20
    assert stats["ring_spare_bytes"] >= 1 << 20
    assert stats["ring_queued_bytes"] == 0
    for reason in ("queue_full", "queue_unprovisioned", "record_too_large", "queue_reentrant", "compact_off"):
        assert stats[reason] == 0
    events.retire()  # Nothing above the target: a no-op the controller may call every tick.
    assert events.stats()["ring_retired"] == 0
    events.close()


@needs_surface
def test_an_inherited_ring_is_never_touched_by_a_forked_child():
    if not hasattr(os, "fork"):
        pytest.skip("fork unavailable")
    events = _ring_events()
    # Records in the ring when it forks: an entry point that did not refuse on the generation
    # would read the mapping the child does not have (excluded from fork) and crash the child.
    assert events._ring_health(_health(3), []) == (3, 0)
    assert events.stats()["admitted"] == 3
    child = os.fork()
    if child == 0:
        status = 1
        try:
            # The mapping is excluded from fork; every entry point refuses on the generation.
            assert events.stats() == {"inherited": 1}
            events.retire()
            assert events.take(0.0) is None
            assert events.offer_health(_health(1), []) is None
            assert events._ring_health(_health(1), []) is None
            events.close()
            del events
            status = 0
        finally:
            os._exit(status)
    _, status = os.waitpid(child, 0)
    assert os.waitstatus_to_exitcode(status) == 0
    # The parent's own ring still answers: its spare target is at least the quiet minimum, more if
    # the keeper saw the writes above arrive fast (it follows the recent rate; slow runners see 2 MiB).
    assert events.stats()["ring_spare_target"] >= 1 << 20
    batch = events.take(0.0)  # the parent still reads its own records
    assert batch is not None
    events.close()


@needs_surface
@pytest.mark.skipif(sys.platform != "linux", reason="MADV_WIPEONFORK and a raw clone are Linux's")
def test_a_child_forked_without_the_atfork_handlers_is_never_crashed_by_a_capture():
    """A child made by a raw `clone` system call skips the `pthread_atfork` handlers, so its
    fork generation does not move and its captures write into the ring. On Linux the ring's
    memory is wiped in a child, not left out of it (`MADV_WIPEONFORK`): the writes land in zeroed
    memory, and past the provisioning the child inherited they are refused, so the child exits
    cleanly, never crashed by Struct. The parent still reads its own records."""
    import ctypes
    import platform
    import signal

    clone = {"x86_64": 56, "aarch64": 220}.get(platform.machine())
    if clone is None:
        pytest.skip("no raw clone number for this machine")
    events = _ring_events()
    assert events._ring_health(_health(3), []) == (3, 0)
    libc = ctypes.PyDLL(None)  # keeps the interpreter lock across the call
    libc.syscall.restype = ctypes.c_long
    zero = ctypes.c_long(0)
    child = libc.syscall(ctypes.c_long(clone), ctypes.c_long(signal.SIGCHLD), zero, zero, zero, zero)
    if child == 0:
        try:
            events._ring_health(_health(200, start=3), [])
        finally:
            os._exit(0)
    assert child > 0
    _, status = os.waitpid(child, 0)
    assert os.WIFEXITED(status) and os.WEXITSTATUS(status) == 0, (
        f"child ended by signal {os.WTERMSIG(status)}" if os.WIFSIGNALED(status) else status
    )
    assert events.take(0.0) is not None
    events.close()


_ENCODING = {
    "version": 1, "kind": "event", "definition_id": "def_1", "output_id": "o", "event_name": "event",
    "severity": "INFO", "fields": [{"name": "count", "type": "int"}],
    "static": [{"name": "region", "type": "string", "value": "us"}],
}


def _layout(**changes):
    import json

    layout = {
        "path": "/emit/event", "output": "o", "prefix": "", "name": "event", "severity": "INFO",
        "attributes": [["count", {"field": "n"}], ["region", "us"]],
        "code": [["code.function.name", "app.run"], ["code.file.path", "/app/run.py"], ["code.line.number", 7]],
        "redact": [], "count_limit": 128, "length_limit": 4096,
    }
    layout.update(changes)
    return json.dumps(layout).encode()


def _encoding(definition=None, **changes):
    """The document that goes beside a layout: the artifact's definition ID and the server's block."""
    import hashlib
    import json

    text = json.dumps(definition or _ENCODING, sort_keys=True, separators=(",", ":"), ensure_ascii=False)
    document = {"definition_id": "def_1", "id": hashlib.sha256(text.encode()).hexdigest(), "definition": text}
    document.update(changes)
    return json.dumps(document).encode()


def _events(resource):
    import json

    budget = _native.EventExportBudget(2, 16384)
    return _native.ObservationEvents(budget, lambda: (0, 0, 0), json.dumps({
        "resource": resource, "schema_url": "", "record_bytes": 8192,
        "batch_records": 2, "batch_bytes": 16384, "delay": 600,
    }).encode())


def test_a_matching_encoding_prepares_a_compact_plan_and_with_any_other_nothing_registers():
    events = _events([["service.name", "api"]])
    assert events.stats()["compact_plans"] == 0
    assert events.register(1, "obs", "member", _layout(), _encoding())
    assert events.stats()["compact_plans"] == 1
    refused = [
        (_layout(), None),
        (_layout(), _encoding(id="0" * 64)),
        (_layout(), _encoding(definition_id="def_2")),
        (_layout(), b"not json"),
        (_layout(), b'"text"'),
        (_layout(), b'{"id": "0"}'),
        (_layout(), _encoding() + b" " * (2 * 64 * 1024)),
        (_layout(output="other"), _encoding()),
        (_layout(name="other"), _encoding()),
        (_layout(severity="WARN"), _encoding()),
        (_layout(redact=["region"]), _encoding()),
        (_layout(length_limit=64), _encoding()),
        (_layout(count_limit=16), _encoding()),
        (_layout(attributes=[["count", {"field": "n"}]]), _encoding()),
        (_layout(attributes=[["count", {"field": "n"}], ["region", "eu"]]), _encoding()),
        (_layout(attributes=[["count", {"field": "n"}], ["region", "us"], ["extra", 1]]), _encoding()),
        (_layout(code=[["code.namespace", "app"]]), _encoding()),
    ]
    for index, (layout, encoding) in enumerate(refused):
        # With no plan nothing registers: an event Observation has no other native path.
        assert not events.register(1, "obs", f"other-{index}", layout, encoding), index
        assert events.stats()["compact_plans"] == 1, index
    # Nor does a refused entry replace the binding already at its key.
    assert not events.register(1, "obs", "member", _layout(), None)
    assert events.register_many([(1, "obs", "member", _layout(), _encoding())]) == [True]
    assert events.stats()["compact_plans"] == 2
    events.close()


@pytest.mark.parametrize("resource", [
    # An array mixing types: OpenTelemetry's attribute arrays never do.
    [["process.command_args", ["python", 1]]],
    [["long", "x" * 4097]],
    # Each string within its own bound, but the rebuilt resource past 128 KiB.
    [["process.command_args", ["x" * 4096] * 40]],
    # Past 256 resource attributes.
    [[f"key.{index}", "v"] for index in range(257)],
])
def test_a_resource_the_format_cannot_carry_makes_no_owner(resource):
    with pytest.raises(ValueError):
        _events([["service.name", "api"], *resource])


@needs_surface
def test_layouts_and_encodings_each_have_their_own_bound():
    """Layouts are bounded as they were before compact batches. Encodings have a bound of their own,
    and past it a binding does not register."""
    padded = _layout(padding="x" * 100000)
    events = _events([["service.name", "api"]])
    count = 0
    while count < 200 and events.register(1, "obs", str(count), padded, _encoding()):
        count += 1
    # The layouts' 8 MiB stops these, with a plan beside each one.
    assert 0 < count < 200 and events.stats()["compact_plans"] == count
    events.close()
    # Encodings of about 59 kB (fifteen static strings of 3,900 characters) beside matching
    # layouts, up to just under the layouts' own 8 MiB. Running the encodings' 8 MiB out is the
    # Rust test `a_retired_plan_keeps_its_room_until_its_last_queued_record_is_gone` and the SDK
    # test `test_a_replaced_encoding_keeps_its_room_until_its_queued_records_are_delivered`.
    statics = [[f"s{i:02}", f"{i:02}" + "v" * 3898] for i in range(15)]
    definition = {**_ENCODING, "static": [{"name": k, "type": "string", "value": v} for k, v in statics]}
    layout = _layout(attributes=[["count", {"field": "n"}], *statics])
    large = _encoding(definition)
    size = len(json.loads(large)["definition"].encode())  # The encoding's own canonical text.
    assert size > 58000 and len(large) > size  # The document around it is not what is charged.
    events = _events([["service.name", "api"]])
    for index in range(140):
        assert events.register(1, "obs", str(index), layout, large), index
    prepared = events.stats()["compact_plans"]
    assert prepared == 140, prepared
    # What is counted is each prepared plan's encoding, once, and never past the bound.
    assert events.stats()["compact_encoding_bytes"] == prepared * size <= 8 * 1024 * 1024
    # Unregistering one gives its room back on the batcher's next look: no queued record holds
    # its plan.
    events.unregister(1, "obs", "0")
    assert events.take(0.0) is None
    assert events.stats()["compact_encoding_bytes"] == (prepared - 1) * size
    assert events.register(1, "obs", "again", layout, large)
    assert events.stats()["compact_plans"] == prepared + 1
    # Registering a key again replaces its plan; it is not counted twice.
    assert events.register(1, "obs", "again", layout, large)
    assert events.stats()["compact_plans"] == prepared + 2
    assert events.take(0.0) is None  # The replaced plan is freed on the next look.
    assert events.stats()["compact_encoding_bytes"] == prepared * size
    # A binding with no encoding does not register, and holds nothing.
    assert not events.register(1, "obs", "plain", _layout(), None)
    assert events.stats()["compact_encoding_bytes"] == prepared * size
    events.close()


def test_no_compact_ring_starts_after_close():
    # A registration that ends after shutdown closed the owner starts no compact ring. (A ring one
    # races into starting while `close` runs is closed at once; the fences in `close` and
    # `compact_plan` cover that case and it has no test hook.)
    events = _events([["service.name", "api"]])
    events.close()
    assert not events.register(1, "obs", "late", _layout(), _encoding())
    stats = events.stats()
    assert stats["compact_plans"] == 0 and stats["ring_spare_target"] == 0 and stats["closed"] == 1
    # Nor does one whose compact ring had already started.
    events = _events([["service.name", "api"]])
    assert events.register(1, "obs", "early", _layout(), _encoding())
    assert events.stats()["compact_plans"] == 1
    events.close()
    assert not events.register(1, "obs", "late", _layout(), _encoding())
    assert events.stats()["compact_plans"] == 1


def test_disabling_compact_is_reported_and_final():
    # Before the compact ring starts: none will, so nothing registers.
    events = _events([["service.name", "api"]])
    stats = events.stats()
    assert stats["disabled"] == 0 and stats["ring_spare_target"] == 0
    assert events.compact_off_reason() is None
    events.disable_compact()
    events.disable_compact()
    assert events.stats()["disabled"] == 1
    assert events.compact_off_reason() == "disabled"
    assert not events.register(1, "obs", "member", _layout(), _encoding())
    stats = events.stats()
    assert stats["compact_plans"] == 0 and stats["ring_spare_target"] == 0
    events.close()
    # After it started: the bindings stay (their events are refused and counted `compact_off`
    # when captured), and no new one registers.
    events = _events([["service.name", "api"]])
    assert events.register(1, "obs", "member", _layout(), _encoding())
    assert events.stats()["ring_spare_target"] == 1 << 20  # Started by the first plan.
    events.disable_compact()
    stats = events.stats()
    assert (stats["disabled"], stats["compact_plans"]) == (1, 1)
    assert events.compact_off_reason() == "disabled"
    assert not events.register(1, "obs", "other", _layout(), _encoding())
    events.close()


def _fields(message):
    """A protobuf message's length-delimited fields as (number, bytes), in order: enough to walk
    OTLP without the opentelemetry package, which this package's tests don't install."""
    out, at = [], 0
    while at < len(message):
        key, at = _varint(message, at)
        number, wire = key >> 3, key & 7
        if wire == 0:
            _, at = _varint(message, at)
        elif wire == 1:
            at += 8
        elif wire == 5:
            at += 4
        else:
            assert wire == 2, wire
            size, at = _varint(message, at)
            out.append((number, message[at : at + size]))
            at += size
    return out


def _varint(data, at):
    value = shift = 0
    while True:
        byte = data[at]
        at += 1
        value |= (byte & 0x7F) << shift
        if byte < 0x80:
            return value, at
        shift += 7


def _log_records(otlp):
    """(event_name, severity_text) of each record in an ExportLogsServiceRequest."""
    def nested(message, number):
        return [value for field, value in _fields(message) if field == number]

    records = []
    for resource in nested(otlp, 1):
        for scope in nested(resource, 2):
            for record in nested(scope, 2):
                fields = dict(_fields(record))
                records.append((fields.get(12, b"").decode(), fields.get(3, b"").decode()))
    return records


@needs_surface
def test_health_records_start_the_compact_ring_and_travel_under_the_built_ins():
    import gzip

    # No binding has an encoding: the first health records start the compact ring. They wait in
    # the health lane, apart from the ring's records, and leave in batches of their own.
    events = _events([["service.name", "api"]])
    taken = events.offer_health(
        [("", "capability", "incompatible", "unsupported_capability", 1, 0)],
        [("capability", 1, "obs-1"), ("capability", 1, "x" * 4097)],
    )
    # A string past the codec's bound makes no record: refused, the rest admitted.
    assert taken == (2, 1)
    # Started: at least the quiet minimum. The keeper sizes it from the recent write rate, so a
    # tick right after these writes can raise it.
    assert events.stats()["ring_spare_target"] >= 1 << 20
    assert events.stats()["admitted"] == 0 and events.stats()["health_admitted"] == 2
    assert events.take(0.0) is None
    batch = events.take_health(5.0)
    assert batch is not None and batch.count == 2
    # No definitions known: the consumer needs none for the built-ins.
    otlp, count, stream_id, _ = _native.decode_observation_batch(gzip.decompress(batch.body), [])
    assert count == 2 and len(stream_id) == 16
    assert _log_records(otlp) == [
        ("struct.observations.health", "WARN"),
        ("struct.observations.health.representative_id", "INFO"),
    ]
    batch.finish()
    # After close nothing is queued; a reporter that used native does not fall back.
    events.close()
    assert events.offer_health([("", "k", "incompatible", "c", 2, 0)], []) is None


def test_no_health_record_goes_compact_once_compact_is_off():
    events = _events([["service.name", "api"]])
    events.disable_compact()
    assert events.offer_health([("", "k", "incompatible", "c", 1, 0)], []) is None
    assert events.stats()["ring_spare_target"] == 0
    events.close()
    # Turned off after the ring started: nothing more queued.
    events = _events([["service.name", "api"]])
    assert events.offer_health([("", "k", "incompatible", "c", 1, 0)], []) == (1, 0)
    events.disable_compact()
    assert events.offer_health([("", "k", "incompatible", "c", 2, 0)], []) is None
    events.close()
