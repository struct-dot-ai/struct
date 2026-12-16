"""Isolated release-extension process walkthrough. Synthetic app and replay history; no servers.

uv run --no-sync --with temporalio==1.32.0 --with opentelemetry-api==1.45.1 python \
    scripts/live_process_lifecycle.py --revision <git SHA>
"""

import argparse
import asyncio
import json
import os
import platform
import sys
import time
import types
import warnings
from dataclasses import asdict, replace
from threading import Event, Thread

from struct_sdk_native import _native, plans, sil
from struct_sdk_native.lifecycle import Lifecycle, Observation, suppress_capture
from struct_sdk_native._native import Discovery
from temporalio import workflow

_replay_app = None
_replay_calls = []


@workflow.defn(name="A9Replay")
class Replay:
    @workflow.run
    async def run(self) -> int:
        _replay_calls.append(workflow.unsafe.is_replaying())
        return _replay_app.run(21)


def make_app():
    app = types.ModuleType("_struct_process_walkthrough")
    exec(  # noqa: S102 — fixed synthetic application, discovered through the production resolver
        """
def run(value, body=None, error=None):
    if body is not None:
        body()
    if error is not None:
        raise error
    return value
""",
        app.__dict__,
    )
    sys.modules[app.__name__] = app
    return app


def install(runtime, app, contributors=1):
    source = {
        "target": {"module": app.__name__, "symbol": "run"},
        "start": {
            "at": {"event": "enter"},
            "capture": {"initial": {"read": "args['value']", "type": "int"}},
        },
        "end": {"events": ["return", "unwind"]},
        "on": [
            {
                "at": {"event": "return"},
                "capture": {"result": {"read": "result", "type": "int"}},
                "emit": {
                    "event": {
                        "name": "result",
                        "attributes": {"value": {"field": "result"}},
                    }
                },
            }
        ],
    }
    lowered = plans.lower(sil.compile_definition(json.dumps(source).encode()))
    assert lowered.reason is None
    selected = Discovery().run([("work", True, [source])])[0]
    assert selected.outcome == "selected"
    item = Observation(
        "work",
        "inc",
        0,
        "membership",
        "definition",
        lowered.plan,
        selected.target.code_generation,
    )
    items = [item] + [
        replace(item, observation_id=f"work-{i}", membership_token=f"membership-{i}")
        for i in range(1, contributors)
    ]
    prepared = runtime.prepare(items, generation=1, publication_revision=1)
    assert prepared is not None, runtime.reason
    assert runtime.activate(prepared), runtime.reason


def fork_walkthrough(app):
    records, fresh = [], []
    runtime = Lifecycle(records.append)
    install(runtime, app)
    parent_id = runtime.runtime_id
    read_fd, write_fd = os.pipe()
    child_pid = None
    is_child = False
    fork_warnings = 0

    def fork():
        nonlocal child_pid, is_child, fork_warnings
        with warnings.catch_warnings(record=True) as notices:
            warnings.simplefilter("always", DeprecationWarning)
            child_pid = os.fork()
        assert all(
            issubclass(w.category, DeprecationWarning)
            and "multi-threaded" in str(w.message)
            for w in notices
        )
        fork_warnings = len(notices)
        if child_pid != 0:
            return
        is_child = True
        os.close(read_fd)
        assert runtime.reason == "started_before_fork"
        assert app.run(11) == 11
        assert len(records) == 1  # the parent's start, no child emission
        assert runtime.initialize(fresh.append), runtime.reason
        assert runtime.runtime_id != parent_id
        assert runtime.initialize(fresh.append)
        assert runtime.drain()["entries"] == 0
        install(runtime, app)

    try:
        assert app.run(10, fork) == 10
        if is_child:
            assert (
                not fresh
            )  # return of the inherited application frame is not retro-admitted
            with suppress_capture():
                assert app.run(12) == 12
            assert not fresh
            assert app.run(13) == 13
            assert [r.completion for r in fresh] == ["started", "complete"]
            result = runtime.shutdown(time.monotonic() + 2)
            assert result.cleanup_complete
            os.write(
                write_fd,
                json.dumps(
                    {
                        "runtime_id": runtime.runtime_id,
                        "records": len(fresh),
                        "shutdown": asdict(result),
                    }
                ).encode(),
            )
            os.close(write_fd)
            os._exit(0)
        os.close(write_fd)
        child = json.loads(os.read(read_fd, 8192))
        os.close(read_fd)
        _, status = os.waitpid(child_pid, 0)
        assert os.waitstatus_to_exitcode(status) == 0
        assert runtime.runtime_id == parent_id
        assert [r.completion for r in records] == ["started", "complete"]
        assert app.run(14) == 14
        assert len(records) == 4
        return {
            "parent_records": len(records),
            "parent_runtime_id": parent_id,
            "interpreter_multithreaded_fork_warnings": fork_warnings,
            "child": child,
        }
    except BaseException:
        if is_child:
            import traceback

            traceback.print_exc()
            os._exit(1)
        raise
    finally:
        runtime.close()


