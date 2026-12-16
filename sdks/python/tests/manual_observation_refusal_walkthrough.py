"""Manual walkthrough: refused interior rewrites and whole-slice backoff on the real controller.

Not collected by default (no `test_` prefix). Run it against built wheels, not the source tree:

    python -m pytest -s -q tests/manual_observation_refusal_walkthrough.py

Unlike the unit suite, the SDK's own controller thread runs the passes at its real cadence (one a
second, more at once while a pass leaves work); polling and auto-instrumentation are stubbed, and
the walkthrough sets the configuration the poller would have received. Rejections are simulated at the boundary
named in each case; everything else is the SDK's and native's real path. Every observation of
controller state is taken under the controller's own pass lock.
"""

import sys
import threading
import time
import types
from collections import Counter

import pytest
from struct_sdk import core
from struct_sdk._observations.poller import ObservationConfigClient

from .test_observation_init_native import configuration
from .test_observation_outputs_native import app as app
from .test_observation_tick_native import compiled, handled, pair

COUNT = 130  # More than one slice (128).
MODULE = "_observation_refusal_walkthrough"


def log(message):
    print(f"[{time.monotonic():10.3f}] {message}", flush=True)


@pytest.fixture
def live():
    """A public `init()` whose Observation controller thread really runs; nothing polls."""
    original = core.StructSDK._auto_instrument, ObservationConfigClient.start
    core.StructSDK._auto_instrument = lambda *a: None
    ObservationConfigClient.start = lambda self: None
    instance = core.StructSDK()
    instance.init(
        "rk-synthetic",
        endpoint="http://127.0.0.1:1",
        api_url="http://127.0.0.1:2",
        service_name="acme-api",
        environment="production",
        auto_instrument=False,
    )
    owner = instance._observation_runtime
    assert owner is not None and owner.lifecycle is not None and owner._thread.is_alive()
    yield owner
    instance.shutdown()
    core.StructSDK._auto_instrument, ObservationConfigClient.start = original


def state(owner):
    """What the controller holds, read under its pass lock."""
    with owner._passing:
        return {
            "bindings": len(owner._bindings),
            "owed": len(owner._installer.owed()),
            "refusals": owner._installer.refusals(),
            "health": {k: (e.condition.code, e.condition.cleared, e.condition.ids)
                       for k, e in owner.health._entries.items()},
            "admitted": owner._native_events.native.stats()["admitted"],
            "layouts": owner._native_events.native.layouts(),
            "settled": owner._settled is not None,
        }


def wait(owner, check, what, timeout=30.0):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        now = state(owner)
        if check(now):
            log(f"{what}: bindings={now['bindings']} owed={now['owed']} admitted={now['admitted']}")
            return now
        time.sleep(0.1)
    raise AssertionError(f"timed out waiting for {what}: {state(owner)}")


@pytest.fixture
def fleet(tmp_path):
    source = "".join(
        f"def run{i}(error):\n    try:\n        raise error\n    except ValueError:\n"
        f"        return {i}\n\n\n"
        for i in range(COUNT)
    )
    path = tmp_path / "walkthrough_fleet.py"
    path.write_text(source)
    module = types.ModuleType(MODULE)
    exec(compile(source, str(path), "exec", dont_inherit=True), module.__dict__)  # noqa: S102
    sys.modules[MODULE] = module
    yield module
    sys.modules.pop(MODULE, None)


def reject(boundary, refused, monkeypatch):
    """Simulates the rejection of the code objects in ``refused`` at ``boundary``;
    counts every assembly by function name."""
    from struct_sdk_native import _native, rewriter
    from struct_sdk_native.source_proof import Refusal

    assembled: Counter = Counter()
    insert, prove, register = rewriter.insert, rewriter.prove, _native.register_rewrite

    def counted_insert(original, points, callback):
        assembled[original.co_name] += 1
        if boundary == "assembly" and any(original is code for code in refused):
            raise Refusal("source_unverifiable")
        return insert(original, points, callback)

    def checked_prove(original, at):
        if boundary == "proof" and any(original is code for code in refused):
            raise Refusal("limit_exceeded")
        return prove(original, at)

    def checked_register(original, rewritten, charge, budget):
        if boundary == "registration" and any(original is code for code in refused):
            raise ValueError("capacity_rejected")  # As native refuses: a plain ValueError.
        return register(original, rewritten, charge, budget)

    monkeypatch.setattr(rewriter, "insert", counted_insert)
    monkeypatch.setattr(rewriter, "prove", checked_prove)
    monkeypatch.setattr(_native, "register_rewrite", checked_register)
    return assembled


