"""The native install state the SDK's controller drives (`Installer`): records and their diff,
the owed set, stop fences, and plans lowered for a whole pass in one call."""

import json
import os
import sys
import types

import pytest
from struct_sdk_native import sil

try:
    from struct_sdk_native._native import Installer
except ImportError:
    if os.environ.get("STRUCT_SDK_NATIVE_REQUIRE_COMPILED"):
        raise
    pytest.skip("needs the compiled module", allow_module_level=True)


@pytest.fixture
def app(monkeypatch):
    """A loaded module, so discovery finds its function."""
    module = types.ModuleType("_struct_installer_fixture")
    exec("def run(value):\n    return value\n", module.__dict__)  # noqa: S102
    monkeypatch.setitem(sys.modules, module.__name__, module)
    return module


def definition_record(app, symbol="run"):
    """A mixed event and metric definition remains selectable without a native event owner or
    encoding. A standalone event needs both."""
    source = {
        "target": {"module": app.__name__, "symbol": symbol},
        "at": {"event": "return"},
        "capture": {},
        "emit": {
            "event": {"name": "result"},
            "metrics": [{"name": "result.count", "type": "counter", "unit": "{call}", "value": 1}],
        },
    }
    artifact = json.loads(
        sil.compile_definition(json.dumps(source).encode()).new_artifact().artifact_json
    )
    return artifact, json.dumps({"kind": "definition", "artifact": artifact}).encode()


def prepare(installer):
    """A pass's `fence`, `prepare` and `refresh`, as the controller runs them: how many targets
    discovery looked at, which is every target the owed records index, each once."""
    installer.fence()
    installer.prepare()
    before = installer.targets_looked
    assert installer.refresh()
    return installer.targets_looked - before


def select(installer, *, live=(), fence=True):
    """A pass as the controller runs it (`fence` first, unless the test already did), ending in
    `select_owed`: its stops, health operations, expired memberships, and, from what it left for
    publication (`pending_changes`), the changes, how many lead as withdrawals and transient IDs;
    then what it raised."""
    if fence:
        installer.fence()
    installer.prepare()
    looked = installer.refresh()
    stops, health, expired, raised = installer.select_owed(
        live_owners=set(live),
        looked=looked,
        native_only=False,
        scope="scope",
    )
    changes, withdrawn, transient = installer.pending_changes()
    return stops, health, expired, changes, withdrawn, transient, raised


def health(result, identifier):
    """The health operations a pass made for one Observation: `(condition, phase, code)`."""
    return [(op[0], op[1], op[2]) for op in result[1] if op[0].split(":")[1] == identifier]


def record(*members, incarnation="i1", serial=0, enabled=True):
    return json.dumps(
        {
            "kind": "observation",
            "observationId": "unused",
            "incarnation": incarnation,
            "stopSerial": serial,
            "baselineRevision": 1,
            "enabled": enabled,
            "memberships": [
                {
                    "token": token,
                    "definitionId": definition,
                    "retirementGeneration": 0,
                    "owner": (
                        {"kind": "overlay", "overlayId": overlay}
                        if overlay
                        else {"kind": "baseline"}
                    ),
                }
                for token, definition, overlay in members
            ],
        }
    ).encode()


def test_a_record_is_owed_until_selected_from_and_owed_again_only_when_it_changes():
    installer = Installer()
    a, b = record(("t", "d", None)), record(("u", "d", None))
    installer.receive({"a": a, "b": b}, {})
    assert installer.owed() == ["a", "b"]
    # Neither definition is offered: each is selected from, with nothing to install, and
    # settled.
    select(installer)
    assert installer.owed() == []
    # The same bytes in a new object, as a new revision delivers them: nothing owed.
    installer.receive({"a": bytes(bytearray(a)), "b": bytes(bytearray(b))}, {})
    assert installer.owed() == []
    installer.receive({"a": a, "b": record(("u", "d", None), serial=1)}, {})
    assert installer.owed() == ["b"]
    # `a` is gone; it was selected, so a removal is owed.
    installer.settle(["b"])
    installer.receive({"b": record(("u", "d", None), serial=1)}, {})
    assert installer.owed() == ["b", "a"]
    # `a` was never held by native: withdrawn with nothing to send, and forgotten.
    _, _, _, changes, _, _, _ = select(installer)
    assert changes == []
    installer.receive({"b": record(("u", "d", None), serial=1)}, {})
    assert installer.owed() == []


