"""Platform-aware ``gen_ai.provider.name`` detection.

The OTel GenAI semconv defines distinct provider values for platform-routed
traffic (``aws.bedrock``, ``gcp.vertex_ai``, ``azure.ai.openai``) and says the
attribute SHOULD be set from the instrumentation's best knowledge. The
Bedrock/Vertex/Azure client flavors reuse the exact same resource classes as
the first-party clients, so the platform is detected per call from the
resource's bound client (class name in the MRO, then ``base_url`` host), with
the first-party value as the fallback whenever routing is not positively
detectable.

No network: fake client/resource shapes named like the real SDK classes drive
the detection helpers and the wrapped create/stream paths end-to-end (span +
log-event assertions via in-memory exporters).
"""

from __future__ import annotations

import threading
from typing import Any, Optional, Sequence

import pytest
from opentelemetry.sdk._logs.export import SimpleLogRecordProcessor
from ._exporters import GenAILogExporter as InMemoryLogExporter
from opentelemetry.sdk.trace import ReadableSpan
from opentelemetry.sdk.trace.export import (
    SimpleSpanProcessor,
    SpanExporter,
    SpanExportResult,
)

from struct_sdk.anthropic import _detect_provider as _detect_anthropic_provider
from struct_sdk.anthropic import _wrap_create, _wrap_stream
from struct_sdk.core import ContentCaptureMode, StructSDK, _patched_integrations
from struct_sdk.openai import _detect_provider as _detect_openai_provider

from tests.mock_anthropic import MockAnthropicResponse


class _InMemorySpanExporter(SpanExporter):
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


@pytest.fixture(autouse=True, scope="module")
def _no_network_export() -> Any:
    """Neutralize the production OTLP exporters ``struct.init()`` wires up.

    Without this, every test in this file would also feed the real
    ``BatchSpanProcessor``/OTLP pipeline pointed at localhost:4318 — retrying
    connections in the background and violating this file's no-network
    contract. The in-memory processors added per-test are the only observers.
    """
    from opentelemetry.exporter.otlp.proto.http._log_exporter import OTLPLogExporter
    from opentelemetry.exporter.otlp.proto.http.trace_exporter import OTLPSpanExporter
    from struct_sdk._otel_logs import LogRecordExportResult

    mp = pytest.MonkeyPatch()
    mp.setattr(OTLPSpanExporter, "export", lambda self, spans: SpanExportResult.SUCCESS)
    mp.setattr(OTLPLogExporter, "export", lambda self, batch: LogRecordExportResult.SUCCESS)
    yield
    mp.undo()


@pytest.fixture()
def span_exporter() -> _InMemorySpanExporter:
    return _InMemorySpanExporter()


@pytest.fixture()
def log_exporter() -> InMemoryLogExporter:
    return InMemoryLogExporter()


@pytest.fixture()
def sdk(span_exporter: _InMemorySpanExporter, log_exporter: InMemoryLogExporter) -> Any:
    _patched_integrations.clear()
    s = StructSDK()
    s.init(ingest_key="pk-test", service_name="t", endpoint="http://localhost:4318",
           content_capture=ContentCaptureMode.EVENT_ONLY)
    s._tracer_provider.add_span_processor(SimpleSpanProcessor(span_exporter))  # type: ignore[union-attr]
    s._logger_provider.add_log_record_processor(SimpleLogRecordProcessor(log_exporter))  # type: ignore[union-attr]
    yield s
    # Shut the providers down WHILE the module-scoped exporter patch is still
    # active — their batch workers would otherwise resume the real OTLP
    # methods after teardown and retry localhost:4318 in the background. Also
    # unpatch integrations: _patched_integrations.clear() alone leaves class
    # wrappers bound to this (now dead) SDK instance.
    import struct_sdk.anthropic as _anthropic_mod
    import struct_sdk.openai as _openai_mod

    for closer in (
        lambda: s._tracer_provider.shutdown(),  # type: ignore[union-attr]
        lambda: s._logger_provider.shutdown(),  # type: ignore[union-attr]
        _anthropic_mod.unpatch,
        _openai_mod.unpatch,
    ):
        try:
            closer()
        except Exception:
            pass


# --- fake clients/resources named like the real anthropic/openai classes ----
#
# Detection is by class NAME in the client's MRO (the real Bedrock/Vertex/Azure
# clients share resource classes with the first-party clients, so the class
# name — not the module — is the discriminator), then by base_url host. Fakes
# with the real names exercise exactly that logic.

def _fake_client(class_name: str, base_url: Any = None) -> Any:
    cls = type(class_name, (), {})
    client = cls()
    if base_url is not None:
        client.base_url = base_url
    return client


class _Resource:
    """Stand-in for a bound ``Messages``/``Responses`` resource."""

    def __init__(self, client: Any) -> None:
        self._client = client


class _ExplodingClient:
    """A client whose ``base_url`` access raises — detection must not."""

    @property
    def base_url(self) -> str:
        raise RuntimeError("kaboom")


class _RaisingClientResource:
    """A resource whose ``_client`` attribute ACCESS raises (hostile proxy /
    lazy descriptor). ``getattr(..., default)`` only swallows AttributeError,
    so this must be caught by the detection helper itself."""

    @property
    def _client(self) -> Any:
        raise RuntimeError("descriptor kaboom")


# ---------------------------------------------------------------------------
# Unit: anthropic._detect_provider
# ---------------------------------------------------------------------------

