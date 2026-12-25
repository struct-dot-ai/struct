"""Tests for struct_sdk.core — StructSDK initialization, content capture modes, and span creation."""

import asyncio
import inspect
import json
import logging
import os
import subprocess
import sys
import threading
import types
import uuid
import warnings
from typing import Callable, Sequence

import pytest
from opentelemetry.sdk.trace.export import SimpleSpanProcessor, SpanExporter, SpanExportResult, ReadableSpan
from opentelemetry.trace import StatusCode

from struct_sdk import core
from struct_sdk.core import ContentCaptureMode, StructSDK, _patched_integrations


class InMemorySpanExporter(SpanExporter):
    """Minimal in-memory exporter for testing."""

    def __init__(self) -> None:
        self._spans: list[ReadableSpan] = []
        self._lock = threading.Lock()

    def export(self, spans: Sequence[ReadableSpan]) -> SpanExportResult:
        with self._lock:
            self._spans.extend(spans)
        return SpanExportResult.SUCCESS

    def get_finished_spans(self) -> list[ReadableSpan]:
        with self._lock:
            return list(self._spans)

    def shutdown(self) -> None:
        pass


@pytest.fixture()
def sdk():
    """Create a fresh SDK instance for each test (not globally initialized)."""
    # Clear patched integrations so auto_instrument doesn't carry state between tests
    _patched_integrations.clear()
    return StructSDK()


@pytest.fixture()
def initialized_sdk(sdk: StructSDK):
    """SDK that has been initialized (with a dummy key)."""
    sdk.init(ingest_key="pk-test-key", service_name="test-agent", endpoint="http://localhost:4318")
    return sdk