REASON = {"assembly": "source_unverifiable", "proof": "limit_exceeded",
          "registration": "capacity_rejected"}


@pytest.mark.parametrize("boundary", ["assembly", "proof", "registration"])
def test_refused_rewrites_within_and_across_slices(live, app, fleet, monkeypatch, boundary):
    owner = live
    log(f"native module {sys.modules['struct_sdk_native._native'].__file__}")
    base = configuration([compiled(pair(app.__name__, "run"))], separate=True)
    owner.client._current = base
    wait(owner, lambda s: s["bindings"] == 1 and s["settled"], "established scope")
    baseline_layouts = state(owner)["layouts"]
    originals = [getattr(fleet, f"run{i}").__code__ for i in range(COUNT)]
    # run0 is in the first slice beside 127 healthy targets; run129 is in the second.
    # By identity: code objects compare equal by content, and a replacement must not match.
    refused = [originals[0], originals[COUNT - 1]]
    assembled = reject(boundary, refused, monkeypatch)
    artifacts = [compiled(handled(MODULE, f"run{i}")) for i in range(COUNT)]
    config = configuration(
        [compiled(pair(app.__name__, "run")), *artifacts], revision=2, current=base, separate=True
    )

    stop = threading.Event()
    calls = Counter()

    def traffic():
        while not stop.is_set():
            for i in (0, 1, 64, 128, COUNT - 1):
                getattr(fleet, f"run{i}")(ValueError("walkthrough"))
                calls[i] += 1
            time.sleep(0.001)

    caller = threading.Thread(target=traffic, daemon=True)
    caller.start()
    try:
        started = time.monotonic()
        owner.client._current = config
        settled = wait(owner, lambda s: s["bindings"] == COUNT - 1 and s["settled"],
                       f"{boundary}: healthy installed, refused left out")
        log(f"{boundary}: settled {time.monotonic() - started:.2f} s after the configuration")
        refused_keys = {f"binding:work-{artifacts[i]['definition_id']}:baseline" for i in (0, COUNT - 1)}
        failing = {k for k, (code, cleared, _) in settled["health"].items()
                   if not cleared and k.startswith("binding:")}
        assert failing == refused_keys, failing
        assert {settled["health"][k][0] for k in refused_keys} == {REASON[boundary]}
        assert "installation" not in settled["health"]
        for i in range(1, COUNT - 1):
            assert getattr(fleet, f"run{i}").__code__ is not originals[i]
        assert fleet.run0.__code__ is originals[0]
        assert fleet.run129.__code__ is originals[COUNT - 1]
        # Healthy captures keep arriving while the refused functions run uncaptured.
        before = state(owner)["admitted"]
        time.sleep(2.0)
        after = state(owner)
        log(f"{boundary}: admitted +{after['admitted'] - before} in 2 s of traffic; calls {dict(calls)}")
        assert after["admitted"] > before
        # Repeated passes don't assemble the refused functions again.
        counted = dict(assembled)
        time.sleep(5.0)
        assert dict(assembled) == counted, (counted, dict(assembled))
        log(f"{boundary}: assemblies of run0={assembled['run0']} run129={assembled['run129']} after 5 more s")

        # New code at run0 is tried again (here it isn't rejected) and installs.
        fleet.run0.__code__ = originals[0].replace()
        wait(owner, lambda s: s["bindings"] == COUNT and s["settled"], f"{boundary}: run0 replaced")
        assert sorted(k for k, (_, c, _) in state(owner)["health"].items()
                      if k.startswith("binding:") and not c) == sorted(refused_keys - {
                          f"binding:work-{artifacts[0]['definition_id']}:baseline"})
        # Whatever rejected run129 has passed; a configuration changing only another
        # Observation tries it again.
        refused.clear()
        renamed = compiled(handled(MODULE, "run1", name="walkthrough.renamed"))
        config3 = configuration(
            [compiled(pair(app.__name__, "run")), artifacts[0], renamed, *artifacts[2:]],
            revision=3, current=config, separate=True,
        )
        owner.client._current = config3
        done = wait(owner, lambda s: s["bindings"] == COUNT + 1 and s["settled"]
                    and not [k for k, (_, c, _) in s["health"].items()
                             if k.startswith("binding:") and not c],
                    f"{boundary}: run129 retried by a new configuration")
        assert fleet.run129.__code__ is not originals[COUNT - 1]
        assert done["refusals"] == []
    finally:
        stop.set()
        caller.join(5)

    # Withdraw everything: bindings and registrations return to the baseline.
    owner.client._current = configuration(
        [compiled(pair(app.__name__, "run")), artifacts[0], renamed, *artifacts[2:]],
        revision=4, current=config3, separate=True, enabled=False,
    )
    final = wait(owner, lambda s: s["bindings"] == 0 and s["settled"], f"{boundary}: withdrawn")
    log(f"{boundary}: layouts {final['layouts']} (baseline before the fleet {baseline_layouts})")
    assert final["layouts"] <= baseline_layouts