class TestAnthropicDetection:
    @pytest.mark.parametrize("class_name,expected", [
        ("Anthropic", "anthropic"),
        ("AsyncAnthropic", "anthropic"),
        ("AnthropicBedrock", "aws.bedrock"),
        ("AsyncAnthropicBedrock", "aws.bedrock"),
        ("AnthropicVertex", "gcp.vertex_ai"),
        ("AsyncAnthropicVertex", "gcp.vertex_ai"),
        # Bedrock Mantle flavor (anthropic/lib/bedrock/_mantle.py) — its base
        # is BaseMantleClient, NOT BaseBedrockClient, so it needs its own names.
        ("AnthropicBedrockMantle", "aws.bedrock"),
        ("AsyncAnthropicBedrockMantle", "aws.bedrock"),
    ])
    def test_client_class_name(self, class_name: str, expected: str) -> None:
        assert _detect_anthropic_provider(_Resource(_fake_client(class_name))) == expected

    def test_subclass_of_bedrock_client_detected_via_mro(self) -> None:
        base = type("AsyncAnthropicBedrock", (), {})
        sub = type("MyCustomClient", (base,), {})()
        assert _detect_anthropic_provider(_Resource(sub)) == "aws.bedrock"

    @pytest.mark.parametrize("base_url,expected", [
        ("https://bedrock-runtime.us-east-1.amazonaws.com", "aws.bedrock"),
        ("https://bedrock-runtime-fips.us-gov-west-1.amazonaws.com", "aws.bedrock"),
        ("https://bedrock-runtime.cn-north-1.amazonaws.com.cn", "aws.bedrock"),
        ("https://bedrock-mantle.us-east-1.api.aws/anthropic", "aws.bedrock"),
        # Baseten serves the Anthropic Messages API on its Model APIs host
        # ("Set the Anthropic SDK's base URL to https://inference.baseten.co").
        ("https://inference.baseten.co", "baseten"),
        ("https://inference.baseten.co/v1", "baseten"),
        # exact-host only: a lookalike stays on the first-party fallback
        ("https://inference.baseten.co.evil.test/", "anthropic"),
        # api.aws without the bedrock-mantle service prefix is NOT platform routing
        ("https://someservice.us-east-1.api.aws", "anthropic"),
        ("https://us-east5-aiplatform.googleapis.com/v1/", "gcp.vertex_ai"),
        ("https://aiplatform.googleapis.com", "gcp.vertex_ai"),
        ("https://api.anthropic.com", "anthropic"),
        # Generic cloud hosts are NOT platform routing — an API-gateway or
        # storage proxy in front of Anthropic must stay "anthropic".
        ("https://abc.execute-api.us-east-1.amazonaws.com", "anthropic"),
        ("https://storage.googleapis.com", "anthropic"),
        # Suffix match must be on a host-label boundary, not a substring.
        ("https://notamazonaws.com", "anthropic"),
        ("", "anthropic"),
        # ---- added 2026-11-17 -------------------------------------------
        # Vendors that serve the Messages API on their OWN host: the call is
        # the vendor's, not Anthropic's. Registry values for DeepSeek and
        # Moonshot, open-enum extensions for MiniMax and Snowflake.
        ("https://api.deepseek.com/anthropic", "deepseek"),
        ("https://api.deepseek.com.evil.test/anthropic", "anthropic"),
        ("https://api.moonshot.ai/anthropic", "moonshot_ai"),
        # UPDATED 2026-11-29. This case used to assert "anthropic", on the
        # grounds that ".cn documents no Anthropic surface today". It does now:
        # platform.moonshot.cn/docs/api/overview prints the row verbatim
        #   Anthropic Messages | https://api.moonshot.cn/anthropic | /messages
        #   | Anthropic 官方 SDK、Claude Code 等工具
        # with base_url/baseURL samples, and the live endpoint answers the same
        # 401 "Incorrect API key provided" as .ai (a /anthropic/v1/zzznope
        # control 404s), so the surface is real and the calls were being
        # attributed to the wrong platform.
        ("https://api.moonshot.cn/anthropic", "moonshot_ai"),
        # The lookalike guard still has to hold for the new host.
        ("https://api.moonshot.cn.evil.test/anthropic", "anthropic"),
        ("https://api.minimax.io/anthropic", "minimax"),
        ("https://api.minimax.cn/anthropic", "minimax"),
        # Hosts that openai.py already maps and whose vendors also document an
        # Anthropic base URL.
        ("https://api.together.ai", "together"),
        ("https://api.novita.ai/anthropic", "novita"),
        ("https://api.aimlapi.com", "aimlapi"),
        ("https://ollama.com", "ollama"),
        ("https://api.together.ai.evil.test", "anthropic"),
        ("https://api.novita.ai.evil.test/anthropic", "anthropic"),
        ("https://api.aimlapi.com.evil.test", "anthropic"),
        ("https://ollama.com.evil.test", "anthropic"),
        ("https://registry.ollama.com", "anthropic"),
        # Local Ollama is a loopback host and names no platform.
        ("http://localhost:11434", "anthropic"),
        # Snowflake Cortex's Messages API ("The Messages API follows the
        # Anthropic specification and supports Claude models only").
        ("https://acct.snowflakecomputing.com/api/v2/cortex/v1", "snowflake"),
        ("https://snowflakecomputing.com/", "anthropic"),
    ])
    def test_base_url_host(self, base_url: str, expected: str) -> None:
        client = _fake_client("PlainClient", base_url=base_url)
        assert _detect_anthropic_provider(_Resource(client)) == expected

    @pytest.mark.parametrize("class_name", ["BedrockShim", "MyVertexHelper", "NotAnthropicBedrock"])
    def test_lookalike_class_names_do_not_match(self, class_name: str) -> None:
        """Matching is on EXACT MRO class names — substring lookalikes must
        fall back (real platform subclasses still match via their inherited
        Base*Client in the MRO)."""
        assert _detect_anthropic_provider(_Resource(_fake_client(class_name))) == "anthropic"

    def test_no_client_falls_back(self) -> None:
        assert _detect_anthropic_provider(object()) == "anthropic"
        assert _detect_anthropic_provider(None) == "anthropic"

    def test_exploding_client_falls_back(self) -> None:
        assert _detect_anthropic_provider(_Resource(_ExplodingClient())) == "anthropic"

    def test_raising_client_descriptor_falls_back(self) -> None:
        """A proxied resource whose ``_client`` ATTRIBUTE ACCESS raises must
        degrade to the fallback — the extraction is host-boundary telemetry
        and can never be allowed to raise."""
        assert _detect_anthropic_provider(_RaisingClientResource()) == "anthropic"


# ---------------------------------------------------------------------------
# Unit: openai._detect_provider
# ---------------------------------------------------------------------------

