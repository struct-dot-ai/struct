"""Release-build SIL -> real CPython lifecycle walkthrough, using synthetic application data.

Run: uv run --no-sync python scripts/live_lifecycle.py --revision <git SHA>
"""

import argparse
import json
import platform
import sys
import time
import types
from dataclasses import replace
from threading import Event, Thread

from struct_sdk_native import _native, plans, sil
from struct_sdk_native.lifecycle import Expiry, Lifecycle, Observation
from struct_sdk_native._native import Discovery


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--revision", required=True)
    revision = parser.parse_args().revision
    assert not hasattr(_native.LifecycleMonitor, "_test_clock"), "use the release build"
    app = types.ModuleType("_struct_live_lifecycle")
    exec(  # noqa: S102 — fixed synthetic application function
        """
def run(value, entered=None, resume=None, error=None):
    if entered is not None:
        entered.set()
        resume.wait(10)
    if error is not None:
        raise error
    return value
""",
        app.__dict__,
    )
    sys.modules[app.__name__] = app
    source = {
        "target": {"module": app.__name__, "symbol": "run"},
        "start": {
            "at": {"event": "enter"},
            "capture": {
                "value": {"read": "args['value']", "type": "int"},
            },
        },
        "end": {"events": ["return", "unwind"]},
        "on": [
            {
                "at": {"event": event},
                "capture": {"duration": {"read": "duration_ns", "type": "int"}},
                "emit": {
                    "event": {
                        "name": "finished",
                        "attributes": {
                            "value": {"field": "value"},
                            "duration": {"field": "duration"},
                        },
                    }
                },
            }
            for event in ("return", "unwind")
        ],
    }
    lowered = plans.lower(sil.compile_definition(json.dumps(source).encode()))
    assert lowered.reason is None, lowered.reason
    selected = Discovery().run([("work", True, [source])])[0]
    assert selected.outcome == "selected"
    item = Observation(
        "work",
        "inc-1",
        0,
        "baseline-member",
        "def-1",
        lowered.plan,
        selected.target.code_generation,
    )
    records = []
    terminal_deadline = None
    notification_deadline = None
    transfer_on_expiry = False
    transferred_tool = None

    def consume(record):
        nonlocal transferred_tool
        records.append(record)
        if (
            transfer_on_expiry
            and record.observation_id == "takeover"
            and record.completion_reason == "expired"
        ):
            transferred_tool = runtime._installation.tool_id
            sys.monitoring.free_tool_id(transferred_tool)
            sys.monitoring.use_tool_id(transferred_tool, "lifecycle-live-foreign")
        deadline = None
        if record.observation_id == "work" and record.completion == "complete":
            deadline = terminal_deadline
        if (
            record.observation_id == "early-peer"
            and record.completion_reason == "expired"
        ):
            deadline = notification_deadline
        if deadline is not None:
            remaining = deadline - runtime.request_time_ns()
            if remaining > 0:
                time.sleep(remaining / 1_000_000_000 + 0.01)

    runtime = Lifecycle(consume)
    entered, resume = Event(), Event()
    thread = None

    def install(items, generation, expiries=()):
        prepared = runtime.prepare(
            items,
            generation=generation,
            publication_revision=generation,
            expiries=expiries,
        )
        assert prepared is not None, runtime.reason
        assert runtime.activate(prepared), runtime.reason

    def start(value):
        entered.clear()
        resume.clear()
        worker = Thread(target=app.run, args=(value, entered, resume))
        worker.start()
        assert entered.wait(5)
        return worker

    def finish(worker):
        resume.set()
        worker.join(5)
        assert not worker.is_alive()

    try:
        install([item], 1)
        assert app.run(7) == 7
        error = ValueError("original host error")
        try:
            app.run(8, error=error)
        except ValueError as caught:
            assert caught is error
        else:
            raise AssertionError("application exception was swallowed")
        thread = start(9)
        edited = replace(item, definition_id="def-2", membership_token="edited-member")
        install([edited], 2)
        app.run(10)
        finish(thread)
        assert records[-1].definition_id == "def-1"
        assert records[-1].publication_revision == 2
        thread = start(11)
        assert runtime.stop("work", "inc-1", 1) == 1
        finish(thread)
        assert records[-1].completion_reason == "stopped"
        assert records[-1].capture is None
        baseline = replace(edited, stop_serial=1)
        overlay = replace(
            baseline, overlay_id="temporary", membership_token="overlay-member"
        )
        now = runtime.request_time_ns()
        assert now is not None
        expiry = Expiry("temporary", 1, now, 10**18, 0)
        install([overlay, baseline], 3, [expiry])
        thread = start(12)
        # A same-generation earlier deadline, already reached on the real elapsed clock.
        install([overlay, baseline], 4, [replace(expiry, expires_at_unix_ns=0)])
        assert records[-1].completion_reason == "expired"
        finish(thread)
        app.run(13)
        assert records[-1].overlay_id is None
        assert records[-1].completion == "complete"
        # One terminal consumer crosses another contributor's real elapsed deadline.
        # The earlier baseline completion stays committed; the overlay must not read/complete.
        peer = replace(
            baseline,
            observation_id="terminal-peer",
            membership_token="terminal-peer-member",
            overlay_id="terminal-peer-owner",
        )
        now = runtime.request_time_ns()
        terminal_deadline = now + 100_000_000
        before = len(records)
        install(
            [baseline, peer], 5, [Expiry("terminal-peer-owner", 1, now, 100_000_000, 0)]
        )
        assert app.run(14) == 14
        assert [(r.observation_id, r.completion) for r in records[before:]] == [
            ("work", "started"),
            ("terminal-peer", "started"),
            ("work", "complete"),
            ("terminal-peer", "incomplete"),
        ]
        assert records[-1].completion_reason == "expired"
        assert records[-1].capture is None
        # An expiry notification can itself cross a second owner's deadline.
        later = replace(
            peer,
            observation_id="later-peer",
            membership_token="later-member",
            overlay_id="later-owner",
        )
        early = replace(
            peer,
            observation_id="early-peer",
            membership_token="early-member",
            overlay_id="early-owner",
        )
        now = runtime.request_time_ns()
        terminal_deadline = now + 100_000_000
        notification_deadline = now + 200_000_000
        before = len(records)
        install(
            [baseline, later, early],
            6,
            [
                Expiry("early-owner", 1, now, 100_000_000, 0),
                Expiry("later-owner", 1, now, 200_000_000, 0),
            ],
        )
        assert app.run(15) == 15
        assert [(r.observation_id, r.completion) for r in records[before:]] == [
            ("work", "started"),
            ("later-peer", "started"),
            ("early-peer", "started"),
            ("work", "complete"),
            ("early-peer", "incomplete"),
            ("later-peer", "incomplete"),
        ]
        assert all(
            r.completion_reason == "expired" and r.capture is None for r in records[-2:]
        )
        # Preparation must finish old-deadline expiry after a slow notification, before
        # extensions can enable future work. Both old pairs close without terminal fields.
        now = runtime.request_time_ns()
        notification_deadline = now + 200_000_000
        expiries = [
            Expiry("early-owner", 2, now, 100_000_000, 0),
            Expiry("later-owner", 2, now, 200_000_000, 0),
        ]
        before = len(records)
        install([early, later], 7, expiries)
        thread = start(16)
        remaining = now + 100_000_000 - runtime.request_time_ns()
        if remaining > 0:
            time.sleep(remaining / 1_000_000_000 + 0.01)
        prepared = runtime.prepare(
            [early, later],
            generation=8,
            publication_revision=8,
            expiries=[
                replace(e, generation=3, expires_at_unix_ns=60_000_000_000)
                for e in expiries
            ],
        )
        assert prepared is not None, runtime.reason
        expired = [r for r in records[before:] if r.completion == "incomplete"]
        assert {r.observation_id for r in expired} == {"early-peer", "later-peer"}
        assert all(
            r.completion_reason == "expired" and r.capture is None for r in expired
        )
        assert runtime.activate(prepared), runtime.reason
        finish(thread)
        assert not any(r.completion == "complete" for r in records[before:])
        assert app.run(17) == 17
        completed = [r for r in records[before:] if r.completion == "complete"]
        assert len(completed) == 2
        assert {r.observation_id for r in completed} == {"early-peer", "later-peer"}
        # Releasing a pending code object may run a finalizer that installs and admits
        # newer work. The superseded preparation must not apply its old stop to that work.
        original_code = app.run.__code__
        replacement = replace(baseline, incarnation="inc-3")
        finalized = []

        class PublishNewer:
            def __del__(self):
                nonlocal thread
                try:
                    install([replacement], 12)
                    thread = start(18)
                    finalized.append(True)
                except BaseException:  # noqa: BLE001 — assert finalizer outcome below
                    finalized.append(False)

        install([baseline], 9)
        app.run.__code__ = original_code.replace(
            co_consts=(*original_code.co_consts, PublishNewer())
        )
        ephemeral = Discovery().run([("work", True, [source])])[0]
        assert ephemeral.outcome == "selected"
        pending = runtime.prepare(
            [replace(baseline, code_generation=ephemeral.target.code_generation)],
            generation=10,
            publication_revision=10,
        )
        assert pending is not None, runtime.reason
        app.run.__code__ = original_code
        assert finalized == []
        before = len(records)
        assert (
            runtime.prepare(
                [replace(baseline, incarnation="inc-2")],
                generation=11,
                publication_revision=11,
            )
            is None
        )
        assert runtime.reason == "superseded"
        assert finalized == [True]
        assert [r.completion for r in records[before:]] == ["started"]
        finish(thread)
        assert records[-1].completion == "complete"
        assert records[-1].incarnation == "inc-3"
        baseline = replacement
        # A real expiry consumer transfers the monitoring slot during logical commit.
        takeover = replace(
            peer,
            observation_id="takeover",
            membership_token="takeover-member",
            overlay_id="takeover-owner",
        )
        now = runtime.request_time_ns()
        expiry = Expiry("takeover-owner", 1, now, 100_000_000, 0)
        install([baseline, takeover], 13, [expiry])
        thread = start(19)
        prepared = runtime.prepare(
            [baseline, takeover],
            generation=14,
            publication_revision=14,
            expiries=[expiry],
        )
        assert prepared is not None, runtime.reason
        tool = runtime._installation.tool_id
        local_mask = sys.monitoring.get_local_events(tool, app.run.__code__)
        global_mask = sys.monitoring.get_events(tool)
        transfer_on_expiry = True
        remaining = now + 100_000_000 - runtime.request_time_ns()
        if remaining > 0:
            time.sleep(remaining / 1_000_000_000 + 0.01)
        assert not runtime.activate(prepared)
        assert runtime.reason == "tool_ownership_lost"
        assert sys.monitoring.get_tool(tool) == "lifecycle-live-foreign"
        assert sys.monitoring.get_local_events(tool, app.run.__code__) == local_mask
        assert sys.monitoring.get_events(tool) == global_mask
        before = len(records)
        assert app.run(20) == 20
        finish(thread)
        assert len(records) == before
        assert not runtime.close()
        assert sys.monitoring.get_tool(tool) == "lifecycle-live-foreign"
        assert sys.monitoring.get_local_events(tool, app.run.__code__) == local_mask
        stats = runtime.drain()
        assert stats["entries"] == stats["bytes"] == 0
        assert runtime.faults == 0
        rows = [
            {
                "definition": r.definition_id,
                "generation": r.generation,
                "publication_revision": r.publication_revision,
                "owner": r.overlay_id or "baseline",
                "completion": r.completion,
                "reason": r.completion_reason,
                "fields": r.capture.fields if r.capture is not None else [],
            }
            for r in records
            if r.completion != "started"
        ]
    finally:
        resume.set()
        if thread is not None:
            thread.join(5)
        if (
            transferred_tool is not None
            and sys.monitoring.get_tool(transferred_tool) == "lifecycle-live-foreign"
        ):
            sys.monitoring.free_tool_id(transferred_tool)
            sys.monitoring.use_tool_id(transferred_tool, runtime._installation._name)
        assert runtime.close()
        del sys.modules[app.__name__]
    print(
        json.dumps(
            {
                "revision": revision,
                "python": sys.version,
                "platform": platform.platform(),
                "native_version": _native.native_version(),
                "test_surface": False,
                "rows": rows,
                "tracking": stats,
                "exception_identity_preserved": True,
                "expiry_rechecked_between_terminal_consumers": True,
                "expiry_rechecked_after_expiry_notifications": True,
                "extensions_close_old_work_after_expiry_notifications": True,
                "pending_code_finalizer_preserves_newer_work": True,
                "ownership_loss_during_commit_disarms_capture": True,
                "foreign_owner_masks_preserved": True,
                "tool_released": runtime._installation.tool_id is None,
            },
            indent=2,
        )
    )


if __name__ == "__main__":
    main()
