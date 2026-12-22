"""The controller's pass does work only when something caused it.

An idle pass must not grow with the number of Observations: no record is parsed again, no
discovery pass runs and no hook mask is read. Each cause still acts within one pass: a new
configuration, an overlay deadline, a late import, retired bindings, a policy withdrawal and a
failed installation. Counts here are calls and allocations, never wall time.
"""

import gc
import gzip
import hashlib
import json
import os
import subprocess
import sys
import types
from collections import Counter
from dataclasses import replace
from datetime import datetime, timezone
from pathlib import Path
from threading import Event, Thread

import pytest
from struct_sdk_native import sil
from struct_sdk_native.monitoring import Installation

from struct_sdk._observations.config import (
    ConfigLimits,
    Disabled,
    ReceivedConfig,
    apply_package,
    parse_descriptor,
)
from struct_sdk._observations.runtime import ObservationRuntime
from .test_observation_compact_events import SIGNAL_LOGS, SIGNAL_OBSERVATION_BATCHES, _conditions, one_int, start as compact_start
from .test_observation_config import build, server as config_server
from .test_observation_init_native import _encoding_items, _native_encodings, configuration, sdk as sdk
from .test_observation_outputs_native import app as app, source
from ._encodings import encoding_block, standalone
from ._health_records import record_health
from .test_observation_outputs import pipeline as pipeline

# Native publication's slice bounds (`installer_publication.rs`): changes a slice, and the names a
# slice's native checks may read past its first module.
SLICE = 128
SLICE_NAMES = 25_000

FLEET = "_observation_tick_fleet"
_COMPILED: dict[str, dict] = {}


def compiled(definition):
    """One compile per distinct definition: each compile draws a new definition ID."""
    text = json.dumps(definition, sort_keys=True)
    if text not in _COMPILED:
        _COMPILED[text] = json.loads(
            sil.compile_definition(text.encode()).new_artifact().artifact_json
        )
    return _COMPILED[text]


def pair(module, symbol):
    """A start/end pair, so each call is one tracked admission."""
    return {
        "target": {"module": module, "symbol": symbol},
        "start": {"at": {"event": "enter"}},
        "end": {"events": ["return", "unwind"]},
        "on": [
            {
                "at": {"event": "return"},
                "capture": {"value": {"read": "result", "type": "int"}},
                "emit": {
                    "event": {
                        "name": "fleet.returned",
                        "attributes": {"value": {"field": "value"}},
                    }
                },
            }
        ],
    }


def location(module, symbol):
    """An event at a verified source line: installing it takes a source proof."""
    return {
        "target": {"module": module, "symbol": symbol},
        "at": {
            "event": "location",
            "location": {"line": 2, "column": 4, "source_digest": "sha256:" + "a" * 64},
        },
        "emit": {"event": {"name": "fleet.reached"}},
    }


@pytest.fixture
def proofs_fail(monkeypatch):
    """Every source proof fails for a reason that says nothing lasting, as when a host audit
    hook refuses each one: every selection of an interior point is transient."""
    from struct_sdk_native import source_proof

    def refused(*_):
        raise RuntimeError("audit hook refused")

    monkeypatch.setattr(source_proof, "prove_target", refused)


@pytest.fixture
def fleet():
    """A module of ``count`` plain functions, ``run0`` upward, loaded or not."""
    module = types.ModuleType(FLEET)

    def make(count, *, loaded=True):
        exec(  # noqa: S102
            "".join(f"def run{i}(value):\n    return value\n" for i in range(count)),
            module.__dict__,
        )
        if loaded:
            sys.modules[FLEET] = module
        return module

    yield make
    sys.modules.pop(FLEET, None)


def fleet_configuration(
    count, *, revision=1, current=None, disabled=0, prefix="work", make=pair, target=None
):
    """``count`` Observations, ``work0`` upward, each on its own function of the fleet (each a
    ``make`` definition), or at ``target(index)``'s module and symbol. The first ``disabled`` of
    them are switched off."""
    records = []
    for index in range(count):
        artifact = compiled(make(*(target(index) if target else (FLEET, f"run{index}"))))
        # Every output gets the encoding the server derives beside its definition, in the
        # ``encodings`` list that names its output: a standalone event's, and a pair's events and
        # spans (without them a pair's events are refused natively and its Observation reports it).
        native = _native_encodings(artifact).get(artifact["definition_id"])
        records.append(
            {"kind": "definition", "artifact": artifact}
            | (
                {"encodings": _encoding_items(artifact, encoding_block(artifact))}
                if standalone(artifact)
                else {"encodings": native} if native else {}
            )
        )
        records.append(
            {
                "kind": "observation",
                "observationId": f"{prefix}{index}",
                "incarnation": "inc",
                "enabled": index >= disabled,
                "stopSerial": 0,
                "baselineRevision": 1,
                "memberships": [
                    {
                        "definitionId": artifact["definition_id"],
                        "token": f"member{index}",
                        "owner": {"kind": "baseline"},
                        "retirementGeneration": 0,
                    }
                ],
            }
        )
    template = json.loads(
        (Path(__file__).parents[3] / "contracts/sil/config/full/descriptor.json").read_text()
    )
    raw = b"".join(json.dumps(record).encode() + b"\n" for record in records)
    compressed = gzip.compress(raw)
    template.update(
        compressedBytes=len(compressed),
        decodedBytes=len(raw),
        payloadSha256=hashlib.sha256(compressed).hexdigest(),
        result={"revision": revision, "artifactId": f"artifact_{revision}"},
        head={"revision": revision},
    )
    descriptor = parse_descriptor(
        json.dumps(template).encode(),
        service="acme-api",
        environment="production",
        limits=ConfigLimits(),
    )
    return apply_package(
        current, descriptor, compressed, request_started=1000.0, limits=ConfigLimits()
    )


def start(sdk):
    sdk.init(
        "rk-synthetic",
        endpoint="http://127.0.0.1:1",
        api_url="http://127.0.0.1:2",
        service_name="acme-api",
        environment="production",
        auto_instrument=False,
    )
    owner = sdk._observation_runtime
    assert owner is not None and owner.lifecycle is not None
    return owner


class Spy:
    """The native installer, counting the calls the controller makes; a subclass stands in for
    one of its methods or properties."""

    def __init__(self, inner, counts=None, keys=None):
        self._inner = inner
        self._counts = counts if counts is not None else Counter()
        self._keys = keys or {}

    def __getattr__(self, name):
        value = getattr(self._inner, name)
        key = self._keys.get(name)
        if key is None or not callable(value):
            return value

        def counted(*args, **kwargs):
            self._counts[key] += 1
            return value(*args, **kwargs)

        return counted


def spy(owner, kind=Spy, counts=None, keys=None):
    """Put ``kind`` in front of ``owner``'s installer (a spy already there stays inside)."""
    owner._installer = kind(owner._installer, counts, keys)
    return owner._installer


def watch(monkeypatch, owner):
    """Count the work an idle pass must not do, wherever it is called from."""
    counts: Counter = Counter()
    # Every native pass (`Installer.step`) runs discovery.
    spy(owner, counts=counts, keys={"step": "discovery_pass"})

    def counted(owner, name, key):
        original = getattr(owner, name)

        def wrapper(*args, **kwargs):
            counts[key] += 1
            return original(*args, **kwargs)

        monkeypatch.setattr(owner, name, wrapper)

    counted(ObservationRuntime, "_reconcile", "reconcile")
    counted(ReceivedConfig, "observation", "record_parse")
    counted(ReceivedConfig, "definition", "record_parse")
    counted(json, "loads", "json_loads")
    counted(Installation, "_sync_lifecycle", "mask_sync")
    return counts


@pytest.fixture
def discovery_fails():
    """Makes native discovery fail (`refresh` looks at nothing and says so) while switched on;
    off again after the test."""
    from struct_sdk_native import _native

    fail = getattr(_native, "_installer_fail_discovery", None)
    if fail is None:
        pytest.skip("needs the adapter test surface")
    yield fail
    fail(False)


def call_events(function, passes=4):
    """How many Python and C calls ``function`` makes on this thread: the most of a few passes."""
    most = 0
    for _ in range(passes):
        events = [0]

        def profiler(frame, event, arg, events=events):
            if event in ("call", "c_call"):
                events[0] += 1

        sys.setprofile(profiler)
        try:
            function()
        finally:
            sys.setprofile(None)
        most = max(most, events[0])
    return most


def tracked_allocations(function):
    """Collector-tracked objects ``function`` leaves for the next young collection."""
    enabled = gc.isenabled()
    gc.collect()
    gc.disable()
    try:
        before = gc.get_count()[0]
        function()
        return gc.get_count()[0] - before
    finally:
        if enabled:
            gc.enable()


@pytest.mark.parametrize("count", [1, 100, 1000])
def test_idle_tick_parses_no_record_runs_no_discovery_and_reads_no_mask(
    sdk, fleet, monkeypatch, count
):
    module = fleet(count)
    owner = start(sdk)
    owner.client._current = fleet_configuration(count)
    owner.tick()
    assert len(owner._bindings) == count
    owner.tick()

    counts = watch(monkeypatch, owner)
    for _ in range(5):
        owner.tick()
    assert counts == Counter()

    # The pass still drains and records: a call made in between shows in the self-metrics.
    assert module.run0(7) == 7
    owner.tick()
    assert owner.metrics._capture["admitted"] == 1
    assert counts == Counter()


def test_idle_tick_work_does_not_grow_with_the_number_of_observations(sdk, fleet):
    fleet(1000)
    owner = start(sdk)
    events, allocations = {}, {}
    config = None
    for revision, count in enumerate((1, 100, 1000), start=1):
        config = fleet_configuration(count, revision=revision, current=config)
        owner.client._current = config
        owner.tick()
        assert len(owner._bindings) == count
        owner.tick()
        events[count] = call_events(owner.tick)
        allocations[count] = tracked_allocations(owner.tick)

    # Ten times the Observations, the same pass: nothing changed, so no target is looked at.
    assert events[1000] <= events[100] + 25
    assert events[1000] <= 5 * events[1]
    assert allocations[1000] <= allocations[100] + 100
    assert allocations[1000] < 1000


def test_idle_tick_with_targets_in_a_module_not_loaded_looks_at_no_target(
    sdk, fleet, monkeypatch
):
    module = fleet(1000, loaded=False)
    owner = start(sdk)
    config = None
    events = {}
    # Both sizes fill the bounded health table, so its restatement is the same work.
    for revision, count in enumerate((200, 1000), start=1):
        config = fleet_configuration(count, revision=revision, current=config)
        owner.client._current = config
        owner.tick()
        assert owner._bindings == []
        owner.tick()
        looked = owner._installer.targets_looked
        events[count] = call_events(owner.tick)
        assert owner._installer.targets_looked == looked
    assert events[1000] <= events[200] + 25
    counts = watch(monkeypatch, owner)
    for _ in range(3):
        owner.tick()
    assert counts == Counter()

    # The import is the cause: the next pass binds all of them.
    sys.modules[FLEET] = module
    owner.tick()
    assert counts["reconcile"] == counts["discovery_pass"] == 1
    assert len(owner._bindings) == 1000
    assert module.run999(3) == 3
    assert owner.lifecycle.drain()["admitted"] == 1


def test_refusal_heartbeat_tracks_server_support_and_delivery_ownership(compact_start, app, config_server, real_otlp_export):
    session = compact_start()
    client, health = session.owner.client, session.owner.health
    client._api_url = config_server.url
    client._status = replace(client.status, running=True)
    original, app.run = app.run, len
    artifact = one_int(app)
    member = {"definitionId": artifact["definition_id"], "token": "t", "owner": {"kind": "baseline"}, "retirementGeneration": 0}
    package = build("full", [
        json.dumps({"kind": "definition", "artifact": artifact,
                    "encodings": _encoding_items(artifact, encoding_block(artifact))}).encode(),
        json.dumps({"kind": "observation", "observationId": "work", "incarnation": "i", "enabled": True,
                    "stopSerial": 0, "baselineRevision": 1, "memberships": [member]}).encode(),
    ])
    advertised = {"X-Struct-Health-Detail": "1"}
    config_server.respond = lambda request: (
        (200, {"ETag": '"full"', **advertised}, package.descriptor)
        if request.path.endswith("/runtime/config") else (200, {}, package.compressed)
    )
    health._sink = None
    health._clock = lambda: now
    for index, (status, headers) in enumerate([(200, advertised), (304, advertised), (304, {}), (503, {}), (304, advertised)]):
        now = index * 240
        if index:
            config_server.respond = lambda _, s=status, h=headers: (s, h, b"")
            health.attach((lambda *args: None) if index == 1 else session.native.offer_health)
        client.poll_once()
        session.owner.tick()
        session.flush()
        assert session.instance._logger_provider.force_flush()
        rows = [(route, r["attributes"]) for route, r in session.records()
                if r["attributes"].get("struct.observations.condition_key", (None, None))[1] == "binding:work:baseline"]
        assert len(rows) == (2, 4, 5, 6, 8)[index]
        route, condition = rows[-2 if headers else -1]
        assert route == (SIGNAL_LOGS if index < 2 else SIGNAL_OBSERVATION_BATCHES)
        assert condition["struct.observations.code"][1] == "unsupported_capability"
        if headers:
            detail = rows[-1][1]
            assert detail["struct.observations.detail_code"][1] == "builtin"
            assert detail["struct.observations.detail"][1].endswith("Watch the calling Python function instead.")
            for field in ("struct.observations.stream_id", "struct.observations.process_sequence"):
                assert condition[field] == detail[field]
    now += 240
    health.attach(lambda *args: None)
    health.collect()
    assert health.stats().emission_failures == 2
    assert session.instance._logger_provider.force_flush()
    assert sum(route == SIGNAL_LOGS for route, _ in session.records()) == 4
    health.attach(session.native.offer_health)
    app.run = original
    session.owner.tick()
    session.flush()
    assert _conditions(session, "binding:work:baseline")[-1][1] == "recovered"
    assert session.records()[-1][1]["name"] == "struct.observations.health"