def test_configuration_before_the_refused_withdrawal(live, fleet, monkeypatch):
    """Healthy A on `run1` is installed; B on `run0` is added and refused. The configuration that
    removes A and keeps B is set inside B's refused activation, so it is the next pass's, before
    B's refused point is withdrawn. Reconciliation settles: A is removed, only B reports."""
    owner = live
    refused = [fleet.run0.__code__]
    reject("assembly", refused, monkeypatch)
    a = compiled(handled(MODULE, "run1"))
    b = compiled(handled(MODULE, "run0"))
    first = configuration([a], separate=True)
    owner.client._current = first
    wait(owner, lambda s: s["bindings"] == 1 and s["settled"], "A installed")
    second = configuration([a, b], separate=True, revision=2, current=first)
    third = configuration([b], separate=True, revision=3, current=second)
    activate = owner.lifecycle.activate
    switched = []

    def activate_then_switch(prepared):
        result = activate(prepared)
        if not result and owner.lifecycle.refused_targets and not switched:
            switched.append(time.monotonic())
            owner.client._current = third  # Read by the next pass, before B's withdrawal.
            log("B refused; the configuration removing A is set before the next pass")
        return result

    monkeypatch.setattr(owner.lifecycle, "activate", activate_then_switch)
    owner.client._current = second
    key = f"binding:work-{b['definition_id']}:baseline"
    done = wait(owner, lambda s: switched and s["bindings"] == 0 and s["settled"] and s["owed"] == 0
                and key in s["health"], "settled after A's removal")
    failing = sorted(k for k, (_, c, _) in done["health"].items() if not c and k.startswith(("binding:", "installation")))
    assert failing == [key], failing
    with owner._passing:
        assert owner._installer.held() == []
    log(f"held nothing; failing conditions {failing}")