def test_a_record_gone_before_it_was_ever_selected_owes_nothing_more():
    installer = Installer()
    installer.receive({"a": record()}, {})
    installer.settle(["a"])
    installer.receive({}, {})
    assert installer.owed() == []


def test_owe_keeps_first_order_and_reset_forgets_what_was_selected_seen_and_indexed():
    installer = Installer()
    installer.owe(["x", "y"])
    installer.owe(["y", "z", "x"])
    installer.settle(["y"])
    installer.owe(["y"])
    assert installer.owed() == ["x", "z", "y"]
    # One ID passed bare is refused, not split into characters.
    with pytest.raises(TypeError):
        installer.owe("xy")
    with pytest.raises(TypeError):
        installer.settle("x")
    assert installer.owed() == ["x", "z", "y"]
    installer.reset()
    installer.receive({"x": record(("t", "d", "o"))}, {})
    select(installer, live=["o"])
    installer.reset()
    assert installer.owed() == []
    # Nothing indexed: no overlay Observation to owe.
    installer.owe_overlays()
    assert installer.owed() == []
    # Nothing seen: a new scope's record with another incarnation sends no fence for the old.
    installer.receive({"x": record(("t", "d", "o"), incarnation="i9")}, {})
    assert installer.owed() == ["x"]
    assert installer.fence() == ([], [])


def test_prepare_lowers_every_owed_plan_and_reads_targets_even_from_a_refused_one(app):
    good, good_record = definition_record(app)
    corrupt = dict(good, content_digest="sha256:" + "0" * 64)
    corrupt_record = json.dumps({"kind": "definition", "artifact": corrupt}).encode()
    # Alone, the refused plan's target is still indexed, looked at and selected: the failure
    # reported is the plan's.
    alone = Installer()
    alone.receive({"bad": record(("t", "dc", None))}, {"dc": corrupt_record})
    assert prepare(alone) == 1
    alone.owe(["bad"])
    assert health(select(alone, fence=False), "bad") == [
        ("binding:bad:baseline", "binding", "invalid_plan")
    ]
    installer = Installer()
    installer.receive(
        {
            "good": record(("t", "dg", None)),
            "bad": record(("t", "dc", "overlay-1")),
            "junk": record(("t", "dj", None)),
            "odd": record(("t", "do", None)),
            "missing": record(("t", "nowhere", None)),
        },
        {"dg": good_record, "dc": corrupt_record, "dj": b"not json", "do": "not bytes"},
    )
    # `good` and `bad` index the same target; the rest name nothing readable, and a
    # definition that isn't `bytes` is refused, never raised.
    assert prepare(installer) == 1
    installer.owe(["good", "bad", "junk", "odd", "missing"])
    result = select(installer, live=["overlay-1"], fence=False)
    _, _, expired, changes, withdrawn, transient, raised = result
    assert (expired, withdrawn, transient, raised) == ([], 0, [], None)
    assert health(result, "bad") == [("binding:bad:overlay-1", "binding", "invalid_plan")]
    for identifier in ("junk", "odd", "missing"):
        assert health(result, identifier) == [
            (f"binding:{identifier}:baseline", "binding", "install_failed")
        ]
    # Only `good` has something to install: its plan, at the loaded target.
    [(identifier, selected, [item])] = changes
    request, owner, member, python_binding, found = item
    plan, code_generation, (observation, incarnation, serial, token, definition, overlay, enabled) = (
        request
    )
    assert (identifier, selected, incarnation, serial, owner) == ("good", True, "i1", 0, None)
    # The lifecycle request is ready to prepare: the owner as the monitor reads it.
    assert (observation, token, definition, overlay, enabled) == ("good", "t", "dg", None, True)
    assert code_generation is not None
    assert (member, python_binding) == (("t", "dg", None), True)
    # The target as plain values: the selected function's qualified name, file and first line.
    code = app.run.__code__
    assert found == ("run", code.co_filename, code.co_firstlineno)
    assert (plan.module, plan.symbol) == (app.__name__, "run")
    # Selected again, it gets the same plan, which native keeps with no Python object of its
    # own (inspection makes one). It never failed, so nothing is recovered: the health owner
    # hears nothing.
    installer.owe(["good"])
    again_result = select(installer)
    [(_, _, [again])] = again_result[3]
    assert (again[0][0].module, again[0][0].symbol) == (plan.module, plan.symbol)
    assert health(again_result, "good") == []
    # The same code, so the same code generation and target.
    assert (again[0][1], again[4]) == (code_generation, found)
    # Only `bad` has an overlay membership.
    installer.settle(installer.owed())
    installer.owe_overlays()
    assert installer.owed() == ["bad"]
    # A configuration that no longer names a definition forgets its plan.
    installer.receive({"good": record(("t", "dg", None))}, {})
    installer.owe(["good"])
    assert health(select(installer), "good") == [
        ("binding:good:baseline", "binding", "install_failed")
    ]