def test_new_configuration_is_applied_by_the_next_tick(sdk, fleet, monkeypatch):
    module = fleet(2)
    owner = start(sdk)
    config = fleet_configuration(1)
    owner.client._current = config
    owner.tick()
    owner.tick()
    counts = watch(monkeypatch, owner)
    owner.tick()
    assert module.run1(1) == 1
    assert owner.lifecycle.drain()["admitted"] == 0

    owner.client._current = fleet_configuration(2, revision=2, current=config)
    owner.tick()
    assert counts["reconcile"] == 1
    assert owner._signature[1] == 2 and len(owner._bindings) == 2
    assert module.run1(2) == 2
    assert owner.lifecycle.drain()["admitted"] == 1
    owner.tick()
    assert counts["reconcile"] == 1


def test_a_slice_is_prepared_with_the_codes_discovery_found(sdk, fleet):
    """each target is looked up once a pass for preparation, by discovery. A slice's
    lifecycle preparation takes the codes from the functions discovery's watch holds, still
    exactly the selected ones, and looks no target up; the commit still checks each."""
    from struct_sdk_native import _native

    lookups = getattr(_native, "_lifecycle_lookups", None)
    if lookups is None:
        pytest.skip("needs the adapter test surface")
    fleet(300)
    owner = start(sdk)
    before = lookups()
    owner.client._current = fleet_configuration(300)
    owner.tick()
    assert len(owner._bindings) == 300 and owner._installer.owed() == []
    assert lookups() == before


def test_bindings_wait_for_the_controller_to_publish(sdk, fleet):
    fleet(2)
    owner = start(sdk)
    owner.client._current = fleet_configuration(2)
    reading = Event()
    observed = []
    lock = owner._passing

    class PassLock:
        def __enter__(self):
            if lock.locked():
                reading.set()
            lock.acquire()

        def __exit__(self, *_):
            lock.release()

    def read():
        try:
            observed.append(owner._bindings)
        finally:
            reading.set()

    reader = Thread(target=read)

    class Installing(Spy):
        def step(self, *args, **kwargs):
            # Model the GIL release inside a mutable PyO3 borrow. Wait until the
            # reader either contends for the pass or reads the incomplete state.
            reader.start()
            assert reading.wait(5)
            return self._inner.step(*args, **kwargs)

    owner._passing = PassLock()
    owner._installer = Installing(owner._installer)
    owner.tick()
    reader.join(5)
    assert not reader.is_alive()
    assert len(owner._bindings) == 2
    assert observed == [owner._bindings]


def test_a_pass_is_one_native_step(sdk, fleet):
    """A first install of 300 Observations is one native call: the controller makes none of the
    installer's step-by-step calls itself, and nothing comes back as a list per Observation."""
    fleet(300)
    owner = start(sdk)
    counts: Counter = Counter()
    steps = ("reset", "receive", "owe_conditioned", "owe_overlays", "fence", "prepare", "refresh")
    keys = {name: "piecemeal" for name in (*steps, "select_owed", "publish")}
    spy(owner, counts=counts, keys={**keys, "step": "step"})
    owner.client._current = fleet_configuration(300)
    owner.tick()
    assert counts == Counter(step=1)
    assert len(owner._bindings) == 300


def test_a_deadline_that_passes_during_a_pass_ends_capture_then_and_withdraws_on_the_next(
    sdk, app, pipeline, monkeypatch
):
    """Overlay memberships are judged with the clock read at the pass's start. One whose deadline
    passes during the pass is still installed, but native's expiry, sent with the deadline as it
    stands when it is published, stops its captures at once; the next pass withdraws it."""
    owner = start(sdk)
    artifact = compiled(source(app))
    clock = [0.0]
    owner.client.clock = lambda: clock[0]
    config = configuration(
        [artifact],
        memberships=[
            {
                "definitionId": artifact["definition_id"],
                "token": "temporary-member",
                "owner": {"kind": "overlay", "overlayId": "temporary"},
                "retirementGeneration": 0,
            }
        ],
        overlays=[
            {
                "kind": "overlay",
                "overlayId": "temporary",
                "revision": 1,
                "expiresAt": "2026-11-05T06:45:00Z",
                "expiryGeneration": 1,
            }
        ],
    )
    deadline = config.overlays["temporary"].deadline
    assert deadline is not None and deadline > 0

    from struct_sdk._observations import runtime

    # Native asks for expiries once selection is done, as publication's first slice begins.
    expiries = runtime._Pass.expiries

    def deadline_passes_during_selection(self, owners):
        clock[0] = deadline + 1.0
        return expiries(self, owners)

    monkeypatch.setattr(runtime._Pass, "expiries", deadline_passes_during_selection)
    clock[0] = deadline - 1.0
    owner.client._current = config
    owner.tick()
    # Live when the pass began: installed.
    assert len(owner._bindings) == 1 and owner._expired == {}
    # Expired by the time it was published: native's expiry already stops its captures.
    assert app.run(1) == 1
    assert owner.lifecycle.drain()["admitted"] == 0
    # The next pass, due at the deadline, withdraws it.
    owner.tick()
    assert owner._bindings == [] and owner._expired == {"temporary": 1}


def test_overlay_deadline_ends_capture_on_the_next_tick_without_a_new_configuration(
    sdk, app, monkeypatch
):
    owner = start(sdk)
    health = record_health(owner)
    artifact = compiled(source(app))
    clock = [0.0]
    owner.client.clock = lambda: clock[0]
    config = configuration(
        [artifact],
        memberships=[
            {
                "definitionId": artifact["definition_id"],
                "token": "temporary-member",
                "owner": {"kind": "overlay", "overlayId": "temporary"},
                "retirementGeneration": 0,
            },
            # A second membership of the same Observation under the overlay: it is still one
            # affected Observation, reported once.
            {
                "definitionId": artifact["definition_id"],
                "token": "temporary-member-2",
                "owner": {"kind": "overlay", "overlayId": "temporary"},
                "retirementGeneration": 0,
            },
        ],
        overlays=[
            {
                "kind": "overlay",
                "overlayId": "temporary",
                "revision": 1,
                "expiresAt": "2026-11-05T06:45:00Z",
                "expiryGeneration": 1,
            }
        ],
    )
    deadline = config.overlays["temporary"].deadline
    assert deadline is not None and deadline > 0
    owner.client._current = config
    owner.tick()
    assert app.run(1) == 1
    assert owner.lifecycle.drain()["admitted"] == 1

    counts = watch(monkeypatch, owner)
    clock[0] = deadline - 0.001
    owner.tick()
    owner.tick()
    assert counts["reconcile"] == 0
    assert app.run(2) == 2
    assert owner.lifecycle.drain()["admitted"] == 2

    clock[0] = deadline
    owner.tick()
    assert counts["reconcile"] == 1
    assert owner._bindings == [] and owner._expired == {"temporary": 1}
    assert app.run(3) == 3
    assert owner.lifecycle.drain()["admitted"] == 2
    from ._health_records import records

    expired = [
        record
        for record in records(health)
        if record.attributes["struct.observations.condition_key"] == "owner:temporary"
    ]
    assert [item.attributes["struct.observations.reason"] for item in expired] == ["expired"]
    # The overlay's condition: no one Observation, its affected one a representative.
    assert expired[0].attributes["struct.observations.observation_id"] == ""
    assert len(expired[0].ids) == 1

    # The deadline is behind: it causes nothing more.
    clock[0] = deadline + 60
    owner.tick()
    assert counts["reconcile"] == 1


def test_an_overlay_extended_with_the_same_memberships_reaches_native(sdk, app):
    """A new expiry generation that moves an overlay's deadline changes no binding. Native
    still has to hear of it, or it ends capture at the old deadline."""
    owner = start(sdk)
    artifact = compiled(source(app))
    owner.client.clock = lambda: 0.0
    members = [
        {
            "definitionId": artifact["definition_id"],
            "token": "temporary-member",
            "owner": {"kind": "overlay", "overlayId": "temporary"},
            "retirementGeneration": 0,
        }
    ]

    def overlay(generation, expires):
        return {
            "kind": "overlay",
            "overlayId": "temporary",
            "revision": generation,
            "expiresAt": expires,
            "expiryGeneration": generation,
        }

    config = configuration(
        [artifact], memberships=members, overlays=[overlay(1, "2026-11-05T06:45:00Z")]
    )
    owner.client._current = config
    owner.tick()
    assert app.run(1) == 1
    assert owner.lifecycle.drain()["admitted"] == 1
    bindings = owner._bindings

    sent = []
    prepare = owner.lifecycle.prepare

    def spy(*args, **kwargs):
        sent.append([(e.overlay_id, e.generation) for e in kwargs.get("expiries", ())])
        return prepare(*args, **kwargs)

    owner.lifecycle.prepare = spy
    extended = configuration(
        [artifact],
        revision=2,
        memberships=members,
        overlays=[overlay(2, "2026-11-05T07:45:00Z")],
        current=config,
    )
    assert extended.overlays["temporary"].deadline > config.overlays["temporary"].deadline
    owner.client._current = extended
    owner.tick()
    assert sent == [[("temporary", 2)]]
    assert owner._bindings == bindings
    assert owner._signature == (extended.scope.incarnation, 2)
    assert app.run(2) == 2
    assert owner.lifecycle.drain()["admitted"] == 2
    owner.tick()
    assert len(sent) == 1


def test_name_defined_after_its_module_loaded_is_bound_by_the_next_tick(
    sdk, app, monkeypatch
):
    """A tick can land while a module is still running its body: it is in ``sys.modules``
    and the function isn't defined yet. No later import announces the definition."""
    owner = start(sdk)
    definition = pair(app.__name__, "late")
    owner.client._current = configuration([compiled(definition)])
    owner.tick()
    assert owner._bindings == []
    assert not owner.health._entries["binding:work:baseline"].condition.cleared
    counts = watch(monkeypatch, owner)
    owner.tick()
    assert counts["reconcile"] == 0

    exec("def late(value):\n    return value\n", app.__dict__)  # noqa: S102
    owner.tick()
    assert counts["reconcile"] == 1 and len(owner._bindings) == 1
    assert app.late(5) == 5
    assert owner.lifecycle.drain()["admitted"] == 1


def test_function_replaced_after_binding_is_bound_again(sdk, app, monkeypatch):
    owner = start(sdk)
    owner.client._current = configuration([compiled(pair(app.__name__, "run"))])
    owner.tick()
    assert app.run(1) == 1
    assert owner.lifecycle.drain()["admitted"] == 1
    generation = owner.lifecycle.drain()["generation"]

    # A reload or a patch: the name now holds another function with other code.
    exec("def run(value, body=None):\n    return value + 0\n", app.__dict__)  # noqa: S102
    counts = watch(monkeypatch, owner)
    owner.tick()
    assert counts["reconcile"] == 1
    assert owner.lifecycle.drain()["generation"] == generation + 1
    assert app.run(2) == 2
    assert owner.lifecycle.drain()["admitted"] == 2


@pytest.mark.parametrize("change", ["code", "rebound"])
def test_any_one_of_a_thousand_replaced_functions_is_bound_again_by_the_next_tick(
    sdk, fleet, monkeypatch, change
):
    """A watcher reports the change, so it is seen at once whichever target it is, and the
    pass after that is idle again."""
    module = fleet(1000)
    owner = start(sdk)
    owner.client._current = fleet_configuration(1000)
    owner.tick()
    owner.tick()
    generation = owner.lifecycle.drain()["generation"]

    replacement: dict = {}
    exec("def run999(value):\n    return value + 0\n", module.__dict__, replacement)  # noqa: S102
    if change == "code":
        module.run999.__code__ = replacement["run999"].__code__
    else:
        module.run999 = replacement["run999"]
    counts = watch(monkeypatch, owner)
    prepared, bound = changed_work(owner, monkeypatch)
    owner.tick()
    assert counts["reconcile"] == counts["discovery_pass"] == 1
    assert owner.lifecycle.drain()["generation"] == generation + 1
    # Only the replaced function's Observation is selected, prepared and bound again; the
    # other 999 keep their bindings.
    assert prepared == [["work999"]] and bound == ["work999"]
    assert counts["record_parse"] == 1  # Its definition, for selection.
    assert len(owner._bindings) == 1000
    assert module.run999(4) == 4
    assert owner.lifecycle.drain()["admitted"] == 1
    owner.tick()
    assert counts["reconcile"] == 1


def changed_work(owner, monkeypatch):
    """The observation IDs each preparation names, and each output binding built (a paired or
    multi-output definition's)."""
    from struct_sdk._observations import runtime

    prepared: list[list[str]] = []
    bound: list[str] = []
    prepare, bind = owner.lifecycle.prepare, runtime.output_binding

    def preparing(observations=(), **kwargs):
        # Native publication hands its ready-built requests as one object a slice.
        requests = kwargs.get("requests")
        named = list(requests.observations()) if requests is not None else []
        named += [o.observation_id for o in observations]
        prepared.append(sorted(set(named)))
        return prepare(observations, **kwargs)

    def binding(artifact, target, key):
        bound.append(key[1])
        return bind(artifact, target, key)

    monkeypatch.setattr(owner.lifecycle, "prepare", preparing)
    monkeypatch.setattr(runtime, "output_binding", binding)
    return prepared, bound