class TestStructSDKInit:
    def test_not_initialized_by_default(self, sdk: StructSDK):
        assert sdk._initialized is False
        assert sdk._tracer_provider is None
        assert sdk._logger_provider is None

    def test_init_sets_initialized(self, initialized_sdk: StructSDK):
        assert initialized_sdk._initialized is True
        assert initialized_sdk._tracer_provider is not None
        assert initialized_sdk._logger_provider is not None

    def test_init_stores_config(self, sdk: StructSDK):
        sdk.init(
            ingest_key="pk-abc123",
            service_name="my-agent",
            endpoint="http://custom:4318",
        )
        assert sdk._ingest_key == "pk-abc123"
        assert sdk._endpoint == "http://custom:4318"

    def test_double_init_is_noop(self, initialized_sdk: StructSDK):
        provider = initialized_sdk._tracer_provider
        initialized_sdk.init(ingest_key="pk-different", service_name="other")
        # Should not have changed anything
        assert initialized_sdk._tracer_provider is provider
        assert initialized_sdk._ingest_key == "pk-test-key"

    def test_a_log_handler_that_raises_does_not_cut_init_short(
        self, sdk: StructSDK, monkeypatch: pytest.MonkeyPatch, failing_log_handler: Callable[..., None]
    ):
        """init() warns about a setting it doesn't know, and says which AI libraries it traces."""
        traced: list[str] = []
        for name in ("ai_one", "ai_two"):
            library = types.SimpleNamespace(patch=lambda sdk, name=name: traced.append(name))
            monkeypatch.setitem(sys.modules, name, library)
        monkeypatch.setattr(core, "_GENAI_INTEGRATIONS", [(name, name, (name,)) for name in ("ai_one", "ai_two")])
        failing_log_handler("struct_sdk")

        sdk.init(ingest_key="pk-test", content_capture="everything", endpoint="http://localhost:4318")

        assert sdk._initialized
        assert traced == ["ai_one", "ai_two"]

    @pytest.mark.parametrize("deferred", [False, True])
    def test_a_log_handler_that_raises_does_not_cut_init_short_when_the_app_has_its_own_handle_on_structs_logger(
        self, sdk: StructSDK, failing_log_handler: Callable[..., None], own_log_handle: Callable[..., list[str]], deferred: bool
    ):
        """The app can only set it once Struct is imported, so after Struct has put its guard there."""
        seen = own_log_handle(core.logger)
        failing_log_handler("struct_sdk", logging.WARNING)

        sdk.init(ingest_key="pk-test", content_capture="everything", endpoint="http://localhost:4318", defer_start=deferred)
        if deferred:
            sdk.start()

        assert sdk._initialized and sdk._tracer_provider is not None
        assert sdk._content_capture is ContentCaptureMode.NONE
        assert sum("'everything'" in message for message in seen) == 1

    @pytest.mark.parametrize(
        ("setting", "wrong"),
        [
            ("OTEL_RESOURCE_ATTRIBUTES", "team=payments,"),
            ("OTEL_TRACES_SAMPLER", "sometimes"),
            ("OTEL_EXPORTER_OTLP_HEADERS", "api-key:none"),
        ],
    )
    def test_a_log_handler_that_raises_on_a_wrong_opentelemetry_setting_does_not_cut_init_short(
        self, sdk: StructSDK, monkeypatch: pytest.MonkeyPatch, caplog: pytest.LogCaptureFixture,
        failing_log_handler: Callable[..., None], setting: str, wrong: str,
    ):
        """OpenTelemetry warns about it while init() sets up. The app's logs still get that warning."""
        monkeypatch.setenv("OTEL_SERVICE_NAME", "checkout")
        monkeypatch.setenv("OTEL_RESOURCE_ATTRIBUTES", "team=payments")
        monkeypatch.setenv(setting, wrong)
        failing_log_handler(None, logging.WARNING)

        sdk.init(ingest_key="pk-test", endpoint="http://localhost:4318")

        assert sdk._initialized and sdk._tracer_provider is not None
        resource = sdk._tracer_provider.resource.attributes
        assert (resource["service.name"], resource["team"]) == ("checkout", "payments")
        assert any(r.levelno == logging.WARNING and r.name.startswith("opentelemetry") for r in caplog.records)

    def test_a_log_handler_that_raises_on_a_wrong_opentelemetry_setting_does_not_fail_the_import_of_struct(self):
        """OpenTelemetry's logs SDK detects the resource while it is imported."""
        app = """
import logging

class Failing(logging.Handler):
    def emit(self, record):
        raise RuntimeError("the app's log handler failed")

logging.getLogger().addHandler(Failing())
import struct_sdk
print("imported")
"""
        env = {**os.environ, "OTEL_RESOURCE_ATTRIBUTES": "team"}
        run = subprocess.run([sys.executable, "-c", app], env=env, capture_output=True, text=True, timeout=60)

        assert run.stdout == "imported\n", run.stderr

    def test_a_log_handler_that_raises_does_not_stop_a_library_from_being_traced(
        self, sdk: StructSDK, monkeypatch: pytest.MonkeyPatch, failing_log_handler: Callable[..., None]
    ):
        """The module that traces a library loads when the app imports it, with a logger of its own."""
        traced: list[StructSDK] = []
        own = logging.getLogger(f"struct_sdk.{uuid.uuid4()}")

        def patch(sdk: StructSDK) -> None:
            own.debug("a message from that module")
            traced.append(sdk)

        monkeypatch.setitem(sys.modules, "struct_sdk.later", types.SimpleNamespace(patch=patch))
        failing_log_handler("struct_sdk")

        sdk._patch_integration("later", "struct_sdk.later")

        assert traced == [sdk]

    def test_get_tracer_before_init_raises(self, sdk: StructSDK):
        with pytest.raises(RuntimeError, match="Call struct.init"):
            sdk.get_tracer()

    def test_get_logger_before_init_raises(self, sdk: StructSDK):
        with pytest.raises(RuntimeError, match="Call struct.init"):
            sdk.get_logger()

    def test_get_tracer_after_init(self, initialized_sdk: StructSDK):
        tracer = initialized_sdk.get_tracer("test")
        assert tracer is not None

    def test_init_sets_a_service_instance_id(self, sdk: StructSDK):
        # Replicas of one service share service.name; without an instance id
        # their gauges and spans cannot be told apart downstream. The id is per
        # process, not per init(): OpenTelemetry >= 1.45 generates one per PID.
        sdk.init(ingest_key="pk-test", service_name="checkout", endpoint="http://localhost:4318")
        assert sdk._tracer_provider.resource.attributes.get("service.instance.id")  # type: ignore[union-attr]

    def test_service_identity_comes_from_otel_env_when_not_passed(
        self, sdk: StructSDK, monkeypatch: pytest.MonkeyPatch
    ):
        monkeypatch.setenv("OTEL_SERVICE_NAME", "checkout-api")
        monkeypatch.setenv(
            "OTEL_RESOURCE_ATTRIBUTES", "service.version=1.4.2,deployment.environment=production"
        )
        sdk.init(ingest_key="pk-test", endpoint="http://localhost:4318")
        attributes = sdk._tracer_provider.resource.attributes  # type: ignore[union-attr]
        assert attributes["service.name"] == "checkout-api"
        assert attributes["service.version"] == "1.4.2"
        assert attributes["deployment.environment"] == "production"
        assert attributes["deployment.environment.name"] == "production"
        assert (sdk._service_name, sdk._environment) == ("checkout-api", "production")

    def test_the_standard_environment_key_in_otel_env_fills_both_keys(
        self, sdk: StructSDK, monkeypatch: pytest.MonkeyPatch
    ):
        monkeypatch.setenv("OTEL_RESOURCE_ATTRIBUTES", "deployment.environment.name=staging")
        sdk.init(ingest_key="pk-test", endpoint="http://localhost:4318")
        attributes = sdk._tracer_provider.resource.attributes  # type: ignore[union-attr]
        assert attributes["deployment.environment.name"] == "staging"
        assert attributes["deployment.environment"] == "staging"
        assert sdk._environment == "staging"

    @pytest.mark.parametrize(
        "value",
        ["deployment.environment.name=,deployment.environment=prod", "deployment.environment.name=prod,deployment.environment="],
    )
    def test_an_empty_environment_key_counts_as_missing(
        self, sdk: StructSDK, monkeypatch: pytest.MonkeyPatch, value: str
    ):
        monkeypatch.setenv("OTEL_RESOURCE_ATTRIBUTES", value)
        sdk.init(ingest_key="pk-test", endpoint="http://localhost:4318")
        attributes = sdk._tracer_provider.resource.attributes  # type: ignore[union-attr]
        assert attributes["deployment.environment.name"] == "prod"
        assert attributes["deployment.environment"] == "prod"
        assert sdk._environment == "prod"

    def test_explicit_environment_writes_both_keys_over_otel_env(
        self, sdk: StructSDK, monkeypatch: pytest.MonkeyPatch
    ):
        monkeypatch.setenv(
            "OTEL_RESOURCE_ATTRIBUTES", "deployment.environment.name=staging,deployment.environment=qa"
        )
        sdk.init(ingest_key="pk-test", environment="production", endpoint="http://localhost:4318")
        attributes = sdk._tracer_provider.resource.attributes  # type: ignore[union-attr]
        assert attributes["deployment.environment.name"] == "production"
        assert attributes["deployment.environment"] == "production"
        assert sdk._environment == "production"

    def test_two_different_environments_in_otel_env_are_kept_and_the_standard_one_is_read(
        self, sdk: StructSDK, monkeypatch: pytest.MonkeyPatch
    ):
        monkeypatch.setenv(
            "OTEL_RESOURCE_ATTRIBUTES", "deployment.environment.name=staging,deployment.environment=qa"
        )
        sdk.init(ingest_key="pk-test", endpoint="http://localhost:4318")
        attributes = sdk._tracer_provider.resource.attributes  # type: ignore[union-attr]
        assert attributes["deployment.environment.name"] == "staging"
        assert attributes["deployment.environment"] == "qa"
        assert sdk._environment == "staging"

    def test_explicit_service_identity_wins_over_otel_env(
        self, sdk: StructSDK, monkeypatch: pytest.MonkeyPatch
    ):
        monkeypatch.setenv("OTEL_SERVICE_NAME", "from-env")
        sdk.init(ingest_key="pk-test", service_name="checkout-api", endpoint="http://localhost:4318")
        assert sdk._tracer_provider.resource.attributes["service.name"] == "checkout-api"  # type: ignore[union-attr]

    def test_service_identity_defaults_without_args_or_env(
        self, sdk: StructSDK, monkeypatch: pytest.MonkeyPatch
    ):
        monkeypatch.delenv("OTEL_SERVICE_NAME", raising=False)
        monkeypatch.delenv("OTEL_RESOURCE_ATTRIBUTES", raising=False)
        sdk.init(ingest_key="pk-test", endpoint="http://localhost:4318")
        attributes = sdk._tracer_provider.resource.attributes  # type: ignore[union-attr]
        assert attributes["service.name"] == "default-agent"
        assert attributes["service.version"] == "0.0.0"
        assert attributes["deployment.environment"] == "development"
        assert attributes["deployment.environment.name"] == "development"

    def test_an_explicit_name_that_starts_like_otels_default_is_kept(
        self, sdk: StructSDK, monkeypatch: pytest.MonkeyPatch
    ):
        monkeypatch.delenv("OTEL_SERVICE_NAME", raising=False)
        monkeypatch.delenv("OTEL_RESOURCE_ATTRIBUTES", raising=False)
        sdk.init(ingest_key="pk-test", service_name="unknown_service-api", endpoint="http://localhost:4318")
        assert sdk._tracer_provider.resource.attributes["service.name"] == "unknown_service-api"  # type: ignore[union-attr]

    def test_an_env_name_that_starts_like_otels_default_is_kept(
        self, sdk: StructSDK, monkeypatch: pytest.MonkeyPatch
    ):
        monkeypatch.setenv("OTEL_SERVICE_NAME", "unknown_service-api")
        sdk.init(ingest_key="pk-test", endpoint="http://localhost:4318")
        assert sdk._tracer_provider.resource.attributes["service.name"] == "unknown_service-api"  # type: ignore[union-attr]

    def test_resource_carries_host_runtime_and_commit_metadata(
        self, sdk: StructSDK, monkeypatch: pytest.MonkeyPatch
    ):
        monkeypatch.setenv("STRUCT_GIT_COMMIT_SHA", "3f9c2a1")
        monkeypatch.setenv("STRUCT_GIT_REPOSITORY_URL", "https://github.com/acme/checkout-api")
        sdk.init(ingest_key="pk-test", service_name="checkout-api", endpoint="http://localhost:4318")
        attributes = sdk._tracer_provider.resource.attributes  # type: ignore[union-attr]
        assert attributes["host.name"]
        assert attributes["os.type"] in ("linux", "darwin", "windows")
        assert attributes["process.runtime.name"] == "cpython"
        assert attributes["vcs.ref.head.revision"] == "3f9c2a1"
        assert attributes["vcs.repository.url.full"] == "https://github.com/acme/checkout-api"
        assert "process.command_args" not in attributes
        assert "process.command_line" not in attributes

    def test_resource_attributes_env_wins_over_detected_metadata(
        self, sdk: StructSDK, monkeypatch: pytest.MonkeyPatch
    ):
        monkeypatch.setenv("STRUCT_GIT_COMMIT_SHA", "3f9c2a1")
        monkeypatch.setenv("OTEL_RESOURCE_ATTRIBUTES", "vcs.ref.head.revision=release-42,host.name=pod-a")
        sdk.init(ingest_key="pk-test", endpoint="http://localhost:4318")
        attributes = sdk._tracer_provider.resource.attributes  # type: ignore[union-attr]
        assert attributes["vcs.ref.head.revision"] == "release-42"
        assert attributes["host.name"] == "pod-a"

    def test_host_provided_service_instance_id_is_kept(
        self, sdk: StructSDK, monkeypatch: pytest.MonkeyPatch
    ):
        monkeypatch.setenv("OTEL_RESOURCE_ATTRIBUTES", "service.instance.id=checkout-7f9c")
        sdk.init(ingest_key="pk-test", service_name="checkout", endpoint="http://localhost:4318")
        resource = sdk._tracer_provider.resource  # type: ignore[union-attr]
        assert resource.attributes["service.instance.id"] == "checkout-7f9c"