def shutdown_walkthrough(app):
    records, results = [], []
    blocked, release, resume = Event(), Event(), Event()
    entered = [Event(), Event()]

    def consumer(record):
        records.append(record)
        assert app.run(99) == 99  # consumer recursion must be suppressed
        if record.completion_reason == "shutdown":
            blocked.set()
            release.wait(10)

    runtime = Lifecycle(consumer)
    install(runtime, app)

    def work(index):
        def body():
            entered[index].set()
            resume.wait(10)

        results.append(app.run(index, body))

    workers = [Thread(target=work, args=(i,)) for i in range(2)]
    audit_armed = False
    audit_calls = []

    def audit(event, _):
        if audit_armed and event == "_thread.start_new_thread":
            audit_calls.append(event)
            time.sleep(0.3)

    sys.addaudithook(audit)
    try:
        for worker in workers:
            worker.start()
        assert all(event.wait(5) for event in entered)
        audit_armed = True
        start = time.monotonic()
        initial = runtime.shutdown(start + 0.15)
        elapsed = time.monotonic() - start
        audit_armed = False
        assert not audit_calls
        assert elapsed < 1 and blocked.is_set()
        assert initial.in_flight == initial.outcome_unknown == 1
        assert runtime.drain()["entries"] == runtime.drain()["bytes"] == 0
        resume.set()
        for worker in workers:
            worker.join(5)
            assert not worker.is_alive()
        assert sorted(results) == [0, 1]
        release.set()
        final = runtime.shutdown(time.monotonic() + 2)
        assert final.cleanup_complete
        assert final.notified == final.abandoned == 1
        assert not final.in_flight
        return {
            "deadline_seconds": 0.15,
            "elapsed_seconds": elapsed,
            "thread_start_audit_calls_during_shutdown": len(audit_calls),
            "initial": asdict(initial),
            "final": asdict(final),
            "application_results": results,
        }
    finally:
        audit_armed = False
        release.set()
        resume.set()
        for worker in workers:
            worker.join(5)
        runtime.close()


def contributor_walkthrough(app):
    from opentelemetry import context

    records, tokens = [], []

    def consume(record):
        records.append(record)
        if record.observation_id == "work" and record.completion == "complete":
            tokens.append(
                context.attach(
                    context.set_value(context._SUPPRESS_INSTRUMENTATION_KEY, True)
                )
            )

    runtime = Lifecycle(consume)
    try:
        install(runtime, app, contributors=2)
        assert app.run(7) == 7
        assert [r.completion for r in records] == [
            "started",
            "started",
            "complete",
            "cleanup",
        ]
        assert records[-2].observation_id == "work"
        assert records[-1].capture is None
        assert runtime.drain()["entries"] == runtime.drain()["bytes"] == 0
        return {
            "started": 2,
            "completed": 1,
            "suppressed_remaining": 1,
            "retained_slots": 0,
        }
    finally:
        for token in reversed(tokens):
            context.detach(token)
        runtime.shutdown(time.monotonic() + 2)