class TestOpenAIDetection:
    @pytest.mark.parametrize("class_name,expected", [
        ("OpenAI", "openai"),
        ("AsyncOpenAI", "openai"),
        ("AzureOpenAI", "azure.ai.openai"),
        ("AsyncAzureOpenAI", "azure.ai.openai"),
    ])
    def test_client_class_name(self, class_name: str, expected: str) -> None:
        assert _detect_openai_provider(_Resource(_fake_client(class_name))) == expected

    @pytest.mark.parametrize("base_url,expected", [
        ("https://myres.openai.azure.com/openai/v1/", "azure.ai.openai"),
        # Sovereign clouds: Azure Government (.us) and Azure China (.cn) use
        # the same service prefixes under different TLD suffixes.
        ("https://myres.openai.azure.us/openai/v1/", "azure.ai.openai"),
        ("https://myres.openai.azure.cn/openai/v1/", "azure.ai.openai"),
        ("https://myres.cognitiveservices.azure.us/", "azure.ai.openai"),
        ("https://myres.cognitiveservices.azure.cn/", "azure.ai.openai"),
        # generic sovereign hosts are NOT the OpenAI service
        ("https://someproxy.azure.us/", "openai"),
        ("https://someproxy.azure.cn/", "openai"),
        ("https://myres.cognitiveservices.azure.com/", "azure.ai.openai"),
        ("https://myproj.services.ai.azure.com/", "azure.ai.openai"),
        ("https://myproj.services.ai.azure.us/", "azure.ai.openai"),
        ("https://myproj.services.ai.azure.cn/", "azure.ai.openai"),
        ("https://api.openai.com/v1", "openai"),
        ("https://evil-openai.azure.com.example.com/", "openai"),
        # OpenAI-compatible vendor endpoints (exact-host match). Values are the
        # CURRENT OTel gen_ai.provider.name enum: x_ai underscored (the
        # deprecated gen_ai.system enum used "xai"), mistral_ai not "mistral".
        ("https://api.x.ai/v1", "x_ai"),
        ("https://api.groq.com/openai/v1", "groq"),
        ("https://api.deepseek.com/v1", "deepseek"),
        ("https://api.mistral.ai/v1", "mistral_ai"),
        ("https://api.perplexity.ai/", "perplexity"),
        ("https://api.moonshot.ai/v1", "moonshot_ai"),
        ("https://api.moonshot.cn/v1", "moonshot_ai"),
        ("https://api.cohere.ai/compatibility/v1", "cohere"),
        ("https://api.cohere.com/compatibility/v1", "cohere"),
        # Bedrock's OpenAI-COMPATIBLE endpoints (an unmodified OpenAI client
        # with only the base URL changed): the PLATFORM is aws.bedrock, not the
        # vendor whose model id is sent (global.openai.gpt-6-sol was reported
        # as "openai" in production until this rule).
        ("https://bedrock-runtime.us-east-1.amazonaws.com/openai/v1/", "aws.bedrock"),
        ("https://bedrock-runtime-fips.us-gov-west-1.amazonaws.com/openai/v1/", "aws.bedrock"),
        ("https://bedrock-runtime.cn-north-1.amazonaws.com.cn/openai/v1/", "aws.bedrock"),
        ("https://bedrock-mantle.us-east-1.api.aws/openai/v1/", "aws.bedrock"),
        # a generic AWS host in front of OpenAI is NOT platform routing
        ("https://abc.execute-api.us-east-1.amazonaws.com/v1", "openai"),
        ("https://someservice.us-east-1.api.aws/openai/v1", "openai"),
        # Open-enum extensions for platforms with no registry value
        ("https://inference.baseten.co/v1", "baseten"),
        ("https://ai-gateway.vercel.sh/v1", "vercel"),
        ("https://notai-gateway.vercel.sh/v1", "openai"),
        ("https://ai-gateway.vercel.sh.evil.test/v1", "openai"),
        # Databricks serves its OpenAI surface on a path of the customer's own
        # workspace host, so the three workspace suffixes are matched.
        ("https://example.staging.cloud.databricks.com/ai-gateway/openai/v1", "databricks"),
        ("https://adb-5555555555555555.19.azuredatabricks.net/ai-gateway/openai/v1", "databricks"),
        ("https://8757561887652360.0.gcp.databricks.com/serving-endpoints", "databricks"),
        # never a bare databricks.com (docs/marketing), nor a lookalike suffix
        ("https://databricks.com/", "openai"),
        ("https://docs.databricks.com/", "openai"),
        ("https://cloud.databricks.com.evil.test/", "openai"),
        # exact-host only: lookalikes stay on the fallback
        ("https://api.perplexity.ai.evil.com/", "openai"),
        ("https://notapi.cohere.ai/compatibility/v1", "openai"),
        # exact match only — lookalike subdomains/suffixes must NOT match
        ("https://api.x.ai.example.com/v1", "openai"),
        ("https://evil.api.groq.com.example.com/", "openai"),
        ("https://notapi.groq.com/", "openai"),
        # ---- added 2026-11-17 -------------------------------------------
        # An audit of all 28 catalog platforms found 14 platform/surface pairs
        # collapsing into first-party "openai"/"anthropic". Each host below was
        # read off the platform's own docs that day; each negative row is a
        # host that is deliberately NOT matched (legacy, unverified, or a
        # generic host of the same vendor), so a later pass cannot quietly
        # widen a rule without failing a test.
        #
        # REGISTRY value: gcp.gemini IS the generativelanguage endpoint.
        ("https://generativelanguage.googleapis.com/v1beta/openai/", "gcp.gemini"),
        ("https://notgenerativelanguage.googleapis.com/v1beta/openai/", "openai"),
        # Vertex's OpenAI-compatible surface, both documented host shapes.
        ("https://aiplatform.googleapis.com/v1/projects/p/locations/l/endpoints/openapi",
         "gcp.vertex_ai"),
        ("https://us-east5-aiplatform.googleapis.com/v1beta1/projects/p/locations/l/endpoints/openapi",
         "gcp.vertex_ai"),
        ("https://storage.googleapis.com", "openai"),          # generic GCP host
        ("https://aiplatform.googleapis.com.evil.test/", "openai"),
        # Open-enum extensions.
        ("https://openrouter.ai/api/v1", "openrouter"),
        # ---- added 2026-11-26 -------------------------------------------
        # The six exact + two suffix platforms that were still undetectable.
        # Each positive row is a host read or probed first-party on 2026-11-26;
        # each negative row is a host a widened rule WOULD wrongly capture, so a
        # later pass cannot loosen one of these without failing here.
        #
        # Upstage, both documented hosts (the second is Korea data residency).
        ("https://api.upstage.ai/v1", "upstage"),
        ("https://kr.api.upstage.ai/v1", "upstage"),
        ("https://api.upstage.ai.evil.test/v1", "openai"),
        ("https://console.upstage.ai/docs", "openai"),       # product surface
        # Nscale: EXACT, because fine-tuning.api.nscale.com is a DIFFERENT
        # service on a sibling subdomain and api.nscale.com is not an
        # inference host at all. A `.api.nscale.com` suffix rule would claim
        # both, which is the mistake these two rows exist to catch.
        ("https://inference.api.nscale.com/v1", "nscale"),
        ("https://inference.api.nscale.com/v1/chat/completions", "nscale"),
        ("https://fine-tuning.api.nscale.com/api/v1/organizations/", "openai"),
        ("https://api.nscale.com/v1", "openai"),
        # Scaleway: EXACT. Managed Inference dedicated deployments live on
        # <uuid>.ifr.<region>.scaleway.com, a different product, and a
        # `.scaleway.com` suffix would capture the whole cloud.
        ("https://api.scaleway.ai/v1", "scaleway"),
        ("https://1234abcd-ifr.ifr.fr-par.scaleway.com/v1", "openai"),
        ("https://www.scaleway.com/en/docs/", "openai"),
        # Volcano Engine Ark. Emits "volcengine", NOT the catalog slug "ark".
        ("https://ark.cn-beijing.volces.com/api/v3", "volcengine"),
        ("https://ark.cn-beijing.volces.com.evil.test/", "openai"),
        # BytePlus ModelArk is a different platform with different ids and its
        # own undated schedule — deliberately unmatched.
        ("https://ark.ap-southeast.bytepluses.com/api/v3", "openai"),
        # Baidu Qianfan, and its retired v1 path's host stays unmatched.
        ("https://qianfan.baidubce.com/v2/chat/completions", "baidu"),
        ("https://aip.baidubce.com/rpc/2.0/ai_custom/v1/wenxinworkshop/chat", "openai"),
        ("https://qianfan.baidubce.com.evil.test/v2", "openai"),
        # Only the inference host identifies CoreWeave. Other wandb.ai hosts do not.
        ("https://api.inference.wandb.ai/v1", "coreweave"),
        ("https://api.inference.wandb.ai/v1/chat/completions", "coreweave"),
        ("https://api.wandb.ai/graphql", "openai"),
        ("https://docs.wandb.ai/", "openai"),
        ("https://api.coreweave.com/v1", "openai"),
        ("https://api.inference.wandb.ai.evil.test/v1", "openai"),
        # OVHcloud: SUFFIX, because it serves one endpoint per model as well as
        # a shared gateway. Both shapes match; a generic OVH host must not.
        ("https://oai.endpoints.kepler.ai.cloud.ovh.net/v1", "ovhcloud"),
        ("https://bge-multilingual-gemma2.endpoints.kepler.ai.cloud.ovh.net/api/", "ovhcloud"),
        ("https://www.ovh.com/", "openai"),
        ("https://storage.gra.cloud.ovh.net/", "openai"),
        ("https://endpoints.kepler.ai.cloud.ovh.net.evil.test/", "openai"),
        # watsonx SaaS: SUFFIX (region-scoped). REGISTRY value, so the spelling
        # is mandated. A bare ml.cloud.ibm.com is not an inference host, and a
        # customer Cloud Pak for Data domain identifies no platform lifecycle.
        ("https://us-south.ml.cloud.ibm.com/ml/v1/text/chat", "ibm.watsonx.ai"),
        ("https://eu-de.ml.cloud.ibm.com/ml/v1", "ibm.watsonx.ai"),
        ("https://ml.cloud.ibm.com/", "openai"),
        ("https://cpd.customer.example.com/ml/v1", "openai"),
        ("https://ml.cloud.ibm.com.evil.test/", "openai"),
        # Tencent CloudBase AI: SUFFIX, because every environment gets its own
        # subdomain — base URL is
        # https://<ENV_ID>.api.tcloudbasegateway.com/v1/ai/<PROVIDER>. A bare
        # api.tcloudbasegateway.com is the gateway apex, not an inference host.
        ("https://env-abc123.api.tcloudbasegateway.com/v1/ai/hunyuan", "tencent"),
        ("https://prod-9xk2.api.tcloudbasegateway.com/v1/ai/deepseek/", "tencent"),
        ("https://api.tcloudbasegateway.com/v1/ai/hunyuan", "openai"),
        ("https://api.tcloudbasegateway.com.evil.test/v1", "openai"),
        ("https://openrouter.ai.evil.test/api/v1", "openai"),
        ("https://api.together.ai/v1", "together"),
        ("https://us-api.together.ai/v1", "together"),
        ("https://notapi.together.ai/v1", "openai"),
        ("https://api.together.xyz/v1", "openai"),             # legacy, unverified
        ("https://api.tokenfactory.nebius.com/v1/", "nebius"),
        ("https://api.studio.nebius.com/v1/", "openai"),       # old host, unverified
        ("https://api.minimax.io/v1", "minimax"),
        ("https://api.minimax.cn/v1", "minimax"),
        ("https://api.minimaxi.com/v1", "openai"),             # not a verified host
        ("https://api.novita.ai/openai", "novita"),
        ("https://integrate.api.nvidia.com/v1", "nvidia"),
        ("https://api.cloudflare.com/client/v4/accounts/abc/ai/v1", "cloudflare"),
        # Ollama Cloud, added 2026-11-30. First-party sample, verbatim:
        # OpenAI(base_url="https://ollama.com/v1", ...). `ollama` is a REGISTRY
        # value (one of the live registry's 17), not an open-enum extension.
        ("https://ollama.com/v1", "ollama"),
        # LOCAL Ollama must NOT match: a loopback host identifies no platform,
        # so anything served there would be mislabelled as Ollama.
        ("http://localhost:11434/v1", "openai"),
        # ---- added 2026-12-05, with their catalog rows ---------------------
        # T-Systems LLMHub. THREE hosts are live at once (the legacy one until
        # 2027-02-28); catalog slug is `tsystems`, emitted value `t_systems`.
        ("https://llm-server.llmhub.t-systems.net/v2", "t_systems"),
        ("https://llm-server.ai.t-systems.net/v1", "t_systems"),
        ("https://llm-server.legacy.ai.t-systems.net/v2", "t_systems"),
        # The customer PORTAL on the same parent domain must NOT match — this
        # is why the three rules are exact and not a `.ai.t-systems.net` suffix.
        ("https://portal.ai.t-systems.net/", "openai"),
        ("https://llm-server.ai.t-systems.net.evil.test/v1", "openai"),
        # AI/ML API.
        ("https://api.aimlapi.com/v1", "aimlapi"),
        ("https://api.aimlapi.com.evil.test/v1", "openai"),
        # StepFun and Hyperbolic — carried in the catalog only as rule-9
        # collision-safety bearers, but their own traffic was mis-attributed to
        # first-party `openai` until these rules landed.
        ("https://api.stepfun.com/v1", "stepfun"),
        ("https://api.hyperbolic.ai/inference/v1", "hyperbolic"),
        # Hyperbolic's OLD host is decommissioned ("now return 404") and is
        # deliberately unmatched.
        ("https://api.hyperbolic.xyz/v1", "openai"),
        ("https://notapi.hyperbolic.ai/v1", "openai"),
        # Cloudflare AI Gateway is a different product and was not verified.
        ("https://gateway.ai.cloudflare.com/v1/abc/gw/openai", "openai"),
        # Snowflake Cortex: per-ACCOUNT suffix, never the bare domain.
        ("https://myacct-myorg.snowflakecomputing.com/api/v2/cortex/v1", "snowflake"),
        ("https://snowflakecomputing.com/", "openai"),
        ("https://myacct.snowflakecomputing.com.evil.test/", "openai"),
        # Alibaba Model Studio: per-WORKSPACE, per-region suffix.
        ("https://ws-abc.ap-southeast-1.maas.aliyuncs.com/compatible-mode/v1", "alibaba"),
        ("https://ws-abc.cn-beijing.maas.aliyuncs.com/compatible-mode/v1", "alibaba"),
        ("https://dashscope-intl.aliyuncs.com/compatible-mode/v1", "openai"),  # legacy
        ("https://oss-cn-beijing.aliyuncs.com/", "openai"),    # generic Alibaba host
    ])
    def test_base_url_host(self, base_url: str, expected: str) -> None:
        client = _fake_client("PlainClient", base_url=base_url)
        assert _detect_openai_provider(_Resource(client)) == expected

    @pytest.mark.parametrize("class_name", ["NotAzureOpenAI", "AzureOpenAIProxy"])
    def test_lookalike_class_names_do_not_match(self, class_name: str) -> None:
        client = _fake_client(class_name, base_url="https://api.openai.com/v1")
        assert _detect_openai_provider(_Resource(client)) == "openai"

    def test_subclass_of_azure_client_detected_via_mro(self) -> None:
        base = type("BaseAzureClient", (), {})
        sub = type("MyGatewayClient", (base,), {})()
        assert _detect_openai_provider(_Resource(sub)) == "azure.ai.openai"

    def test_no_client_falls_back(self) -> None:
        assert _detect_openai_provider(object()) == "openai"

    def test_exploding_client_falls_back(self) -> None:
        assert _detect_openai_provider(_Resource(_ExplodingClient())) == "openai"

    def test_unbound_call_with_self_keyword_still_detects(
        self, sdk: StructSDK, span_exporter: _InMemorySpanExporter,
    ) -> None:
        """``Responses.create(self=resource, ...)`` is a valid unbound call —
        the resource arrives as a KEYWORD, not args[0], and must still be
        detected (an Azure resource was silently labeled openai)."""
        from struct_sdk.openai import _wrap_create as _wrap_openai_create

        def original(self: Any = None, **kwargs: Any) -> Any:
            return object()

        wrapped = _wrap_openai_create(
            original, sdk.get_tracer("struct-sdk-openai"), sdk, None, is_async=False,
        )
        wrapped(self=_Resource(_fake_client("AsyncAzureOpenAI")), model="gpt-5", input="hi")
        spans = _chat_spans(span_exporter)
        assert len(spans) == 1
        assert spans[0].attributes is not None
        assert spans[0].attributes.get("gen_ai.provider.name") == "azure.ai.openai"

    def test_raising_client_descriptor_falls_back(self) -> None:
        assert _detect_openai_provider(_RaisingClientResource()) == "openai"


