"""``struct.agent(metadata=...)`` reaches every span started inside it.

A cost or error query by customer tenant, agent purpose or any other key the
host passes must not need a TraceId join back to ``invoke_agent``: chat, tool,
nested-agent and the host's own spans on Struct's provider carry the same
``struct.metadata.*`` keys. A nested agent merges its metadata over its
parent's; nothing leaks out of the scope or across concurrent tasks; nothing
rides OTel Baggage (no HTTP headers).
"""

from __future__ import annotations

import asyncio
import json
import logging
from typing import Any

import pytest
from opentelemetry import baggage
from opentelemetry.sdk.trace import ReadableSpan
from opentelemetry.sdk.trace.export import SimpleSpanProcessor
from opentelemetry.sdk.trace.export.in_memory_span_exporter import InMemorySpanExporter

from struct_sdk import core
from struct_sdk.core import ContentCaptureMode, StructSDK, _patched_integrations


class _Exporter(InMemorySpanExporter):
    def named(self, name: str) -> ReadableSpan:
        spans = self.get_finished_spans()
        matches = [s for s in spans if s.name == name]
        assert len(matches) == 1, [s.name for s in spans]
        return matches[0]


@pytest.fixture()
def exporter() -> _Exporter:
    return _Exporter()


@pytest.fixture()
def sdk(exporter: _Exporter) -> StructSDK:
    _patched_integrations.clear()
    s = StructSDK()
    s.init(ingest_key="pk-test", service_name="t", endpoint="http://localhost:4318",
           content_capture=ContentCaptureMode.NONE)
    s._tracer_provider.add_span_processor(SimpleSpanProcessor(exporter))  # type: ignore[union-attr]
    return s


def _metadata(span: ReadableSpan) -> dict[str, Any]:
    prefix = "struct.metadata."
    return {k[len(prefix):]: v for k, v in (span.attributes or {}).items() if k.startswith(prefix)}


def _child(sdk: StructSDK, name: str, **attributes: Any) -> None:
    sdk.get_tracer("host").start_span(name, attributes=attributes or None).end()


def test_chat_and_tool_spans_inside_an_agent_carry_its_metadata(sdk: StructSDK, exporter: _Exporter) -> None:
    with sdk.agent(name="investigation", metadata={"tenant_id": "t_demo123", "purpose": "answer"}):
        _child(sdk, "chat claude-opus-5-5")
        with sdk.tool(name="lookup"):
            pass

    expected = {"tenant_id": "t_demo123", "purpose": "answer"}
    assert _metadata(exporter.named("chat claude-opus-5-5")) == expected
    assert _metadata(exporter.named("execute_tool lookup")) == expected
    assert _metadata(exporter.named("invoke_agent investigation")) == expected


def test_a_nested_agent_merges_over_its_parent(sdk: StructSDK, exporter: _Exporter) -> None:
    with sdk.agent(name="outer", metadata={"tenant_id": "t1", "run_kind": "main"}):
        with sdk.agent(name="inner", metadata={"run_kind": "fork", "purpose": "team_presence"}):
            _child(sdk, "chat inner")
        _child(sdk, "chat outer")

    assert _metadata(exporter.named("invoke_agent inner")) == {
        "tenant_id": "t1", "run_kind": "fork", "purpose": "team_presence"}
    assert _metadata(exporter.named("chat inner")) == {
        "tenant_id": "t1", "run_kind": "fork", "purpose": "team_presence"}
    # The inner scope's keys do not outlive it.
    assert _metadata(exporter.named("chat outer")) == {"tenant_id": "t1", "run_kind": "main"}


def test_nothing_outside_an_agent_and_nothing_leaks_after_it(sdk: StructSDK, exporter: _Exporter) -> None:
    _child(sdk, "chat before")
    with sdk.agent(name="a", metadata={"tenant_id": "t1"}):
        pass
    _child(sdk, "chat after")
    assert _metadata(exporter.named("chat before")) == {}
    assert _metadata(exporter.named("chat after")) == {}


def test_an_attribute_the_host_sets_at_start_wins(sdk: StructSDK, exporter: _Exporter) -> None:
    with sdk.agent(name="a", metadata={"tenant_id": "from-agent"}):
        _child(sdk, "chat explicit", **{"struct.metadata.tenant_id": "explicit"})
    assert _metadata(exporter.named("chat explicit")) == {"tenant_id": "explicit"}


def test_metadata_never_rides_baggage(sdk: StructSDK, exporter: _Exporter) -> None:
    with sdk.agent(name="a", metadata={"tenant_id": "t1"}):
        assert baggage.get_all() == {}


