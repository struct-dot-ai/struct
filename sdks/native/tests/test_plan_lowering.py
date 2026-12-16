"""Real SIL compiler output -> Rust plan -> real CPython boundary callbacks."""

import json
import os
import sys
import types
from pathlib import Path

import pytest
from struct_sdk_native import plans, sil
from struct_sdk_native.monitoring import Installation, PlannedBoundary

if not sil.compiler_status().available:
    if os.environ.get("STRUCT_SDK_NATIVE_REQUIRE_ADAPTER"):
        raise RuntimeError("compiled module is required")
    pytest.skip("needs the compiled module", allow_module_level=True)

from struct_sdk_native._native import Discovery


@pytest.fixture
def app():
    module = types.ModuleType("_struct_plan_fixture")
    exec(  # noqa: S102 — real ordinary function and discovery declaration
        """
def run(payload, fail=None):
    local = 27
    if fail is not None:
        raise fail
    return payload
""",
        module.__dict__,
    )
    sys.modules[module.__name__] = module
    yield module
    del sys.modules[module.__name__]


def definition(app, *, capture=None, emit=None, event="return", when=None):
    result = {
        "target": {"module": app.__name__, "symbol": "run"},
        "at": {"event": event},
        "capture": capture or {},
        "emit": emit or {"event": {"name": "result"}},
    }
    if when is not None:
        result["when"] = when
    return result


def field(path, ty="int"):
    return {"read": path, "type": ty}


def compiled(source):
    return sil.compile_definition(json.dumps(source).encode())


def install(sources, records):
    requests = []
    for source in sources:
        result = plans.lower(compiled(source))
        assert result.reason is None
        selected = Discovery().run([("test", True, [source])])[0]
        assert selected.outcome == "selected"
        requests.append(PlannedBoundary(result.plan, selected.target.code_generation))
    handle = Installation()
    assert handle.install(requests, records.append), handle.reason
    return handle


def values(record):
    return {
        name: (value, state, presence) for name, value, state, presence in record.fields
    }


def test_mixed_numeric_comparisons_drive_gates_metrics_and_conditional_reads(app):
    source = definition(
        app,
        capture={
            "n": field("result", "float"),
            "choice": field(
                {
                    "if": {"lt": [{"field": "n"}, 1]},
                    "then": {"literal": 7},
                    "else": {"literal": 9},
                }
            ),
        },
        when={"eq": [1, 1.0]},
        emit={
            "event": {"name": "choice", "attributes": {"choice": {"field": "choice"}}},
            "metrics": [
                {
                    "name": "small",
                    "type": "gauge",
                    "unit": "1",
                    "value": {"field": "n"},
                    "when": {"gt": [1, {"field": "n"}]},
                }
            ],
        },
    )
    records = []
    handle = install([source], records)
    try:
        app.run(0.5)
        assert records[-1].gate == "passed"
        assert values(records[-1])["choice"] == (7, "valid", "present")
        assert records[-1].actions == [
            ("/emit/event", "run", None, None),
            ("/emit/metrics/0", "run", None, None),
        ]
        app.run(1.5)
        assert values(records[-1])["choice"] == (9, "valid", "present")
        assert records[-1].actions[-1][1] == "filtered"
        # Numeric comparison does not relax capture type checks.
        app.run(1)
        assert values(records[-1])["n"][1] == "type_mismatch"
        assert records[-1].actions[-1][1:3] == (
            "condition_unavailable",
            "type_mismatch",
        )
    finally:
        assert handle.remove()


@pytest.mark.parametrize("depth", [15, 16, 17])
@pytest.mark.parametrize("operand", ["field", "literal"])
def test_compiler_and_plan_agree_at_expression_depth_boundary(app, depth, operand):
    condition = {"eq": [{"field": "n"} if operand == "field" else 1, 1]}
    for _ in range(depth - 1):
        condition = {"not": condition}
    source = definition(app, capture={"n": field("result")}, when=condition)
    if depth == 17:
        with pytest.raises(sil.SilRefused) as refused:
            compiled(source)
        assert "expression_depth_limit" in {d.code for d in refused.value.diagnostics}
        return
    records = []
    handle = install([source], records)
    try:
        app.run(1)
        assert records[-1].gate == ("passed" if depth % 2 else "filtered")
    finally:
        assert handle.remove()