def node_record():
    """A definition compiled for Node: its module is a package's file, which Python can't import."""
    source = {
        "target": {"module": "@acme/agent/src/run.ts", "symbol": "run"},
        "at": {"event": "return"},
        "emit": {"metrics": [{"name": "result.count", "type": "counter", "unit": "{call}", "value": 1}]},
    }
    compiled = sil.compile_definition(json.dumps(source).encode(), runtime="node")
    artifact = json.loads(compiled.new_artifact().artifact_json)
    assert artifact["requirements"]["runtime"] == "node"
    return json.dumps({"kind": "definition", "artifact": artifact}).encode()


def test_a_definition_for_another_runtime_is_never_looked_up_and_is_refused_as_unsupported(app):
    """A Python process refuses a Node definition without indexing or
    resolving its target, and falls back to a Python version offered after it."""
    _, python_record = definition_record(app)
    installer = Installer()
    installer.receive(
        {
            "node": record(("t", "dn", None)),
            "fallback": record(("t1", "dn", None), ("t2", "dp", None)),
        },
        {"dn": node_record(), "dp": python_record},
    )
    # Only the Python target is indexed, so discovery looks at one target, not two.
    assert prepare(installer) == 1
    installer.owe(["node", "fallback"])
    result = select(installer, fence=False)
    assert result[-1] is None
    assert health(result, "node") == [
        ("binding:node:baseline", "binding", "unsupported_capability")
    ]
    assert health(result, "fallback") == []
    changes = {identifier: items for identifier, _, items in result[3]}
    assert "node" not in changes
    [item] = changes["fallback"]
    assert item[2] == ("t2", "dp", None)
    assert (item[0][0].module, item[0][0].symbol) == (app.__name__, "run")
    # Offered alone again, the Node definition still names no target to look at.
    again = Installer()
    again.receive({"node": record(("t", "dn", None))}, {"dn": node_record()})
    assert prepare(again) == 0


def test_a_standalone_event_with_no_native_event_owner_is_not_installed(app):
    """A definition that is exactly one event has one path, the native queue: with no native event
    owner it is not installed (no change, never bound in Python), and its condition says why."""
    source = {"target": {"module": app.__name__, "symbol": "run"}, "at": {"event": "return"},
              "capture": {}, "emit": {"event": {"name": "result"}}}
    artifact = json.loads(sil.compile_definition(json.dumps(source).encode()).new_artifact().artifact_json)
    installer = Installer()
    installer.receive({"lone": record(("t", "dl", None))},
                      {"dl": json.dumps({"kind": "definition", "artifact": artifact}).encode()})
    installer.owe(["lone"])
    result = select(installer)
    assert result[3] == []
    assert [(op[0], op[2], op[3]) for op in result[1] if op[0].split(":")[1] == "lone"] == [
        ("binding:lone:baseline", "events_unavailable", "incompatible")
    ]