class TestContentCaptureModes:
    def test_default_captures_no_content(self, sdk: StructSDK):
        sdk.init(ingest_key="pk-test", endpoint="http://localhost:4318")
        assert sdk.content_capture == ContentCaptureMode.NONE

    def test_capture_content_true_keeps_event_only(self, sdk: StructSDK):
        sdk.init(ingest_key="pk-test", capture_content=True, endpoint="http://localhost:4318")
        assert sdk.content_capture == ContentCaptureMode.EVENT_ONLY

    def test_capture_content_false_sets_none(self, sdk: StructSDK):
        sdk.init(ingest_key="pk-test", capture_content=False, endpoint="http://localhost:4318")
        assert sdk.content_capture == ContentCaptureMode.NONE

    def test_explicit_mode_overrides_bool(self, sdk: StructSDK):
        sdk.init(
            ingest_key="pk-test",
            capture_content=False,
            content_capture=ContentCaptureMode.SPAN_AND_EVENT,
            endpoint="http://localhost:4318",
        )
        assert sdk.content_capture == ContentCaptureMode.SPAN_AND_EVENT

    def test_a_mode_given_as_its_string_is_that_mode(self, sdk: StructSDK):
        # Before: init() logged self._content_capture.value and raised AttributeError
        # into the caller for content_capture="span_and_event".
        sdk.init(ingest_key="pk-test", content_capture="span_and_event", endpoint="http://localhost:4318")
        assert sdk.content_capture is ContentCaptureMode.SPAN_AND_EVENT
        assert sdk.emit_events is True and sdk.emit_span_content is True

    def test_an_unknown_mode_captures_no_content_and_does_not_raise(self, sdk: StructSDK, caplog):
        with caplog.at_level("WARNING", logger="struct_sdk"):
            sdk.init(ingest_key="pk-test", content_capture="everything", endpoint="http://localhost:4318")
        assert sdk.content_capture is ContentCaptureMode.NONE
        assert any("unknown content_capture" in r.getMessage() for r in caplog.records)

    def test_emit_events_property(self, sdk: StructSDK):
        sdk.init(ingest_key="pk-test", content_capture=ContentCaptureMode.EVENT_ONLY, endpoint="http://localhost:4318")
        assert sdk.emit_events is True
        assert sdk.emit_span_content is False

    def test_emit_span_content_property(self, sdk: StructSDK):
        sdk.init(ingest_key="pk-test", content_capture=ContentCaptureMode.SPAN_ONLY, endpoint="http://localhost:4318")
        assert sdk.emit_events is False
        assert sdk.emit_span_content is True

    def test_span_and_event_enables_both(self, sdk: StructSDK):
        sdk.init(ingest_key="pk-test", content_capture=ContentCaptureMode.SPAN_AND_EVENT, endpoint="http://localhost:4318")
        assert sdk.emit_events is True
        assert sdk.emit_span_content is True

    def test_none_disables_both(self, sdk: StructSDK):
        sdk.init(ingest_key="pk-test", content_capture=ContentCaptureMode.NONE, endpoint="http://localhost:4318")
        assert sdk.emit_events is False
        assert sdk.emit_span_content is False
        assert sdk.capture_content is False

    def test_capture_content_backward_compat(self, sdk: StructSDK):
        # EVENT_ONLY => capture_content should be True
        sdk.init(ingest_key="pk-test", content_capture=ContentCaptureMode.EVENT_ONLY, endpoint="http://localhost:4318")
        assert sdk.capture_content is True

    def test_explicit_content_capture_emits_one_time_user_warning(self, monkeypatch):
        import warnings
        from struct_sdk import core

        monkeypatch.setattr(core, "_content_capture_warned_pid", None)
        _patched_integrations.clear()

        with warnings.catch_warnings(record=True) as caught:
            warnings.simplefilter("always", UserWarning)
            off = StructSDK()
            off.init(ingest_key="pk-test", endpoint="http://localhost:4318", auto_instrument=False)
            assert [w for w in caught if "content capture is enabled" in str(w.message)] == []

            first = StructSDK()
            first.init(
                ingest_key="pk-test",
                content_capture=ContentCaptureMode.EVENT_ONLY,
                endpoint="http://localhost:4318",
                auto_instrument=False,
            )
            notices = [w for w in caught if "content capture is enabled" in str(w.message)]
            assert len(notices) == 1
            assert notices[0].category is UserWarning
            assert "content_capture=event_only" in str(notices[0].message)

            second = StructSDK()
            second.init(
                ingest_key="pk-test",
                capture_content=True,
                endpoint="http://localhost:4318",
                auto_instrument=False,
            )
            assert len([w for w in caught if "content capture is enabled" in str(w.message)]) == 1

            # Fork resets the per-process notice state so a child process gets its own notice.
            core._sdk_after_fork()
            child = StructSDK()
            child.init(
                ingest_key="pk-test",
                content_capture=ContentCaptureMode.EVENT_ONLY,
                endpoint="http://localhost:4318",
                auto_instrument=False,
            )
            assert len([w for w in caught if "content capture is enabled" in str(w.message)]) == 2

    def test_content_capture_warning_never_raises_under_error_filter(self, monkeypatch):
        import warnings
        from struct_sdk import core

        monkeypatch.setattr(core, "_content_capture_warned_pid", None)
        _patched_integrations.clear()

        with warnings.catch_warnings():
            warnings.simplefilter("error", UserWarning)
            sdk = StructSDK()
            sdk.init(
                ingest_key="pk-test",
                content_capture=ContentCaptureMode.SPAN_ONLY,
                endpoint="http://localhost:4318",
                auto_instrument=False,
            )
            assert sdk._initialized is True
            assert sdk.content_capture is ContentCaptureMode.SPAN_ONLY