@pytest.mark.asyncio
async def test_concurrent_agents_on_separate_tasks_keep_their_own_metadata(
    sdk: StructSDK, exporter: _Exporter,
) -> None:
    # asyncio.Event, not Barrier (3.11+): the SDK supports Python 3.10.
    entered: list[str] = []
    both_inside = asyncio.Event()

    async def run(tenant: str) -> None:
        async with sdk.agent(name=f"agent {tenant}", metadata={"tenant_id": tenant}):
            entered.append(tenant)
            if len(entered) == 2:
                both_inside.set()
            await both_inside.wait()
            _child(sdk, f"chat {tenant}")

    await asyncio.gather(run("a"), run("b"))
    assert _metadata(exporter.named("chat a")) == {"tenant_id": "a"}
    assert _metadata(exporter.named("chat b")) == {"tenant_id": "b"}


@pytest.mark.asyncio
async def test_agent_closed_on_a_foreign_task_is_clean(
    sdk: StructSDK, exporter: _Exporter, caplog: pytest.LogCaptureFixture,
) -> None:
    caplog.set_level(logging.DEBUG)
    cm = sdk.agent(name="a", metadata={"tenant_id": "t1"})
    await cm.__aenter__()

    async def finalize() -> None:
        await cm.__aexit__(None, None, None)

    await asyncio.create_task(finalize())
    assert "Failed to detach context" not in caplog.text
    assert not [r for r in caplog.records if r.levelno >= logging.WARNING]
    assert _metadata(exporter.named("invoke_agent a")) == {"tenant_id": "t1"}


def test_a_broken_metadata_read_never_stops_a_span(
    sdk: StructSDK, exporter: _Exporter, monkeypatch: pytest.MonkeyPatch,
) -> None:
    class _Broken:
        def get(self, default: Any = None) -> Any:
            raise RuntimeError("telemetry bug")

    with sdk.agent(name="a", metadata={"tenant_id": "t1"}):
        # Restored before the agent exits, so its contextvar reset runs for real.
        with monkeypatch.context() as patch:
            patch.setattr(core, "_current_metadata", _Broken())
            _child(sdk, "chat survives")
    assert exporter.named("chat survives").end_time is not None


def test_uninitialised_sdk_agent_is_a_no_op() -> None:
    s = StructSDK()
    with s.agent(name="a", metadata={"tenant_id": "t1"}):
        pass


def test_a_none_value_is_skipped_without_warnings(
    sdk: StructSDK, exporter: _Exporter, caplog: pytest.LogCaptureFixture,
) -> None:
    caplog.set_level(logging.WARNING)
    with sdk.agent(name="a", metadata={"tenant_id": "t1", "purpose": None}):
        # Keep agent-entry warnings: invalid values are skipped on all spans.
        for i in range(3):
            _child(sdk, f"chat {i}")
    assert _metadata(exporter.named("chat 2")) == {"tenant_id": "t1"}
    assert not [r for r in caplog.records if r.levelno >= logging.WARNING], caplog.text


def test_a_value_otel_cannot_store_is_skipped_on_child_spans_without_warnings(
    sdk: StructSDK, exporter: _Exporter, caplog: pytest.LogCaptureFixture,
) -> None:
    caplog.set_level(logging.WARNING)
    with sdk.agent(name="a", metadata={"tenant_id": "t1", "cfg": {"nested": 1}, "ids": ["a", "b"]}):
        # Keep agent-entry warnings: invalid values are skipped on all spans.
        for i in range(3):
            _child(sdk, f"chat {i}")
    assert _metadata(exporter.named("chat 2")) == {"tenant_id": "t1", "ids": ("a", "b")}
    assert not [r for r in caplog.records if r.levelno >= logging.WARNING], caplog.text


@pytest.mark.asyncio
async def test_an_agent_closed_on_a_foreign_task_leaves_no_metadata_behind(
    sdk: StructSDK, exporter: _Exporter,
) -> None:
    cm = sdk.agent(name="a", metadata={"tenant_id": "t1"})
    await cm.__aenter__()

    async def finalize() -> None:
        await cm.__aexit__(None, None, None)
        _child(sdk, "chat after on B")

    await asyncio.create_task(finalize())
    _child(sdk, "chat after on A")
    assert _metadata(exporter.named("chat after on A")) == {}
    assert _metadata(exporter.named("chat after on B")) == {}


def test_an_inner_none_inherits_on_the_agent_and_its_children(sdk: StructSDK, exporter: _Exporter) -> None:
    with sdk.agent(name="outer", metadata={"purpose": "answer"}):
        with sdk.agent(name="inner", metadata={"purpose": None}):
            _child(sdk, "chat inner")
    assert _metadata(exporter.named("invoke_agent inner")) == {"purpose": "answer"}
    assert _metadata(exporter.named("chat inner")) == {"purpose": "answer"}


def test_an_empty_sequence_reaches_child_spans(sdk: StructSDK, exporter: _Exporter) -> None:
    with sdk.agent(name="a", metadata={"ids": []}):
        _child(sdk, "chat empty")
    assert _metadata(exporter.named("chat empty")) == {"ids": ()}