def test_a_disabled_record_names_no_targets_and_leaves_the_overlay_index(app):
    _, good_record = definition_record(app)
    installer = Installer()
    installer.receive({"x": record(("t", "dg", "o"))}, {"dg": good_record})
    assert prepare(installer) == 1
    installer.receive({"x": record(("t", "dg", "o"), enabled=False)}, {"dg": good_record})
    # Disabled: it indexes no target, so even one marked stale is not looked at.
    installer.invalidate([(app.__name__, "run")])
    assert prepare(installer) == 0
    installer.settle(["x"])
    installer.owe_overlays()
    assert installer.owed() == []
    # Enabled again, it is indexed: its target is looked at again.
    installer.receive({"x": record(("t", "dg", "o"))}, {"dg": good_record})
    assert prepare(installer) == 1


def test_a_record_native_cannot_read_is_reported_unreadable_not_raised():
    installer = Installer()
    # Python's JSON reads a lone surrogate and `-0`; native's doesn't.
    lone = record(("t", "d", None)).replace(b'"i1"', b'"\\ud800"')
    installer.receive({"x": lone, "y": record(serial=0).replace(b'"stopSerial": 0', b'"stopSerial": -0')}, {})
    assert installer.owed() == ["x", "y"]
    # Withdrawals that need no look, like a record with every version retired.
    assert installer.fence() == ([], ["x", "y"])
    result = select(installer, fence=False)
    for identifier in ("x", "y"):
        assert health(result, identifier) == [
            (f"observation:{identifier}", "lifecycle", "invalid_record")
        ]
        assert installer.conditions_of(identifier) == [f"observation:{identifier}"]
    # Never held by native: nothing to send, and settled.
    assert result[3] == [] and installer.owed() == []
    # A key with no UTF-8 form names no loaded code: skipped, not raised.
    installer.receive({"\ud800": record()}, {})
    assert installer.owed() == []


def test_fences_go_out_once_a_pass_and_seen_tracks_what_selection_read():
    installer = Installer()
    installer.receive({"x": record(("t", "d", None))}, {})
    assert select(installer)[0] == []
    # Replaced incarnation and disabled: both fences, sent by `fence`, not again by the
    # selection. The binding the first pass reported failing (its definition isn't offered) is
    # retired, and the Observation is reported stopped, as its incarnation is new to selection.
    installer.receive({"x": record(incarnation="i2", serial=4, enabled=False)}, {})
    stops, retiring = installer.fence()
    assert stops == [("x", "i1", 4), ("x", "i2", 4)] and retiring == ["x"]
    result = select(installer, fence=False)
    assert result[0] == [] and health(result, "x") == [
        ("binding:x:baseline", "lifecycle", "stopped"),
        ("observation:x", "lifecycle", "stopped"),
    ]
    # Not owed when the pass began (`fence`), owed since (by discovery, say): the selection
    # sends what is due.
    installer.receive({"x": record(incarnation="i3", serial=0, enabled=True)}, {})
    installer.settle(["x"])
    assert installer.fence() == ([], [])
    installer.owe(["x"])
    assert select(installer, fence=False)[0] == [("x", "i2", 4)]