class TestNoOpContext:
    def test_agent_decorator_noop_when_not_initialized(self, sdk: StructSDK):
        @sdk.agent()
        def my_func():
            return 42

        assert my_func() == 42

    def test_tool_decorator_noop_when_not_initialized(self, sdk: StructSDK):
        @sdk.tool()
        def my_tool(x: int):
            return x * 2

        assert my_tool(5) == 10

    def test_agent_context_manager_noop(self, sdk: StructSDK):
        with sdk.agent(name="test"):
            result = 1 + 1
        assert result == 2

    def test_agent_invalid_argument_raises(self, sdk: StructSDK):
        # Uninitialised SDK returns the argument unchanged for non-callable
        # but initialized SDK should raise for non-callable, non-None
        sdk.init(ingest_key="pk-test", endpoint="http://localhost:4318")
        with pytest.raises(TypeError, match="callable"):
            sdk.agent("not_a_function")  # type: ignore[arg-type]


@pytest.fixture()
def sdk_with_exporter():
    """SDK with an in-memory span exporter for asserting on created spans."""
    _patched_integrations.clear()
    sdk = StructSDK()
    sdk.init(ingest_key="pk-test", service_name="test-agent", endpoint="http://localhost:4318")

    exporter = InMemorySpanExporter()
    sdk._tracer_provider.add_span_processor(SimpleSpanProcessor(exporter))  # type: ignore[union-attr]
    return sdk, exporter