def test_refused_membership_beside_a_healthy_one(live, fleet, monkeypatch):
    """One Observation with a live overlay on `run1` ahead of a refused baseline on `run0` (it
    captures through its first eligible membership), beside a healthy Observation on `run2`,
    under traffic."""
    owner = live
    owner.client.clock = lambda: 0.0
    refused = [fleet.run0.__code__]
    assembled = reject("assembly", refused, monkeypatch)
    base = compiled(handled(MODULE, "run0"))
    lay = compiled(handled(MODULE, "run1", name="walkthrough.overlay"))
    other = compiled(handled(MODULE, "run2", name="walkthrough.other"))

    def member(artifact, owner_):
        return {"definitionId": artifact["definition_id"], "token": "member-" + artifact["definition_id"],
                "owner": owner_, "retirementGeneration": 0}

    groups = [("work", [member(lay, {"kind": "overlay", "overlayId": "temporary"}),
                        member(base, {"kind": "baseline"})]),
              ("other", [member(other, {"kind": "baseline"})])]
    overlay = {"kind": "overlay", "overlayId": "temporary", "revision": 1,
               "expiresAt": "2026-11-05T06:45:00Z", "expiryGeneration": 1}
    baseline_layouts = state(owner)["layouts"]
    stop = threading.Event()

    def traffic():
        while not stop.is_set():
            for i in (0, 1, 2):
                getattr(fleet, f"run{i}")(ValueError("walkthrough"))
            time.sleep(0.001)

    caller = threading.Thread(target=traffic, daemon=True)
    caller.start()
    try:
        config = configuration([base, lay, other], groups=groups, overlays=[overlay])
        owner.client._current = config
        now = wait(owner, lambda s: s["bindings"] == 2 and s["settled"] and s["owed"] == 0,
                   "overlay and other installed, baseline refused")
        failing = sorted(k for k, (_, c, _) in now["health"].items() if not c and k.startswith("binding:"))
        assert failing == ["binding:work:baseline"], failing
        assert now["health"]["binding:work:baseline"][0] == "source_unverifiable"
        counted = assembled["run0"]
        time.sleep(5.0)
        assert assembled["run0"] == counted == 1
        log(f"run0 assembled {assembled['run0']} time(s) after 5 more s")
    finally:
        stop.set()
        caller.join(5)

    def captures(i, calls=100):
        """Events admitted for ``calls`` calls of `run{i}`, with no other traffic."""
        with owner._passing:
            before = owner._native_events.native.stats()["admitted"]
            for _ in range(calls):
                getattr(fleet, f"run{i}")(ValueError("walkthrough"))
            return owner._native_events.native.stats()["admitted"] - before

    measured = [captures(i) for i in (0, 1, 2)]
    log(f"captures per 100 calls of run0, run1, run2 with the baseline refused: {measured}")
    assert measured == [0, 100, 100]
    fleet.run0.__code__ = fleet.run0.__code__.replace()
    wait(owner, lambda s: s["bindings"] == 3 and s["settled"] and "binding:work:baseline" not in s["health"],
         "baseline installed after run0's code was replaced")
    measured = [captures(i) for i in (0, 1, 2)]
    log(f"captures per 100 calls after the replacement (the overlay still first): {measured}")
    assert measured == [0, 100, 100]
    owner.client.clock = lambda: 1e12  # The overlay's deadline passes.
    wait(owner, lambda s: s["bindings"] == 2 and s["settled"], "overlay ended")
    measured = [captures(i) for i in (0, 1, 2)]
    log(f"captures per 100 calls after the overlay ended: {measured}")
    assert measured == [100, 0, 100]
    owner.client._current = configuration(
        [base, lay, other], groups=groups, overlays=[overlay], revision=2, current=config, enabled=False
    )
    final = wait(owner, lambda s: s["bindings"] == 0 and s["settled"], "withdrawn")
    log(f"layouts {final['layouts']} (baseline {baseline_layouts})")
    assert final["layouts"] == baseline_layouts


def test_whole_slice_failure_backs_off_and_keeps_its_condition(live, fleet, monkeypatch):
    """A host audit hook refuses every assignment of `run5`'s code: the slice fails as a whole on
    every attempt. Attempts are timed, the condition is read between them, then the hook stops
    and the next attempt recovers it."""
    owner = live
    rejecting = [True]
    attempts = []
    activate = owner.lifecycle.activate
    target = fleet.run5

    def audit(event, args):
        if rejecting[0] and event == "object.__setattr__" and args[:2] == (target, "__code__"):
            raise RuntimeError("host audit hook refused")

    sys.addaudithook(audit)

    def timed(prepared):
        attempts.append(time.monotonic())
        result = activate(prepared)
        log(f"activation attempt {len(attempts)}: {result} reason={owner.lifecycle.reason}")
        return result

    monkeypatch.setattr(owner.lifecycle, "activate", timed)
    try:
        owner.client._current = configuration([compiled(handled(MODULE, "run5"))], separate=True)
        deadline = time.monotonic() + 150
        readings = 0
        while len(attempts) < 8 and time.monotonic() < deadline:
            time.sleep(0.5)
            entry = state(owner)["health"].get("installation")
            if attempts:
                readings += 1
                # Failing with its code and the slice's Observation, never read as recovered.
                assert entry is not None and not entry[1] and entry[0] == "install_failed", entry
                assert len(entry[2]) == 1 and entry[2][0].startswith("work-"), entry
        gaps = [round(b - a, 1) for a, b in zip(attempts, attempts[1:])]
        log(f"gaps between attempts: {gaps}; condition read {readings} times, never cleared")
        # The first retry is the next tick's (about 1 s); then 2, 4, 8, 16, 32 s and the 60 s
        # cap, each taken at the controller's next tick after the delay.
        expected = [1, 2, 4, 8, 16, 32, 60]
        assert len(gaps) == 7, gaps
        assert all(e - 0.2 <= g <= e + 1.3 for g, e in zip(gaps, expected)), gaps
        assert target(ValueError("walkthrough")) == 5
    finally:
        rejecting[0] = False
    # The next attempt, at most a minute later, gets through and recovers the condition.
    wait(owner, lambda s: s["bindings"] == 1 and "installation" not in s["health"],
         "recovered after the hook stopped", timeout=75)
    log(f"attempts in all: {len(attempts)}")