def test_a_pass_the_host_interrupts_hands_back_what_it_decided_first(app, monkeypatch):
    """A proof that raises what isn't an `Exception` ends the pass there, but what it decided
    before (native records those reports as made) still comes back, with the error to raise."""
    from struct_sdk_native import source_proof

    source = {
        "target": {"module": app.__name__, "symbol": "run"},
        "at": {
            "event": "location",
            "location": {"line": 2, "column": 4, "source_digest": "sha256:" + "a" * 64},
        },
        "emit": {"event": {"name": "reached"}},
    }
    artifact = json.loads(
        sil.compile_definition(json.dumps(source).encode()).new_artifact().artifact_json
    )
    located = json.dumps({"kind": "definition", "artifact": artifact}).encode()

    def interrupted(*_):
        raise KeyboardInterrupt

    monkeypatch.setattr(source_proof, "prove_target", interrupted)
    installer = Installer()
    installer.receive(
        {"a": record(("t", "nowhere", None)), "b": record(("t", "dl", None))}, {"dl": located}
    )
    result = select(installer)
    assert isinstance(result[6], KeyboardInterrupt)
    # `a` was decided and settled; `b`, where the pass stopped, is still owed.
    assert health(result, "a") == [("binding:a:baseline", "binding", "install_failed")]
    assert installer.owed() == ["b"]


def _modules(monkeypatch, sizes):
    """A loaded module per entry of ``sizes``, each with ``run`` and that many more names."""
    made = []
    for index, names in enumerate(sizes):
        module = types.ModuleType(f"_struct_installer_slices_{index}")
        exec("def run(value):\n    return value\n", module.__dict__)  # noqa: S102
        module.__dict__.update({f"name_{n}": n for n in range(names)})
        monkeypatch.setitem(sys.modules, module.__name__, module)
        made.append(module)
    return made


def _changes(targets):
    """The changes one pass selects for an Observation on ``run`` in each module given, in
    order: ``o0`` upward."""
    records, definitions = {}, {}
    for index, module in enumerate(targets):
        definitions[f"d{index}"] = definition_record(module)[1]
        records[f"o{index}"] = record((f"t{index}", f"d{index}", None))
    installer = Installer()
    installer.receive(records, definitions)
    installer.owe(list(records))
    changes = select(installer)[3]
    assert [change[0] for change in changes] == list(records)
    return installer, changes


def _slices(changes, count, names):
    """The Observation IDs of each slice native publication cuts ``changes`` into."""
    from struct_sdk_native import _native

    cut = getattr(_native, "_installer_slices", None)
    if cut is None:
        pytest.skip("needs the adapter test surface")
    return cut(changes, count, names)


def test_slices_group_one_modules_changes_however_the_configuration_interleaves_them(monkeypatch):
    a, b = _modules(monkeypatch, [15_000, 15_000])
    _, changes = _changes([a, b, a, b, a, b])
    # Each module alone fits; both together pass 25,000 names, so each gets a slice, and its
    # changes share it instead of one slice per change in owed order.
    assert _slices(changes, 128, 25_000) == [
        ["o0", "o2", "o4"],
        ["o1", "o3", "o5"],
    ]
    # The count still caps a slice.
    assert _slices(changes, 2, 25_000) == [
        ["o0", "o2"],
        ["o4"],
        ["o1", "o3"],
        ["o5"],
    ]


def test_a_module_larger_than_the_room_gets_slices_of_its_own_filled_by_count(monkeypatch):
    huge, small = _modules(monkeypatch, [30_000, 10])
    _, changes = _changes([huge, small, huge, huge])
    assert _slices(changes, 2, 25_000) == [["o0", "o2"], ["o3"], ["o1"]]


def test_sys_modules_leaves_modules_at_least_half_the_names(monkeypatch):
    # With a limit below what `sys.modules` alone holds, modules still get half of it: two
    # modules of 47 names (40, `run` and six module attributes) share a slice under 200; a
    # third would pass 100. Without that floor, every new module would start a slice.
    modules = _modules(monkeypatch, [40] * 5)
    assert len(sys.modules) > 200
    _, changes = _changes(modules)
    assert _slices(changes, 128, 200) == [["o0", "o1"], ["o2", "o3"], ["o4"]]


def test_nothing_to_slice_is_one_empty_slice():
    assert _slices([], 128, 25_000) == [[]]