async def context_walkthrough(app):
    from opentelemetry import context
    from temporalio import activity
    from temporalio.client import WorkflowHistory
    from temporalio.testing import ActivityEnvironment
    from temporalio.worker import Replayer, UnsandboxedWorkflowRunner

    global _replay_app
    _replay_app = app
    records = []
    runtime = Lifecycle(records.append, max_entries=2)
    install(runtime, app)

    @activity.defn
    def run_activity() -> int:
        assert activity.in_activity()
        return app.run(22)

    history = WorkflowHistory.from_json(
        "a9-local",
        {
            "events": [
                {
                    "eventId": "1",
                    "eventType": "EVENT_TYPE_WORKFLOW_EXECUTION_STARTED",
                    "workflowExecutionStartedEventAttributes": {
                        "workflowType": {"name": "A9Replay"},
                        "taskQueue": {"name": "a9-local"},
                        "workflowTaskTimeout": "10s",
                        "originalExecutionRunId": "a9-run",
                        "firstExecutionRunId": "a9-run",
                        "attempt": 1,
                    },
                },
                {
                    "eventId": "2",
                    "eventType": "EVENT_TYPE_WORKFLOW_TASK_SCHEDULED",
                    "workflowTaskScheduledEventAttributes": {
                        "taskQueue": {"name": "a9-local"},
                        "startToCloseTimeout": "10s",
                        "attempt": 1,
                    },
                },
                {
                    "eventId": "3",
                    "eventType": "EVENT_TYPE_WORKFLOW_TASK_STARTED",
                    "workflowTaskStartedEventAttributes": {
                        "scheduledEventId": "2",
                        "identity": "local",
                    },
                },
                {
                    "eventId": "4",
                    "eventType": "EVENT_TYPE_WORKFLOW_TASK_COMPLETED",
                    "workflowTaskCompletedEventAttributes": {
                        "scheduledEventId": "2",
                        "startedEventId": "3",
                        "identity": "local",
                    },
                },
                {
                    "eventId": "5",
                    "eventType": "EVENT_TYPE_WORKFLOW_EXECUTION_COMPLETED",
                    "workflowExecutionCompletedEventAttributes": {
                        "workflowTaskCompletedEventId": "4"
                    },
                },
            ]
        },
    )
    for event in history.events:
        event.event_time.FromJsonString("2026-01-01T00:00:00Z")
    try:
        await Replayer(
            workflows=[Replay], workflow_runner=UnsandboxedWorkflowRunner()
        ).replay_workflow(history)
        assert _replay_calls and all(_replay_calls)
        assert not records
        assert ActivityEnvironment().run(run_activity) == 22
        assert [r.completion for r in records] == ["started", "complete"]
        token = context.attach(
            context.set_value(context._SUPPRESS_INSTRUMENTATION_KEY, True)
        )
        try:
            assert app.run(23) == 23
        finally:
            context.detach(token)
        assert len(records) == 2
        error = ValueError("host exception identity")
        try:
            app.run(24, error=error)
        except ValueError as caught:
            assert caught is error
        else:
            raise AssertionError("host exception swallowed")
        assert len(records) == 4
        retired = 0
        for ending in ("return", "unwind"):
            for value in range(3):
                tokens = []

                def deny(tokens=tokens):
                    tokens.append(
                        context.attach(
                            context.set_value(
                                context._SUPPRESS_INSTRUMENTATION_KEY, True
                            )
                        )
                    )

                before = len(records)
                error = ValueError("suppressed unwind") if ending == "unwind" else None
                try:
                    assert app.run(value, body=deny, error=error) == value
                    assert error is None
                except ValueError as caught:
                    assert caught is error
                finally:
                    context.detach(tokens[0])
                assert len(records) == before + 2
                assert records[-2].completion == "started"
                assert records[-1].completion == "cleanup"
                assert records[-1].capture is None
                assert runtime.drain()["entries"] == runtime.drain()["bytes"] == 0
                retired += 1
        before = len(records)
        assert app.run(99) == 99
        assert len(records) == before + 2
        assert runtime.drain()["refused_count"] == 0
        assert runtime.drain()["entries"] == runtime.faults == 0
        return {
            "real_replay_calls": len(_replay_calls),
            "workflow_records": 0,
            "activity_records": 2,
            "otel_suppressed_records": 0,
            "suppressed_terminals_retired": retired,
            "exception_identity": "preserved",
        }
    finally:
        runtime.shutdown(time.monotonic() + 2)


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--revision", required=True)
    revision = parser.parse_args().revision
    assert not hasattr(_native.LifecycleMonitor, "_test_clock"), (
        "use the release extension"
    )
    app = make_app()
    result = {
        "revision": revision,
        "python": sys.version,
        "platform": platform.platform(),
        "native_version": _native.native_version(),
    }
    result["fork"] = fork_walkthrough(app)
    result["shutdown"] = shutdown_walkthrough(app)
    result["contexts"] = asyncio.run(context_walkthrough(app))
    result["contributor_suppression"] = contributor_walkthrough(app)
    print(json.dumps(result, indent=2))


if __name__ == "__main__":
    main()