def test_a_large_install_is_published_in_slices_that_capture_as_they_land(
    sdk, fleet, monkeypatch
):
    """Native publishes 300 changes in slices of 128, 128 and 44, each capturing once activated,
    while later slices are still being installed. The controller's loop never sleeps between
    slices: native offers the GIL only once a burst of work fills the hold budget."""
    from struct_sdk._observations import runtime

    module = fleet(300)
    owner = start(sdk)
    prepared, _ = changed_work(owner, monkeypatch)
    captured_while_installing = []
    activate = owner.lifecycle.activate

    def activating(token):
        if len(prepared) == 2:
            # The first slice is live while the second is still being installed. (Another
            # thread calls: the controller's own calls are never captured.)
            before = owner.lifecycle.drain()["admitted"]
            caller = Thread(target=module.run0, args=(1,))
            caller.start()
            caller.join(5)
            captured_while_installing.append(owner.lifecycle.drain()["admitted"] - before)
        return activate(token)

    monkeypatch.setattr(owner.lifecycle, "activate", activating)
    sleeps: list[float] = []
    sleep = runtime.time.sleep
    monkeypatch.setattr(runtime.time, "sleep", lambda seconds: sleeps.append(seconds) or sleep(seconds))
    owner.client._current = fleet_configuration(300)
    owner.tick()
    assert [len(p) for p in prepared] == [128, 128, 44]
    assert captured_while_installing == [1]
    assert sleeps == []
    assert len(owner._bindings) == 300
    assert module.run299(1) == 1


@pytest.fixture
def wide_fleet():
    """``count`` modules of ``names`` names each, with one function, ``run``, in each."""
    made = []

    def make(count, names):
        for index in range(count):
            module = types.ModuleType(f"{FLEET}_wide_{index}")
            exec("def run(value):\n    return value\n", module.__dict__)  # noqa: S102
            module.__dict__.update({f"name_{n}": n for n in range(names)})
            sys.modules[module.__name__] = module
            made.append(module)
        return made

    yield make
    for module in made:
        sys.modules.pop(module.__name__, None)


def test_an_install_over_many_large_modules_is_sliced_by_names_and_all_of_it_captures(
    sdk, wide_fleet, monkeypatch
):
    """128 Observations in 128 modules of 1,000 names: one slice of 128 would read more than
    100,000 names in each native check. Sliced by names, each slice reads about 25,000, and all
    of them install."""

    modules = wide_fleet(128, 1_000)
    owner = start(sdk)
    prepared, _ = changed_work(owner, monkeypatch)
    owner.client._current = fleet_configuration(
        128, target=lambda index: (modules[index].__name__, "run")
    )
    # Discovery's looks are budgeted too, so finding all 128 can take more than one pass.
    for _ in range(10):
        owner.tick()
        if len(owner._bindings) == 128:
            break
    assert len(owner._bindings) == 128 and sum(len(p) for p in prepared) == 128
    registry = len(sys.modules)
    assert max(len(p) for p in prepared) <= (SLICE_NAMES - registry) // 1_000 + 1
    before = owner.lifecycle.drain()["admitted"]
    caller = Thread(target=lambda: [module.run(i) for i, module in enumerate(modules)])
    caller.start()
    caller.join(5)
    assert owner.lifecycle.drain()["admitted"] - before == 128


def test_overlay_expiries_are_built_once_a_pass_and_sent_once(
    sdk, fleet, monkeypatch
):
    """A first install of several slices sends every overlay's expiry with its first slice
    only; later slices send just the overlays their own memberships name (none here)."""
    import dataclasses

    from struct_sdk._observations.config import Overlay

    fleet(200)
    owner = start(sdk)
    owner.client.clock = lambda: 0.0
    overlays = {
        f"ov{i}": Overlay(f"ov{i}", 1, "2026-11-05T06:45:00Z", 1, 3600.0, 100) for i in range(300)
    }
    config = dataclasses.replace(fleet_configuration(200), overlays=overlays)
    sent = []
    prepare = owner.lifecycle.prepare

    def spy(*args, **kwargs):
        sent.append(len(kwargs.get("expiries", ())))
        return prepare(*args, **kwargs)

    monkeypatch.setattr(owner.lifecycle, "prepare", spy)
    owner.client._current = config
    owner.tick()
    assert len(owner._bindings) == 200
    assert sent == [300, 0]


def test_native_event_layouts_are_built_as_each_paced_bind_ends(sdk, fleet, monkeypatch):
    """A slice's Python-bound layouts are registered in one native call, but each is built as its
    binding is made, between the controller's pacing checks, not all at once when the slice
    closes."""
    from struct_sdk._observations import native_events
    from struct_sdk_native._native import Pace

    fleet(100)
    owner = start(sdk)
    if owner._native_events is None:
        pytest.skip("native events are not enabled here")
    order: list[str] = []
    layout = native_events.NativeEvents.layout
    monkeypatch.setattr(
        native_events.NativeEvents, "layout", lambda self, b: order.append("layout") or layout(self, b)
    )

    class Pacing:
        """Native pacing, with each check recorded."""

        def __init__(self, inner):
            self._inner = inner

        def __call__(self):
            order.append("pace")
            self._inner()

        def offer(self):
            self._inner.offer()

    owner._pace = Pacing(Pace())
    owner.client._current = fleet_configuration(100)
    owner.tick()
    assert len(owner._bindings) == 100
    assert order.count("layout") == min(100, SLICE)
    # Every layout follows a pacing check made after the one before it.
    assert "layout,layout" not in ",".join(x for x in order if x in ("layout", "pace"))


def event(module, symbol):
    """An independent event, with no start or end: native delivers it with no Python binding."""
    return {
        "target": {"module": module, "symbol": symbol},
        "at": {"event": "return"},
        "emit": {"event": {"name": "fleet.ran"}},
    }


def test_independent_events_register_their_layouts_in_one_native_call_a_slice(
    sdk, fleet, monkeypatch
):
    """Event Observations native delivers, installed over two slices: each slice's layouts
    are built and registered in native in one call, and no Python binding is made."""
    module = fleet(150)
    owner = start(sdk)
    if owner._native_events is None:
        pytest.skip("native events are not enabled here")
    from struct_sdk._observations import native_events

    prepared, bound = changed_work(owner, monkeypatch)
    from struct_sdk_native import _native

    counts = getattr(_native, "_installer_counts", None)
    registered_before = counts()[1] if counts else None
    python_layouts: list = []
    layout = native_events.NativeEvents.layout
    monkeypatch.setattr(
        native_events.NativeEvents,
        "layout",
        lambda self, b: python_layouts.append(b) or layout(self, b),
    )
    owner.client._current = fleet_configuration(150, make=event)
    owner.tick()
    assert [len(p) for p in prepared] == [128, 22]
    if counts is not None:
        assert counts()[1] - registered_before == 2
    assert bound == [] and python_layouts == []
    assert owner._native_events.native.layouts() == 150
    assert module.run149(1) == 1


def test_layouts_are_prepared_in_batches_the_registry_could_take(sdk, fleet):
    """128 event Observations, one slice, with about 30 KiB of compact-encodable statics per layout.
    Preparation's limit is lowered to 1 MiB (it is the registry's 8 MiB otherwise).
    Publication registers each batch before preparing the next, so within one slice it never holds
    more prepared and unregistered than the limit plus one layout, and every Observation installs."""
    from struct_sdk_native import _native

    counts = getattr(_native, "_installer_counts", None)
    if counts is None:
        pytest.skip("needs the adapter test surface")
    module = fleet(128)
    owner = start(sdk)
    if owner._native_events is None:
        pytest.skip("native events are not enabled here")

    def large(module_name, symbol):
        return {
            "target": {"module": module_name, "symbol": symbol},
            "at": {"event": "return"},
            "emit": {
                "event": {
                    "name": "fleet.ran",
                    "attributes": {f"note{i}": "x" * 3800 for i in range(8)},
                },
            },
        }

    _native._installer_layout_batch(1024 * 1024)
    try:
        registered = counts()[1]
        owner.client._current = fleet_configuration(128, make=large)
        owner.tick()
        assert len(owner._bindings) == 128
        assert counts()[2] <= 1024 * 1024 + 64 * 1024
        # One slice, registered in several batches.
        assert counts()[1] - registered > 1
        assert module.run127(1) == 1
    finally:
        _native._installer_layout_batch(0)


def test_a_pass_that_fails_before_native_takes_the_configuration_sends_it_again(
    sdk, fleet, monkeypatch
):
    """A revision drops one Observation, and the controller's first pass at it fails before
    native takes the configuration. The configuration isn't counted as taken: the next pass sends
    it, and the dropped Observation is withdrawn."""
    from struct_sdk._observations import runtime

    fleet(2)
    owner = start(sdk)
    config = fleet_configuration(2)
    owner.client._current = config
    owner.tick()
    assert len(owner._bindings) == 2
    revised = fleet_configuration(1, revision=2, current=config)
    owner.client._current = revised
    made = runtime._Pass.__init__

    def failing_once(self, *args, **kwargs):
        monkeypatch.setattr(runtime._Pass, "__init__", made)
        raise OSError("the clock failed")

    monkeypatch.setattr(runtime._Pass, "__init__", failing_once)
    with pytest.raises(OSError):
        owner.tick()
    assert owner._config is config
    owner.tick()
    assert owner._config is revised
    assert [key[1] for key in owner._bindings] == ["work0"]


def test_a_pass_that_fails_before_native_takes_an_expired_overlay_withdraws_it_on_the_retry(
    sdk, app, monkeypatch
):
    """An unchanged configuration whose overlay deadline has passed, and the pass at it fails
    before native takes it: the deadline isn't counted as taken, so the retry still withdraws
    the overlay's binding and reports it expired."""
    from struct_sdk._observations import runtime

    owner = start(sdk)
    artifact = compiled(source(app))
    clock = [0.0]
    owner.client.clock = lambda: clock[0]
    config = configuration(
        [artifact],
        memberships=[
            {
                "definitionId": artifact["definition_id"],
                "token": "temporary-member",
                "owner": {"kind": "overlay", "overlayId": "temporary"},
                "retirementGeneration": 0,
            }
        ],
        overlays=[
            {
                "kind": "overlay",
                "overlayId": "temporary",
                "revision": 1,
                "expiresAt": "2026-11-05T06:45:00Z",
                "expiryGeneration": 1,
            }
        ],
    )
    deadline = config.overlays["temporary"].deadline
    assert deadline is not None
    owner.client._current = config
    clock[0] = deadline - 1.0
    owner.tick()
    assert len(owner._bindings) == 1
    made = runtime._Pass.__init__

    def failing_once(self, *args, **kwargs):
        monkeypatch.setattr(runtime._Pass, "__init__", made)
        raise OSError("the pass failed")

    monkeypatch.setattr(runtime._Pass, "__init__", failing_once)
    clock[0] = deadline
    with pytest.raises(OSError):
        owner.tick()
    owner.tick()
    assert owner._bindings == [] and owner._expired == {"temporary": 1}


def test_publishing_native_events_keeps_no_python_object_per_observation(tmp_path):
    # Take both heap snapshots in a fresh interpreter. Other SDK tests can leave background
    # work that imports optional dependencies while the installer releases the GIL.
    test_file = Path(__file__).resolve()
    result = subprocess.run(
        [
            sys.executable,
            "-m",
            "pytest",
            "-q",
            "-p",
            "no:cacheprovider",
            "-o",
            "python_functions=_assert_native_publication_retention",
            "--basetemp",
            str(tmp_path / "retention"),
            f"{test_file}::_assert_native_publication_retention",
        ],
        cwd=test_file.parents[1],
        env=dict(os.environ, PYTEST_ADDOPTS=""),
        capture_output=True,
        text=True,
        check=False,
        timeout=60,
    )
    assert result.returncode == 0, result.stdout + result.stderr


def _assert_native_publication_retention(sdk, fleet):
    """1,000 event Observations native delivers are installed with no Python object
    kept for any of them (plan, request, target, binding key or journal entry). The collector
    stops tracking a tuple of strings and integers, so counting tracked objects alone would miss
    one kept per Observation. Three checks: tracked objects grow by far fewer than one per
    Observation; no container the pass made holds an entry for even half of them; and no
    container that existed before it (a set of binding keys made at start, say) grew by that
    much. The configuration's own records were made before the pass, so they don't count."""
    fleet(1000)
    owner = start(sdk)
    assert owner._native_events is not None
    owner.client._current = fleet_configuration(1000, make=event)
    gc.collect()
    objects = gc.get_objects()
    containers = (list, tuple, dict, set, frozenset)
    sized = [(item, len(item)) for item in objects if isinstance(item, containers)]
    existing = {id(item) for item in objects}
    del objects
    gc.collect()
    before = len(gc.get_objects())
    owner.tick()
    gc.collect()
    after = gc.get_objects()
    grown = len(after) - before
    ours = (after, existing, sized)
    made = [
        type(item).__name__
        for item in after
        if id(item) not in existing
        and all(item is not mine for mine in ours)
        and isinstance(item, containers)
        and len(item) >= 500
    ]
    grew = [
        type(item).__name__
        for item, size in sized
        if item is not after and len(item) - size >= 500
    ]
    assert owner._installer.owed() == []
    assert owner._native_events.native.layouts() == 1000
    assert grown < 200, grown
    assert made == [], made
    assert grew == [], grew
    # The collector doesn't track a dict of ints to code objects at all, so the state the
    # controller, lifecycle, installation and outputs own is inspected directly: the mask journal
    # is native, and none of them holds a container with an entry for even half of them.
    lifecycle = owner.lifecycle
    assert type(lifecycle._installation._codes).__name__ == "Journal"
    owners = (owner, lifecycle, lifecycle._installation, owner._native_events)
    held = [
        (type(holder).__name__, name)
        for holder in owners
        for name, value in vars(holder).items()
        if isinstance(value, containers) and len(value) >= 500
    ]
    assert held == [], held