def _sdk_with_exporter_in_mode(mode: ContentCaptureMode):
    """SDK + in-memory exporter with an explicit content-capture mode
    (the shared fixture uses the default, NONE)."""
    _patched_integrations.clear()
    sdk = StructSDK()
    sdk.init(
        ingest_key="pk-test",
        service_name="test-agent",
        endpoint="http://localhost:4318",
        content_capture=mode,
    )
    exporter = InMemorySpanExporter()
    sdk._tracer_provider.add_span_processor(SimpleSpanProcessor(exporter))  # type: ignore[union-attr]
    return sdk, exporter


class TestAgentSpans:
    def test_agent_decorator_creates_span(self, sdk_with_exporter: tuple):
        sdk, exporter = sdk_with_exporter

        @sdk.agent(name="checkout")
        def my_agent():
            return "done"

        result = my_agent()
        assert result == "done"

        spans = exporter.get_finished_spans()
        agent_spans = [s for s in spans if s.name == "invoke_agent checkout"]
        assert len(agent_spans) == 1

        span = agent_spans[0]
        assert span.attributes["gen_ai.operation.name"] == "invoke_agent"
        assert span.attributes["gen_ai.agent.name"] == "checkout"
        assert span.status.status_code == StatusCode.OK

    def test_agent_context_manager_creates_span(self, sdk_with_exporter: tuple):
        sdk, exporter = sdk_with_exporter

        with sdk.agent(name="search-agent", session_id="sess-123"):
            pass

        spans = exporter.get_finished_spans()
        agent_spans = [s for s in spans if s.name == "invoke_agent search-agent"]
        assert len(agent_spans) == 1

        span = agent_spans[0]
        assert span.attributes["gen_ai.conversation.id"] == "sess-123"
        assert "session.id" not in span.attributes

    def test_agent_id_opt_in(self, sdk_with_exporter: tuple):
        """``gen_ai.agent.id`` is ONLY emitted when the caller passes agent_id."""
        sdk, exporter = sdk_with_exporter

        with sdk.agent(name="with-id", agent_id="agent-v1"):
            pass
        with sdk.agent(name="no-id"):
            pass

        spans = {s.name: s for s in exporter.get_finished_spans()}
        with_id = spans["invoke_agent with-id"]
        no_id = spans["invoke_agent no-id"]

        assert with_id.attributes["gen_ai.agent.id"] == "agent-v1"
        # Must NOT auto-derive agent.id from session/conversation id.
        assert "gen_ai.agent.id" not in no_id.attributes

    def test_agent_records_error(self, sdk_with_exporter: tuple):
        sdk, exporter = sdk_with_exporter

        with pytest.raises(ValueError, match="boom"):
            with sdk.agent(name="failing"):
                raise ValueError("boom")

        spans = exporter.get_finished_spans()
        agent_spans = [s for s in spans if s.name == "invoke_agent failing"]
        assert len(agent_spans) == 1
        assert agent_spans[0].status.status_code == StatusCode.ERROR

    def test_agent_sets_metadata(self, sdk_with_exporter: tuple):
        sdk, exporter = sdk_with_exporter

        with sdk.agent(name="meta-agent", metadata={"repo": "checkout", "pr": "123"}):
            pass

        spans = exporter.get_finished_spans()
        span = [s for s in spans if s.name == "invoke_agent meta-agent"][0]
        assert span.attributes["struct.metadata.repo"] == "checkout"
        assert span.attributes["struct.metadata.pr"] == "123"