@pytest.mark.parametrize("length", [16, 17])
def test_field_dependency_limit_is_separate_from_syntax_depth(app, length):
    capture = {"n0": field("result")}
    for i in range(1, length):
        capture[f"n{i}"] = field(
            {
                "if": {"present": {"field": f"n{i - 1}"}},
                "then": {"literal": 1},
                "else": {"literal": 2},
            }
        )
    source = definition(
        app,
        capture=capture,
        emit={
            "event": {
                "name": "chain",
                "requires": [f"n{length - 1}"],
                "attributes": {"n": {"field": f"n{length - 1}"}},
            },
        },
    )
    result = plans.lower(compiled(source))
    if length == 17:
        assert result.reason == "limit_exceeded"
        return
    assert result.reason is None
    records = []
    handle = install([source], records)
    try:
        app.run(1)
        assert values(records[-1])["n15"] == (1, "valid", "present")
        assert records[-1].actions == [("/emit/event", "run", None, None)]
    finally:
        assert handle.remove()


def test_conditional_read_accepts_full_syntax_depth(app):
    read = "result"
    for _ in range(15):
        read = {"if": {"eq": [1, 1]}, "then": read, "else": {"literal": 0}}
    source = definition(
        app,
        capture={"n": field(read)},
        emit={
            "event": {
                "name": "deep",
                "requires": ["n"],
                "attributes": {"n": {"field": "n"}},
            },
        },
    )
    records = []
    handle = install([source], records)
    try:
        app.run(7)
        assert values(records[-1])["n"] == (7, "valid", "present")
    finally:
        assert handle.remove()


def test_conditional_read_uses_only_selected_branch_and_unavailable_is_not_false(app):
    class Hostile:
        @property
        def bad(self):
            raise AssertionError("customer descriptor must not execute")

    source = definition(
        app,
        capture={
            "chosen": field(
                {
                    "if": {"present": {"path": "result['count']"}},
                    "then": "result['count']",
                    "else": "result['fallback'].bad",
                }
            )
        },
        emit={
            "event": {
                "name": "result",
                "requires": ["chosen"],
                "attributes": {"count": {"field": "chosen"}},
            }
        },
    )
    records = []
    handle = install([source], records)
    try:
        payload = {"count": 3, "fallback": Hostile()}
        assert app.run(payload) is payload
        assert values(records[-1]) == {"chosen": (3, "valid", "present")}
        assert records[-1].faults == 0
        assert records[-1].actions == [("/emit/event", "run", None, None)]
        app.run({"fallback": Hostile()})
        assert values(records[-1])["chosen"] == (None, "blocked_read", "unknown")
        assert records[-1].actions == [
            ("/emit/event", "suppressed", "blocked_read", "chosen")
        ]

        # An unavailable guard propagates; it must not take the otherwise branch.
        class Mapping(dict):
            def __getitem__(self, name):
                raise AssertionError("customer mapping must not execute")

        app.run(Mapping(count=3, fallback=Hostile()))
        assert values(records[-1])["chosen"] == (None, "blocked_read", "unknown")
    finally:
        assert handle.remove()


def test_false_and_unavailable_gates_leave_unused_captures_unread(app):
    source = definition(
        app,
        capture={
            "ok": field("result['ok']", "bool"),
            "unused": field("result['unused']"),
        },
        when={"eq": [{"field": "ok"}, True]},
        emit={"event": {"name": "result", "attributes": {"x": {"field": "unused"}}}},
    )
    records = []
    handle = install([source], records)
    try:
        app.run({"ok": False, "unused": object()})
        assert records[-1].gate == "filtered"
        assert set(values(records[-1])) == {"ok"}
        assert records[-1].actions == []
        app.run({"ok": None, "unused": object()})
        assert (records[-1].gate, records[-1].gate_issue) == (
            "condition_unavailable",
            "null",
        )
        assert set(values(records[-1])) == {"ok"}
    finally:
        assert handle.remove()