# ---------------------------------------------------------------------------
# Integration: the wrapped anthropic create/stream paths stamp the detected
# provider on the chat span AND on every content log event.
# ---------------------------------------------------------------------------

def _chat_spans(exp: _InMemorySpanExporter) -> list[ReadableSpan]:
    return [s for s in exp.get_finished_spans() if s.name.startswith("chat ")]


def _event_providers(log_exporter: InMemoryLogExporter) -> set[Any]:
    out: set[Any] = set()
    for record in log_exporter.get_finished_logs():
        attrs = dict(record.log_record.attributes or {})
        if str(attrs.get("event.name", "")).startswith("gen_ai."):
            out.add(attrs.get("gen_ai.provider.name"))
    return out


class TestWrappedCreateProvider:
    def _run_create(self, sdk: StructSDK, client: Any) -> None:
        response = MockAnthropicResponse()

        def original(self: Any, **kwargs: Any) -> Any:
            return response

        wrapped = _wrap_create(
            original, sdk.get_tracer("struct-sdk-anthropic"), sdk,
            sdk.get_logger("struct-sdk-anthropic"), is_async=False,
        )
        wrapped(_Resource(client), model="claude-opus-4-8",
                messages=[{"role": "user", "content": "hi"}])

    def test_bedrock_create_span_and_events(
        self, sdk: StructSDK, span_exporter: _InMemorySpanExporter,
        log_exporter: InMemoryLogExporter,
    ) -> None:
        self._run_create(sdk, _fake_client("AsyncAnthropicBedrock"))
        spans = _chat_spans(span_exporter)
        assert len(spans) == 1
        assert spans[0].attributes is not None
        assert spans[0].attributes.get("gen_ai.provider.name") == "aws.bedrock"
        assert _event_providers(log_exporter) == {"aws.bedrock"}

    def test_first_party_create_still_anthropic(
        self, sdk: StructSDK, span_exporter: _InMemorySpanExporter,
        log_exporter: InMemoryLogExporter,
    ) -> None:
        self._run_create(sdk, _fake_client("AsyncAnthropic"))
        spans = _chat_spans(span_exporter)
        assert len(spans) == 1
        assert spans[0].attributes is not None
        assert spans[0].attributes.get("gen_ai.provider.name") == "anthropic"
        assert _event_providers(log_exporter) == {"anthropic"}