class TestToolSpans:
    def test_tool_decorator_creates_span(self, sdk_with_exporter: tuple):
        sdk, exporter = sdk_with_exporter

        @sdk.tool(name="search")
        def do_search(query: str):
            return [f"result for {query}"]

        result = do_search(query="test")
        assert result == ["result for test"]

        spans = exporter.get_finished_spans()
        tool_spans = [s for s in spans if s.name == "execute_tool search"]
        assert len(tool_spans) == 1

        span = tool_spans[0]
        assert span.attributes["gen_ai.operation.name"] == "execute_tool"
        assert span.attributes["gen_ai.tool.name"] == "search"
        assert span.status.status_code == StatusCode.OK

    def test_tool_context_manager_creates_span(self, sdk_with_exporter: tuple):
        sdk, exporter = sdk_with_exporter

        with sdk.tool(name="fetch", tool_call_id="call-456"):
            pass

        spans = exporter.get_finished_spans()
        tool_spans = [s for s in spans if s.name == "execute_tool fetch"]
        assert len(tool_spans) == 1
        assert tool_spans[0].attributes["gen_ai.tool.call.id"] == "call-456"

    def test_tool_records_error(self, sdk_with_exporter: tuple):
        sdk, exporter = sdk_with_exporter

        with pytest.raises(RuntimeError):
            with sdk.tool(name="bad-tool"):
                raise RuntimeError("network error")

        spans = exporter.get_finished_spans()
        span = [s for s in spans if s.name == "execute_tool bad-tool"][0]
        assert span.status.status_code == StatusCode.ERROR
        assert span.attributes["error.type"] == "RuntimeError"

    def test_tool_inherits_session_context(self, sdk_with_exporter: tuple):
        sdk, exporter = sdk_with_exporter

        with sdk.agent(name="parent", session_id="sess-parent"):
            with sdk.tool(name="child-tool"):
                pass

        spans = exporter.get_finished_spans()
        tool_spans = [s for s in spans if s.name == "execute_tool child-tool"]
        assert len(tool_spans) == 1
        assert tool_spans[0].attributes["gen_ai.conversation.id"] == "sess-parent"

    def test_tool_result_is_error_marks_tool_error(self):
        # Content-derived status messages are SPAN content — they need a
        # span-content mode (NONE and EVENT_ONLY yield the fixed literal).
        sdk, exporter = _sdk_with_exporter_in_mode(ContentCaptureMode.SPAN_AND_EVENT)

        @sdk.tool(name="lookup")
        def do_lookup():
            return {"is_error": True, "content": "entity not found"}

        result = do_lookup()
        assert result == {"is_error": True, "content": "entity not found"}

        span = [s for s in exporter.get_finished_spans() if s.name == "execute_tool lookup"][0]
        assert span.status.status_code == StatusCode.ERROR
        assert span.status.description == "entity not found"
        assert span.attributes["error.type"] == "tool_error"
        # No exception event — nothing was raised.
        assert not span.events

    def test_tool_result_camelcase_iserror_marks_tool_error(self):
        sdk, exporter = _sdk_with_exporter_in_mode(ContentCaptureMode.SPAN_AND_EVENT)

        @sdk.tool(name="lookup")
        def do_lookup():
            return {"isError": True, "content": [{"type": "text", "text": "rate limited"}]}

        do_lookup()
        span = [s for s in exporter.get_finished_spans() if s.name == "execute_tool lookup"][0]
        assert span.status.status_code == StatusCode.ERROR
        assert span.status.description == "rate limited"
        assert span.attributes["error.type"] == "tool_error"

    def test_tool_result_truthy_nonbool_is_error_stays_ok(self, sdk_with_exporter: tuple):
        sdk, exporter = sdk_with_exporter

        @sdk.tool(name="lookup")
        def do_lookup():
            return {"is_error": "yes"}

        do_lookup()
        span = [s for s in exporter.get_finished_spans() if s.name == "execute_tool lookup"][0]
        assert span.status.status_code == StatusCode.OK
        assert "error.type" not in span.attributes

    def test_tool_result_is_error_false_and_plain_results_stay_ok(self, sdk_with_exporter: tuple):
        sdk, exporter = sdk_with_exporter

        @sdk.tool(name="a")
        def tool_a():
            return {"is_error": False}

        @sdk.tool(name="b")
        def tool_b():
            return "plain result"

        tool_a()
        tool_b()
        for name in ("execute_tool a", "execute_tool b"):
            span = [s for s in exporter.get_finished_spans() if s.name == name][0]
            assert span.status.status_code == StatusCode.OK
            assert "error.type" not in span.attributes

    def test_tool_result_object_attribute_is_error_marks_tool_error(self):
        """MCP CallToolResult-style results are attribute-shaped, not dicts."""
        from types import SimpleNamespace

        sdk, exporter = _sdk_with_exporter_in_mode(ContentCaptureMode.SPAN_AND_EVENT)

        @sdk.tool(name="lookup")
        def do_lookup():
            return SimpleNamespace(isError=True, content="entity not found")

        do_lookup()
        span = [s for s in exporter.get_finished_spans() if s.name == "execute_tool lookup"][0]
        assert span.status.status_code == StatusCode.ERROR
        assert span.status.description == "entity not found"
        assert span.attributes["error.type"] == "tool_error"

    def test_hostile_alias_getter_does_not_mask_sibling_flag(self, sdk_with_exporter: tuple):
        """Per-property probe isolation: a throwing property on one alias
        must not mask a readable True on the other."""
        sdk, exporter = sdk_with_exporter

        class HostileAliased:
            isError = True

            @property
            def is_error(self):  # probed first — must not mask isError
                raise RuntimeError("hostile getter")

        @sdk.tool(name="lookup")
        def do_lookup():
            return HostileAliased()

        do_lookup()
        span = [s for s in exporter.get_finished_spans() if s.name == "execute_tool lookup"][0]
        assert span.status.status_code == StatusCode.ERROR
        assert span.attributes["error.type"] == "tool_error"

    def test_hostile_content_iterator_contained_and_still_classified(self):
        """A list-subclass content with a throwing __iter__ must neither
        crash the host call nor downgrade the ERROR classification."""
        sdk, exporter = _sdk_with_exporter_in_mode(ContentCaptureMode.SPAN_AND_EVENT)

        class EvilList(list):
            def __iter__(self):
                raise RuntimeError("hostile __iter__")

        @sdk.tool(name="lookup")
        def do_lookup():
            return {"is_error": True, "content": EvilList([{"text": "unreachable"}])}

        result = do_lookup()  # must not raise into the host
        assert isinstance(result["content"], EvilList)
        span = [s for s in exporter.get_finished_spans() if s.name == "execute_tool lookup"][0]
        assert span.status.status_code == StatusCode.ERROR
        assert span.attributes["error.type"] == "tool_error"
        assert span.status.description == "tool returned is_error=true"

    def test_status_message_traversal_is_bounded(self):
        """Text beyond the 20-item traversal cap is not extracted."""
        sdk, exporter = _sdk_with_exporter_in_mode(ContentCaptureMode.SPAN_AND_EVENT)

        @sdk.tool(name="lookup")
        def do_lookup():
            return {
                "is_error": True,
                "content": [{} for _ in range(25)] + [{"text": "beyond the cap"}],
            }

        do_lookup()
        span = [s for s in exporter.get_finished_spans() if s.name == "execute_tool lookup"][0]
        assert span.status.status_code == StatusCode.ERROR
        assert span.status.description == "tool returned is_error=true"

    def test_tool_error_detection_works_without_content_capture(self):
        """Status is not content: detection must fire with capture disabled."""
        sdk, exporter = _sdk_with_exporter_in_mode(ContentCaptureMode.NONE)

        @sdk.tool(name="lookup")
        def do_lookup():
            return {"is_error": True, "content": "nope"}

        do_lookup()
        span = [s for s in exporter.get_finished_spans() if s.name == "execute_tool lookup"][0]
        assert span.status.status_code == StatusCode.ERROR
        assert span.attributes["error.type"] == "tool_error"
        # But the result attribute stays capture-gated:
        assert "gen_ai.tool.call.result" not in span.attributes
        # And so does the status MESSAGE — no content leaks via the
        # description when capture is off (fixed message instead):
        assert span.status.description == "tool returned is_error=true"

    def test_tool_error_event_only_fixed_message_but_result_attr_present(self):
        """EVENT_ONLY routes content to log events: the span
        status message must be the fixed literal, while the result
        attribute — the sanctioned tool-content channel, which has no
        event equivalent — is still captured."""
        sdk, exporter = _sdk_with_exporter_in_mode(ContentCaptureMode.EVENT_ONLY)

        @sdk.tool(name="lookup")
        def do_lookup():
            return {"is_error": True, "content": "sensitive detail"}

        do_lookup()
        span = [s for s in exporter.get_finished_spans() if s.name == "execute_tool lookup"][0]
        assert span.status.status_code == StatusCode.ERROR
        assert span.attributes["error.type"] == "tool_error"
        assert span.status.description == "tool returned is_error=true"
        assert "sensitive detail" in str(span.attributes["gen_ai.tool.call.result"])