def test_independent_actions_keep_optional_attributes_and_refuse_bad_measurements(app):
    source = definition(
        app,
        capture={"n": field("result['n']"), "tag": field("result['tag']", "string")},
        emit={
            "event": {
                "name": "result",
                "attributes": {"field": "literal", "optional": {"field": "tag"}},
            },
            "metrics": [
                {
                    "name": "count",
                    "type": "counter",
                    "unit": "1",
                    "value": {"field": "n"},
                },
                {
                    "name": "depth",
                    "type": "gauge",
                    "unit": "1",
                    "value": {"field": "n"},
                },
                {
                    "name": "tagged",
                    "type": "histogram",
                    "unit": "1",
                    "value": 1,
                    "attributes": {"tag": {"field": "tag"}},
                },
                {
                    "name": "positive",
                    "type": "up_down_counter",
                    "unit": "1",
                    "value": {"field": "n"},
                    "when": {"gt": [{"field": "n"}, 0]},
                },
            ],
        },
    )
    records = []
    handle = install([source], records)
    try:
        app.run({"n": -3})
        assert records[-1].actions == [
            ("/emit/event", "run", None, None),
            ("/emit/metrics/0", "invalid_measurement", None, None),
            ("/emit/metrics/1", "run", None, None),
            ("/emit/metrics/2", "suppressed", "missing", "tag"),
            ("/emit/metrics/3", "filtered", None, None),
        ]
        app.run({"n": None, "tag": "ok"})
        assert records[-1].actions[1] == ("/emit/metrics/0", "suppressed", "null", "n")
        assert records[-1].actions[3][1] == "run"
        assert records[-1].actions[4][1:3] == ("condition_unavailable", "null")
    finally:
        assert handle.remove()


def test_compiled_entry_return_unwind_share_one_hook_and_keep_identity(app):
    sources = [
        definition(
            app,
            event="enter",
            capture={"x": field("args['payload']")},
            emit={"event": {"name": "entry", "attributes": {"x": {"field": "x"}}}},
        ),
        definition(
            app,
            capture={"x": field("locals['local']")},
            emit={"event": {"name": "result", "attributes": {"x": {"field": "x"}}}},
        ),
        definition(
            app,
            event="unwind",
            capture={"type": field("exception.type", "string")},
            emit={
                "event": {"name": "error", "attributes": {"type": {"field": "type"}}}
            },
        ),
    ]
    records = []
    handle = install(sources, records)
    try:
        assert app.run(4) == 4
        error = ValueError("same object")
        with pytest.raises(ValueError) as caught:
            app.run(8, error)
        assert caught.value is error
        assert [(r.request_index, r.event) for r in records] == [
            (0, "enter"),
            (1, "return"),
            (0, "enter"),
            (2, "unwind"),
        ]
        assert values(records[1])["x"][0] == 27
        assert values(records[-1])["type"][0] == "ValueError"
    finally:
        assert handle.remove()


def test_aliases_and_conditions_share_raw_path_and_literal_reads_need_no_input(app):
    captures = {f"v{i}": field("result['n']") for i in range(12)}
    captures["fallback"] = field({"literal": 99})
    source = definition(
        app,
        capture=captures,
        emit={
            "event": {
                "name": "result",
                "attributes": {name: {"field": name} for name in captures},
            }
        },
    )
    records = []
    handle = install([source], records)
    try:
        app.run({"n": 7})
        assert all(
            value[0] == 7
            for name, value in values(records[-1]).items()
            if name != "fallback"
        )
        assert values(records[-1])["fallback"][0] == 99
    finally:
        assert handle.remove()


@pytest.mark.parametrize("kind", ["actions", "fields", "depth"])
def test_compiler_and_runtime_limits_refuse_before_registration(app, kind):
    source = definition(app)
    if kind == "actions":
        source["emit"] = {
            "metrics": [
                {"name": f"m{i}", "type": "counter", "unit": "1", "value": 1}
                for i in range(9)
            ]
        }
    elif kind == "fields":
        source["capture"] = {f"v{i}": field({"literal": i}) for i in range(65)}
    else:
        condition = {"eq": [1, 1]}
        for _ in range(16):
            condition = {"not": condition}
        source["when"] = condition
    before = [sys.monitoring.get_tool(i) for i in (3, 4)]
    if kind == "fields":
        assert plans.lower(compiled(source)) == plans.PlanResult(None, "limit_exceeded")
    else:
        with pytest.raises(sil.SilRefused) as refused:
            compiled(source)
        expected = "output_limit" if kind == "actions" else "expression_depth_limit"
        assert [d.code for d in refused.value.diagnostics] == [expected]
    assert [sys.monitoring.get_tool(i) for i in (3, 4)] == before