def test_a_native_preparation_refused_uses_up_its_requests_and_the_retry_takes_fresh_ones(
    sdk, fleet, monkeypatch
):
    """Native refuses a slice's preparation (here, as superseded): the `Requests` it read are
    used up all the same, naming no Observation but keeping their count, and the pass fails with
    the slice owed. The next pass builds fresh requests, and native installs them."""
    fleet(100)
    owner = start(sdk)
    real = owner.lifecycle.prepare
    seen = []

    def refused_once(*args, **kwargs):
        requests = kwargs["requests"]
        if seen:
            return real(*args, **kwargs)
        named = requests.observations()
        assert real(*args, **{**kwargs, "generation": 0}) is None
        seen.append((named, requests.observations(), len(requests)))
        return None

    monkeypatch.setattr(owner.lifecycle, "prepare", refused_once)
    owner.client._current = fleet_configuration(100)
    with pytest.raises(RuntimeError):
        owner.tick()
    [(named, after, count)] = seen
    assert len(named) == count == 100 and after == []
    assert len(owner._installer.owed()) == 100
    owner.tick()
    assert len(owner._bindings) == 100 and owner._installer.owed() == []


@pytest.mark.parametrize("failure", ["prepare", "activate"])
def test_a_failed_publication_leaves_its_observations_owed_and_nothing_bound(
    sdk, fleet, monkeypatch, failure
):
    """A slice that fails to prepare or activate raises out of the pass. Its Observations stay
    owed, with the rest of the pass, and what it registered and bound is withdrawn; with the
    failure gone, the next pass installs them all."""
    fleet(300)
    owner = start(sdk)
    prepare, activate = owner.lifecycle.prepare, owner.lifecycle.activate
    if failure == "prepare":
        monkeypatch.setattr(owner.lifecycle, "prepare", lambda *a, **k: None)
    else:
        monkeypatch.setattr(owner.lifecycle, "activate", lambda token: False)
    owner.client._current = fleet_configuration(300)
    with pytest.raises(RuntimeError):
        owner.tick()
    assert len(owner._installer.owed()) == 300
    assert owner._bindings == []
    native = owner._native_events
    assert native is None or native.native.layouts() == 0
    monkeypatch.setattr(owner.lifecycle, "prepare", prepare)
    monkeypatch.setattr(owner.lifecycle, "activate", activate)
    owner.tick()
    assert len(owner._bindings) == 300 and owner._installer.owed() == []


def test_a_vanished_observation_native_never_held_is_not_owed(sdk, fleet, monkeypatch):
    """Native keeps refusing every preparation: an Observation that appears and then vanishes
    was never sent with memberships, so nothing is withdrawn and it is not owed again, even
    when an earlier slice of the same pass fails before the loop reaches it."""

    total, kept = 2 * SLICE + 2, SLICE + 1
    fleet(total)
    owner = start(sdk)
    monkeypatch.setattr(owner.lifecycle, "prepare", lambda *args, **kwargs: None)
    config = fleet_configuration(total)
    owner.client._current = config
    with pytest.raises(RuntimeError):
        ObservationRuntime._reconcile(owner, config)
    assert len(owner._installer.owed()) == total and owner._installer.held() == []
    config = fleet_configuration(kept, revision=2, current=config)
    owner.client._current = config
    with pytest.raises(RuntimeError):
        ObservationRuntime._reconcile(owner, config)
    assert set(owner._installer.owed()) == {f"work{i}" for i in range(kept)}


def test_a_stop_reaches_native_when_discovery_fails(sdk, fleet, monkeypatch, discovery_fails):
    """A revision disables an installed Observation while discovery fails: its stop reaches
    native this pass and its binding is withdrawn; the others are left as they are."""
    fleet(3)
    owner = start(sdk)
    config = fleet_configuration(3)
    owner.client._current = config
    owner.tick()
    assert len(owner._bindings) == 3
    stops = []
    stop = owner.lifecycle.stop
    monkeypatch.setattr(
        owner.lifecycle, "stop", lambda *args: stops.append(args) or stop(*args)
    )
    discovery_fails(True)
    config = fleet_configuration(3, revision=2, current=config, disabled=1)
    owner.client._current = config
    ObservationRuntime._reconcile(owner, config)
    assert stops == [("work0", "inc", 0)]
    assert "work0" not in owner._installer.owed() and owner._installer.held() == ["work1", "work2"]
    assert len(owner._bindings) == 2

def test_a_removal_reaches_native_when_discovery_fails(sdk, fleet, monkeypatch, discovery_fails):
    """A revision drops an installed Observation while discovery fails: it is withdrawn this
    pass, the ordinary way (a preparation that removes it, no stop), so capture ends."""
    fleet(3)
    owner = start(sdk)
    config = fleet_configuration(3)
    owner.client._current = config
    owner.tick()
    assert len(owner._bindings) == 3
    stops = []
    stop = owner.lifecycle.stop
    monkeypatch.setattr(
        owner.lifecycle, "stop", lambda *args: stops.append(args) or stop(*args)
    )
    discovery_fails(True)
    removed = fleet_configuration(2, revision=2, current=config)
    owner.client._current = removed
    owner.tick()
    assert len(owner._bindings) == 2 and owner._installer.held() == ["work0", "work1"]
    assert stops == []
    # Once discovery works again, the same record added back is installed again.
    monkeypatch.undo()
    discovery_fails(False)
    owner.client._current = fleet_configuration(3, revision=3, current=removed)
    owner.tick()
    assert len(owner._bindings) == 3


def test_retiring_every_version_reaches_native_when_discovery_fails(sdk, fleet, monkeypatch, discovery_fails):
    """A revision leaves an installed Observation enabled with no memberships (every version
    retired) while discovery fails: that needs no look, so it is withdrawn this pass."""
    import dataclasses

    fleet(3)
    owner = start(sdk)
    config = fleet_configuration(3)
    owner.client._current = config
    owner.tick()
    assert len(owner._bindings) == 3
    discovery_fails(True)
    revised = fleet_configuration(3, revision=2, current=config)
    record = json.loads(revised.observations["work0"])
    record["memberships"] = []
    retired = dataclasses.replace(
        revised, observations={**revised.observations, "work0": json.dumps(record).encode()}
    )
    owner.client._current = retired
    ObservationRuntime._reconcile(owner, retired)
    assert owner._installer.held() == ["work1", "work2"] and len(owner._bindings) == 2


def test_a_policy_withdrawal_reaches_native_when_discovery_fails(sdk, app, monkeypatch, discovery_fails):
    from dataclasses import replace

    owner = start(sdk)
    owner.client._current = configuration([compiled(source(app))])
    owner.tick()
    assert app.run(1) == 1
    discovery_fails(True)
    disabled = Disabled("tenant_1", "client_not_approved", "below minimum", datetime.now(timezone.utc))
    owner.client._current = None
    owner.client._disabled = disabled
    owner.client._status = replace(owner.client._status, disabled=disabled.code)
    owner.tick()
    assert owner._bindings == []
    assert app.run(2) == 2
    assert owner.lifecycle.drain()["admitted"] == 1


def test_a_new_scope_replaces_what_is_installed_when_discovery_fails(sdk, fleet, monkeypatch, discovery_fails):
    """A new scope arrives while discovery fails: the old scope's capture is replaced at once
    (nothing is selected yet), and the new scope's Observations stay owed for the next look."""
    import dataclasses

    fleet(3)
    owner = start(sdk)
    config = fleet_configuration(3)
    owner.client._current = config
    owner.tick()
    assert len(owner._bindings) == 3
    discovery_fails(True)
    scope = dataclasses.replace(config.scope, incarnation="scope_inc_2")
    moved = dataclasses.replace(fleet_configuration(2, revision=2, current=config), scope=scope)
    owner.client._current = moved
    ObservationRuntime._reconcile(owner, moved)
    assert owner._bindings == [] and owner._installer.held() == []
    assert set(owner._installer.owed()) == {"work0", "work1"}


@pytest.mark.parametrize("retire", [False, True, "unreadable"])
def test_a_failing_change_does_not_hold_back_a_removal(sdk, fleet, monkeypatch, retire):
    """Native refuses every activation that installs something. A revision changes one slice of
    Observations and removes another, retires its every version, or replaces its record with
    one native can't read: that withdrawal goes out on its own first and lands."""
    import dataclasses
    import re

    total = SLICE + 1
    fleet(total)
    owner = start(sdk)
    config = fleet_configuration(total)
    owner.client._current = config
    owner.tick()
    assert len(owner._bindings) == total
    activate = owner.lifecycle.activate

    def refusing(prepared):
        return False if prepared._observations else activate(prepared)

    monkeypatch.setattr(owner.lifecycle, "activate", refusing)
    full = fleet_configuration(total, revision=2, current=config)
    last = f"work{SLICE}"
    observations = {
        key: re.sub(rb'"member(\d+)"', rb'"again\1"', raw)
        for key, raw in full.observations.items()
    }
    if retire == "unreadable":
        # A lone surrogate: Python's JSON reads it, native's doesn't.
        before = observations[last]
        observations[last] = before.replace(b'"inc"', b'"\\ud800"', 1)
        assert observations[last] != before
    elif retire:
        # The last one stays enabled with every version retired.
        record = json.loads(observations[last])
        record["memberships"] = []
        observations[last] = json.dumps(record).encode()
    else:
        del observations[last]
    # Every other Observation changes (a new membership token).
    changed = dataclasses.replace(full, observations=observations)
    owner.client._current = changed
    with pytest.raises(RuntimeError):
        ObservationRuntime._reconcile(owner, changed)
    assert last not in owner._installer.held()
    assert all(key[1] != last for key in owner._installer.bindings())
    if retire == "unreadable":
        assert owner.health._entries["observation:" + last].condition.code == "invalid_record"


def test_a_revision_that_changes_one_observation_installs_only_that_one(
    sdk, fleet, monkeypatch
):
    fleet(200)
    owner = start(sdk)
    config = fleet_configuration(200)
    owner.client._current = config
    owner.tick()
    prepared, bound = changed_work(owner, monkeypatch)
    # A new revision with every record as it was: nothing to install.
    config = fleet_configuration(200, revision=2, current=config)
    owner.client._current = config
    owner.tick()
    assert prepared == [] and bound == []
    assert owner._signature[1] == 2
    # One Observation switched off: only it is withdrawn.
    owner.client._current = fleet_configuration(200, revision=3, current=config, disabled=1)
    owner.tick()
    assert prepared == [[]] and bound == []
    assert len(owner._bindings) == 199


CONTEXT_APP = "_observation_tick_context"


@pytest.fixture
def context_app():
    """A module holding a `contextlib.contextmanager` target, ``scope``."""
    module = types.ModuleType(CONTEXT_APP)
    exec(  # noqa: S102 - fixed synthetic host
        compile(
            "from contextlib import contextmanager\n\n\n"
            "@contextmanager\ndef scope(value):\n    yield value\n",
            "/app/observation_tick_context.py",
            "exec",
        ),
        module.__dict__,
    )
    sys.modules[CONTEXT_APP] = module
    yield module
    sys.modules.pop(CONTEXT_APP, None)


@pytest.mark.parametrize("change", ["code", "rebound", "bare"])
def test_a_replaced_context_manager_is_bound_again_by_the_next_tick(
    sdk, context_app, monkeypatch, change
):
    """A `contextlib` target is bound through its wrapper to the generator it wraps. Replacing
    that generator's code, rebinding the name to another context manager, or to the bare
    generator, is reported by a watcher and bound again by the next pass."""
    owner = start(sdk)
    definition = {
        "target": {"module": CONTEXT_APP, "symbol": "scope"},
        "start": {"at": {"event": "enter"}, "capture": {}},
        "end": {"events": ["return", "unwind"]},
        "on": [
            {
                "at": {"event": "return"},
                "capture": {},
                "emit": {"event": {"name": "context.returned"}},
            }
        ],
    }
    owner.client._current = configuration([compiled(definition)])
    owner.tick()
    owner.tick()
    with context_app.scope(1) as value:
        assert value == 1
    assert owner.lifecycle.drain()["admitted"] == 1
    generation = owner.lifecycle.drain()["generation"]

    replacement: dict = {}
    if change == "code":
        exec(  # noqa: S102
            "def scope(value):\n    yield value + 0\n", context_app.__dict__, replacement
        )
        context_app.scope.__wrapped__.__code__ = replacement["scope"].__code__
    elif change == "rebound":
        exec(  # noqa: S102
            "@contextmanager\ndef scope(value):\n    yield value + 0\n",
            context_app.__dict__,
            replacement,
        )
        context_app.scope = replacement["scope"]
    else:
        context_app.scope = context_app.scope.__wrapped__
    counts = watch(monkeypatch, owner)
    owner.tick()
    assert counts["reconcile"] == counts["discovery_pass"] == 1
    assert owner.lifecycle.drain()["generation"] == generation + 1
    if change == "bare":
        assert list(context_app.scope(2)) == [2]
    else:
        with context_app.scope(2) as value:
            assert value == 2
    assert owner.lifecycle.drain()["admitted"] == 2
    owner.tick()
    assert counts["reconcile"] == 1