@pytest.mark.asyncio
async def test_a_closed_outer_scope_stops_applying_inside_an_open_inner_one(
    sdk: StructSDK, exporter: _Exporter,
) -> None:
    outer = sdk.agent(name="outer", metadata={"tenant_id": "old"})
    await outer.__aenter__()
    inner_entered, outer_closed = asyncio.Event(), asyncio.Event()

    async def task_b() -> None:
        async with sdk.agent(name="inner", metadata={"purpose": "new"}):
            inner_entered.set()
            await outer_closed.wait()
            _child(sdk, "chat B after outer closed")

    b = asyncio.create_task(task_b())
    await inner_entered.wait()
    await outer.__aexit__(None, None, None)  # task A closes the outer scope
    outer_closed.set()
    await b
    assert _metadata(exporter.named("chat B after outer closed")) == {"purpose": "new"}


@pytest.mark.asyncio
async def test_closed_frames_do_not_pile_up_on_a_surviving_task(sdk: StructSDK) -> None:
    for _ in range(200):
        cm = sdk.agent(name="a", metadata={"tenant_id": "t1"})
        await cm.__aenter__()

        async def finalize() -> None:
            await cm.__aexit__(None, None, None)

        await asyncio.create_task(finalize())
    depth, frame = 0, core._current_metadata.get(None)
    while frame is not None:
        depth, frame = depth + 1, frame.parent
    assert depth <= 1


@pytest.mark.asyncio
async def test_overlapping_handoffs_keep_the_frame_chain_bounded(sdk: StructSDK, exporter: _Exporter) -> None:
    """Each task enters its successor's scope before its own is closed elsewhere;
    the chain must stay bounded and the open scope's metadata intact."""
    previous = sdk.agent(name="a0", metadata={"tenant_id": "t0"})
    await previous.__aenter__()
    for i in range(1, 300):
        current = sdk.agent(name=f"a{i}", metadata={"tenant_id": f"t{i}"})
        await current.__aenter__()  # successor starts before the predecessor exits

        async def finalize(cm: Any = previous) -> None:
            await cm.__aexit__(None, None, None)

        await asyncio.create_task(finalize())
        previous = current
    _child(sdk, "chat at the end")
    assert _metadata(exporter.named("chat at the end")) == {"tenant_id": "t299"}
    depth, frame = 0, core._current_metadata.get(None)
    while frame is not None:
        depth, frame = depth + 1, frame.parent
    assert depth <= 2
    await previous.__aexit__(None, None, None)


@pytest.mark.asyncio
async def test_overlapping_handoffs_under_an_unsampled_trace_stay_bounded(sdk: StructSDK) -> None:
    """An unsampled host trace makes every agent span non-recording, so no span
    processor runs: entering a scope must compact the chain by itself."""
    from opentelemetry import context as otel_context
    from opentelemetry import trace as otel_trace
    from opentelemetry.trace import NonRecordingSpan, SpanContext, TraceFlags

    unsampled = NonRecordingSpan(SpanContext(0x1234, 0x5678, is_remote=True, trace_flags=TraceFlags(0)))
    token = otel_context.attach(otel_trace.set_span_in_context(unsampled))
    try:
        previous = sdk.agent(name="a0", metadata={"tenant_id": "t0"})
        await previous.__aenter__()
        for i in range(1, 300):
            current = sdk.agent(name=f"a{i}", metadata={"tenant_id": f"t{i}"})
            await current.__aenter__()

            async def finalize(cm: Any = previous) -> None:
                await cm.__aexit__(None, None, None)

            await asyncio.create_task(finalize())
            previous = current
        depth, frame = 0, core._current_metadata.get(None)
        while frame is not None:
            depth, frame = depth + 1, frame.parent
        assert depth <= 2
        await previous.__aexit__(None, None, None)
    finally:
        otel_context.detach(token)


@pytest.mark.asyncio
async def test_generators_closed_out_of_order_on_one_task_keep_the_inner_scope(
    sdk: StructSDK, exporter: _Exporter,
) -> None:
    async def scope(name: str, metadata: dict[str, str]) -> Any:
        async with sdk.agent(name=name, metadata=metadata):
            yield
            yield

    outer = scope("outer", {"tenant_id": "t_demo123"})
    await outer.__anext__()
    inner = scope("inner", {"purpose": "answer"})
    await inner.__anext__()
    await outer.aclose()  # the outer scope ends first, on the same task
    _child(sdk, "chat inner after outer closed")
    assert _metadata(exporter.named("chat inner after outer closed")) == {"purpose": "answer"}
    await inner.aclose()
    _child(sdk, "chat after both")
    assert _metadata(exporter.named("chat after both")) == {}