class TestOpenAIWrappedCreateProvider:
    """The detected value must reach the actual chat span and events through
    the wrapped ``Responses.create`` path — not just the detection helper."""

    def _run_create(self, sdk: StructSDK, client: Any) -> None:
        from struct_sdk.openai import _wrap_create as _openai_wrap_create

        class _Resp:
            usage = None
            model = "gpt-5.5"
            id = "resp_1"
            status = "completed"
            incomplete_details = None
            output: list = []

        def original(self_: Any, **kwargs: Any) -> Any:
            return _Resp()

        wrapped = _openai_wrap_create(
            original, sdk.get_tracer("struct-sdk-openai"), sdk,
            sdk.get_logger("struct-sdk-openai"), is_async=False,
        )
        wrapped(_Resource(client), model="gpt-5.5", input="hello")

    def test_azure_create_span_and_events(
        self, sdk: StructSDK, span_exporter: _InMemorySpanExporter,
        log_exporter: InMemoryLogExporter,
    ) -> None:
        self._run_create(sdk, _fake_client("AsyncAzureOpenAI"))
        spans = _chat_spans(span_exporter)
        assert len(spans) == 1
        assert spans[0].attributes is not None
        assert spans[0].attributes.get("gen_ai.provider.name") == "azure.ai.openai"
        assert _event_providers(log_exporter) == {"azure.ai.openai"}

    def test_first_party_create_still_openai(
        self, sdk: StructSDK, span_exporter: _InMemorySpanExporter,
        log_exporter: InMemoryLogExporter,
    ) -> None:
        self._run_create(sdk, _fake_client("AsyncOpenAI"))
        spans = _chat_spans(span_exporter)
        assert len(spans) == 1
        assert spans[0].attributes is not None
        assert spans[0].attributes.get("gen_ai.provider.name") == "openai"
        assert _event_providers(log_exporter) == {"openai"}


class TestWrappedStreamProvider:
    def test_bedrock_stream_span(
        self, sdk: StructSDK, span_exporter: _InMemorySpanExporter,
    ) -> None:
        class _Stream:
            def get_final_message(self) -> MockAnthropicResponse:
                return MockAnthropicResponse()

        class _Manager:
            def __enter__(self) -> _Stream:
                return _Stream()

            def __exit__(self, *exc: Any) -> Optional[bool]:
                return False

        def original(self: Any, **kwargs: Any) -> _Manager:
            return _Manager()

        wrapped = _wrap_stream(
            original, sdk.get_tracer("struct-sdk-anthropic"), sdk, None, is_async=False,
        )
        resource = _Resource(_fake_client("AnthropicBedrock"))
        with wrapped(resource, model="claude-opus-4-8",
                     messages=[{"role": "user", "content": "hi"}]):
            pass

        spans = _chat_spans(span_exporter)
        assert len(spans) == 1
        assert spans[0].attributes is not None
        assert spans[0].attributes.get("gen_ai.provider.name") == "aws.bedrock"


class TestHostCallSurvivesRaisingClient:
    """The host call must be IMPOSSIBLE to break from provider detection —
    including hostile ``_client`` descriptors on proxied resources."""

    def test_stream_survives_and_falls_back(
        self, sdk: StructSDK, span_exporter: _InMemorySpanExporter,
    ) -> None:
        class _Stream:
            def __iter__(self) -> Any:
                return iter(["a"])

            def get_final_message(self) -> MockAnthropicResponse:
                return MockAnthropicResponse()

        class _Mgr:
            def __enter__(self) -> "_Stream":
                return _Stream()

            def __exit__(self, *exc: Any) -> Optional[bool]:
                return False

        def original(self_: Any, **kwargs: Any) -> _Mgr:
            return _Mgr()

        wrapped = _wrap_stream(
            original, sdk.get_tracer("struct-sdk-anthropic"), sdk, None, is_async=False,
        )
        with wrapped(_RaisingClientResource(), model="m",
                     messages=[{"role": "user", "content": "hi"}]) as stream:
            assert list(stream) == ["a"]

        spans = _chat_spans(span_exporter)
        assert len(spans) == 1
        assert spans[0].attributes is not None
        assert spans[0].attributes.get("gen_ai.provider.name") == "anthropic"

    def test_create_survives_and_still_emits_fallback_span(
        self, sdk: StructSDK, span_exporter: _InMemorySpanExporter,
    ) -> None:
        response = MockAnthropicResponse()

        def original(self_: Any, **kwargs: Any) -> Any:
            return response

        wrapped = _wrap_create(
            original, sdk.get_tracer("struct-sdk-anthropic"), sdk, None, is_async=False,
        )
        result = wrapped(_RaisingClientResource(), model="m",
                         messages=[{"role": "user", "content": "hi"}])
        assert result is response
        # Not just host survival: the span must still be emitted with the
        # fallback provider, not silently dropped by the outer bypass.
        spans = _chat_spans(span_exporter)
        assert len(spans) == 1
        assert spans[0].attributes is not None
        assert spans[0].attributes.get("gen_ai.provider.name") == "anthropic"


# ---------------------------------------------------------------------------
# LangChain: AzureChatOpenAI maps to the semconv value.
# ---------------------------------------------------------------------------

def test_langchain_azure_value_is_semconv() -> None:
    from struct_sdk.langchain import _detect_provider_from_serialized

    serialized = {"id": ["langchain_openai", "chat_models", "azure", "AzureChatOpenAI"]}
    assert _detect_provider_from_serialized(serialized) == "azure.ai.openai"


# ---------------------------------------------------------------------------
# pydantic-ai: the PLATFORM behind whatever name the framework gave a provider.
# ---------------------------------------------------------------------------

class TestPydanticAIPlatform:
    """``pydantic_ai._platform`` reads the endpoint HOST, whatever the framework
    called the provider. pydantic-ai names its Azure provider ``azure``, and a
    custom provider whatever its ``name`` property returns (Struct's own
    investigation harness returns ``azure_openai``/``databricks``/``vercel``), so
    a rule that only looked at ``openai``/``anthropic`` passed those through
    unmapped — and ``azure_openai`` conflicts with the registry's
    ``azure.ai.openai`` for exactly the same platform."""

    @pytest.mark.parametrize("system,base_url,expected", [
        # The platform value is the same whichever name the provider carries.
        ("openai", "https://myres.openai.azure.com/openai/v1/", "azure.ai.openai"),
        ("azure", "https://myres.openai.azure.com/openai/v1/", "azure.ai.openai"),
        ("azure_openai", "https://myres.openai.azure.com/openai/v1/", "azure.ai.openai"),
        ("azure_openai", "https://myproj.services.ai.azure.com/", "azure.ai.openai"),
        # Bedrock Converse models go through boto3 and have no endpoint host.
        ("bedrock", None, "aws.bedrock"),
        ("bedrock-mantle", None, "aws.bedrock"),
        # Bedrock's OpenAI-compatible endpoint, whatever the provider is called.
        ("openai", "https://bedrock-runtime.us-east-1.amazonaws.com/openai/v1/", "aws.bedrock"),
        ("bedrock", "https://bedrock-runtime.us-east-1.amazonaws.com/openai/v1/", "aws.bedrock"),
        # Platforms with no registry value, by their documented hosts.
        ("vercel", "https://ai-gateway.vercel.sh/v1/", "vercel"),
        ("databricks", "https://dbc-a1b2.cloud.databricks.com/ai-gateway/openai/v1/", "databricks"),
        ("baseten", "https://inference.baseten.co/v1", "baseten"),
        # The anthropic host rules stay reachable, for every provider name.
        ("anthropic", "https://us-east5-aiplatform.googleapis.com/v1/", "gcp.vertex_ai"),
        ("google-cloud", "https://us-east5-aiplatform.googleapis.com/v1/", "gcp.vertex_ai"),
        # Not positively detected: the framework's own value is left in place.
        ("groq", None, None),
        ("openai", None, None),
        ("openai", "https://gateway.example.com/v1/", None),
        ("ollama", "http://localhost:11434/v1", None),
    ])
    def test_platform_from_host(self, system: str, base_url: Any, expected: Any) -> None:
        from struct_sdk.pydantic_ai import _platform

        assert _platform(system, base_url) == expected

    @pytest.mark.parametrize("system,composite", [
        ("fallback:azure_openai,databricks,vercel", True),
        ("chain:gpt-6.1-sol,system.ai.gpt-6-1-sol", True),
        ("fallback:openai,anthropic", True),
        ("azure_openai", False),
        ("aws.bedrock", False),
        ("openai", False),
        (None, False),
    ])
    def test_composite_wrapper_names(self, system: Any, composite: bool) -> None:
        """A wrapper model reports every wrapped model's name joined with commas,
        for the provider as well as the model; that is not a provider."""
        from struct_sdk.pydantic_ai import _composite

        assert _composite(system) is composite