def test_retired_bindings_are_released_after_delivery_ends_without_reconciling(
    sdk, app, monkeypatch
):
    from struct_sdk._observations import runtime

    entered, resume = Event(), Event()

    def delayed(record):
        if record.generation == 1 and record.completion == "started":
            entered.set()
            assert resume.wait(5)

    # A binding whose events native refused reaches Python's consumer, which emits nothing: the
    # one path left that a callback can hold in flight (a pair whose events are native makes none).
    monkeypatch.setattr(runtime, "_no_python_output", delayed)
    owner = start(sdk)
    monkeypatch.setattr(type(owner._native_events), "layout", lambda self, binding: None)
    definition = source(app)
    config = configuration([compiled(definition)])
    owner.client._current = config
    owner.tick()
    result = []
    worker = Thread(target=lambda: result.append(app.run(42)))
    try:
        worker.start()
        assert entered.wait(5)
        assert owner.lifecycle.drain()["in_flight"] == 1
        # A new membership: the observation changed, so its binding is replaced. (A revision
        # that leaves it as it was keeps its binding.)
        artifact = compiled(definition)
        owner.client._current = configuration(
            [artifact],
            revision=2,
            current=config,
            memberships=[
                {
                    "definitionId": artifact["definition_id"],
                    "token": "member-2",
                    "owner": {"kind": "baseline"},
                    "retirementGeneration": 0,
                }
            ],
        )
        owner.tick()
        assert owner._signature[1] == 2
        assert owner._installer.retired and owner._native_events.native.stats()["output_binding_aliases"] == 2
        counts = watch(monkeypatch, owner)
        owner.tick()
        assert owner._installer.retired and counts["reconcile"] == 0
    finally:
        resume.set()
        worker.join(5)
    assert result == [42]
    owner.tick()
    assert owner._installer.retired == 0 and owner._native_events.native.stats()["output_binding_aliases"] == 1
    assert counts["reconcile"] == 0


def test_policy_withdrawal_is_applied_by_the_next_tick_and_then_costs_nothing(
    sdk, app, monkeypatch
):
    from dataclasses import replace

    owner = start(sdk)
    owner.client._current = configuration([compiled(source(app))])
    owner.tick()
    assert app.run(1) == 1
    assert owner.lifecycle.drain()["admitted"] == 1
    counts = watch(monkeypatch, owner)

    disabled = Disabled("tenant_1", "client_not_approved", "below minimum", datetime.now(timezone.utc))
    owner.client._current = None
    owner.client._disabled = disabled
    owner.client._status = replace(owner.client._status, disabled=disabled.code)
    owner.tick()
    assert counts["reconcile"] == 1
    assert owner._bindings == [] and owner.lifecycle.drain()["generation"] == 2
    assert app.run(2) == 2
    assert owner.lifecycle.drain()["admitted"] == 1
    assert owner._disabled_reported == ("client_not_approved", "below minimum")

    synchronized = counts["mask_sync"]
    for _ in range(3):
        owner.tick()
    assert counts["reconcile"] == 1 and counts["mask_sync"] == synchronized

    owner.client._disabled = None
    owner.client._status = replace(owner.client._status, disabled=None)
    owner.client._current = configuration([compiled(source(app))], revision=3)
    owner.tick()
    assert counts["reconcile"] == 2
    assert app.run(3) == 3
    assert owner.lifecycle.drain()["admitted"] == 2


def test_failed_installation_is_retried_by_the_next_tick(sdk, app, monkeypatch):
    owner = start(sdk)
    owner.client._current = configuration([compiled(pair(app.__name__, "run"))])
    activate = owner.lifecycle.activate
    refusals = []

    def refuse_once(prepared):
        if not refusals:
            refusals.append(prepared)
            return False
        return activate(prepared)

    monkeypatch.setattr(owner.lifecycle, "activate", refuse_once)
    counts = watch(monkeypatch, owner)
    with pytest.raises(RuntimeError, match="native installation refused"):
        owner.tick()
    assert owner._bindings == [] and owner._settled is None
    assert app.run(1) == 1
    assert owner.lifecycle.drain()["admitted"] == 0

    owner.tick()
    assert counts["reconcile"] == 2 and len(owner._bindings) == 1
    assert app.run(2) == 2
    assert owner.lifecycle.drain()["admitted"] == 1
    owner.tick()
    assert counts["reconcile"] == 2


INTERIOR_SOURCE = """\
def run(error):
    try:
        raise error
    except ValueError:
        return "run"


def other(error):
    try:
        raise error
    except ValueError:
        return "other"


def third(error):
    try:
        raise error
    except ValueError:
        return "third"
"""


@pytest.fixture
def interior_app(tmp_path):
    """Three functions with an `except ValueError` handler each, in a module with a real source file."""
    path = tmp_path / "tick_interior.py"
    path.write_text(INTERIOR_SOURCE)
    module = types.ModuleType("_observation_tick_interior")
    exec(compile(INTERIOR_SOURCE, str(path), "exec", dont_inherit=True), module.__dict__)  # noqa: S102
    sys.modules[module.__name__] = module
    yield module
    del sys.modules[module.__name__]


def handled(module, symbol, name="tick.handled"):
    """An event at the function's `except ValueError` handler: installing it rewrites the function."""
    return {
        "target": {"module": module, "symbol": symbol},
        "at": {"event": "except", "handler": {"source": "ValueError"}},
        "capture": {"type": {"read": "exception.type", "type": "string"}},
        "emit": {"event": {"name": name, "attributes": {"type": {"field": "type"}}}},
    }


@pytest.fixture
def run_unrewritable(interior_app, monkeypatch):
    """`run`'s current code can't be rewritten (as staging's reordered locals couldn't); every
    other assembly goes through. Counts each function's assemblies."""
    from struct_sdk_native import rewriter
    from struct_sdk_native.source_proof import Refusal

    refused = interior_app.run.__code__
    insert = rewriter.insert
    assembled: Counter = Counter()

    def refuse_run(original, points, callback):
        assembled[original.co_name] += 1
        if original is refused:
            raise Refusal("source_unverifiable")
        return insert(original, points, callback)

    monkeypatch.setattr(rewriter, "insert", refuse_run)
    assembled.real = insert
    return assembled


def test_a_function_that_cannot_be_rewritten_refuses_only_its_own_observation(
    sdk, interior_app, run_unrewritable, monkeypatch
):
    """Two Observations in one slice; activation refuses `run`'s rewrite. Nothing raises and no
    whole-slice `installation` condition is reported: the next pass, due at once, withdraws
    `run`'s Observation first and installs `other`'s, and `run`'s is refused under its own
    binding condition with the refusal's reason; the pass after settles it. No later pass
    assembles `run` again while its code is unchanged."""
    owner = start(sdk)
    run, other = interior_app.run.__code__, interior_app.other.__code__
    a = compiled(handled(interior_app.__name__, "run"))
    b = compiled(handled(interior_app.__name__, "other"))
    owner.client._current = configuration([a, b], separate=True)
    assert owner.tick() is True
    assert owner._bindings == [] and owner._installer.refusals_recorded
    assert [(definition, reason) for definition, _, reason in owner._installer.refusals()] == [
        (a["definition_id"], "source_unverifiable")
    ]
    assert owner.tick() is True
    assert interior_app.run.__code__ is run and interior_app.other.__code__ is not other
    assert len(owner._bindings) == 1
    owner.tick()
    assert owner._installer.owed() == []
    refused = "work-" + a["definition_id"]
    condition = owner.health._entries[f"binding:{refused}:baseline"].condition
    assert (condition.observation_id, condition.reason, condition.code) == (
        refused, "installation_failed", "source_unverifiable"
    )
    assert "installation" not in owner.health._entries
    assert interior_app.other(ValueError("host")) == "other"
    assembled = dict(run_unrewritable)
    counts = watch(monkeypatch, owner)
    for _ in range(3):
        owner.tick()
    assert dict(run_unrewritable) == assembled and assembled["run"] == 1
    assert counts["reconcile"] <= 1


def test_a_refused_rewrite_is_tried_again_once_its_code_changes(
    sdk, interior_app, run_unrewritable
):
    """The refusal holds for the code it was made at: a function replaced since is selected and
    rewritten again, and its binding condition recovers."""
    owner = start(sdk)
    a = compiled(handled(interior_app.__name__, "run"))
    owner.client._current = configuration([a], separate=True)
    for _ in range(3):
        owner.tick()
    key = "binding:work-" + a["definition_id"] + ":baseline"
    assert owner._bindings == [] and not owner.health._entries[key].condition.cleared
    replaced = interior_app.run.__code__.replace()
    interior_app.run.__code__ = replaced
    for _ in range(3):
        owner.tick()
    assert len(owner._bindings) == 1 and interior_app.run.__code__ is not replaced
    # Recovered, and the recovery sent: the condition has left the table.
    assert key not in owner.health._entries
    assert run_unrewritable["run"] == 2


def test_a_slice_that_fails_as_a_whole_reports_its_reason_and_observations(
    sdk, fleet, monkeypatch
):
    """A whole-slice failure carries the refusal's own reason, not a bare `install_failed`, and
    names the Observations the slice held."""
    fleet(3)
    owner = start(sdk)

    def refused(prepared):
        owner.lifecycle.reason = "capacity_rejected"
        return False

    monkeypatch.setattr(owner.lifecycle, "activate", refused)
    owner.client._current = fleet_configuration(3)
    with pytest.raises(RuntimeError, match="native installation refused"):
        owner.tick()
    condition = owner.health._entries["installation"].condition
    assert (condition.observation_id, condition.reason, condition.code) == (
        "", "capacity_rejected", "capacity_rejected"
    )
    assert sorted(condition.ids) == ["work0", "work1", "work2"]


def test_a_slice_that_keeps_failing_is_retried_with_backoff(sdk, app, monkeypatch):
    """A failure that repeats is not rebuilt every tick: the first retry is the next tick's, then
    2, 4, 8 and so on seconds apart. A new configuration is tried at once."""
    from struct_sdk._observations import runtime

    now = [100.0]
    monkeypatch.setattr(runtime, "_monotonic", lambda: now[0])
    owner = start(sdk)
    activate = owner.lifecycle.activate
    monkeypatch.setattr(owner.lifecycle, "activate", lambda prepared: False)
    config = configuration([compiled(pair(app.__name__, "run"))])
    owner.client._current = config
    counts = watch(monkeypatch, owner)

    def failing():
        """The installation condition stands, with its code and the slice's Observation."""
        entry = owner.health._entries["installation"]
        return (entry.condition.cleared, entry.condition.code, entry.condition.ids) == (
            False, "install_failed", ("work",)
        )

    for passes in (1, 2):
        with pytest.raises(RuntimeError, match="native installation refused"):
            owner.tick()
        assert counts["reconcile"] == passes
    # Ticks skipped while backing off read no recovery into the snapshot they still take.
    owner.tick()
    assert failing()
    now[0] += 1.9
    owner.tick()
    assert counts["reconcile"] == 2 and failing()
    now[0] += 0.1
    with pytest.raises(RuntimeError):
        owner.tick()
    assert counts["reconcile"] == 3
    now[0] += 3.9
    owner.tick()
    assert counts["reconcile"] == 3 and failing()
    config = configuration([compiled(pair(app.__name__, "run"))], revision=2, current=config)
    owner.client._current = config
    with pytest.raises(RuntimeError):
        owner.tick()
    assert counts["reconcile"] == 4 and failing()
    # A pass that gets through recovers the condition, and the recovery is sent.
    monkeypatch.setattr(owner.lifecycle, "activate", activate)
    owner.tick()
    assert counts["reconcile"] == 5 and len(owner._bindings) == 1
    assert "installation" not in owner.health._entries


@pytest.fixture
def interior_fleet(tmp_path):
    """A module of ``count`` functions, ``run0`` upward, each with an `except ValueError`
    handler, with a real source file."""
    name = "_observation_tick_interior_fleet"

    def make(count):
        source = "".join(
            f"def run{i}(error):\n    try:\n        raise error\n"
            f"    except ValueError:\n        return {i}\n\n\n"
            for i in range(count)
        )
        path = tmp_path / "tick_interior_fleet.py"
        path.write_text(source)
        module = types.ModuleType(name)
        exec(compile(source, str(path), "exec", dont_inherit=True), module.__dict__)  # noqa: S102
        sys.modules[name] = module
        return module

    yield make
    sys.modules.pop(name, None)


def test_a_refused_rewrite_in_one_slice_does_not_fail_the_next(
    sdk, app, interior_fleet, monkeypatch
):
    """An established scope adds 130 interior Observations, more than one slice. Activation
    refuses the first slice's `run0`. That pass publishes nothing more, since native now desires
    `run0`'s point and any slice would rewrite for it; the next pass, run at once, first sends
    what `run0`'s Observation now selects (nothing), then installs the other 129. Nothing raises
    and no whole-slice `installation` condition is reported."""
    from struct_sdk_native import rewriter
    from struct_sdk_native.source_proof import Refusal

    module = interior_fleet(130)
    owner = start(sdk)
    base = configuration([compiled(pair(app.__name__, "run"))], separate=True)
    owner.client._current = base
    owner.tick()
    assert len(owner._bindings) == 1
    originals = [getattr(module, f"run{i}").__code__ for i in range(130)]
    refused = originals[0]
    insert = rewriter.insert
    assembled = Counter()

    def refuse_run0(original, points, callback):
        assembled[original.co_name] += 1
        if original is refused:
            raise Refusal("source_unverifiable")
        return insert(original, points, callback)

    monkeypatch.setattr(rewriter, "insert", refuse_run0)
    artifacts = [compiled(handled(module.__name__, f"run{i}")) for i in range(130)]
    owner.client._current = configuration(
        [compiled(pair(app.__name__, "run")), *artifacts], revision=2, current=base,
        separate=True,
    )
    for _ in range(4):
        owner.tick()
    assert len(owner._bindings) == 130 and owner._installer.owed() == []
    assert module.run0.__code__ is refused and assembled["run0"] == 1
    assert all(getattr(module, f"run{i}").__code__ is not originals[i] for i in range(1, 130))
    assert module.run129(ValueError("host")) == 129
    key = "binding:work-" + artifacts[0]["definition_id"] + ":baseline"
    assert owner.health._entries[key].condition.code == "source_unverifiable"
    assert "installation" not in owner.health._entries