def test_a_list_is_snapshotted_when_the_scope_starts(sdk: StructSDK, exporter: _Exporter) -> None:
    ids = ["before"]
    with sdk.agent(name="a", metadata={"ids": ids}):
        ids.append("after")
        _child(sdk, "chat after append")
    assert _metadata(exporter.named("invoke_agent a")) == {"ids": ("before",)}
    assert _metadata(exporter.named("chat after append")) == {"ids": ("before",)}


def test_integers_outside_signed_64_bit_are_skipped(sdk: StructSDK, exporter: _Exporter) -> None:
    with sdk.agent(name="a", metadata={"big": 2**63, "seq": [2**63], "neg": -2**63 - 1,
                                       "ok": 2**63 - 1, "flag": True}):
        _child(sdk, "chat ints")
    assert _metadata(exporter.named("chat ints")) == {"ok": 2**63 - 1, "flag": True}


def test_repeated_metadata_faults_log_one_traceback_per_site(
    sdk: StructSDK, exporter: _Exporter, monkeypatch: pytest.MonkeyPatch, caplog: pytest.LogCaptureFixture,
) -> None:
    class _Broken:
        def get(self, default: Any = None) -> Any:
            raise RuntimeError("telemetry bug")

    core._first_failure_logged.discard("metadata.on_start")
    caplog.set_level(logging.DEBUG, logger="struct_sdk")
    with monkeypatch.context() as patch:
        patch.setattr(core, "_current_metadata", _Broken())
        for i in range(3):
            _child(sdk, f"chat fault {i}")
    records = [r for r in caplog.records if "metadata.on_start" in r.getMessage()]
    assert len(records) == 3
    assert [r.exc_info is not None for r in records] == [True, False, False]


def test_inherited_metadata_never_evicts_attributes_set_at_start(sdk: StructSDK, exporter: _Exporter) -> None:
    many = {f"key{i}": i for i in range(129)}
    with sdk.agent(name="wide", metadata=many):
        _child(sdk, "host child", **{"host.important": "yes", "struct.metadata.key128": "explicit"})
    span = exporter.named("host child")
    assert span.attributes is not None
    assert span.attributes["host.important"] == "yes"
    metadata = _metadata(span)
    assert metadata["key128"] == "explicit"
    assert len(metadata) == 1 + core.MAX_METADATA_KEYS


def test_no_inherited_metadata_when_the_limit_leaves_no_headroom(sdk: StructSDK, exporter: _Exporter) -> None:
    from opentelemetry.sdk.trace import SpanLimits, TracerProvider

    provider = TracerProvider(span_limits=SpanLimits(max_span_attributes=core.METADATA_HEADROOM))
    provider.add_span_processor(core._MetadataSpanProcessor())
    provider.add_span_processor(SimpleSpanProcessor(exporter))
    with sdk.agent(name="narrow", metadata={"tenant_id": "t1"}):
        provider.get_tracer("host").start_span("narrow child", attributes={"host.important": "yes"}).end()
    span = exporter.named("narrow child")
    assert dict(span.attributes or {}) == {"host.important": "yes"}


def test_strings_protobuf_cannot_encode_are_skipped_and_export_quietly(
    sdk: StructSDK, exporter: _Exporter, caplog: pytest.LogCaptureFixture,
) -> None:
    from opentelemetry.exporter.otlp.proto.common.trace_encoder import encode_spans

    bad = json.loads('"\\ud800"')  # a lone surrogate, as json.loads produces it
    with sdk.agent(name="outer", metadata={"label": "outer", "seq": ["a"]}):
        with sdk.agent(name="inner", metadata={"label": bad, "seq": ["b", bad], bad: "x", "ok": "v"}):
            _child(sdk, "host child")
    child = exporter.named("host child")
    assert _metadata(child) == {"label": "outer", "seq": ("a",), "ok": "v"}
    assert _metadata(exporter.named("invoke_agent inner")) == {"label": "outer", "seq": ("a",), "ok": "v"}
    caplog.set_level(logging.DEBUG)
    encode_spans(exporter.get_finished_spans()).SerializeToString()
    assert not [r for r in caplog.records if r.levelno >= logging.WARNING], caplog.text


@pytest.mark.asyncio
async def test_a_lookup_releases_closed_frames_from_the_head(sdk: StructSDK, exporter: _Exporter) -> None:
    scopes = [sdk.agent(name=f"a{i}", metadata={"k": i}) for i in range(100)]
    for scope in scopes:
        scope.__enter__()

    async def close_elsewhere() -> None:
        for scope in reversed(scopes):
            scope.__exit__(None, None, None)

    await asyncio.create_task(close_elsewhere())
    scopes.clear()  # drop the context managers
    _child(sdk, "after foreign close")
    assert _metadata(exporter.named("after foreign close")) == {}
    assert core._current_metadata.get(None) is None  # the closed chain is no longer the head