# ---------------------------------------------------------------------------
# Placement: invoke_agent spans inherit the provider from their first child
# chat call (write-once, best knowledge); execute_tool spans never carry one.
# ---------------------------------------------------------------------------

class TestProviderPropagationToAgentSpan:
    def _wrapped_create(self, sdk: StructSDK) -> Any:
        def original(self_: Any, **kwargs: Any) -> Any:
            return MockAnthropicResponse()

        return _wrap_create(
            original, sdk.get_tracer("struct-sdk-anthropic"), sdk, None, is_async=False,
        )

    def _agent_span(self, exp: _InMemorySpanExporter, name: str) -> ReadableSpan:
        spans = [s for s in exp.get_finished_spans() if s.name == f"invoke_agent {name}"]
        assert len(spans) == 1
        return spans[0]

    def test_agent_span_inherits_provider_from_chat_call(
        self, sdk: StructSDK, span_exporter: _InMemorySpanExporter,
    ) -> None:
        wrapped = self._wrapped_create(sdk)
        resource = _Resource(_fake_client("AsyncAnthropicBedrock"))

        @sdk.agent(name="prop-agent", session_id="sess-prop")
        def my_agent() -> None:
            wrapped(resource, model="claude-opus-4-8",
                    messages=[{"role": "user", "content": "hi"}])

        my_agent()
        agent = self._agent_span(span_exporter, "prop-agent")
        assert agent.attributes is not None
        assert agent.attributes.get("gen_ai.provider.name") == "aws.bedrock"

    def test_first_chat_call_wins_write_once(
        self, sdk: StructSDK, span_exporter: _InMemorySpanExporter,
    ) -> None:
        wrapped = self._wrapped_create(sdk)
        bedrock = _Resource(_fake_client("AsyncAnthropicBedrock"))
        plain = _Resource(_fake_client("AsyncAnthropic"))

        @sdk.agent(name="mixed-agent", session_id="sess-mixed")
        def my_agent() -> None:
            wrapped(bedrock, model="m", messages=[{"role": "user", "content": "a"}])
            wrapped(plain, model="m", messages=[{"role": "user", "content": "b"}])

        my_agent()
        agent = self._agent_span(span_exporter, "mixed-agent")
        assert agent.attributes is not None
        assert agent.attributes.get("gen_ai.provider.name") == "aws.bedrock"

    def test_agent_without_chat_call_omits_provider(
        self, sdk: StructSDK, span_exporter: _InMemorySpanExporter,
    ) -> None:
        @sdk.agent(name="modelless-agent", session_id="sess-none")
        def my_agent() -> str:
            return "no model involved"

        my_agent()
        agent = self._agent_span(span_exporter, "modelless-agent")
        assert agent.attributes is not None
        assert "gen_ai.provider.name" not in agent.attributes

    def test_write_once_holds_for_write_only_spans(self) -> None:
        """The OTel API ``Span`` is write-only; a proxy/custom span may not
        expose ``attributes``. Write-once must still hold via the SDK-owned
        WeakSet — the second stamp must NOT overwrite the first."""
        from struct_sdk._genai_content import stamp_provider_once

        class _WriteOnlySpan:
            def __init__(self) -> None:
                self.writes: list[tuple[str, str]] = []

            def set_attribute(self, key: str, value: str) -> None:
                self.writes.append((key, value))

        span = _WriteOnlySpan()
        stamp_provider_once(span, "aws.bedrock")
        stamp_provider_once(span, "openai")
        assert span.writes == [("gen_ai.provider.name", "aws.bedrock")]

    def test_langchain_unknown_model_does_not_stamp_agent(
        self, sdk: StructSDK, span_exporter: _InMemorySpanExporter,
    ) -> None:
        """``_detect_provider_from_serialized`` falls back to the sentinel
        "langchain" for unknown/custom chat models — that framework value must
        never be propagated onto the agent span."""
        import uuid

        from struct_sdk.langchain import StructCallbackHandler

        handler = StructCallbackHandler(
            sdk,
            sdk.get_tracer("struct-sdk-langchain"),
            None,
        )
        serialized_agent = {"lc": 1, "type": "constructor", "id": ["langchain", "agents", "AgentExecutor"]}
        serialized_custom = {"lc": 1, "type": "constructor", "id": ["my_custom_pkg", "MyCustomChat"]}
        msg = type("HumanMessage", (), {})()
        msg.content = "hello"
        msg.tool_calls = []
        msg.usage_metadata = {}
        msg.response_metadata = {}

        parent_run = uuid.uuid4()
        chat_run = uuid.uuid4()
        handler.on_chain_start(serialized_agent, {}, run_id=parent_run, name="AgentExecutor")
        handler.on_chat_model_start(
            serialized_custom, [[msg]], run_id=chat_run, parent_run_id=parent_run,
            invocation_params={"model": "my-model"},
        )
        handler.on_llm_error(RuntimeError("stop here"), run_id=chat_run)
        handler.on_chain_end({}, run_id=parent_run)

        agent = self._agent_span(span_exporter, "AgentExecutor")
        assert agent.attributes is not None
        assert "gen_ai.provider.name" not in agent.attributes

    def test_openai_streaming_call_still_stamps_agent_provider(
        self, sdk: StructSDK, span_exporter: _InMemorySpanExporter,
    ) -> None:
        """CLASS: detection => propagation on EVERY path. A streaming call
        must stamp the agent span too — an agent whose only inference is a
        stream once stayed provider-less."""
        from struct_sdk.openai import _wrap_create as _wrap_openai_create

        def original(self_: Any, **kwargs: Any) -> Any:
            return iter(())  # stand-in (not an openai.Stream): returned untouched

        wrapped = _wrap_openai_create(
            original, sdk.get_tracer("struct-sdk-openai"), sdk, None, is_async=False,
        )

        @sdk.agent(name="stream-agent", session_id="sess-stream")
        def my_agent() -> None:
            wrapped(_Resource(_fake_client("AsyncOpenAI")), model="gpt-5",
                    input="hi", stream=True)

        my_agent()
        agent = self._agent_span(span_exporter, "stream-agent")
        assert agent.attributes is not None
        assert agent.attributes.get("gen_ai.provider.name") == "openai"
        # And the streaming call's own chat span carries the same provider.
        chats = [s2 for s2 in span_exporter.get_finished_spans()
                 if s2.name.startswith("chat ")]
        assert len(chats) == 1
        assert chats[0].attributes is not None
        assert chats[0].attributes.get("gen_ai.provider.name") == "openai"

    def test_unreadable_attributes_does_not_prevent_first_stamp(self) -> None:
        """CLASS (same rule, next instance): the OPTIONAL ``attributes`` read
        is bookkeeping too — ``hasattr`` swallows only AttributeError, so a
        property raising anything else must not gate the write. Unreadable
        attributes => treat as not-stamped, write, and let the WeakSet keep
        write-once."""
        from struct_sdk._genai_content import stamp_provider_once

        class _UnreadableAttrsSpan:
            def __init__(self) -> None:
                self.writes: list[tuple[str, str]] = []

            @property
            def attributes(self) -> dict:
                raise RuntimeError("attributes kaboom")

            def set_attribute(self, key: str, value: str) -> None:
                self.writes.append((key, value))

        span = _UnreadableAttrsSpan()
        stamp_provider_once(span, "aws.bedrock")
        assert span.writes == [("gen_ai.provider.name", "aws.bedrock")], (
            "unreadable attributes must not prevent the first stamp"
        )
        stamp_provider_once(span, "openai")
        # hashable + weakref-able span -> WeakSet still enforces first-wins
        assert span.writes == [("gen_ai.provider.name", "aws.bedrock")]

    def test_unhashable_unreadable_span_still_write_once(self) -> None:
        """CLASS: an unhashable span (WeakSet unusable) with NO readable
        attributes must still be write-once — identity-based weak bookkeeping
        covers the gap (guarding id-reuse via a weakref cleanup)."""
        from struct_sdk._genai_content import stamp_provider_once

        class _UnhashableOpaqueSpan:
            def __init__(self) -> None:
                self.writes: list[tuple[str, str]] = []

            def __eq__(self, other: object) -> bool:
                return self is other

            __hash__ = None  # type: ignore[assignment]

            def set_attribute(self, key: str, value: str) -> None:
                self.writes.append((key, value))

        span = _UnhashableOpaqueSpan()
        stamp_provider_once(span, "aws.bedrock")
        stamp_provider_once(span, "openai")
        assert span.writes == [("gen_ai.provider.name", "aws.bedrock")], (
            f"unhashable+unreadable span must still be write-once, got {span.writes}"
        )

    def test_hash_reentrant_span_cannot_deadlock(self) -> None:
        """CLASS: no user code may run under the reservation lock. A proxy
        span whose __hash__/__eq__ re-enters stamping deadlocked when the
        WeakSet evaluated them while the lock was held — bookkeeping must be
        identity-based (id() never calls user code).

        Runs in a SUBPROCESS: a pre-fix deadlock would otherwise hold the
        module lock forever and poison every later test in this process."""
        import subprocess
        import sys as _sys

        script = (
            "from struct_sdk._genai_content import stamp_provider_once\n"
            "class S:\n"
            "    def __init__(self): self.writes = []\n"
            "    def __hash__(self):\n"
            "        stamp_provider_once(self, 'openai')\n"
            "        return object.__hash__(self)\n"
            "    def set_attribute(self, k, v): self.writes.append((k, v))\n"
            "s = S()\n"
            "stamp_provider_once(s, 'aws.bedrock')\n"
            "assert s.writes[:1] == [('gen_ai.provider.name', 'aws.bedrock')], s.writes\n"
        )
        try:
            proc = subprocess.run(
                [_sys.executable, "-c", script], timeout=15, capture_output=True,
            )
        except subprocess.TimeoutExpired:
            pytest.fail("stamp_provider_once deadlocked on a hash-re-entrant span")
        assert proc.returncode == 0, proc.stderr.decode()

    def test_equal_but_distinct_spans_each_get_their_own_stamp(self) -> None:
        """Two DIFFERENT spans that compare equal (hostile __eq__/__hash__)
        must each receive their own provider — reservations are per-identity,
        not per-equality."""
        from struct_sdk._genai_content import stamp_provider_once

        class _EqualSpan:
            def __init__(self) -> None:
                self.writes: list[tuple[str, str]] = []

            def __hash__(self) -> int:
                return 42

            def __eq__(self, other: object) -> bool:
                return isinstance(other, _EqualSpan)

            def set_attribute(self, key: str, value: str) -> None:
                self.writes.append((key, value))

        a, b = _EqualSpan(), _EqualSpan()
        stamp_provider_once(a, "aws.bedrock")
        stamp_provider_once(b, "openai")
        assert a.writes == [("gen_ai.provider.name", "aws.bedrock")]
        assert b.writes == [("gen_ai.provider.name", "openai")], (
            "distinct span treated as already-reserved via equality"
        )

    def test_module_path_fallback_is_segment_exact(self) -> None:
        """CLASS: module-path matching must be SEGMENT-exact — a package named
        langchain_notopenai must not classify (and get write-once stamped!)
        as openai."""
        from struct_sdk.langchain import _detect_provider_from_serialized

        assert _detect_provider_from_serialized(
            {"id": ["langchain_openai", "chat_models", "X"]}
        ) == "openai"
        assert _detect_provider_from_serialized(
            {"id": ["langchain_notopenai", "chat_models", "X"]}
        ) == "langchain"
        assert _detect_provider_from_serialized(
            {"id": ["my_google_proxy", "X"]}
        ) == "langchain"
        assert _detect_provider_from_serialized(
            {"id": ["langchain_google_genai", "X"]}
        ) == "gcp.gemini"

    def test_langchain_provider_values_are_registry_conformant(self) -> None:
        """Every LangChain mapping must emit an OTel gen_ai.provider.name
        well-known value where one exists. ChatGoogleGenerativeAI calls
        generativelanguage.googleapis.com, which the registry names gcp.gemini
        (gcp.generative_ai is not a registry value); Mistral is mistral_ai,
        matching this SDK's own OpenAI-compatible host map."""
        from struct_sdk.langchain import _detect_provider_from_serialized

        assert _detect_provider_from_serialized(
            {"id": ["langchain_google_genai", "chat_models", "ChatGoogleGenerativeAI"]}
        ) == "gcp.gemini"
        assert _detect_provider_from_serialized(
            {"id": ["langchain_mistralai", "chat_models", "ChatMistralAI"]}
        ) == "mistral_ai"

    def test_module_fallback_distinguishes_vertex_from_gemini(self) -> None:
        """An unfamiliar/wrapped class falls back to its module path. The
        Vertex package also contains a "google" segment, so Vertex must be
        matched first; Mistral's package segment is "mistralai"."""
        from struct_sdk.langchain import _detect_provider_from_serialized

        assert _detect_provider_from_serialized(
            {"id": ["langchain_google_vertexai", "chat_models", "WrappedChat"]}
        ) == "gcp.vertex_ai"
        assert _detect_provider_from_serialized(
            {"id": ["langchain_google_genai", "chat_models", "WrappedChat"]}
        ) == "gcp.gemini"
        assert _detect_provider_from_serialized(
            {"id": ["langchain_mistralai", "chat_models", "WrappedChat"]}
        ) == "mistral_ai"

    def test_owned_span_contract_sentinel_write_once(self) -> None:
        """Struct owns the agent span and marks the first successful write
        directly on it. Only our span creation code sets the ambient agent.
        This pins: sentinel write-once, sentinel independence from
        ``attributes``, and the documented worst-case degrade (a frozen span
        may be re-stamped with another REAL provider — never a framework
        name)."""
        from struct_sdk._genai_content import stamp_provider_once

        class _OwnedSpan:  # shaped like an SDK span: plain class, settable attrs
            def __init__(self) -> None:
                self.writes: list[tuple[str, str]] = []

            def set_attribute(self, key: str, value: str) -> None:
                self.writes.append((key, value))

        span = _OwnedSpan()
        stamp_provider_once(span, "aws.bedrock")
        stamp_provider_once(span, "openai")
        assert span.writes == [("gen_ai.provider.name", "aws.bedrock")]

        class _FrozenSpan:
            __slots__ = ("writes",)

            def __init__(self) -> None:
                self.writes: list = []

            def set_attribute(self, key: str, value: str) -> None:
                self.writes.append((key, value))

        frozen = _FrozenSpan()
        stamp_provider_once(frozen, "aws.bedrock")
        stamp_provider_once(frozen, "openai")
        # documented degrade: duplicate stamp of a REAL provider, no crash
        assert all(v in ("aws.bedrock", "openai") for _, v in frozen.writes)

    def test_failed_write_releases_reservation(self) -> None:
        """A reservation must not outlive a failed write — otherwise one
        transient set_attribute error leaves the agent provider-less forever."""
        from struct_sdk._genai_content import stamp_provider_once

        class _FlakySpan:
            def __init__(self) -> None:
                self.writes: list[tuple[str, str]] = []
                self._fail_next = True

            def set_attribute(self, key: str, value: str) -> None:
                if self._fail_next:
                    self._fail_next = False
                    raise RuntimeError("transient write failure")
                self.writes.append((key, value))

        span = _FlakySpan()
        stamp_provider_once(span, "aws.bedrock")
        assert span.writes == []
        stamp_provider_once(span, "aws.bedrock")
        assert span.writes == [("gen_ai.provider.name", "aws.bedrock")], (
            "second attempt must succeed — reservation was not released"
        )

    def test_langchain_agent_stamped_even_when_chat_span_creation_fails(
        self, sdk: StructSDK, span_exporter: _InMemorySpanExporter,
    ) -> None:
        """CLASS: detection => propagation BEFORE child-span telemetry, in the
        langchain handler too — a throwing tracer must not leave the healthy
        ancestor agent provider-less."""
        import uuid

        from struct_sdk.langchain import StructCallbackHandler

        class _ThrowingTracer:
            def start_span(self, *a: Any, **k: Any) -> Any:
                raise RuntimeError("tracer kaboom")

        good_handler = StructCallbackHandler(
            sdk, sdk.get_tracer("struct-sdk-langchain"), None,
        )
        serialized_agent = {"lc": 1, "type": "constructor", "id": ["langchain", "agents", "AgentExecutor"]}
        parent_run = uuid.uuid4()
        good_handler.on_chain_start(serialized_agent, {}, run_id=parent_run, name="AgentExecutor")

        # Swap in a throwing tracer for the CHAT span only.
        good_handler._tracer = _ThrowingTracer()  # type: ignore[assignment]
        serialized_chat = {"lc": 1, "type": "constructor", "id": ["langchain_anthropic", "ChatAnthropic"]}
        msg = type("HumanMessage", (), {})()
        msg.content = "hello"
        msg.tool_calls = []
        msg.usage_metadata = {}
        msg.response_metadata = {}
        chat_run = uuid.uuid4()
        good_handler.on_chat_model_start(
            serialized_chat, [[msg]], run_id=chat_run, parent_run_id=parent_run,
            invocation_params={"model": "claude-opus-4-8"},
        )
        good_handler._tracer = sdk.get_tracer("struct-sdk-langchain")  # type: ignore[assignment]
        good_handler.on_llm_error(RuntimeError("stop"), run_id=chat_run)
        good_handler.on_chain_end({}, run_id=parent_run)

        agent = self._agent_span(span_exporter, "AgentExecutor")
        assert agent.attributes is not None
        assert agent.attributes.get("gen_ai.provider.name") == "anthropic", (
            "agent must be stamped even when the chat span could not be created"
        )

    def test_langchain_agent_chain_inherits_chat_provider(
        self, sdk: StructSDK, span_exporter: _InMemorySpanExporter,
    ) -> None:
        import uuid

        from struct_sdk.langchain import StructCallbackHandler

        handler = StructCallbackHandler(
            sdk,
            sdk.get_tracer("struct-sdk-langchain"),
            None,
        )
        serialized_agent = {"lc": 1, "type": "constructor", "id": ["langchain", "agents", "AgentExecutor"]}
        serialized_chat = {"lc": 1, "type": "constructor", "id": ["langchain_anthropic", "ChatAnthropic"]}
        msg = type("HumanMessage", (), {})()
        msg.content = "hello"
        msg.tool_calls = []
        msg.usage_metadata = {}
        msg.response_metadata = {}

        parent_run = uuid.uuid4()
        chat_run = uuid.uuid4()
        handler.on_chain_start(serialized_agent, {}, run_id=parent_run, name="AgentExecutor")
        handler.on_chat_model_start(
            serialized_chat, [[msg]], run_id=chat_run, parent_run_id=parent_run,
            invocation_params={"model": "claude-opus-4-8"},
        )
        handler.on_llm_error(RuntimeError("stop here"), run_id=chat_run)
        handler.on_chain_end({}, run_id=parent_run)

        agent = self._agent_span(span_exporter, "AgentExecutor")
        assert agent.attributes is not None
        assert agent.attributes.get("gen_ai.provider.name") == "anthropic"