def test_a_new_configuration_tries_a_refused_rewrite_again(
    sdk, interior_app, run_unrewritable, monkeypatch
):
    """A refused Observation whose record never changes (its bytes are the same in both
    revisions) is still tried again by a new configuration that changes only another one (here,
    switches it off)."""
    from struct_sdk_native import rewriter

    owner = start(sdk)
    symbols = ("other", "run")

    def revision(number, current=None, disabled=0):
        return fleet_configuration(
            2, revision=number, current=current, disabled=disabled, make=handled,
            target=lambda index: (interior_app.__name__, symbols[index]),
        )

    config = revision(1)
    owner.client._current = config
    for _ in range(3):
        owner.tick()
    run = interior_app.run.__code__
    key = "binding:work1:baseline"
    assert len(owner._bindings) == 1 and key in owner.health._entries
    # Whatever refused it has passed, with no change to `run`'s code or its record.
    monkeypatch.setattr(rewriter, "insert", run_unrewritable.real)
    config2 = revision(2, current=config, disabled=1)
    assert config2.observations["work1"] == config.observations["work1"]
    assert config2.observations["work0"] != config.observations["work0"]
    owner.client._current = config2
    for _ in range(3):
        owner.tick()
    assert len(owner._bindings) == 1 and interior_app.run.__code__ is not run
    assert key not in owner.health._entries


@pytest.mark.parametrize("discovery", ["works", "fails"])
def test_a_configuration_before_the_refused_withdrawal_does_not_block_reconciliation(
    sdk, interior_app, run_unrewritable, monkeypatch, request, discovery
):
    """Healthy A is installed; B, added next, is refused. Before the pass that withdraws B's
    refused membership, a configuration removes A and keeps B. A's withdrawal must not be
    refused for B's point native still desires: B's bare withdrawal goes out first (it needs no
    look, so even while discovery fails), the refusal is forgotten only after it, and B, tried
    once more, is refused alone. Nothing raises and no `installation` condition appears."""
    owner = start(sdk)
    other = interior_app.other.__code__
    a = compiled(handled(interior_app.__name__, "other"))
    b = compiled(handled(interior_app.__name__, "run"))
    a_id, b_id = "work-" + a["definition_id"], "work-" + b["definition_id"]
    first = configuration([a], separate=True)
    owner.client._current = first
    owner.tick()
    assert len(owner._bindings) == 1
    second = configuration([a, b], separate=True, revision=2, current=first)
    owner.client._current = second
    assert owner.tick() is True and owner._installer.refusals_recorded
    removed: list = []
    prepare = owner.lifecycle.prepare

    def recorded(*args, **kwargs):
        removed.extend(kwargs.get("removed", ()))
        return prepare(*args, **kwargs)

    monkeypatch.setattr(owner.lifecycle, "prepare", recorded)
    owner.client._current = configuration([b], separate=True, revision=3, current=second)
    if discovery == "fails":
        fail = request.getfixturevalue("discovery_fails")
        fail(True)
        for _ in range(3):
            owner.tick()
        # Both withdrawals went out with discovery failing, B's first; A's bindings retired.
        assert removed[:2] == [b_id, a_id], removed
        assert owner._bindings == [] and interior_app.other.__code__ is other
        assert "installation" not in owner.health._entries
        assert owner._installer.held() == []
        fail(False)
    for _ in range(6):
        owner.tick()
    assert removed.index(b_id) < removed.index(a_id), removed
    assert owner._bindings == [] and owner._installer.owed() == []
    assert owner._installer.held() == []
    # A's rewrite is undone; B was tried once more after the new configuration, and refused.
    assert interior_app.other.__code__ is other and run_unrewritable["run"] == 2
    failing = sorted(k for k, e in owner.health._entries.items() if not e.condition.cleared)
    assert failing == ["binding:" + b_id + ":baseline"]
    assert owner._settled is not None


def test_a_refused_membership_is_dropped_while_its_observations_healthy_one_installs(
    sdk, interior_app, run_unrewritable
):
    """One Observation with a live overlay on `other` ahead of a refused interior baseline on
    `run` (an Observation captures through its first eligible membership), beside an unrelated
    healthy Observation on `third`. Only the baseline's binding condition fails; the overlay and
    the unrelated Observation capture; nothing stays owed and `run` isn't assembled again.
    Replacing `run`'s code installs the baseline behind the overlay; once the overlay ends the
    baseline captures, one capture per call throughout; withdrawing everything returns bindings
    and layouts to where they were."""
    owner = start(sdk)
    owner.client.clock = lambda: 0.0
    native = owner._native_events.native
    baseline_layouts = native.layouts()
    base = compiled(handled(interior_app.__name__, "run"))
    lay = compiled(handled(interior_app.__name__, "other", name="tick.overlay"))
    unrelated = compiled(handled(interior_app.__name__, "third", name="tick.unrelated"))

    def member(artifact, owner_):
        return {
            "definitionId": artifact["definition_id"],
            "token": "member-" + artifact["definition_id"],
            "owner": owner_,
            "retirementGeneration": 0,
        }

    groups = [
        ("work", [member(lay, {"kind": "overlay", "overlayId": "temporary"}),
                  member(base, {"kind": "baseline"})]),
        ("unrelated", [member(unrelated, {"kind": "baseline"})]),
    ]
    overlay = {"kind": "overlay", "overlayId": "temporary", "revision": 1,
               "expiresAt": "2026-11-05T06:45:00Z", "expiryGeneration": 1}

    def build(**kwargs):
        return configuration([base, lay, unrelated], groups=groups, overlays=[overlay], **kwargs)

    config = build()
    owner.client._current = config
    for _ in range(4):
        owner.tick()
    assert len(owner._bindings) == 2 and owner._installer.owed() == []
    failing = sorted(k for k, e in owner.health._entries.items() if not e.condition.cleared)
    assert failing == ["binding:work:baseline"]
    assert owner.health._entries["binding:work:baseline"].condition.code == "source_unverifiable"

    def admitted(call):
        before = native.stats()["admitted"]
        call(ValueError("host"))
        return native.stats()["admitted"] - before

    assert (admitted(interior_app.run), admitted(interior_app.other), admitted(interior_app.third)) == (0, 1, 1)
    assert owner.health._entries["binding:work:baseline"].condition.code == "source_unverifiable"
    for _ in range(3):
        owner.tick()
    assert run_unrewritable["run"] == 1

    interior_app.run.__code__ = interior_app.run.__code__.replace()
    for _ in range(3):
        owner.tick()
    assert len(owner._bindings) == 3 and "binding:work:baseline" not in owner.health._entries
    assert (admitted(interior_app.run), admitted(interior_app.other), admitted(interior_app.third)) == (0, 1, 1)
    # The overlay ends: its membership is withdrawn and the baseline captures, once a call.
    owner.client.clock = lambda: 1e12
    for _ in range(3):
        owner.tick()
    assert len(owner._bindings) == 2
    assert (admitted(interior_app.run), admitted(interior_app.other), admitted(interior_app.third)) == (1, 0, 1)
    owner.client._current = build(revision=2, current=config, enabled=False)
    for _ in range(3):
        owner.tick()
    assert owner._bindings == [] and native.layouts() == baseline_layouts


def test_a_refused_version_is_not_replaced_by_a_lower_priority_one(
    sdk, interior_app, run_unrewritable
):
    """Activation refuses after version selection: the owner's selected interior version stays
    refused, and its usable boundary version below it is not tried."""
    owner = start(sdk)
    interior = compiled(handled(interior_app.__name__, "run"))
    boundary = compiled(pair(interior_app.__name__, "run"))
    owner.client._current = configuration([interior, boundary])
    for _ in range(3):
        owner.tick()
    assert owner._bindings == [] and owner._installer.owed() == []
    condition = owner.health._entries["binding:work:baseline"].condition
    assert condition.code == "source_unverifiable"
    assert [definition for definition, _, _ in owner._installer.refusals()] == [
        interior["definition_id"]
    ]


def audit_once(event, target, error):
    """An audit hook raising ``error`` once, at the next ``event`` whose first argument is
    ``target`` (any, when None). Audit hooks can't be removed from a process: only a case
    running in its own process (`isolated`) may add one."""
    assert os.environ.get(ISOLATED) == "1"
    armed = [error]

    def hook(name, args):
        if armed and name == event and (target is None or args[:1] == (target,)):
            raise armed.pop()

    sys.addaudithook(hook)


# Set in the process `isolated` starts, so the case it reruns there may add an audit hook.
ISOLATED = "STRUCT_TEST_AUDIT_ISOLATED"


def isolated(request):
    """Reruns the calling test case in a process of its own and asserts it passed; returns
    True when the caller should return (it is not that process)."""
    if os.environ.get(ISOLATED) == "1":
        return False
    result = subprocess.run(
        [sys.executable, "-m", "pytest", "-q", "-p", "no:cacheprovider", request.node.nodeid],
        cwd=request.config.rootpath,
        env={**os.environ, ISOLATED: "1"},
        capture_output=True,
        text=True,
        timeout=600,
    )
    assert result.returncode == 0, result.stdout[-4000:] + result.stderr[-4000:]
    assert result.stdout.splitlines()[-1].startswith("1 passed"), result.stdout[-2000:]
    return True


@pytest.mark.parametrize(
    "failure",
    [
        "allocation",  # The assembler runs out of memory once.
        "code.__new__",  # A host audit hook refuses building the rewritten code once.
        "object.__getattr__",  # One refuses reading `run.__code__` with a refusal's text.
        "object.__setattr__",  # One refuses assigning `run.__code__` with a refusal's text.
    ],
)
def test_a_failure_that_says_nothing_lasting_is_retried_never_cached(
    sdk, interior_app, monkeypatch, request, failure
):
    """What says nothing about the function (an allocation failure, a host's audit hook, even
    one raising `ValueError("capacity_rejected")`) fails the slice as a whole with
    `install_failed`, refuses nothing, and the next tick installs it with no change to code or
    configuration. The audit cases run in a process of their own: a hook can't be removed."""
    from bytecode import ControlFlowGraph

    if failure != "allocation" and isolated(request):
        return
    owner = start(sdk)
    run = interior_app.run.__code__
    activate = owner.lifecycle.activate

    def activate_failing_once(prepared):
        monkeypatch.setattr(owner.lifecycle, "activate", activate)
        if failure == "allocation":
            compute = ControlFlowGraph.compute_stacksize

            def exhausted(*args, **kwargs):
                monkeypatch.setattr(ControlFlowGraph, "compute_stacksize", compute)
                raise MemoryError

            monkeypatch.setattr(ControlFlowGraph, "compute_stacksize", exhausted)
        elif failure == "code.__new__":
            audit_once(failure, None, RuntimeError("audit hook refused"))
        else:
            audit_once(failure, interior_app.run, ValueError("capacity_rejected"))
        return activate(prepared)

    monkeypatch.setattr(owner.lifecycle, "activate", activate_failing_once)
    owner.client._current = configuration(
        [compiled(handled(interior_app.__name__, "run"))], separate=True
    )
    with pytest.raises(RuntimeError, match="native installation refused"):
        owner.tick()
    assert owner._installer.refusals() == [] and interior_app.run.__code__ is run
    assert owner.health._entries["installation"].condition.code == "install_failed"
    owner.tick()
    assert len(owner._bindings) == 1 and interior_app.run.__code__ is not run
    assert "installation" not in owner.health._entries


def test_tick_with_traffic_beside_a_running_call_reads_no_mask(sdk, app, monkeypatch):
    """A long-lived observed call, a new revision installed while it runs, then ordinary calls
    between passes: nothing to repair, so no pass reads a mask."""
    owner = start(sdk)
    definition = source(app)
    config = configuration([compiled(definition)])
    owner.client._current = config
    owner.tick()
    entered, resume = Event(), Event()

    def body():
        entered.set()
        assert resume.wait(5)

    worker = Thread(target=lambda: app.run(1, body))
    try:
        worker.start()
        assert entered.wait(5)
        owner.client._current = configuration([compiled(definition)], revision=2, current=config)
        owner.tick()
        assert owner._signature[1] == 2
        owner.tick()
        counts = watch(monkeypatch, owner)
        for value in range(4):
            assert app.run(value) == value
            owner.tick()
        # The calls themselves parse JSON while emitting; the passes do none of this.
        del counts["json_loads"]
        assert counts == Counter()
        assert owner.metrics._capture["admitted"] == 5
    finally:
        resume.set()
        worker.join(5)
    owner.tick()
    # The revision left the observation as it was: nothing was replaced, so the call that
    # ends retires no mask either.
    assert counts["reconcile"] == 0 and counts["mask_sync"] == 0
    owner.tick()
    assert counts["mask_sync"] == 0