def test_shared_contract_compiler_outputs_lower_or_explicitly_refuse_unsupported_points():
    root = Path(__file__).resolve().parents[3] / "contracts/sil/examples/valid"
    count = 0
    for path in sorted(root.glob("*.json")):
        chunks = []
        sil.compile_document(path.read_bytes(), chunks.extend)
        for observation in chunks:
            for version in observation.versions:
                normalized = json.loads(version.definition.normalized_json)
                source = normalized["definition"]
                result = plans.lower(version.definition)
                # A definition written for Node never runs in this Python process.
                supported = normalized["runtime"] == "python" and (
                    source.get("at", {}).get("event")
                    in (
                        "enter",
                        "return",
                        "unwind",
                        "except",
                        "before",
                        "after",
                        "location",
                    )
                    or source.get("start", {}).get("at", {}).get("event") == "enter"
                )
                if path.name == "at-the-limits.json":
                    # This compiler fixture has 17 return actions; the core has an existing
                    # eight-action bound per execution point, across all matching rules.
                    assert result.reason == "limit_exceeded"
                    continue
                assert (result.reason is None) == supported, (path.name, result.reason)
                if not supported:
                    assert result.reason == "unsupported_capability"
                count += 1
    assert count >= 20


def test_eight_distinct_reads_run_and_ninth_is_refused_before_hooks(app):
    captures = {f"v{i}": field(f"result['v{i}']") for i in range(8)}
    source = definition(
        app,
        capture=captures,
        emit={
            "event": {
                "name": "result",
                "attributes": {name: {"field": name} for name in captures},
            }
        },
    )
    records = []
    handle = install([source], records)
    try:
        app.run({f"v{i}": i for i in range(8)})
        assert len(values(records[-1])) == 8
        assert records[-1].faults == 0
    finally:
        assert handle.remove()
    source["capture"]["v8"] = field("result['v8']")
    with pytest.raises(sil.SilRefused) as refused:
        compiled(source)
    assert [d.code for d in refused.value.diagnostics] == ["read_input_limit"]


def test_runtime_read_limits_propagate_to_action_refusal(app):
    source = definition(
        app,
        capture={"s": field("result['s']", "string")},
        emit={
            "event": {
                "name": "result",
                "requires": ["s"],
                "attributes": {"s": {"field": "s"}},
            }
        },
    )
    records = []
    handle = install([source], records)
    try:
        for payload, presence in [
            ({"s": "x" * 4097}, "present"),
            ({str(i): i for i in range(1025)}, "unknown"),
        ]:
            assert app.run(payload) is payload
            assert values(records[-1])["s"] == (None, "limit_exceeded", presence)
            assert records[-1].actions == [
                ("/emit/event", "suppressed", "limit_exceeded", "s")
            ]
    finally:
        assert handle.remove()


def test_many_output_references_to_one_alias_do_not_consume_extra_field_slots(app):
    source = definition(
        app,
        capture={"n": field("result")},
        emit={
            "event": {
                "name": "result",
                "attributes": {f"key{i}": {"field": "n"} for i in range(65)},
            }
        },
    )
    records = []
    handle = install([source], records)
    try:
        assert app.run(7) == 7
        assert records[-1].actions == [("/emit/event", "run", None, None)]
        assert values(records[-1]) == {"n": (7, "valid", "present")}
    finally:
        assert handle.remove()


def test_downloaded_artifact_lowers_without_reassigning_identity(app):
    artifact = compiled(
        definition(
            app,
            capture={"value": field("result")},
            emit={
                "event": {"name": "result", "attributes": {"value": {"field": "value"}}}
            },
        )
    ).new_artifact()
    raw = artifact.artifact_json.encode()
    result = plans.load_artifact(raw)
    assert result.reason is None
    records = []
    source = json.loads(artifact.artifact_json)["definition"]
    target = Discovery().run([("test", True, [source])])[0].target
    handle = Installation()
    try:
        assert handle.install(
            [PlannedBoundary(result.plan, target.code_generation)], records.append
        )
        assert app.run(42) == 42
        assert values(records[0])["value"] == (42, "valid", "present")
        assert artifact.artifact_json.encode() == raw
    finally:
        handle.remove()


@pytest.mark.parametrize("mutation", ["digest", "normalized", "output"])
def test_downloaded_artifact_refuses_corrupt_contract(app, mutation):
    artifact = json.loads(compiled(definition(app)).new_artifact().artifact_json)
    if mutation == "digest":
        artifact["content_digest"] = "sha256:" + "0" * 64
    elif mutation == "normalized":
        artifact["definition"]["target"]["symbol"] = "different"
    else:
        artifact["outputs"][0]["action_path"] = "/emit/span"
    result = plans.load_artifact(json.dumps(artifact).encode())
    assert result.plan is None
    assert result.reason == "invalid_plan"
