"""Real compiler -> Rust plan -> real CPython hooks. No OTel or customer data.

Run with the release extension installed: python scripts/live_plans.py --revision <git SHA>.
"""

import argparse
import json
import platform
import sys
import types

from struct_sdk_native import _native, plans, sil
from struct_sdk_native.monitoring import Installation, PlannedBoundary
from struct_sdk_native._native import Discovery


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--revision", required=True)
    revision = parser.parse_args().revision
    app = types.ModuleType("_struct_live_plans")
    exec(  # noqa: S102 — fixed synthetic ordinary function
        "def run(payload, fail=None):\n    if fail is not None: raise fail\n    return payload\n",
        app.__dict__,
    )
    sys.modules[app.__name__] = app
    target = {"module": app.__name__, "symbol": "run"}
    point = {
        "target": target,
        "at": {"event": "return"},
        "capture": {
            "count": {
                "type": "int",
                "read": {
                    "if": {"present": {"path": "result['count']"}},
                    "then": "result['count']",
                    "else": "result['fallback']",
                },
            }
        },
        "emit": {
            "event": {
                "name": "count",
                "requires": ["count"],
                "attributes": {"count": {"field": "count"}},
            },
            "metrics": [
                {
                    "name": "count",
                    "type": "counter",
                    "unit": "1",
                    "value": {"field": "count"},
                },
                {
                    "name": "level",
                    "type": "gauge",
                    "unit": "1",
                    "value": {"field": "count"},
                },
            ],
        },
    }
    unwind = {
        "target": target,
        "at": {"event": "unwind"},
        "capture": {"type": {"type": "string", "read": "exception.type"}},
        "emit": {"event": {"name": "error", "attributes": {"type": {"field": "type"}}}},
    }
    records, requests = [], []
    for source in (point, unwind):
        compiled = sil.compile_definition(json.dumps(source).encode())
        lowered = plans.lower(compiled)
        assert lowered.reason is None, lowered.reason
        selected = Discovery().run([("demo", True, [source])])[0]
        assert selected.outcome == "selected"
        requests.append(PlannedBoundary(lowered.plan, selected.target.code_generation))
    handle = Installation()
    rows = []
    try:
        assert handle.install(requests, records.append), handle.reason
        cases = [
            ("then", {"count": 5}, ["run", "run", "run"]),
            ("else", {"fallback": 9}, ["run", "run", "run"]),
            ("negative", {"count": -1}, ["run", "invalid_measurement", "run"]),
            ("null", {"count": None}, ["suppressed"] * 3),
            ("read_limit", {str(i): i for i in range(1025)}, ["suppressed"] * 3),
        ]
        for name, payload, expected in cases:
            assert app.run(payload) is payload
            record = records[-1]
            assert [action[1] for action in record.actions] == expected
            rows.append(
                {"case": name, "fields": record.fields, "actions": record.actions}
            )
        error = ValueError("host exception")
        try:
            app.run({}, error)
        except ValueError as caught:
            assert caught is error
        else:
            raise AssertionError("host exception changed")
        assert records[-1].event == "unwind"
        assert records[-1].fields == [("type", "ValueError", "valid", "present")]
        assert handle.faults == 0
    finally:
        assert handle.remove()
    numeric = {
        "target": target,
        "at": {"event": "return"},
        "capture": {"n": {"read": "result", "type": "int"}},
        "when": {"gt": [{"field": "n"}, 9007199254740992.0]},
        "emit": {"event": {"name": "exact_numeric"}},
    }
    # Syntax depth 16 still permits a captured operand. Fourteen additional nots plus
    # an outer not give depth 16 and invert this comparison once.
    for _ in range(15):
        numeric["when"] = {"not": numeric["when"]}
    compiled_numeric = sil.compile_definition(json.dumps(numeric).encode())
    lowered = plans.lower(compiled_numeric)
    assert lowered.reason is None, lowered.reason
    selected = Discovery().run([("numeric", True, [numeric])])[0]
    try:
        assert handle.install(
            [PlannedBoundary(lowered.plan, selected.target.code_generation)],
            records.append,
        )
        for value, gate in [
            (9007199254740993, "filtered"),
            (9007199254740992, "passed"),
        ]:
            assert app.run(value) == value
            assert records[-1].gate == gate
            rows.append(
                {"case": "exact_numeric_at_depth_16", "input": value, "gate": gate}
            )
    finally:
        assert handle.remove()
        del sys.modules[app.__name__]
    limit = {
        "target": target,
        "at": {"event": "return"},
        "capture": {
            f"v{i}": {"read": f"result['v{i}']", "type": "int"} for i in range(9)
        },
        "emit": {"event": {"name": "over_limit"}},
    }
    try:
        sil.compile_definition(json.dumps(limit).encode())
    except sil.SilRefused as error:
        assert [d.code for d in error.diagnostics] == ["read_input_limit"]
    else:
        raise AssertionError("compiler accepted nine read inputs")
    limit["capture"] = {
        f"v{i}": {"read": {"literal": i}, "type": "int"} for i in range(65)
    }
    refused = plans.lower(sil.compile_definition(json.dumps(limit).encode()))
    assert refused == plans.PlanResult(None, "limit_exceeded")
    print(
        json.dumps(
            {
                "revision": revision,
                "python": sys.version,
                "platform": platform.platform(),
                "native_version": _native.native_version(),
                "cases": rows,
                "compiler_refusal": "read_input_limit",
                "plan_refusal": refused.reason,
                "exception_identity_preserved": True,
                "removed": handle.tool_id is None,
            },
            indent=2,
        )
    )


if __name__ == "__main__":
    main()