def _health_reports(monkeypatch):
    """Every attempt to put a condition in the health table."""
    from struct_sdk._observations.health import ObservationHealth

    calls = []
    store = ObservationHealth._store
    monkeypatch.setattr(
        ObservationHealth,
        "_store",
        lambda self, condition, now, **kw: calls.append(condition.key) or store(self, condition, now, **kw),
    )
    return calls


def test_notice_refused_by_a_full_health_table_is_counted_and_not_retried(
    sdk, fleet, monkeypatch
):
    """200 switched-off Observations: 128 one-shot notices fit; the other 72 are counted as
    overflow. The stops themselves are recorded, so no later pass reports them."""
    fleet(200)
    from ._health_records import records

    owner = start(sdk)
    health = record_health(owner)
    owner.client._current = fleet_configuration(200, disabled=200)
    counts = watch(monkeypatch, owner)

    def stopped():
        return {
            record.attributes["struct.observations.condition_key"]
            for record in records(health)
            if record.attributes["struct.observations.condition_key"].startswith("observation:")
        }

    owner.tick()
    assert len(stopped()) == 128 and owner.health.stats().overflow == 72
    reports = _health_reports(monkeypatch)
    for _ in range(3):
        owner.tick()
    assert len(stopped()) == 128 and owner.health.stats().overflow == 72
    assert reports == [] and counts["reconcile"] == 1


@pytest.mark.parametrize("limit", ["count", "bytes"])
def test_full_health_table_costs_idle_passes_nothing(sdk, fleet, monkeypatch, limit):
    """Conditions that stay, refused for count or (with 1.8 KiB identifiers) for bytes: nothing
    leaves the table, so no pass reconciles or offers anything again."""
    fleet(200, loaded=False)
    owner = start(sdk)
    prefix = "work" if limit == "count" else "w" * 1800
    owner.client._current = fleet_configuration(200, prefix=prefix)
    counts = watch(monkeypatch, owner)
    owner.tick()
    entries = len(owner.health._entries)
    assert entries == 128 if limit == "count" else 10 < entries < 128
    assert owner.health.stats().overflow > 0
    reports = _health_reports(monkeypatch)
    for _ in range(4):
        owner.tick()
    assert counts["reconcile"] == 1 and reports == []
    assert len(owner.health._entries) == entries


def test_clock_replaced_after_settling_is_reconciled_once(sdk, app, monkeypatch):
    owner = start(sdk)
    owner.client._current = configuration([compiled(pair(app.__name__, "run"))])
    owner.tick()
    counts = watch(monkeypatch, owner)
    owner.tick()
    assert counts["reconcile"] == 0

    owner.client.clock = lambda: 0.0
    owner.tick()
    owner.tick()
    assert counts["reconcile"] == 1
    owner.client.clock = None
    owner.tick()
    owner.tick()
    assert counts["reconcile"] == 2
    assert app.run(1) == 1
    assert owner.lifecycle.drain()["admitted"] == 1


def test_removing_the_clock_withdraws_an_installed_overlay(sdk, app):
    """With no clock, no overlay can be ended on time, so its membership is withdrawn. Removing
    the clock owes the overlay's Observations a selection though nothing else changed."""
    owner = start(sdk)
    artifact = compiled(source(app))
    owner.client.clock = lambda: 0.0
    owner.client._current = configuration(
        [artifact],
        memberships=[
            {
                "definitionId": artifact["definition_id"],
                "token": "temporary-member",
                "owner": {"kind": "overlay", "overlayId": "temporary"},
                "retirementGeneration": 0,
            }
        ],
        overlays=[
            {
                "kind": "overlay",
                "overlayId": "temporary",
                "revision": 1,
                "expiresAt": "2026-11-05T06:45:00Z",
                "expiryGeneration": 1,
            }
        ],
    )
    owner.tick()
    assert len(owner._bindings) == 1
    assert app.run(1) == 1
    assert owner.lifecycle.drain()["admitted"] == 1

    owner.client.clock = None
    owner.tick()
    assert owner._bindings == []
    assert app.run(2) == 2
    assert owner.lifecycle.drain()["admitted"] == 1


def test_reconcile_cut_short_by_shutdown_does_not_settle(sdk, app):
    owner = start(sdk)
    config = configuration([compiled(pair(app.__name__, "run"))])
    owner.client._current = config
    owner._stop.set()
    try:
        ObservationRuntime._reconcile(owner, config)
        assert owner._settled is None and owner._bindings == []
    finally:
        owner._stop.clear()
    owner.tick()
    assert owner._settled is not None and len(owner._bindings) == 1


def test_watcher_slots_full_is_a_health_condition_until_watching_resumes(sdk, app, monkeypatch):
    """With no free watcher slot discovery looks at every target in turn; the process says so."""
    owner = start(sdk)
    owner.client._current = configuration([compiled(pair(app.__name__, "run"))])
    unwatched = [["dict", "function"]]

    class Unwatched(Spy):
        @property
        def unwatched(self):
            return unwatched[0]

    spy(owner, Unwatched)
    owner.tick()
    entry = owner.health._entries["change_watch:dict,function"]
    assert (entry.condition.code, entry.condition.reason) == ("watcher_slots_full", "runtime_conflict")
    assert not entry.condition.cleared

    recovered = []
    recover = owner.health.recover
    monkeypatch.setattr(owner.health, "recover", lambda key: recovered.append(key) or recover(key))
    owner.tick()
    assert [key for key in recovered if key.startswith("change_watch")] == []  # Unchanged.
    unwatched[0] = []
    owner.tick()
    assert [key for key in recovered if key.startswith("change_watch")] == [
        "change_watch:dict,function"
    ]


def test_shutdown_releases_what_discovery_watches(sdk, app):
    owner = start(sdk)
    owner.client._current = configuration([compiled(pair(app.__name__, "late"))])
    owner.tick()
    from struct_sdk_native._native import watch_stats

    watch = owner._installer.watch_owner
    assert watch_stats(watch)[0] == 1
    sdk.shutdown()
    assert watch_stats(watch) is None  # The native owner is gone, with every reference it held.


def test_incomplete_watching_and_slow_retries_are_health_conditions(sdk, app, monkeypatch):
    owner = start(sdk)
    owner.client._current = configuration([compiled(pair(app.__name__, "run"))])
    slow = [True]

    class Degraded(Spy):
        unwatched = ["incomplete"]

        @property
        def retrying_slowly(self):
            return slow[0]

    spy(owner, Degraded)
    owner.tick()
    watching = owner.health._entries["change_watch:incomplete"].condition
    assert (watching.code, watching.reason) == ("watching_incomplete", "runtime_conflict")
    retries = owner.health._entries["discovery_retries"].condition
    assert (retries.code, retries.reason) == ("transient_failure_retrying", "installation_failed")
    recovered = []
    recover = owner.health.recover
    monkeypatch.setattr(owner.health, "recover", lambda key: recovered.append(key) or recover(key))
    slow[0] = False
    owner.tick()
    assert "discovery_retries" in recovered


def test_a_failed_native_lifecycle_leaves_ticks_working(sdk, monkeypatch):
    """`_configure` returns before creating discovery when the native lifecycle can't start; the
    controller's per-tick health checks must not fail on the missing discovery."""
    from struct_sdk_native import lifecycle

    initialize = lifecycle.Lifecycle.__init__

    def refused(self, *args, **kwargs):
        initialize(self, *args, **kwargs)
        self.reason = "unsupported_capability"

    monkeypatch.setattr(lifecycle.Lifecycle, "__init__", refused)
    sdk.init(
        "rk-synthetic",
        endpoint="http://127.0.0.1:1",
        api_url="http://127.0.0.1:2",
        service_name="acme-api",
        environment="production",
        auto_instrument=False,
    )
    owner = sdk._observation_runtime
    assert owner is not None and owner.lifecycle is not None and owner.lifecycle.reason
    assert owner._installer is None
    ObservationRuntime._report_watching(owner)
    ObservationRuntime._report_slow_retries(owner)
    owner.tick()
    owner.client._current = configuration([compiled(pair("_not_loaded", "run"))])
    assert not ObservationRuntime._reconcile_due(owner, owner.client.current)
    owner.tick()


def other_pair(module, symbol):
    """The same target, a different definition (a different event name)."""
    source = pair(module, symbol)
    source["on"][0]["emit"]["event"]["name"] = "fleet.returned.v2"
    return source


def test_a_revert_after_a_failed_slice_is_published_again(
    sdk, app, monkeypatch
):
    owner = start(sdk)
    a = compiled(pair(app.__name__, "run"))
    b = compiled(other_pair(app.__name__, "run"))
    rev1 = configuration([a], revision=1)
    owner.client._current = rev1
    owner.tick()
    assert app.run(1) == 1
    admitted = owner.lifecycle.drain()["admitted"]
    assert admitted == 1

    # Revision 2 changes the definition; its activation is refused once.
    activate = owner.lifecycle.activate
    monkeypatch.setattr(owner.lifecycle, "activate", lambda prepared: False)
    rev2 = configuration([b], revision=2, current=rev1)
    owner.client._current = rev2
    with pytest.raises(RuntimeError, match="native installation refused"):
        owner.tick()
    monkeypatch.setattr(owner.lifecycle, "activate", activate)

    # Revision 3 reverts to revision 1's record.
    rev3 = configuration([a], revision=3, current=rev2)
    owner.client._current = rev3
    for _ in range(3):
        owner.tick()
    before = owner.lifecycle.drain()["admitted"]
    assert app.run(2) == 2
    after = owner.lifecycle.drain()["admitted"]
    assert after - before == 1


def test_a_removal_is_published_before_an_interrupted_proof_is_raised(sdk, fleet, monkeypatch):
    """A proof that raises what isn't an `Exception` (here `KeyboardInterrupt`) stops the pass,
    but what selection finished before it still goes out: the removed Observation stops
    capturing, and the interrupted one stays owed."""
    from struct_sdk_native import source_proof

    module = fleet(1)
    owner = start(sdk)
    first = fleet_configuration(1)
    owner.client._current = first
    owner.tick()
    before = owner.lifecycle.drain()["admitted"]
    module.run0(1)
    assert owner.lifecycle.drain()["admitted"] == before + 1

    def interrupted(*_):
        raise KeyboardInterrupt

    monkeypatch.setattr(source_proof, "prove_target", interrupted)
    # `work0` is gone; `next0`, an interior point, needs a proof.
    owner.client._current = fleet_configuration(
        1, revision=2, current=first, prefix="next", make=location
    )
    with pytest.raises(KeyboardInterrupt):
        owner.tick()
    before = owner.lifecycle.drain()["admitted"]
    module.run0(1)
    assert owner.lifecycle.drain()["admitted"] == before
    assert owner._installer.owed() == ["next0"] and owner._settled is None


def test_a_persistently_transient_selection_follows_discoverys_backoff(
    sdk, fleet, monkeypatch, proofs_fail
):
    """Discovery backs off a selection that keeps failing transiently; the controller must too."""
    fleet(1)
    owner = start(sdk)
    owner.client._current = fleet_configuration(1, make=location)
    owner.tick()
    assert owner._installer.owed() == ["work0"]
    counts = watch(monkeypatch, owner)
    for _ in range(40):
        owner.tick()
    # QUICK_TRANSIENT_RETRIES=3, then backoff 2,4,8,16,32 passes: about 8 passes in 40 ticks.
    assert 3 <= counts["reconcile"] <= 12


def test_transient_selections_of_many_observations_count_once_a_pass(
    sdk, fleet, monkeypatch, proofs_fail
):
    """The retry schedule counts passes: four observations failing transiently in one pass are
    one retry, so the quick retries aren't spent in a single pass."""
    fleet(4)
    owner = start(sdk)
    owner.client._current = fleet_configuration(4, make=location)
    owner.tick()
    counts = watch(monkeypatch, owner)
    owner.tick()
    # Two passes, two retries: still quick, so the next tick reconciles too. Counted per
    # Observation, four in a pass would already be slow.
    assert counts["reconcile"] == 1
    assert not owner._installer.retrying_slowly
    owner.tick()
    owner.tick()
    assert counts["reconcile"] == 3
    assert owner._installer.retrying_slowly


def test_a_revert_without_a_failure_dispatches(sdk, app):
    owner = start(sdk)
    a = compiled(pair(app.__name__, "run"))
    b = compiled(other_pair(app.__name__, "run"))
    rev1 = configuration([a], revision=1)
    owner.client._current = rev1
    owner.tick()
    rev2 = configuration([b], revision=2, current=rev1)
    owner.client._current = rev2
    owner.tick()
    rev3 = configuration([a], revision=3, current=rev2)
    owner.client._current = rev3
    owner.tick()
    before = owner.lifecycle.drain()["admitted"]
    assert app.run(2) == 2
    assert owner.lifecycle.drain()["admitted"] - before == 1