def test_openai_and_anthropic_host_maps_agree_where_they_overlap():
    """``pydantic_ai._platform()`` scans the OpenAI and Anthropic rule sets as
    one, on the documented assumption that they "agree wherever they overlap".
    The maps share exact vendor hosts and the Bedrock, Vertex and Snowflake
    predicates, so platform resolution depends on those rules agreeing. This
    test checks both the exact-host maps and representative hosts matched by
    the shared predicates.
    """
    from struct_sdk import anthropic as anthropic_mod
    from struct_sdk import openai as openai_mod

    shared = set(openai_mod._OPENAI_COMPATIBLE_HOSTS) & set(
        anthropic_mod._ANTHROPIC_COMPATIBLE_HOSTS
    )
    assert shared, "expected at least the baseten/deepseek/moonshot/minimax overlap"
    for host in sorted(shared):
        assert (
            openai_mod._OPENAI_COMPATIBLE_HOSTS[host]
            == anthropic_mod._ANTHROPIC_COMPATIBLE_HOSTS[host]
        ), host

    # And no host may be matched by predicates from the two _HOST_RULES tuples
    # that disagree — the predicates, not just the exact-host maps.
    probes = [
        "acct.snowflakecomputing.com",
        "aiplatform.googleapis.com",
        "us-east5-aiplatform.googleapis.com",
        "bedrock-runtime.us-east-1.amazonaws.com",
        "bedrock-mantle.us-east-1.api.aws",
        "inference.baseten.co",
        "api.deepseek.com",
        "api.minimax.io",
    ]
    for host in probes:
        a = next((v for pred, v in openai_mod._HOST_RULES if pred(host)), None)
        b = next((v for pred, v in anthropic_mod._HOST_RULES if pred(host)), None)
        if a is not None and b is not None:
            assert a == b, (host, a, b)


