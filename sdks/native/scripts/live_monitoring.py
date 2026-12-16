"""Run the built physical installer on real ordinary functions; print revision-tagged evidence.

From the repository root (after building the extension):
  (cd sdks/native && uv run --no-sync python scripts/live_monitoring.py \\
      --revision "$(git rev-parse HEAD)")

No collector, server, OTel adapter, application service or test-only native surface is involved.
"""

import argparse
import json
import platform
import sys
import threading
import types

from struct_sdk_native import _native
from struct_sdk_native.monitoring import BoundaryRead, BoundaryRequest, Installation
from struct_sdk_native._native import Discovery


def main() -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument("--revision", required=True)
    args = parser.parse_args()
    app = types.ModuleType("_struct_live_monitoring_app")
    exec(  # noqa: S102 — a fixed ordinary-function fixture in its own real module
        """
def calculate(value, fail=None, entered=None, release=None):
    if entered is not None:
        entered.set()
        if not release.wait(10):
            raise RuntimeError('application release timed out')
    total = value + 1
    if fail is not None:
        raise fail
    return {'total': total}
""",
        app.__dict__,
    )
    sys.modules[app.__name__] = app
    definition = {
        "target": {"module": app.__name__, "symbol": "calculate"},
        "at": {"event": "enter"},
    }
    selected = Discovery().run(
        [("live.boundary", True, [definition])]
    )[0]
    assert selected.outcome == "selected" and selected.target is not None
    assert selected.target.code_generation is not None
    request = BoundaryRequest(
        app.__name__,
        "calculate",
        selected.target.code_generation,
        {
            "enter": (BoundaryRead("input", "args:value", (), "int"),),
            "return": (
                BoundaryRead("total", "result", (("key", "total"),), "int"),
                BoundaryRead("local", "locals:total", (), "int"),
            ),
            "unwind": (BoundaryRead("type", "exception.type", (), "str"),),
        },
    )
    monitor = sys.monitoring
    events = monitor.events
    other = next(tool for tool in (3, 4) if monitor.get_tool(tool) is None)
    other_calls = []
    monitor.use_tool_id(other, "Struct verification companion")
    monitor.register_callback(
        other, events.PY_START, lambda code, offset: other_calls.append(code)
    )
    monitor.set_local_events(other, app.calculate.__code__, events.PY_START)
    installation = Installation()
    records = []
    summary = {
        "revision": args.revision,
        "python": sys.version,
        "platform": platform.platform(),
        "native_version": _native.native_version(),
    }
    try:
        assert installation.install([request], records.append)
        owned_tool = installation.tool_id
        assert owned_tool != other
        result = app.calculate(41)
        assert result == {"total": 42}
        error = ValueError("original application exception")
        try:
            app.calculate(1, error)
        except ValueError as caught:
            assert caught is error
        else:
            raise AssertionError("application exception was swallowed")
        assert [record.event for record in records] == [
            "enter",
            "return",
            "enter",
            "unwind",
        ]
        assert records[1].fields == [
            ("total", 42, "valid", "present"),
            ("local", 42, "valid", "present"),
        ]
        assert records[3].fields == [("type", "ValueError", "valid", "present")]
        summary["boundaries"] = [
            {"event": record.event, "fields": record.fields} for record in records
        ]
        summary["application_result"] = result
        summary["exception_identity_preserved"] = True

        entered, release = threading.Event(), threading.Event()
        results = []
        worker = threading.Thread(
            target=lambda: results.append(
                app.calculate(9, entered=entered, release=release)
            )
        )
        worker.start()
        try:
            assert entered.wait(10)
            assert installation.remove()
            before = len(records)
            release.set()
            worker.join(10)
            assert not worker.is_alive()
            assert results == [{"total": 10}] and len(records) == before
        finally:
            release.set()
            worker.join(10)
        assert monitor.get_tool(owned_tool) is None
        assert monitor.get_events(owned_tool) == 0
        assert monitor.get_local_events(owned_tool, app.calculate.__code__) == 0
        summary["removal_while_running"] = {
            "result": results[0],
            "later_captures": 0,
            "tool_released": True,
        }
        assert len(other_calls) == 3
        summary["coexisting_tool"] = {
            "calls": len(other_calls),
            "owner_unchanged": monitor.get_tool(other)
            == "Struct verification companion",
        }

        for _ in range(10):
            assert installation.install([request], records.append)
            app.calculate(0)
            assert installation.remove() and installation.remove()
        summary["installation_cycles"] = 10

        original = monitor.set_events
        failed_tools = []

        def fail_after_enabling(tool, mask):
            original(tool, mask)
            failed_tools.append(tool)
            if mask:
                raise RuntimeError("injected failure after enabling unwind")

        monitor.set_events = fail_after_enabling
        try:
            assert not installation.install([request], records.append)
        finally:
            monitor.set_events = original
        failed_tool = failed_tools[0]
        assert installation.tool_id is None
        assert monitor.get_tool(failed_tool) is None
        assert monitor.get_events(failed_tool) == 0
        assert monitor.get_local_events(failed_tool, app.calculate.__code__) == 0
        for event in (events.PY_START, events.PY_RETURN, events.PY_UNWIND):
            assert monitor.register_callback(failed_tool, event, None) is None
        summary["partial_failure"] = {
            "masks_cleared": True,
            "callbacks_removed": True,
            "tool_released": True,
        }
        summary["status"] = "passed"
    finally:
        installation.remove()
        monitor.set_local_events(other, app.calculate.__code__, 0)
        monitor.register_callback(other, events.PY_START, None)
        monitor.free_tool_id(other)
        del sys.modules[app.__name__]
    print(json.dumps(summary, indent=2))


if __name__ == "__main__":
    main()