@pytest.mark.parametrize("unseen", ["closed watch", "blind watch"])
def test_a_slice_refused_for_an_unreported_code_change_looks_again_next_pass(sdk, app, unseen):
    owner = start(sdk)
    a = compiled(pair(app.__name__, "run"))
    b = compiled(other_pair(app.__name__, "run"))
    rev1 = configuration([a], revision=1)
    owner.client._current = rev1
    owner.tick()
    from struct_sdk_native import _native

    if unseen == "closed watch":
        # Nothing is watched any more, so nothing reports a change: a pass looks only at what
        # it is owed. Runs with the published module.
        _native.close_watch(owner._watch_owner)
        lose = None
    else:
        # Every look for changes says one may have been missed (as with full watcher slots), so
        # only sweeps from `Installer.changed` find changes.
        lose = getattr(_native, "_watch_inject_loss", None)
        if lose is None:
            pytest.skip("needs the compiled module built with the adapter-test-surface feature")

    def tick():
        if lose is not None:
            lose()
        owner.tick()

    tick()  # settles again with the watch that sees nothing
    # The function is rebuilt (same source, new code object) and nothing reports it; in the
    # same interval the Observation's record changes.
    namespace = {}
    exec(compile("def run(value, body=None):\n    if body is not None:\n        body()\n    return value\n",  # noqa: S102
                 "/app/observation_sample.py", "exec"), namespace)
    app.run.__code__ = namespace["run"].__code__
    owner.client._current = configuration([b], revision=2, current=rev1)
    errors = 0
    for _ in range(20):
        try:
            tick()
        except RuntimeError:
            errors += 1
    before = owner.lifecycle.drain()["admitted"]
    app.run(3)
    admitted = owner.lifecycle.drain()["admitted"] - before
    assert errors < 3 and admitted == 1


@pytest.mark.parametrize("failed_first", [True, False])
def test_disabling_withdraws_what_native_holds_even_after_a_failed_activation(
    sdk, app, monkeypatch, failed_first
):
    """A failed activation leaves native holding the last good binding while this side counts
    nothing installed; disabling the Observation must still withdraw and unhook it."""
    owner = start(sdk)
    a = compiled(pair(app.__name__, "run"))
    b = compiled(other_pair(app.__name__, "run"))
    config = configuration([a], revision=1)
    owner.client._current = config
    owner.tick()
    tool = owner.lifecycle._installation.tool_id
    assert sys.monitoring.get_local_events(tool, app.run.__code__) != 0
    if failed_first:
        activate = owner.lifecycle.activate
        monkeypatch.setattr(owner.lifecycle, "activate", lambda prepared: False)
        config = configuration([b], revision=2, current=config)
        owner.client._current = config
        with pytest.raises(RuntimeError, match="native installation refused"):
            owner.tick()
        monkeypatch.setattr(owner.lifecycle, "activate", activate)
    owner.client._current = configuration(
        [b if failed_first else a], revision=3, enabled=False, current=config
    )
    for _ in range(3):
        owner.tick()
    owner.lifecycle.drain()
    assert sys.monitoring.get_local_events(tool, app.run.__code__) == 0
    assert owner._installer.held() == []


def unreadable(config):
    """``config`` with the ``work`` record's incarnation a lone surrogate: Python's JSON reads
    it, native's doesn't."""
    raw = config.observations["work"]
    for old in (b'"incarnation":"inc"', b'"incarnation": "inc"'):
        raw = raw.replace(old, old.replace(b'"inc"', b'"\\ud800"'))
    assert raw != config.observations["work"]
    config.observations["work"] = raw
    return config


@pytest.mark.parametrize("then", ["readable", "removed"])
def test_a_record_native_cannot_read_is_withdrawn_and_reported(sdk, app, then, monkeypatch):
    """An installed Observation whose record becomes unreadable stops capturing and is reported
    `invalid_record`; the pass still settles. A readable record recovers the report and
    captures again; a removal retires it as stopped, never as recovered."""
    artifact = compiled(pair(app.__name__, "run"))
    owner = start(sdk)
    calls = []
    report, recover = owner.health.report, owner.health.recover

    def reporting(key, **kwargs):
        calls.append((key, kwargs.get("code")))
        report(key, **kwargs)

    def recovering(key):
        calls.append((key, "recovered"))
        recover(key)

    monkeypatch.setattr(owner.health, "report", reporting)
    monkeypatch.setattr(owner.health, "recover", recovering)
    first = configuration([artifact])
    owner.client._current = first
    owner.tick()
    app.run(0)
    assert owner.lifecycle.drain()["admitted"] == 1
    second = unreadable(configuration([artifact], revision=2, current=first))
    owner.client._current = second
    owner.tick()
    entry = owner.health._entries["observation:work"].condition
    assert (entry.code, entry.cleared) == ("invalid_record", False)
    assert owner._installer.owed() == [] and owner._settled is not None
    app.run(1)
    assert owner.lifecycle.drain()["admitted"] == 1
    # The same unreadable record in the next revision: still reported, never retired between.
    calls.clear()
    second = unreadable(configuration([artifact], revision=3, current=second))
    owner.client._current = second
    owner.tick()
    assert [c for c in calls if c[0] == "observation:work"] == [("observation:work", "invalid_record")]
    calls.clear()
    if then == "readable":
        owner.client._current = configuration([artifact], revision=4, current=second)
        owner.tick()
        assert [c for c in calls if c[0] == "observation:work"] == [("observation:work", "recovered")]
        app.run(2)
        assert owner.lifecycle.drain()["admitted"] == 2
    else:
        third = configuration([], revision=4, current=second, memberships=[])
        del third.observations["work"]
        owner.client._current = third
        owner.tick()
        assert [c for c in calls if c[0] == "observation:work"] == [("observation:work", "stopped")]
        assert owner._installer.conditions_of("work") == []


def test_a_definition_native_refuses_to_lower_is_reported_as_the_plan_and_not_pending(sdk, app):
    """A refused definition still names its target, so discovery looks at it and the failure
    reported is the plan's (`invalid_plan`), not a missing import."""
    owner = start(sdk)
    artifact = dict(compiled(pair(app.__name__, "run")), content_digest="sha256:" + "0" * 64)
    owner.client._current = configuration([artifact])
    owner.tick()
    entries = {k: e.condition.code for k, e in owner.health._entries.items()}
    assert entries.get("binding:work:baseline") == "invalid_plan"
    # Discovery looked at it: indexed from the definition, though its plan was refused.
    assert owner._installer.targets_looked == 1


@pytest.fixture
def health_sink():
    """A health reporter whose records land in memory."""
    from struct_sdk._observations.health import ObservationHealth

    from ._health_records import RecordingSink

    sink = RecordingSink()
    reporter = ObservationHealth(clock=lambda: 0.0)
    reporter.attach(sink)
    yield reporter, sink
    reporter.shutdown()


@pytest.mark.parametrize("retirement", ["disabled", "expired", "removed"])
def test_reconciliation_retires_binding_without_recovery(health_sink, retirement):
    """Native operations are controlled; real reconciliation must not claim repair."""
    import json
    from types import SimpleNamespace
    from unittest.mock import MagicMock

    from struct_sdk import core
    from struct_sdk._observations.config import ConfigScope, Overlay, ReceivedConfig
    from struct_sdk._observations.runtime import ObservationRuntime

    from struct_sdk_native._native import Installer

    reporter, sink = health_sink
    owner = ObservationRuntime(core.StructSDK())
    owner.health = reporter
    owner.lifecycle = MagicMock()
    owner.lifecycle.reason = None
    owner.lifecycle.drain.return_value = {"generation": 1}
    owner.lifecycle.request_time_ns.return_value = None
    owner._installer = Installer()
    owner.client = SimpleNamespace(clock=lambda: 10.0)
    overlay = "temporary" if retirement == "expired" else None
    condition = "binding:work:" + (overlay or "baseline")
    scope = ConfigScope("t", "s", "e", "inc")

    def offered(revision, *, enabled=True, present=True, deadline=None):
        record = {"incarnation": "inc", "stopSerial": 1, "enabled": enabled,
                  "memberships": [{"token": "t", "definitionId": "d", "owner": {"overlayId": overlay}}]}
        overlays = {"temporary": Overlay("temporary", 1, "", 1, deadline, 0)} if overlay else {}
        records = {"work": json.dumps(record).encode()} if present else {}
        return ReceivedConfig(scope, revision, f"a{revision}", {}, records, overlays, {})

    # A first pass reports the binding failing: its definition isn't offered.
    owner._reconcile(offered(1, deadline=20.0))
    reporter.collect()
    assert condition in reporter._entries
    owner._reconcile(
        offered(
            2,
            enabled=retirement != "disabled",
            present=retirement != "removed",
            deadline=0.0,
        )
    )
    reporter.collect()
    from ._health_records import records

    emitted = [r.attributes for r in records(sink) if r.attributes["struct.observations.condition_key"] == condition]
    reasons = [r["struct.observations.reason"] for r in emitted]
    # Reported failing, then retired: never a recovery between.
    assert len(reasons) == 2 and reasons[1] == "stopped" and "recovered" not in reasons
    # The retirement names the Observation it is about, as the report did.
    assert [r["struct.observations.observation_id"] for r in emitted] == ["work", "work"]
    assert emitted[1]["struct.observations.process_sequence"] > emitted[0]["struct.observations.process_sequence"]
    assert condition not in reporter._entries
    assert owner._installer.conditions_of("work") == []


def _counted_ticks(monkeypatch, result=None):
    """Patch the controller's pass to record what each said (with `result`, it only says that)."""
    from struct_sdk._observations import runtime

    said: list[bool] = []
    real = runtime.ObservationRuntime.tick

    def tick(self):
        answer = result if result is not None else real(self)
        said.append(answer)
        return answer

    monkeypatch.setattr(runtime.ObservationRuntime, "tick", tick)
    return said


class _Wake:
    """Stands in for the controller's wake event: each wait is recorded, then held until the test
    lets it go, so exactly what ran between two waits can be counted, with no clock."""

    def __init__(self):
        from threading import Semaphore

        self.timeouts: list[float | None] = []
        self.waiting = Semaphore(0)
        self.go = Event()

    def wait(self, timeout=None):
        self.timeouts.append(timeout)
        self.waiting.release()
        self.go.wait(10)
        self.go.clear()
        return True

    def clear(self):
        pass

    def set(self):
        self.go.set()

    def next_wait(self):
        assert self.waiting.acquire(timeout=10), "the controller never waited"


def _controller(owner, wake):
    """Start the controller thread, as `ObservationRuntime.start` does (the fixture stubs it)."""
    import weakref

    owner._thread = Thread(
        target=ObservationRuntime._run,
        args=(weakref.proxy(owner), owner._stop, wake, owner.pid),
        daemon=True,
    )
    owner._thread.start()
    return owner


def _stop_controller(owner, wake):
    owner._stop.set()
    wake.set()
    owner._thread.join(10)
    assert not owner._thread.is_alive()


def test_a_new_configuration_wakes_the_controller_before_its_tick(sdk, monkeypatch):
    owner = start(sdk)
    # The configuration client's change hook sets the controller's wake event...
    owner._wake.clear()
    owner.client._changed()
    assert owner._wake.is_set()
    # ...and the controller passes each time its wait on that event returns: a pass, then a wait
    # (with the one-second tick as its timeout), and the next pass only once the wait returns.
    said = _counted_ticks(monkeypatch)
    wake = _Wake()
    _controller(owner, wake)
    wake.next_wait()
    assert said == [False]
    wake.set()
    wake.next_wait()
    assert said == [False, False]
    assert wake.timeouts == [1.0, 1.0]
    _stop_controller(owner, wake)


def test_a_pass_that_leaves_work_is_followed_at_once_a_few_times(sdk, monkeypatch):
    from struct_sdk._observations import runtime

    said = _counted_ticks(monkeypatch, result=True)
    wake = _Wake()
    owner = _controller(start(sdk), wake)
    wake.next_wait()
    # The first pass and the quick ones ran with no wait between them; then it waits.
    assert len(said) == 1 + runtime._QUICK_PASSES
    wake.set()
    wake.next_wait()
    assert len(said) == 2 * (1 + runtime._QUICK_PASSES)
    _stop_controller(owner, wake)


def test_a_pass_says_whether_it_left_targets_unreached(sdk, app):
    owner = start(sdk)

    class Unreached:
        def __init__(self, inner):
            self._inner = inner

        def __getattr__(self, name):
            return getattr(self._inner, name)

        unreached = True

    assert owner.tick() is False
    owner._installer = Unreached(owner._installer)
    assert owner.tick() is True


def test_a_broken_capture_policy_route_is_reported_by_the_tick_and_recovered_by_a_later_one(
    sdk, fleet
):
    """Through the real controller pass: a change the proof cannot accept (a replaced
    `get_current` code) leaves no proof standing, so the tick reports `capture_policy`
    (`incompatible`, `policy_unproven`); once restored, a later tick proves again and reports it
    recovered."""
    from opentelemetry import context
    from struct_sdk_native._native import policy_counts

    fleet(1)
    from ._health_records import records

    owner = start(sdk)
    health = record_health(owner)
    owner.client._current = fleet_configuration(1)
    owner.tick()

    def reported():
        return [
            (
                record.attributes["struct.observations.reason"],
                record.attributes["struct.observations.code"],
            )
            for record in records(health)
            if record.attributes["struct.observations.condition_key"] == "capture_policy"
        ]

    assert reported() == []
    function = context.get_current
    original = function.__code__
    # Still answers the current context, but not with the code the proof accepts.
    module = compile(
        "def get_current():\n"
        "    return _RUNTIME_CONTEXT.get_current() or _RUNTIME_CONTEXT.get_current()\n",
        "<changed get_current>",
        "exec",
    )
    function.__code__ = next(c for c in module.co_consts if isinstance(c, types.CodeType))
    try:
        owner.tick()
        assert reported() == [("incompatible", "policy_unproven")]
    finally:
        function.__code__ = original
    # Restored, the old plan would stand again with no proof: end it, so a later tick must prove.
    original_get_value = context.get_value
    context.get_value = lambda key, context=None: None
    context.get_value = original_get_value
    arms = policy_counts()["arms"]
    for _ in range(3):  # a failed proof is retried after two calls; each pass makes two
        owner.tick()
    assert policy_counts()["arms"] > arms
    assert reported() == [("incompatible", "policy_unproven"), ("recovered", "policy_unproven")]