class TestAsyncSupport:
    @pytest.mark.asyncio()
    async def test_async_agent_decorator(self, sdk_with_exporter: tuple):
        sdk, exporter = sdk_with_exporter

        @sdk.agent(name="async-agent")
        async def my_async_agent():
            return "async-done"

        result = await my_async_agent()
        assert result == "async-done"

        spans = exporter.get_finished_spans()
        assert any(s.name == "invoke_agent async-agent" for s in spans)

    @pytest.mark.asyncio()
    async def test_async_tool_decorator(self, sdk_with_exporter: tuple):
        sdk, exporter = sdk_with_exporter

        @sdk.tool(name="async-search")
        async def async_search(query: str):
            return [query]

        result = await async_search(query="hello")
        assert result == ["hello"]

        spans = exporter.get_finished_spans()
        assert any(s.name == "execute_tool async-search" for s in spans)

    @pytest.mark.asyncio()
    async def test_async_agent_context_manager(self, sdk_with_exporter: tuple):
        sdk, exporter = sdk_with_exporter

        async with sdk.agent(name="async-ctx"):
            pass

        spans = exporter.get_finished_spans()
        assert any(s.name == "invoke_agent async-ctx" for s in spans)


def _asyncio_marked(coroutine_function):
    """A plain function returning a coroutine, marked with asyncio's ``_is_coroutine``
    the way asgiref's ``sync_to_async`` marks its callables on Python 3.10 and 3.11."""

    def marked(*args, **kwargs):
        return coroutine_function(*args, **kwargs)

    marked._is_coroutine = asyncio.coroutines._is_coroutine  # type: ignore[attr-defined]
    return marked