def test_new_provider_values_are_registry_or_extension_shaped():
    """Every provider value outside the semconv-genai registry must look like
    the open-enum extensions already in use (lower-case, [a-z0-9_]). The host
    parameterizations assert the registry spellings themselves."""
    import re

    from struct_sdk import anthropic as anthropic_mod
    from struct_sdk import openai as openai_mod

    # CORRECTED 2026-11-29. This snapshot is why the catalog refresh kept
    # re-discovering the same defect: it listed "mistral_ai" as a registry
    # value, so the one off-registry value in the SDK was the only one the
    # check waved through. Re-read from the LIVE authoritative file —
    # open-telemetry/semantic-conventions-genai, model/gen-ai/registry.yaml,
    # gen_ai.provider.name — which has 17 values. Note the attribute MOVED
    # repos: the old core-repo path now 404s. The registry says "mistral", not
    # "mistral_ai", and it has since gained "moonshot_ai" and "ollama".
    #
    # "mistral_ai" therefore falls through to the extension-shape assertion
    # below, which it satisfies — deliberately, because the SDK still emits it
    # and renaming an emitted attribute retires a live GenAiProvider rollup
    # series. That rename is a human decision; this list only stops asserting
    # something untrue.
    registry = {
        "openai", "gcp.gen_ai", "gcp.vertex_ai", "gcp.gemini", "anthropic",
        "cohere", "azure.ai.inference", "azure.ai.openai", "ibm.watsonx.ai",
        "aws.bedrock", "perplexity", "x_ai", "deepseek", "groq", "mistral",
        "moonshot_ai", "ollama",
    }
    values = set(openai_mod._OPENAI_COMPATIBLE_HOSTS.values()) | set(
        anthropic_mod._ANTHROPIC_COMPATIBLE_HOSTS.values()
    ) | {v for _, v in openai_mod._HOST_RULES} | {v for _, v in anthropic_mod._HOST_RULES}
    for value in sorted(values - registry):
        assert re.fullmatch(r"[a-z0-9_]+", value), value