@pytest.mark.skipif(sys.version_info >= (3, 14), reason="asyncio deprecates its coroutine marker from Python 3.14")
class TestAsyncioMarkedCallables:
    @pytest.mark.asyncio()
    async def test_agent_parents_child_spans(self, sdk_with_exporter: tuple):
        sdk, exporter = sdk_with_exporter

        async def run():
            await asyncio.sleep(0)
            with sdk.tool(name="child"):
                pass
            return "done"

        assert await sdk.agent(name="marked")(_asyncio_marked(run))() == "done"

        spans = exporter.get_finished_spans()
        agent_span = next(s for s in spans if s.name == "invoke_agent marked")
        tool_span = next(s for s in spans if s.name == "execute_tool child")
        assert tool_span.parent is not None
        assert tool_span.parent.span_id == agent_span.context.span_id
        assert agent_span.end_time >= tool_span.end_time

    @pytest.mark.asyncio()
    async def test_agent_error_marks_span_and_reraises_unchanged(self, sdk_with_exporter: tuple):
        sdk, exporter = sdk_with_exporter
        error = ValueError("boom")

        async def run():
            await asyncio.sleep(0)
            raise error

        with pytest.raises(ValueError) as raised:
            await sdk.agent(name="marked")(_asyncio_marked(run))()
        assert raised.value is error

        span = next(s for s in exporter.get_finished_spans() if s.name == "invoke_agent marked")
        assert span.status.status_code == StatusCode.ERROR

    @pytest.mark.asyncio()
    async def test_tool_records_awaited_result(self):
        sdk, exporter = _sdk_with_exporter_in_mode(ContentCaptureMode.SPAN_AND_EVENT)

        async def lookup(query: str):
            await asyncio.sleep(0)
            return [f"result for {query}"]

        assert await sdk.tool(name="marked")(_asyncio_marked(lookup))(query="q") == ["result for q"]

        span = next(s for s in exporter.get_finished_spans() if s.name == "execute_tool marked")
        assert json.loads(span.attributes["gen_ai.tool.call.result"]) == ["result for q"]
        assert span.status.status_code == StatusCode.OK

    @pytest.mark.asyncio()
    async def test_tool_error_marks_span_and_reraises_unchanged(self, sdk_with_exporter: tuple):
        sdk, exporter = sdk_with_exporter
        error = RuntimeError("network error")

        async def lookup():
            await asyncio.sleep(0)
            raise error

        with pytest.raises(RuntimeError) as raised:
            await sdk.tool(name="marked")(_asyncio_marked(lookup))()
        assert raised.value is error

        span = next(s for s in exporter.get_finished_spans() if s.name == "execute_tool marked")
        assert span.status.status_code == StatusCode.ERROR
        assert span.attributes["error.type"] == "RuntimeError"


def test_decorators_pick_their_wrapper_without_warnings(sdk_with_exporter: tuple):
    sdk, _ = sdk_with_exporter

    async def native():
        return None

    def plain():
        return None

    with warnings.catch_warnings():
        warnings.simplefilter("error")
        for decorator in (sdk.agent(name="a"), sdk.tool(name="t")):
            assert inspect.iscoroutinefunction(decorator(native))
            assert not inspect.iscoroutinefunction(decorator(plain))
