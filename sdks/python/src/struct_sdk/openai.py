"""OpenAI SDK auto-instrumentation — OTel GenAI Semantic Conventions v1.37+.

Patches ``create()`` at the CLASS level for both OpenAI APIs and both client
flavors, plus Chat Completions structured-output ``parse()``:

- ``openai.resources.responses.Responses.create`` / ``AsyncResponses.create``
- ``openai.resources.chat.completions.Completions.create`` / ``AsyncCompletions.create``
- ``chat.completions.parse`` and the older ``beta.chat.completions.parse`` resource

LiteLLM 1.108.1 and later sends its OpenAI chat completions through the client's own
``post()`` rather than ``create()``. ``post()`` is patched too, and traces those calls
only (``_wrap_post``).

Azure clients (``AzureOpenAI`` / ``AsyncAzureOpenAI``) and every
OpenAI-compatible vendor served through the ``openai`` client (vLLM, Groq,
Together, DeepSeek, xAI, ...) reuse these same resource classes, so they are
covered by the same patch. The ``responses.stream()`` and
``chat.completions.stream()`` helpers call ``self.create(stream=True)``
internally, so they are covered too.

Each call is recorded as a ``chat {model}`` CLIENT span carrying:

- ``gen_ai.operation.name`` = ``"chat"``
- ``gen_ai.provider.name`` = ``"openai"``, ``"azure.ai.openai"`` when the call
  is detectably routed through Azure (Azure client class or Azure
  ``base_url`` host), or the vendor's enum value for a known
  OpenAI-compatible API host (semconv: set from the instrumentation's best
  knowledge)
- ``gen_ai.request.model`` (and ``gen_ai.response.model`` / ``gen_ai.response.id``)
- ``gen_ai.conversation.id`` — from the ambient ``struct.agent(session_id=...)``
  scope, when one is active (never fabricated otherwise)
- ``gen_ai.usage.input_tokens`` / ``gen_ai.usage.output_tokens`` /
  ``gen_ai.usage.cache_read.input_tokens``
- recommended request attributes (``gen_ai.request.max_tokens``,
  ``gen_ai.request.temperature``, ``gen_ai.request.top_p``)

Streaming
---------
For ``stream=True`` the span covers the whole generation: it stays open after
``create()`` returns and ends EXACTLY ONCE when the stream is exhausted,
closed (``close()`` / ``with`` exit), fails (including cancellation, possibly
on another asyncio task), or is released (garbage collected) unclosed. Every
loop over the stream shares its one iteration, as with ``openai.Stream``, so
a loop that stops early (a ``break``, or LiteLLM's new loop per chunk) does
not end it; a ``break`` that releases the stream does. The caller receives a
``wrapt`` proxy of the real ``openai.Stream`` / ``AsyncStream``
(``isinstance`` still holds); chunks pass through unchanged and are never
buffered beyond the content truncation cap.
The span is never left as the ambient context during iteration. Streaming
spans also carry ``gen_ai.request.stream`` and
``gen_ai.response.time_to_first_chunk``; usage comes from the chunk that
carries it (Chat Completions sends it only when the caller passes
``stream_options={"include_usage": True}`` — the SDK never adds or changes a
request parameter). A stream that ends before its final event reports
``error`` as the generation's finish reason.

``with_raw_response`` and ``with_streaming_response`` results are wrapped too;
the span follows each stream their ``parse()`` returns, and a
``with_streaming_response`` block's exit (its ``close()``) ends it.

The helpers' own ``close()`` closes the HTTP response directly, bypassing the
raw stream: after an early exit from ``chat.completions.stream()`` /
``responses.stream()``, the span ends when the helper stream is released.

``responses.parse()`` (which posts directly) and the legacy text
``completions.create()`` are not instrumented.

Message-content capture
-----------------------
Content capture is at parity with the Anthropic integration. Per the configured
``ContentCaptureMode``:

- EVENT_ONLY / SPAN_AND_EVENT: the call's ``gen_ai.input.messages`` (from the
  Responses ``input`` items or the chat ``messages``),
  ``gen_ai.system_instructions`` (Responses ``instructions``),
  ``gen_ai.tool.definitions`` and ``gen_ai.output.messages`` (one message per
  returned choice) on one ``operation.details`` log record
  (``_operation_details``), written when the call's span ends — for a stream,
  when the stream ends.
- SPAN_ONLY / SPAN_AND_EVENT: ``gen_ai.input.messages`` /
  ``gen_ai.system_instructions`` (Responses ``instructions`` only — Chat
  Completions system messages are chat history and stay in the input
  messages, per the spec) / ``gen_ai.tool.definitions`` /
  ``gen_ai.output.messages`` span attributes.

The provider-agnostic truncation primitives are shared with the Anthropic
integration via ``struct_sdk._genai_content``, and content leaves through
``_operation_details.record_content``; only the Responses-item and
chat-message -> spec ``parts`` MAPPERS below are OpenAI-specific.
``reasoning.encrypted_content`` is NEVER emitted. Content emission can never
fault the customer call (every path is ``_safe``/``_contain``-wrapped or
try/except -> ``logger.debug``).

Auto-applied by ``struct.init()`` when the ``openai`` package is installed.
"""

from __future__ import annotations

import contextvars
import functools
import json
import sys
import time
from typing import TYPE_CHECKING, Any, Callable, Generator, NamedTuple, Optional

import wrapt
from opentelemetry import trace
from opentelemetry.trace import StatusCode

from struct_sdk._genai_content import (
    _FRAMEWORK_SCOPES,
    _MAX_FIELD_SIZE,
    ADK_SCOPE,
    _contain,
    _log_contained,
    detect_provider_from_resource,
    drive_instrumented_call,
    drive_instrumented_call_async,
    framework_owns_current_span,
    guarded_client_span,
    is_bedrock_host,
    is_snowflake_host,
    is_vertex_host,
    native_usage_wanted,
    propagate_provider_to_parent,
    propagate_user_prompt_to_parent,
    record_span_error,
    report_native_usage,
    safe_json,
    span_error_description,
    truncate_and_serialize,
)
from struct_sdk._logging import own_logger
from struct_sdk._operation_details import record_content

if TYPE_CHECKING:
    from struct_sdk.core import StructSDK

logger = own_logger("struct_sdk.openai")

# Exact client class names (sync, async, shared base — the base covers
# customer subclasses via the MRO without substring matching) and Azure
# endpoint host suffixes (classic resource endpoints, Cognitive Services
# shared endpoints, and Azure AI Foundry project endpoints).
_CLASS_NAME_RULES: tuple[tuple[frozenset[str], str], ...] = (
    (frozenset({"AzureOpenAI", "AsyncAzureOpenAI", "BaseAzureClient"}), "azure.ai.openai"),
)
def _is_azure_host(host: str) -> bool:
    # Precise SERVICE suffixes only — generic .azure.{com,us,cn} proxies must
    # not match. Sovereign clouds (Azure Government .us, Azure China .cn) use
    # the same service prefixes under different TLD suffixes.
    return host.endswith((
        ".openai.azure.com", ".openai.azure.us", ".openai.azure.cn",
        ".cognitiveservices.azure.com", ".cognitiveservices.azure.us",
        ".cognitiveservices.azure.cn",
        ".services.ai.azure.com", ".services.ai.azure.us", ".services.ai.azure.cn",
    ))


# OpenAI-compatible vendor endpoints served through the openai client. Values
# are the OTel gen_ai.provider.name well-known enum (semconv-genai registry):
# note ``x_ai`` (underscored — the deprecated gen_ai.system enum used ``xai``).
# Fixed API hosts, so exact-match — a lookalike like ``api.x.ai.evil.com`` must
# not match.
#
# ⚠️ CORRECTED 2026-11-29: this comment used to assert the registry uses
# ``mistral_ai`` "(not ``mistral``)". THAT IS BACKWARDS. The attribute moved
# repos — raw.githubusercontent.com/open-telemetry/semantic-conventions/main/
# model/gen-ai/registry.yaml now 404s — and the live authoritative file,
# open-telemetry/semantic-conventions-genai, model/gen-ai/registry.yaml, lists
# 17 values for gen_ai.provider.name, verbatim:
#
#     - id: mistral
#       stability: development
#       value: "mistral"
#       brief: '[Mistral](https://mistral.ai/)'
#
# ``mistral_ai`` is NOT among them (it was in the retired core-repo snapshot).
# So the ``api.mistral.ai`` value below is OFF-REGISTRY, and this SDK is also
# internally inconsistent about it: llamaindex.py, crewai.py and ag2.py already
# emit ``mistral``, while this map, langchain.py, litellm.py and
# openai_agents.py emit ``mistral_ai`` — two spellings for one vendor on the
# wire today. The VALUE is deliberately left unchanged here: renaming an
# emitted attribute retires a live GenAiProvider ClickHouse rollup series, so
# it needs a human and a migration, not an unattended edit.
# The registry also now defines ``moonshot_ai`` and ``ollama``.
#
# ⚠️ 2026-12-04: this note used to give a SECOND reason — that a rename "changes
# a string pydantic-ai compares when deciding reasoning-part replay". That is
# FALSE and is removed. ``model_config/_fork_reasoning.py`` contains no
# ``mistral`` reference at all (``grep -c -i mistral`` = 0), and the set it
# actually compares is ``{"openai", "azure_openai", "databricks", "vercel"}`` —
# pydantic-ai provider names, a different vocabulary from these
# ``gen_ai.provider.name`` semconv values. Only the rollup-series reason is
# real, and it is reason enough. Recorded so the next reader does not inherit a
# phantom blocker — but note it also makes the rename look CHEAPER than it is,
# because of what replaces it:
#
# ⚠️ A rename here CANNOT make the wire single-valued, so do not expect it to.
# Two producers outside this file emit ``mistral_ai`` independently:
#   * the vendored OTel semconv code artifacts are stale pre-move snapshots
#     that define ``mistral_ai`` and NOT ``mistral`` — npm
#     ``@opentelemetry/semantic-conventions@1.43.0``
#     (``experimental_attributes.d.ts``) and the PyPI
#     ``opentelemetry-semantic-conventions`` (``gen_ai_attributes.py``), both
#     carrying only 15 members and missing ``moonshot_ai``/``ollama``. Anything
#     importing the constant from them re-introduces the old spelling, which is
#     the mechanical origin of this inconsistency and a standing revert risk.
#   * ``@ai-sdk/otel`` maps Mistral to ``mistral_ai`` itself, and the TypeScript
#     ``vercel-ai`` integration passes ``gen_ai.provider.name`` through verbatim.
# So normalising server-side (at rollup/query time) fixes every producer at once
# and needs no customer SDK upgrade, whereas an SDK rename fixes neither of the
# two above and still retires the series. That trade-off is the human's call.
_OPENAI_COMPATIBLE_HOSTS: dict[str, str] = {
    "api.x.ai": "x_ai",
    "api.groq.com": "groq",
    "api.deepseek.com": "deepseek",
    # Off-registry; see the ⚠️ note above before "fixing" it.
    "api.mistral.ai": "mistral_ai",
    # Enum values verified 2026-10-01 against each vendor's own API docs.
    "api.perplexity.ai": "perplexity",
    "api.moonshot.ai": "moonshot_ai",
    "api.moonshot.cn": "moonshot_ai",
    # Cohere's OpenAI-compatible endpoint is api.cohere.ai/compatibility/v1;
    # its docs also use api.cohere.com for the same path.
    "api.cohere.ai": "cohere",
    "api.cohere.com": "cohere",
    # Open-enum EXTENSIONS (no registry value exists for these platforms), each
    # host read off the vendor's own docs on 2026-11-16 and each already seen in
    # production traces, where a plain OpenAI client pointed at them reported
    # first-party "openai":
    #   Baseten, verbatim: "Set the OpenAI client's base URL to
    #   https://inference.baseten.co/v1". (Dedicated deployments use
    #   model-<id>.api.baseten.co, whose label is customer-chosen — deliberately
    #   NOT matched, since it carries no platform meaning.)
    "inference.baseten.co": "baseten",
    #   Vercel AI Gateway, verbatim: "The Chat Completions API is available at
    #   the following base URL: https://ai-gateway.vercel.sh/v1".
    "ai-gateway.vercel.sh": "vercel",
    # ---- added 2026-11-17 -------------------------------------------------
    # An audit of all 28 catalog platforms found 14 platform/surface pairs
    # collapsing into first-party "openai"/"anthropic", so a customer calling
    # these through a plain OpenAI client was indistinguishable from one calling
    # OpenAI itself — which also means the platform-specific EOL could not be
    # resolved from the trace even in principle (``Provider`` in the server's
    # model_catalog is the lifecycle scope). Each host below was read off the
    # platform's own docs on 2026-11-17.
    #
    # REGISTRY value: gcp.gemini is defined as exactly this endpoint. Google's
    # OpenAI-compatibility page, verbatim:
    # base_url="https://generativelanguage.googleapis.com/v1beta/openai/".
    "generativelanguage.googleapis.com": "gcp.gemini",
    # Open-enum EXTENSIONS (the registry defines no value for these):
    #   OpenRouter, verbatim: base_url="https://openrouter.ai/api/v1".
    "openrouter.ai": "openrouter",
    #   Together, verbatim: base_url="https://api.together.ai/v1", plus "To keep
    #   inference processing in the United States, set the base URL to
    #   https://us-api.together.ai/v1". The legacy api.together.xyz host is
    #   deliberately NOT listed: it is absent from that page today, so it is
    #   unverified rather than forgotten.
    "api.together.ai": "together",
    "us-api.together.ai": "together",
    #   Nebius Token Factory (the renamed AI Studio; docs.nebius.com/studio
    #   redirects there), base URL "https://api.tokenfactory.nebius.com/v1/".
    #   api.studio.nebius.com is the old host and is likewise not listed.
    "api.tokenfactory.nebius.com": "nebius",
    #   MiniMax, verbatim: "export OPENAI_BASE_URL=https://api.minimax.io/v1";
    #   its China platform documents https://api.minimax.cn/v1 for the same API.
    "api.minimax.io": "minimax",
    "api.minimax.cn": "minimax",
    #   Novita, verbatim: base_url="https://api.novita.ai/openai".
    "api.novita.ai": "novita",
    #   NVIDIA's hosted NIM API, listed as "https://integrate.api.nvidia.com".
    "integrate.api.nvidia.com": "nvidia",
    #   Cloudflare Workers AI, verbatim: baseURL:
    #   `https://api.cloudflare.com/client/v4/accounts/${env.CLOUDFLARE_ACCOUNT_ID}/ai/v1`.
    #   gateway.ai.cloudflare.com (AI Gateway) is a different product and is not
    #   listed — it was not verified.
    "api.cloudflare.com": "cloudflare",
    # Only the hosted service has this fixed domain. Local instances can run on any host.
    "ollama.com": "ollama",
    # Match the global and Korean inference endpoints separately. These rules label
    # calls instrumented by the SDK. They do not add coverage for embedding requests.
    "api.upstage.ai": "upstage",
    "kr.api.upstage.ai": "upstage",
    #   Nscale, "https://inference.api.nscale.com/v1" (4 occurrences in its docs
    #   bundle, plus /v1/chat/completions). EXACT, not a suffix: the same docs
    #   carry "https://fine-tuning.api.nscale.com/api/v1/organizations/", a
    #   DIFFERENT service on a sibling subdomain, which a `.api.nscale.com`
    #   suffix rule would wrongly claim as inference traffic.
    "inference.api.nscale.com": "nscale",
    #   Scaleway Generative APIs, "https://api.scaleway.ai/v1" from its
    #   quickstart. EXACT: Scaleway Managed Inference serves dedicated
    #   deployments on <uuid>.ifr.<region>.scaleway.com, so a `.scaleway.com`
    #   suffix would capture an unrelated product (and all of Scaleway besides).
    "api.scaleway.ai": "scaleway",
    # Use the provider name for the Ark endpoint. BytePlus ModelArk is a separate service.
    "ark.cn-beijing.volces.com": "volcengine",
    # Baidu Qianfan serves chat completions under /v2 on this host.
    "qianfan.baidubce.com": "baidu",
    # Match only the CoreWeave inference endpoint. Other wandb.ai hosts
    # also serve requests unrelated to model inference.
    "api.inference.wandb.ai": "coreweave",
    # Match exact inference hosts to avoid attributing unrelated services on sibling domains.
    #   T-Systems AI Foundation Services (LLMHub), catalog slug `tsystems`,
    #   emitted value `t_systems` (the two-vocabulary pattern: a catalog
    #   PLATFORM slug is not the OTel gen_ai.provider.name spelling). Its
    #   llms.txt says "OpenAI-compatible LLM inference API by T-Systems." and it
    #   serves chat at /v2/chat/completions and /v1/chat/completions.
    #   THREE hosts are live at once and two expire: its api-transition page
    #   says the legacy endpoint runs "until 28 February 2027" and "from 1 March
    #   2027 ... the existing and Legacy endpoints are discontinued", so all
    #   three are needed now and the latter two can be dropped after
    #   2027-03-01. A suffix on `.ai.t-systems.net` would WRONGLY claim
    #   portal.ai.t-systems.net, the customer portal, which is not inference.
    "llm-server.llmhub.t-systems.net": "t_systems",
    "llm-server.ai.t-systems.net": "t_systems",
    "llm-server.legacy.ai.t-systems.net": "t_systems",
    #   AI/ML API. "OpenAI-compatible base URL https://api.aimlapi.com/v1". It
    #   also documents an Anthropic-protocol path on the SAME host
    #   (ANTHROPIC_BASE_URL=https://api.aimlapi.com), so this host can carry
    #   either protocol. This rule covers the OpenAI protocol only. Python's
    #   anthropic.py lists the same host for Anthropic-protocol calls, so those
    #   also report `aimlapi`. The Node SDK does not list it yet, so Node still
    #   reports `anthropic` for them. Deprecation matching is unaffected
    #   (model literal).
    "api.aimlapi.com": "aimlapi",
    #   StepFun and Hyperbolic, added with their catalog rows. Both exist only
    #   as rule-9 collision-safety bearers (they publish no model retirement of
    #   their own), but their own traffic was being mis-attributed to
    #   first-party "openai" — grep returned 0 hits for either before today.
    #   StepFun: docs sample is "Python 示例使用 OpenAI SDK:" with
    #   `from openai import OpenAI` against https://api.stepfun.com/v1.
    #   Hyperbolic: "| **Request format** | OpenAI chat completions, with
    #   streaming |" against https://api.hyperbolic.ai/inference/v1. Note the
    #   host is api.hyperbolic.ai — its older api.hyperbolic.xyz/v1 is
    #   decommissioned ("now return 404") and is deliberately NOT matched.
    "api.stepfun.com": "stepfun",
    "api.hyperbolic.ai": "hyperbolic",
}


def _is_databricks_host(host: str) -> bool:
    """True for a Databricks WORKSPACE host (open-enum extension ``databricks``).

    Databricks serves its OpenAI-compatible surface on a path of the customer's
    own workspace host, so this is a suffix rule, not an exact one. Its docs
    pass the workspace host to the OpenAI client verbatim as
    ``base_url="https://example.staging.cloud.databricks.com/ai-gateway/openai/v1"``
    (and ``https://<workspace_host>.databricks.com/ai-gateway/openai/v1/`` for
    REST). The three per-workspace host shapes, each read from the platform's own
    docs on 2026-11-16:
      * AWS: ``<workspace>.cloud.databricks.com``
      * Azure Databricks: ``adb-<workspace-id>.<n>.azuredatabricks.net``
        (and the legacy regional ``<region>.azuredatabricks.net``)
      * GCP: ``<workspace-id>.<n>.gcp.databricks.com``
    Only these workspace suffixes, never a bare ``databricks.com`` (the docs and
    marketing site live there), so a non-workspace Databricks host cannot match.
    """
    return host.endswith((".cloud.databricks.com", ".gcp.databricks.com", ".azuredatabricks.net"))


def _is_alibaba_model_studio_host(host: str) -> bool:
    """True for an Alibaba Model Studio WORKSPACE host (extension ``alibaba``).

    Model Studio's OpenAI-compatible endpoint is workspace- and region-scoped,
    so this is a suffix rule. Its own docs, read 2026-11-17, give six regional
    forms of one shape — verbatim for Singapore: ``https://{WorkspaceId}.
    ap-southeast-1.maas.aliyuncs.com/compatible-mode/v1`` (also ``us-east-1``,
    ``cn-beijing``, ``cn-hongkong``, ``eu-central-1``, ``ap-northeast-1``).

    The legacy ``dashscope[-intl].aliyuncs.com`` hosts are deliberately NOT
    matched: they no longer appear on that page, so they are unverified, not
    forgotten. A generic Alibaba host (``oss-cn-beijing.aliyuncs.com``) must not
    match, which is why the suffix is ``.maas.aliyuncs.com`` and not
    ``.aliyuncs.com``.
    """
    return host.endswith(".maas.aliyuncs.com")


def _is_ovhcloud_host(host: str) -> bool:
    """True for an OVHcloud AI Endpoints host (extension ``ovhcloud``).

    OVHcloud serves BOTH a shared OpenAI-compatible gateway and one endpoint
    PER MODEL on the same suffix, so this is a suffix rule. Read from its live,
    unauthenticated Catalog API on 2026-11-26 (33 entries), every endpoint URL
    has the shape ``https://<model>.endpoints.kepler.ai.cloud.ovh.net/...`` —
    e.g. ``bge-multilingual-gemma2.endpoints.kepler.ai.cloud.ovh.net``, which is
    the model this catalog arms at 2027-01-21 — alongside the gateway host
    ``oai.endpoints.kepler.ai.cloud.ovh.net``. One suffix covers both, where an
    exact list would need a new entry per model.

    The suffix is deliberately the full ``.endpoints.kepler.ai.cloud.ovh.net``
    and never ``.ovh.net`` or ``.cloud.ovh.net``: OVHcloud is a general-purpose
    cloud and those would capture every unrelated OVH service a customer runs.

    ⚠️ Known gap, not fixable with a host rule: OVHcloud documents a model
    "DSL" that goes in the OpenAI ``model`` field instead of a model name
    (``mistral@latest``, ``gpt-oss@cheapest``, ``qwen@latest?input_cost<0.5``).
    Those strings can never match a catalog id — the same class of problem as
    the ``fallback:``/``chain:`` composites.
    """
    return host.endswith(".endpoints.kepler.ai.cloud.ovh.net")


def _is_watsonx_host(host: str) -> bool:
    """Match regional watsonx.ai SaaS hosts such as us-south.ml.cloud.ibm.com.

    The leading dot excludes the bare domain. Custom deployments and other
    host families cannot be identified by this suffix.
    """
    return host.endswith(".ml.cloud.ibm.com")


def _is_tencent_cloudbase_host(host: str) -> bool:
    """True for a Tencent CloudBase AI host (open-enum value ``tencent``).

    Added 2026-12-04 alongside the catalog's ``tencent`` platform. CloudBase
    gives every environment its OWN subdomain, so this must be a suffix rule
    and cannot be an entry in ``_OPENAI_COMPATIBLE_HOSTS``. Verbatim from its
    OpenAI-compatibility page, ``docs.cloudbase.net/ai/model/openai-sdk-access``:
    the base URL is ``https://<ENV_ID>.api.tcloudbasegateway.com/v1/ai/<PROVIDER>``
    — the env id is the leftmost label and is customer-specific, and the path
    carries a further per-vendor segment, neither of which this predicate reads.

    The leading dot is load-bearing: a bare ``api.tcloudbasegateway.com`` is the
    gateway's own apex and not an inference endpoint, and matching it would
    claim traffic this platform's lifecycle says nothing about.

    Why it is worth a rule rather than left as ``openai``: CloudBase publishes
    firm, currently-FUTURE retirement dates on chat models — seven literals fire
    in the catalog today, the nearest (``hy4-preview``) three days after this was
    written — and it rehosts other vendors' models under BARE lowercase ids that
    other platforms also serve (``kimi-k2.6``, ``glm-5.1``, ``step-5-preview``,
    ``qwen3.5-plus``). Those are exactly the literals whose platform a trace
    cannot express while this host reads as plain ``openai``.

    ``tencent`` is an open-enum extension: the OTel ``gen_ai.provider.name``
    registry read on 2026-12-04 has 17 members and none of them is Tencent's.
    """
    return host.endswith(".api.tcloudbasegateway.com")


_HOST_RULES: tuple[tuple[Callable[[str], bool], str], ...] = (
    (_is_azure_host, "azure.ai.openai"),
    (is_bedrock_host, "aws.bedrock"),
    (is_vertex_host, "gcp.vertex_ai"),
    (_is_databricks_host, "databricks"),
    (is_snowflake_host, "snowflake"),
    (_is_alibaba_model_studio_host, "alibaba"),
    (_is_ovhcloud_host, "ovhcloud"),
    (_is_watsonx_host, "ibm.watsonx.ai"),
    (_is_tencent_cloudbase_host, "tencent"),
    # One (predicate, provider) entry per fixed vendor host —
    # detect_provider_from_resource returns the first matching rule's value.
    *(
        ((lambda h, _host=vendor_host: h == _host), provider)
        for vendor_host, provider in _OPENAI_COMPATIBLE_HOSTS.items()
    ),
)


def _detect_provider(instance: Any) -> str:
    """Best-knowledge ``gen_ai.provider.name`` for one create call.

    See ``struct_sdk._genai_content.detect_provider_from_resource`` — Azure's
    client flavors reuse the exact same resource classes as the first-party
    client, so the platform is read per call from the resource's bound
    client. Falls back to ``"openai"``.
    """
    return detect_provider_from_resource(
        instance,
        _CLASS_NAME_RULES,
        _HOST_RULES,
        "openai",
    )


def _patch_targets() -> tuple[tuple[Any, str, bool, _Api], ...]:
    """Unique supported ``(class, method, is_async, api)`` bindings."""
    from openai.resources.chat.completions import AsyncCompletions, Completions
    from openai.resources.responses import AsyncResponses, Responses

    targets: list[tuple[Any, str, bool, _Api]] = [
        (Responses, "create", False, _RESPONSES),
        (AsyncResponses, "create", True, _RESPONSES),
        (Completions, "create", False, _CHAT),
        (AsyncCompletions, "create", True, _CHAT),
    ]
    chat_classes: list[tuple[Any, bool]] = [(Completions, False), (AsyncCompletions, True)]
    try:
        # Older releases implement parse only on dedicated beta resources.
        # Newer releases alias beta.chat.completions to the stable resource.
        from openai.resources.beta.chat import completions as beta_completions
    except ImportError:
        beta_completions = None
    if beta_completions is not None:
        chat_classes.extend([
            (beta_completions.Completions, False),
            (beta_completions.AsyncCompletions, True),
        ])

    for cls, is_async in dict.fromkeys(chat_classes):
        if "parse" in vars(cls):
            targets.append((cls, "parse", is_async, _CHAT))
    try:
        from openai._base_client import AsyncAPIClient, SyncAPIClient
    except ImportError:
        pass
    else:
        targets.extend([(SyncAPIClient, "post", False, _CHAT), (AsyncAPIClient, "post", True, _CHAT)])
    return tuple(targets)


def patch(sdk: StructSDK) -> None:
    """Patch the OpenAI Responses and Chat Completions classes. Raises
    ImportError if openai is not installed."""
    import openai

    targets = _patch_targets()
    if getattr(openai, "__struct_patched", False):
        return

    tracer = sdk.get_tracer("struct-sdk-openai")
    otel_logger = sdk.get_logger("struct-sdk-openai") if sdk.emit_events else None

    for cls, name, is_async, api in targets:
        method = getattr(cls, name)
        if getattr(method, "__struct_wrapped__", False):
            continue
        if name == "post":
            wrapper = _wrap_post(method, tracer, sdk, otel_logger, is_async=is_async)
        else:
            wrapper = _wrap_create(
                method, tracer, sdk, otel_logger, is_async=is_async, api=api, is_parse=name == "parse",
            )
        setattr(cls, name, wrapper)

    openai.__struct_patched = True  # type: ignore[attr-defined]  # ty: ignore[missing-attribute]


def unpatch() -> None:
    """Remove patches. Restores original methods."""
    try:
        import openai
    except ImportError:
        return

    if not getattr(openai, "__struct_patched", False):
        return

    for cls, name, _is_async, _api in _patch_targets():
        method = getattr(cls, name)
        if getattr(method, "__struct_wrapped__", False):
            setattr(cls, name, method.__struct_original__)

    openai.__struct_patched = False  # type: ignore[attr-defined]  # ty: ignore[missing-attribute]


# ---------------------------------------------------------------------------
# create — sync/async via generator
# ---------------------------------------------------------------------------

def _create_common(
    f: Any, args: tuple, kwargs: dict, tracer: trace.Tracer, sdk: StructSDK,
    otel_logger: Any = None, api: Optional["_Api"] = None, *, is_parse: bool = False,
    owners: tuple[str, ...] = _FRAMEWORK_SCOPES,
) -> Generator:
    """Shared pre/post logic for ``create`` and Chat Completions ``parse``.

    Telemetry side-effects (pre-call attribute setup, post-call attribute
    extraction, error-path attribute writes) are wrapped in ``_safe`` so a
    failure inside instrumentation can never replace the user's response or
    mask the user's API exception.

    Four paths:

    1. **Suppressed** — when ``is_genai_suppressed()`` is True, a framework
       layer (e.g. the LangChain callback handler) already owns a ``chat
       <model>`` span for this call. Run the original call to completion and
       emit NO span — avoiding duplicate chat spans. A suppressed stream is
       returned unwrapped.

    2. **Direct non-streaming result** — create our own span and set the full
       attribute set; the span ends when ``create()`` or ``parse()`` returns.

    3. **Streaming** (``stream=True``) — the same request telemetry, but the
       span is handed, still open, to a stream wrapper that ends it exactly
       once (see ``_hand_off_stream``).

    4. **Deferred structured parsing** — a raw or lazy-body response keeps
       the span open until the caller parses, closes, or releases it. Caller
       parsing records the result or error and ends the span exactly once.
    """
    from struct_sdk.core import _safe, is_genai_suppressed

    api = api if api is not None else _RESPONSES
    model = kwargs.get("model")
    # Unset arguments can arrive as the client's ``omit``/``NOT_GIVEN``
    # sentinels (the OpenAI Agents SDK passes them); they are not values.
    if not isinstance(model, str) or not model:
        model = "unknown"
    # args[0] is the bound resource (class-level patch); absent when tests
    # drive the wrapper as a bare callable. An unbound
    # ``Responses.create(self=resource, ...)`` passes it as a keyword.
    resource = args[0] if args else kwargs.get("self")
    provider = _detect_provider(resource)
    # CLASS RULE: detection => propagation, on EVERY path — including the
    # suppressed one. propagate_provider_to_parent is exception-proof and
    # write-once.
    propagate_provider_to_parent(provider)

    if is_genai_suppressed() or framework_owns_current_span(scopes=owners):
        # No span of our own. A framework span that owns this call but could
        # not see the request (the OpenAI Agents processor's Responses spans)
        # gets the requested model from here.
        _safe(lambda: _record_model_on_owner(model), site=f"{api.site}.owner_model")
        result = yield f, args, kwargs
        if native_usage_wanted():
            _safe(lambda: report_native_usage(_native_usage(result, provider)), site="openai.native_usage")
        return result  # noqa: B901

    streaming = bool(kwargs.get("stream"))
    # guarded_client_span, not start_as_current_span: use_span's exit runs
    # span.end() (=> every customer SpanProcessor.on_end) and its own
    # record_exception unguarded on the gen.send/gen.throw host path. The
    # span is ambient only for the duration of the create() call itself.
    deferred = False
    with guarded_client_span(
        tracer, f"chat {model}", end_on_success=not streaming, keep_open=lambda: deferred,
    ) as span:
        def set_pre_call_attrs() -> None:
            _set_common_request_attrs(span, kwargs, model, provider)
            if streaming:
                span.set_attribute("gen_ai.request.stream", True)
            api.set_request_attrs(span, sdk, kwargs, otel_logger, provider)

        _safe(set_pre_call_attrs, site=f"{api.site}.pre_call_attrs")
        started = time.monotonic()

        try:
            result = yield f, args, kwargs
        except Exception as e:
            # Snapshot ``e`` outside the lambdas — ``except X as e`` unbinds
            # ``e`` at end-of-block. These satellites run inside ``gen.throw``
            # on the HOST error path, and two of them stringify the host's
            # exception (``str(exc)``; ``record_exception`` formats it
            # internally) — a hostile ``__str__`` raising a BASE exception
            # would escape ``_safe`` (Exception-only) and REPLACE the original
            # exception we're re-raising. ``record_span_error`` contains each
            # step, and keeps the text off spans outside span-content modes.
            exc = e
            record_span_error(span, exc, sdk, api.site)
            raise
        if is_parse and not streaming:
            def inspect_response() -> None:
                nonlocal deferred
                deferred = _is_raw_response(result)

            _contain(inspect_response, site=f"{api.site}.raw_type")
        if not streaming and not deferred:
            _safe(lambda: api.set_response_attrs(span, sdk, result, otel_logger, provider),
                  site=f"{api.site}.set_response_attrs")

            def set_status() -> None:
                failure = _response_failure(result) if api is _RESPONSES else None
                if failure is not None:
                    err_type, err_msg = failure
                    span.set_attribute("error.type", err_type)
                    span.set_status(StatusCode.ERROR, span_error_description(sdk, err_msg, err_type))
                else:
                    span.set_status(StatusCode.OK)

            _safe(set_status, site=f"{api.site}.set_ok_status")
            return result  # noqa: B901
    # Streaming or deferred parsing succeeded: the span is still open and no
    # longer ambient. Everything from here runs on the host's success path.
    return _hand_off_stream(
        span, result, sdk, otel_logger, provider, api, started, deferred_parse=deferred,
    )  # noqa: B901


def _is_number(value: Any) -> bool:
    return isinstance(value, (int, float)) and not isinstance(value, bool)


def _record_model_on_owner(model: str) -> None:
    """Write the requested model on the current ``chat`` span when its owner
    left it unset. Only spans created by Struct's Agents processor are eligible;
    the host's spans and other integrations retain their own naming policy."""
    if model == "unknown":
        return
    span = trace.get_current_span()
    scope = getattr(span, "instrumentation_scope", None)
    if getattr(scope, "name", None) != "struct-sdk-openai-agents":
        return
    attributes = getattr(span, "attributes", None)
    if not span.is_recording() or not attributes:
        return
    if attributes.get("gen_ai.operation.name") != "chat" or attributes.get("gen_ai.request.model"):
        return
    span.set_attribute("gen_ai.request.model", model)
    span.update_name(f"chat {model}")


def _wrap_create(
    original: Any, tracer: trace.Tracer, sdk: StructSDK, otel_logger: Any, is_async: bool,
    api: Optional["_Api"] = None, *, is_parse: bool = False,
) -> Any:
    # All host-boundary mechanics (prime / error-forward / complete, each
    # BaseException-contained) live in the shared drivers — the choke point.
    # This wrapper only binds the provider's telemetry generator.
    api = api if api is not None else _RESPONSES
    if is_async:
        @functools.wraps(original)
        async def wrapper(*args: Any, **kwargs: Any) -> Any:
            return await drive_instrumented_call_async(
                lambda: _create_common(original, args, kwargs, tracer, sdk, otel_logger, api, is_parse=is_parse),
                original, args, kwargs,
                site=f"{api.site}.async",
            )
    else:
        @functools.wraps(original)
        def wrapper(*args: Any, **kwargs: Any) -> Any:
            return drive_instrumented_call(
                lambda: _create_common(original, args, kwargs, tracer, sdk, otel_logger, api, is_parse=is_parse),
                original, args, kwargs,
                site=f"{api.site}.sync",
            )

    wrapper.__struct_wrapped__ = True  # type: ignore[attr-defined]  # ty: ignore[invalid-assignment]
    wrapper.__struct_original__ = original  # type: ignore[attr-defined]  # ty: ignore[invalid-assignment]
    return wrapper


# ---------------------------------------------------------------------------
# post — the chat completions LiteLLM sends without create()
# ---------------------------------------------------------------------------

# Google ADK and Strands Agents record the model calls they make through LiteLLM, on the
# app's global OpenTelemetry provider: Struct receives those spans only in full-app mode.
_FULL_APP_OWNERS = (*_FRAMEWORK_SCOPES, ADK_SCOPE, "strands.telemetry.tracer")


def _wrap_post(
    original: Any, tracer: trace.Tracer, sdk: StructSDK, otel_logger: Any, *, is_async: bool,
) -> Any:
    """Trace LiteLLM's chat completions; hand every other request to ``original``.

    Every request the client makes goes through ``post()``: the one inside a
    ``create()`` call, traced there, and any an app posts itself, which is not
    traced. Only the calling module tells LiteLLM's apart from those.
    """
    if is_async:
        @functools.wraps(original)
        async def wrapper(*args: Any, **kwargs: Any) -> Any:
            if not _is_litellm_chat(args, kwargs):
                return await original(*args, **kwargs)
            return await drive_instrumented_call_async(
                lambda: _post_common(original, args, kwargs, tracer, sdk, otel_logger),
                original, args, kwargs,
                site="openai.chat.post.async",
            )
    else:
        @functools.wraps(original)
        def wrapper(*args: Any, **kwargs: Any) -> Any:
            if not _is_litellm_chat(args, kwargs):
                return original(*args, **kwargs)
            return drive_instrumented_call(
                lambda: _post_common(original, args, kwargs, tracer, sdk, otel_logger),
                original, args, kwargs,
                site="openai.chat.post.sync",
            )

    wrapper.__struct_wrapped__ = True  # type: ignore[attr-defined]  # ty: ignore[invalid-assignment]
    wrapper.__struct_original__ = original  # type: ignore[attr-defined]  # ty: ignore[invalid-assignment]
    return wrapper


def _is_litellm_chat(args: tuple, kwargs: dict) -> bool:
    """Whether LiteLLM's code called ``_wrap_post``'s wrapper, this function's
    caller, to send a chat completion. The app can refuse access to frames with an
    audit hook: its request then goes out untraced."""
    try:
        wrapper = sys._getframe().f_back
        # A greenlet's first frame has no caller.
        caller = wrapper.f_back if wrapper is not None else None
        module = caller.f_globals.get("__name__") if caller is not None else None
        if not isinstance(module, str) or module.split(".")[0] != "litellm":
            return False
        return (args[1] if len(args) > 1 else kwargs.get("path")) == "/chat/completions"
    except BaseException:  # noqa: BLE001 — the host's request must always go out
        _log_contained("openai.chat.post.caller")
        return False


def _post_common(
    f: Any, args: tuple, kwargs: dict, tracer: trace.Tracer, sdk: StructSDK, otel_logger: Any,
) -> Generator:
    """``client.post("/chat/completions", body=request, ...)`` traced as the
    ``client.chat.completions.create(**request)`` it replaces. LiteLLM asks for
    the raw response and parses it at once, so a non-streaming call is recorded
    then."""
    def send(*_args: Any, **_request: Any) -> Any:
        return f(*args, **kwargs)

    return (yield from _create_common(
        send, (args[0].chat.completions,), kwargs["body"], tracer, sdk, otel_logger, _CHAT, is_parse=True,
        owners=_FULL_APP_OWNERS if sdk._full_app_requested else _FRAMEWORK_SCOPES,
    ))


def _number(value: Any) -> Any:
    """``value`` when it is a real int/float, else None.

    Callers (pydantic-ai, other wrappers) pass openai's ``NOT_GIVEN`` / ``omit``
    sentinels for unset parameters; recording one would make OTel log an
    "Invalid type" WARNING on the host's request path.
    """
    if isinstance(value, (int, float)) and not isinstance(value, bool):
        return value
    return None


def _set_common_request_attrs(span: trace.Span, kwargs: dict, model: Any, provider: str) -> None:
    """Request attributes both OpenAI APIs share."""
    from struct_sdk.core import _current_session_id

    # Required attributes
    span.set_attribute("gen_ai.operation.name", "chat")
    span.set_attribute("gen_ai.provider.name", provider)

    # Conditionally required
    span.set_attribute("gen_ai.request.model", model)
    session_id = _current_session_id.get(None)
    if session_id:
        span.set_attribute("gen_ai.conversation.id", session_id)

    # Recommended request attributes
    temperature = _number(kwargs.get("temperature"))
    if temperature is not None:
        span.set_attribute("gen_ai.request.temperature", temperature)
    top_p = _number(kwargs.get("top_p"))
    if top_p is not None:
        span.set_attribute("gen_ai.request.top_p", top_p)


def _set_responses_request_attrs(
    span: trace.Span, sdk: StructSDK, kwargs: dict, otel_logger: Any, provider: str,
) -> None:
    """Responses API request attributes and input content."""
    # The Responses API names its output cap ``max_output_tokens``; the
    # semconv attribute is ``gen_ai.request.max_tokens`` (same name the
    # Anthropic emitter uses, so downstream queries see one key for both).
    max_tokens = _number(kwargs.get("max_output_tokens"))
    if max_tokens:
        span.set_attribute("gen_ai.request.max_tokens", max_tokens)

    # Message count: ``input`` is either a bare string (one user message) or
    # a list of Responses input items.
    input_items = kwargs.get("input")
    instructions = kwargs.get("instructions")
    if isinstance(input_items, str):
        span.set_attribute("struct.input.message_count", 1)
    elif isinstance(input_items, list):
        span.set_attribute("struct.input.message_count", len(input_items))

    # User-prompt propagation to the parent invoke_agent span (write-once).
    _propagate_user_prompt_to_parent(sdk, input_items)

    # Content: on the span and/or the call's operation.details event.
    if sdk.capture_content:
        if input_items is not None:
            record_content(sdk, span, "gen_ai.input.messages", _to_input_messages(input_items))
        if instructions:
            record_content(sdk, span, "gen_ai.system_instructions", _to_system_instructions(instructions))
        if kwargs.get("tools"):
            record_content(sdk, span, "gen_ai.tool.definitions", safe_json(kwargs["tools"]))


def _chat_output_type(response_format: Any) -> Optional[str]:
    """Name the requested output modality without reading the schema."""
    if isinstance(response_format, dict):
        requested_type = response_format.get("type")
        if requested_type in ("json_schema", "json_object"):
            return "json"
        if requested_type == "text":
            return "text"
    elif isinstance(response_format, type):
        # parse() converts Pydantic models and Pydantic-configured types to a JSON schema.
        from pydantic import BaseModel

        if issubclass(response_format, BaseModel) or hasattr(response_format, "__pydantic_config__"):
            return "json"
    # An omitted response_format (including tool-only parse) is not JSON output.
    return None


def _set_chat_request_attrs(
    span: trace.Span, sdk: StructSDK, kwargs: dict, otel_logger: Any, provider: str,
) -> None:
    """Chat Completions request attributes and input content."""
    output_type = _chat_output_type(kwargs.get("response_format"))
    if output_type is not None:
        span.set_attribute("gen_ai.output.type", output_type)

    for argument, attribute in (("n", "choice.count"), ("seed", "seed")):
        value = kwargs.get(argument)
        if isinstance(value, int) and not isinstance(value, bool) and (argument != "n" or value != 1):
            span.set_attribute(f"gen_ai.request.{attribute}", value)
    service_tier = kwargs.get("service_tier")
    if isinstance(service_tier, str) and service_tier:
        span.set_attribute("gen_ai.request.service_tier", service_tier)

    # ``max_completion_tokens`` replaced ``max_tokens``; compatible providers
    # still take the older name.
    max_tokens = _number(kwargs.get("max_completion_tokens")) or _number(kwargs.get("max_tokens"))
    if max_tokens:
        span.set_attribute("gen_ai.request.max_tokens", max_tokens)

    messages = _sequence(kwargs.get("messages"))
    if messages is not None:
        span.set_attribute("struct.input.message_count", len(messages))
        _propagate_chat_user_prompt_to_parent(sdk, messages)

    # Content: on the span and/or the call's operation.details event.
    # System and developer messages stay in the input messages (chat history).
    if sdk.capture_content:
        if messages is not None:
            record_content(sdk, span, "gen_ai.input.messages", _to_chat_input_messages(messages))
        if kwargs.get("tools"):
            record_content(sdk, span, "gen_ai.tool.definitions", safe_json(kwargs["tools"]))


def _sequence(value: Any) -> Optional[Any]:
    """``value`` when it is a list or tuple, else None.

    The openai client types ``messages`` / ``content`` / ``tool_calls`` as
    ``Iterable``: a caller may pass a one-shot iterator, which the SDK must
    never consume before the client sends it.
    """
    return value if isinstance(value, (list, tuple)) else None


# ---------------------------------------------------------------------------
# Streaming — the span is handed to a stream wrapper that ends it exactly once
# ---------------------------------------------------------------------------

def _is_raw_response(response: Any) -> bool:
    from openai._legacy_response import LegacyAPIResponse
    from openai._response import APIResponse, AsyncAPIResponse

    return isinstance(response, (LegacyAPIResponse, APIResponse, AsyncAPIResponse))


def _hand_off_stream(
    span: Any, result: Any, sdk: StructSDK, otel_logger: Any, provider: str,
    api: "_Api", started: float, *, deferred_parse: bool = False,
) -> Any:
    """Return ``result`` wrapped so its still-open ``chat`` span ends exactly once.

    Real ``openai.Stream`` / ``openai.AsyncStream`` objects are wrapped, and so
    is the raw response LiteLLM asks for, or ``with_raw_response`` or
    ``with_streaming_response.create(stream=True)`` returns: its span follows
    the stream ``parse()`` returns.
    Anything else passes through unchanged and the span ends now. This runs on
    the host's success path, so every step is BaseException-contained: a
    wrapping fault returns the caller's stream unwrapped and still ends the span.
    """
    if span is None:
        return result
    traced: Any = None

    def wrap() -> None:
        nonlocal traced
        import openai

        from struct_sdk.core import _ambient_pending_tool_calls

        # The stream or deferred parse may end in another context (a nested agent, a foreign
        # asyncio task, the GC). Its tool-call ids and session belong to the
        # scope that made the call, so the finish runs in a snapshot of THIS
        # context. The snapshot shares the scope's tool-call queue only if
        # the queue exists before it is taken — the non-stream path creates
        # a transient one lazily for calls outside any agent scope.
        _ambient_pending_tool_calls()
        accumulator = _DeferredCompletion() if deferred_parse else api.new_accumulator(sdk)
        recorder = _StreamRecorder(
            span, sdk, otel_logger, provider, accumulator, started,
            contextvars.copy_context(),
        )
        if isinstance(result, openai.AsyncStream):
            traced = _TracedAsyncStream(result, recorder)
        elif isinstance(result, openai.Stream):
            traced = _TracedStream(result, recorder)
        else:
            from openai._legacy_response import LegacyAPIResponse
            from openai._response import APIResponse, AsyncAPIResponse

            if isinstance(result, LegacyAPIResponse):
                traced = _TracedRawResponse(result, recorder)
            elif isinstance(result, APIResponse):
                traced = _TracedAPIResponse(result, recorder)
            elif isinstance(result, AsyncAPIResponse):
                traced = _TracedAsyncAPIResponse(result, recorder)

    _contain(wrap, site=f"{api.site}.wrap_stream")
    if traced is not None:
        return traced
    _contain(lambda: span.set_status(StatusCode.OK), site=f"{api.site}.unwrapped_stream_status")
    _contain(span.end, site=f"{api.site}.unwrapped_stream_end")
    return result


class _DeferredCompletion:
    """A non-streaming completion that the caller has not parsed yet."""

    response: Any = None

    def record(
        self, span: trace.Span, sdk: StructSDK, otel_logger: Any, provider: str,
        *, completed: bool,
    ) -> None:
        response, self.response = self.response, None
        if completed and response is not None:
            _set_chat_response_attrs(span, sdk, response, otel_logger, provider)


class _StreamRecorder:
    """Owns one streaming ``chat`` span from hand-off to its single end.

    Shared by the sync and async stream proxies. ``observe`` and ``finish``
    run on the host's iteration path, so both are BaseException-contained.
    ``finish`` is idempotent — the first call wins — which is what makes
    every end path (exhaustion, close, ``with`` exit, error, release) end
    the span exactly once. Nothing here attaches or detaches the ambient
    context, so a finish on another asyncio task (or the GC) is as clean as
    one on the task that created the stream; the output is recorded inside
    ``context``, the snapshot taken when ``create()`` returned, which is then
    released.
    """

    __slots__ = (
        "span", "sdk", "otel_logger", "provider", "accumulator", "started",
        "context", "observing", "first_chunk_seen", "ended", "holders",
    )

    def __init__(
        self, span: Any, sdk: StructSDK, otel_logger: Any, provider: str,
        accumulator: Any, started: float, context: contextvars.Context,
    ) -> None:
        self.span = span
        self.sdk = sdk
        self.otel_logger = otel_logger
        self.provider = provider
        self.accumulator = accumulator
        self.started = started
        self.context = context
        self.observing = True
        self.first_chunk_seen = False
        self.ended = False
        # Stream proxies sharing this span (a raw response can parse to more
        # than one); garbage collection ends it only with the last of them.
        self.holders = 0

    def release(self) -> None:
        """One holding proxy was garbage-collected unclosed."""
        self.holders -= 1
        if self.holders <= 0:
            self.finish()

    def observe(self, chunk: Any) -> None:
        if not self.observing:
            return
        # Re-armed only when observation succeeds: one faulty chunk read stops
        # recording for the rest of the stream rather than faulting per chunk.
        self.observing = False

        def body() -> None:
            if not self.first_chunk_seen:
                self.first_chunk_seen = True
                self.span.set_attribute(
                    "gen_ai.response.time_to_first_chunk", time.monotonic() - self.started,
                )
            self.accumulator.add(chunk)
            self.observing = not self.ended

        _contain(body, site="openai.stream.observe")

    def finish(self, exc: Optional[BaseException] = None, *, completed: bool = False) -> None:
        if self.ended:
            return
        self.ended = True
        self.observing = False
        if isinstance(exc, GeneratorExit):
            # The caller closed a generator around the stream — an early
            # exit, not a failure of the call.
            exc = None
        span = self.span

        def record_output() -> None:
            self.accumulator.record(
                span, self.sdk, self.otel_logger, self.provider, completed=completed,
            )

        def record_status() -> None:
            if exc is None:
                failure = getattr(self.accumulator, "failure", None)
                if failure is not None:
                    err_type, err_msg = failure
                    span.set_attribute("error.type", err_type)
                    span.set_status(StatusCode.ERROR, span_error_description(self.sdk, err_msg, err_type))
                    return
                span.set_status(StatusCode.OK)
                return
            if isinstance(exc, Exception):
                record_span_error(span, exc, self.sdk, "openai.stream.status")
            else:
                span.set_attribute("error.type", type(exc).__name__)
                # CancelledError / KeyboardInterrupt: type name only.
                span.set_status(StatusCode.ERROR, type(exc).__name__)

        def record_in_context() -> None:
            try:
                self.context.run(record_output)
            finally:
                # A finished stream may stay referenced for long; the snapshot
                # must not pin every request-local ContextVar value with it.
                self.context = contextvars.Context()

        # Output content first: the operation.details record is written from
        # what the span holds when it ends.
        _contain(record_in_context, site="openai.stream.record_output")
        _contain(record_status, site="openai.stream.record_status")
        _contain(span.end, site="openai.stream.end")


class _TracedStream(wrapt.ObjectProxy):  # type: ignore[misc]
    """``openai.Stream`` proxy whose ``chat`` span ends exactly once.

    The proxy preserves ``isinstance(stream, openai.Stream)`` and forwards
    attributes to the stream. ``__iter__`` returns the proxy. On first use,
    ``__next__`` takes the stream's iterator and reuses it on later calls.
    A ``Stream`` subclass (``parse(to=...)``) keeps its
    iteration, and every loop over the stream reads on from the same place,
    as with ``openai.Stream``: LiteLLM starts a new loop per chunk, and a
    caller may stop one loop and read on in another. A stopped
    loop is therefore not the end of the stream: a ``break`` ends the span
    when it releases the stream (at once when the loop held the only
    reference), else ``close()``, ``with`` exit or garbage collection does.
    """

    def __init__(self, wrapped: Any, recorder: _StreamRecorder) -> None:
        super().__init__(wrapped)
        self._self_recorder = recorder
        self._self_iterator: Any = None
        recorder.holders += 1

    def __iter__(self) -> Any:
        return self

    def __next__(self) -> Any:
        try:
            if self._self_iterator is None:
                self._self_iterator = iter(self.__wrapped__)
            chunk = next(self._self_iterator)
        except StopIteration:
            self._self_recorder.finish(completed=True)
            raise
        except BaseException as exc:
            self._self_recorder.finish(exc)
            raise
        self._self_recorder.observe(chunk)
        return chunk

    def __enter__(self) -> Any:
        # The caller's ``with ... as s`` must bind the proxy, not the stream.
        self.__wrapped__.__enter__()
        return self

    def __exit__(self, exc_type: Any, exc_value: Any, traceback: Any) -> Any:
        exc, tb = exc_value, traceback
        teardown_exc: Optional[BaseException] = None
        try:
            return self.__wrapped__.__exit__(exc_type, exc, tb)
        except BaseException as err:
            teardown_exc = err
            raise
        finally:
            self._self_recorder.finish(exc if exc is not None else teardown_exc)

    def close(self, *args: Any, **kwargs: Any) -> Any:
        teardown_exc: Optional[BaseException] = None
        try:
            return self.__wrapped__.close(*args, **kwargs)
        except BaseException as err:
            teardown_exc = err
            raise
        finally:
            self._self_recorder.finish(teardown_exc)

    def __del__(self) -> None:
        # A stream nobody closed or exhausted. May run during interpreter
        # shutdown, when module globals are already gone.
        try:
            self._self_recorder.release()
        except BaseException:  # noqa: BLE001 — never raise from a finalizer
            pass


class _TracedAsyncStream(wrapt.ObjectProxy):  # type: ignore[misc]
    """``openai.AsyncStream`` twin of ``_TracedStream``.

    ``__aiter__`` returns the proxy and ``__anext__`` advances the stream's
    own ``__aiter__()``, taken once, so a new ``async for`` per chunk
    (LiteLLM's ``CustomStreamWrapper.__anext__``) reads on where the last
    loop stopped. An async-generator ``__aiter__`` would hand each loop a
    generator that asyncio closes once dropped, ending the span at the first
    chunk. Cancellation reaches ``__anext__`` on whichever task awaits it.
    """

    def __init__(self, wrapped: Any, recorder: _StreamRecorder) -> None:
        super().__init__(wrapped)
        self._self_recorder = recorder
        self._self_iterator: Any = None
        recorder.holders += 1

    def __aiter__(self) -> Any:
        return self

    async def __anext__(self) -> Any:
        try:
            if self._self_iterator is None:
                self._self_iterator = self.__wrapped__.__aiter__()
            chunk = await self._self_iterator.__anext__()
        except StopAsyncIteration:
            self._self_recorder.finish(completed=True)
            raise
        except BaseException as exc:
            self._self_recorder.finish(exc)
            raise
        self._self_recorder.observe(chunk)
        return chunk

    async def __aenter__(self) -> Any:
        await self.__wrapped__.__aenter__()
        return self

    async def __aexit__(self, exc_type: Any, exc_value: Any, traceback: Any) -> Any:
        exc, tb = exc_value, traceback
        teardown_exc: Optional[BaseException] = None
        try:
            return await self.__wrapped__.__aexit__(exc_type, exc, tb)
        except BaseException as err:
            teardown_exc = err
            raise
        finally:
            self._self_recorder.finish(exc if exc is not None else teardown_exc)

    async def close(self, *args: Any, **kwargs: Any) -> Any:
        teardown_exc: Optional[BaseException] = None
        try:
            return await self.__wrapped__.close(*args, **kwargs)
        except BaseException as err:
            teardown_exc = err
            raise
        finally:
            self._self_recorder.finish(teardown_exc)

    async def aclose(self, *args: Any, **kwargs: Any) -> Any:
        # ``AsyncStream.aclose`` calls ``close`` on the stream itself, which
        # would bypass the recorder (``contextlib.aclosing``).
        return await self.close(*args, **kwargs)

    def __del__(self) -> None:
        try:
            self._self_recorder.release()
        except BaseException:  # noqa: BLE001 — never raise from a finalizer
            pass


class _TracedRawResponse(wrapt.ObjectProxy):  # type: ignore[misc]
    """``with_raw_response.create(stream=True)`` result whose span follows the
    stream ``parse()`` returns.

    ``parse()`` hands its ``Stream`` / ``AsyncStream`` to the same recorder as a
    direct stream, so the span ends exactly once on that stream's end paths.
    ``parse(to=...)`` builds a new stream per target type over the same
    response: each distinct one is traced, a repeated parse returns the proxy
    it returned before, and garbage collection ends the span only with the
    last of them. A first parse to another type, or a failing first parse,
    ends the span then; a response never parsed ends it when it is
    garbage-collected.
    """

    def __init__(self, wrapped: Any, recorder: _StreamRecorder) -> None:
        super().__init__(wrapped)
        self._self_recorder = recorder
        self._self_parsed: list[tuple[Any, Any]] = []  # (parsed, returned) per distinct parse

    def parse(self, *args: Any, **kwargs: Any) -> Any:
        try:
            parsed = self.__wrapped__.parse(*args, **kwargs)
        except BaseException as exc:
            _raw_parse_failed(self, exc)
            raise
        return _raw_parse_result(self, parsed)

    def __del__(self) -> None:
        if not self._self_parsed:
            try:
                self._self_recorder.finish()
            except BaseException:  # noqa: BLE001 — never raise from a finalizer
                pass


def _raw_parse_failed(raw: Any, exc: BaseException) -> None:
    if not raw._self_parsed:
        raw._self_recorder.finish(exc)


def _raw_parse_result(raw: Any, parsed: Any) -> Any:
    """What a raw response proxy's ``parse()`` returns for ``parsed``."""
    recorder = raw._self_recorder
    if isinstance(recorder.accumulator, _DeferredCompletion):
        if not recorder.ended:
            recorder.accumulator.response = parsed
            recorder.finish(completed=True)
        return parsed
    for seen, returned in raw._self_parsed:
        if parsed is seen:
            return returned
    traced: Any = None

    def wrap() -> None:
        nonlocal traced
        import openai

        if isinstance(parsed, openai.AsyncStream):
            traced = _TracedAsyncStream(parsed, recorder)
        elif isinstance(parsed, openai.Stream):
            traced = _TracedStream(parsed, recorder)

    _contain(wrap, site="openai.raw_stream.wrap")
    if traced is None and not raw._self_parsed:
        recorder.finish(completed=True)
    returned = traced if traced is not None else parsed
    raw._self_parsed.append((parsed, returned))
    return returned


class _TracedAPIResponse(_TracedRawResponse):
    """``with_streaming_response.create(stream=True)``'s ``APIResponse``.

    Its context manager's exit calls ``close()``, which closes the HTTP
    response directly rather than through a parsed stream, so ``close()``
    ends the span too (first end wins, as everywhere).
    """

    def close(self, *args: Any, **kwargs: Any) -> Any:
        teardown_exc: Optional[BaseException] = None
        try:
            return self.__wrapped__.close(*args, **kwargs)
        except BaseException as err:
            teardown_exc = err
            raise
        finally:
            self._self_recorder.finish(teardown_exc)


class _TracedAsyncAPIResponse(_TracedRawResponse):
    """The ``AsyncAPIResponse`` twin of ``_TracedAPIResponse``: ``parse()`` and
    ``close()`` are awaited."""

    async def parse(self, *args: Any, **kwargs: Any) -> Any:  # type: ignore[override]
        try:
            parsed = await self.__wrapped__.parse(*args, **kwargs)
        except BaseException as exc:
            _raw_parse_failed(self, exc)
            raise
        return _raw_parse_result(self, parsed)

    async def close(self, *args: Any, **kwargs: Any) -> Any:
        teardown_exc: Optional[BaseException] = None
        try:
            return await self.__wrapped__.close(*args, **kwargs)
        except BaseException as err:
            teardown_exc = err
            raise
        finally:
            self._self_recorder.finish(teardown_exc)


class _CappedText:
    """One streamed text field, buffered only up to the truncation cap.

    The emitted value is truncated to ``_MAX_FIELD_SIZE`` anyway, so keeping
    one character past the cap (enough for the truncation marker to apply)
    bounds memory however long the stream runs.
    """

    __slots__ = ("pieces", "size")

    def __init__(self) -> None:
        self.pieces: list[str] = []
        self.size = 0

    def add(self, piece: Any) -> None:
        room = _MAX_FIELD_SIZE + 1 - self.size
        if room > 0 and isinstance(piece, str) and piece:
            piece = piece[:room]
            self.pieces.append(piece)
            self.size += len(piece)

    def text(self) -> str:
        return "".join(self.pieces)


class _ToolCallBuffer:
    """One streamed tool call. Its ``id`` and ``name`` may arrive split across
    chunks like its arguments, and are concatenated as OpenAI's own stream
    helper does (``openai.lib.streaming._deltas.accumulate_delta``)."""

    __slots__ = ("call_id", "name", "arguments", "is_custom")

    def __init__(self) -> None:
        self.call_id = _CappedText()
        self.name = _CappedText()
        self.arguments = _CappedText()
        self.is_custom = False


class _ChoiceBuffer:
    __slots__ = ("finish_reason", "text", "refusal", "tool_calls", "function_call")

    def __init__(self) -> None:
        self.finish_reason: Optional[str] = None
        self.text = _CappedText()
        self.refusal = _CappedText()
        self.tool_calls: dict[int, _ToolCallBuffer] = {}
        self.function_call: Optional[_ToolCallBuffer] = None


class _ChatStreamAccumulator:
    """Rebuilds a Chat Completions result from its streamed chunks.

    Tool-call ids/names, finish reasons, usage and the response id/model are
    always kept (they are structural); text is kept only when content capture
    is on, and then only up to the truncation cap.
    """

    def __init__(self, sdk: StructSDK) -> None:
        self._capture = sdk.capture_content
        self.response_id: Optional[str] = None
        self.model: Optional[str] = None
        self.usage: Any = None
        self.service_tier: Optional[str] = None
        self.choices: dict[int, _ChoiceBuffer] = {}

    def add(self, chunk: Any) -> None:
        if self.response_id is None:
            self.response_id = _get(chunk, "id") or None
        model = _get(chunk, "model")
        if model:
            self.model = model
        tier = _get(chunk, "service_tier")
        if isinstance(tier, str) and tier:
            self.service_tier = tier
        usage = _get(chunk, "usage")
        if usage is not None:
            # The usage chunk (``stream_options.include_usage``) has no choices.
            self.usage = usage
        for choice in _get(chunk, "choices") or ():
            buffer = self.choices.setdefault(_get(choice, "index", 0) or 0, _ChoiceBuffer())
            finish_reason = _get(choice, "finish_reason")
            if finish_reason:
                buffer.finish_reason = finish_reason
            delta = _get(choice, "delta")
            if delta is None:
                continue
            if self._capture:
                buffer.text.add(_get(delta, "content"))
                buffer.refusal.add(_get(delta, "refusal"))
            for call in _get(delta, "tool_calls") or ():
                call_buffer = buffer.tool_calls.setdefault(
                    _get(call, "index", 0) or 0, _ToolCallBuffer(),
                )
                call_buffer.call_id.add(_get(call, "id"))
                function = _get(call, "function")
                if function is not None:
                    call_buffer.name.add(_get(function, "name"))
                    if self._capture:
                        call_buffer.arguments.add(_get(function, "arguments"))
                    continue
                custom = _get(call, "custom")
                if custom is not None:
                    call_buffer.is_custom = True
                    call_buffer.name.add(_get(custom, "name"))
                    if self._capture:
                        call_buffer.arguments.add(_get(custom, "input"))
            function_call = _get(delta, "function_call")
            if function_call is not None:
                fc_name = _get(function_call, "name")
                fc_args = _get(function_call, "arguments")
                if fc_name or fc_args is not None:
                    if buffer.function_call is None:
                        buffer.function_call = _ToolCallBuffer()
                    buffer.function_call.name.add(fc_name)
                    if self._capture:
                        buffer.function_call.arguments.add(fc_args)

    def buffered_chars(self) -> int:
        """Total buffered text (for the bounded-state tests)."""
        return sum(
            buffer.text.size + buffer.refusal.size
            + sum(call.arguments.size for call in buffer.tool_calls.values())
            + (buffer.function_call.arguments.size if buffer.function_call is not None else 0)
            for buffer in self.choices.values()
        )

    def record(
        self, span: trace.Span, sdk: StructSDK, otel_logger: Any, provider: str,
        *, completed: bool,
    ) -> None:
        choices: list[_ChatChoice] = []
        for index in sorted(self.choices):
            buffer = self.choices[index]
            # Content parts only feed content capture; in ``none`` mode only
            # the structural tool-call (name, id) pairs are kept.
            parts: list[dict[str, Any]] = []
            if self._capture:
                text = buffer.text.text()
                if text:
                    parts.append({"type": "text", "content": text})
                refusal = buffer.refusal.text()
                if refusal:
                    parts.append({"type": "text", "content": refusal})
            tool_calls: list[tuple[str, str]] = []
            for call_index in sorted(buffer.tool_calls):
                call = buffer.tool_calls[call_index]
                name, call_id = call.name.text(), call.call_id.text()
                if self._capture:
                    parts.append(_tool_call_part(
                        name, call_id, call.arguments.text(), parse_json=not call.is_custom,
                    ))
                if name and call_id:
                    tool_calls.append((name, call_id))
            if self._capture and buffer.function_call is not None:
                fc = buffer.function_call
                parts.append(_tool_call_part(fc.name.text(), None, fc.arguments.text()))
            choices.append(_ChatChoice(index, buffer.finish_reason, parts, tool_calls))
        if self.service_tier is not None:
            span.set_attribute("gen_ai.response.service_tier", self.service_tier)
        _record_chat_output(
            span, sdk, otel_logger, provider,
            response_id=self.response_id, model=self.model, usage=self.usage,
            choices=choices, completed=completed,
        )


# Responses stream events that carry the finished ``Response``.
_TERMINAL_RESPONSE_EVENTS = frozenset({"response.completed", "response.incomplete", "response.failed"})


class _ResponsesUsage(NamedTuple):
    input_tokens: int
    output_tokens: int
    reasoning_tokens: int
    cache_read: int
    cache_write: int


class _ResponsesStreamAccumulator:
    """Extracts structural fields and (in content modes) bounded choice parts
    from a Responses stream's terminal event without retaining the ``Response``."""

    def __init__(self, sdk: StructSDK) -> None:
        self._capture = sdk.capture_content
        self.has_terminal = False
        self.response_id: Optional[str] = None
        self.model: Optional[str] = None
        self.usage: Optional[_ResponsesUsage] = None
        self.finish_reason: Optional[str] = None
        self.failure: Optional[tuple[str, str]] = None
        self.tool_calls: list[tuple[str, str]] = []
        self.choice_parts: list[dict[str, Any]] = []
        self._buffered_chars = 0

    def add(self, event: Any) -> None:
        event_type = _get(event, "type")
        if event_type in _TERMINAL_RESPONSE_EVENTS:
            response = _get(event, "response")
            self.has_terminal = True
            self.response_id = _get(response, "id") or self.response_id
            self.model = _get(response, "model") or self.model
            self.usage = _extract_responses_usage(_get(response, "usage"))
            self.finish_reason = _derive_finish_reason(response)
            self.failure = _response_failure(response, event_type=event_type)
            output_items = _get(response, "output")
            self.tool_calls = _extract_pending_tool_calls(output_items)
            if self._capture:
                self.choice_parts, self._buffered_chars = _extract_bounded_choice_parts(output_items)
            else:
                self.choice_parts = []
                self._buffered_chars = 0
        elif event_type == "response.created":
            response = _get(event, "response")
            self.response_id = _get(response, "id")
            self.model = _get(response, "model")

    def buffered_chars(self) -> int:
        return self._buffered_chars

    def record(
        self, span: trace.Span, sdk: StructSDK, otel_logger: Any, provider: str,
        *, completed: bool,
    ) -> None:
        if self.has_terminal:
            if self.usage is not None:
                _set_responses_usage_attrs(span, self.usage)
            if self.model:
                span.set_attribute("gen_ai.response.model", self.model)
            if self.response_id:
                span.set_attribute("gen_ai.response.id", self.response_id)
            if self.finish_reason:
                span.set_attribute("gen_ai.response.finish_reasons", [self.finish_reason])
            _queue_pending_tool_calls(self.tool_calls)
            if sdk.capture_content:
                record_content(
                    sdk, span, "gen_ai.output.messages",
                    _parts_to_output_messages(self.choice_parts, self.finish_reason),
                )
            return
        if self.model:
            span.set_attribute("gen_ai.response.model", self.model)
        if self.response_id:
            span.set_attribute("gen_ai.response.id", self.response_id)
        # Spec: a stream that ended before its final event reports ``error``;
        # no choice is synthesized from an in-progress response.
        span.set_attribute("gen_ai.response.finish_reasons", ["error"])


# ---------------------------------------------------------------------------
# Response attribute extraction — Responses API
# ---------------------------------------------------------------------------

def _extract_responses_usage(usage: Any) -> Optional[_ResponsesUsage]:
    if usage is None:
        return None
    input_tokens = _get(usage, "input_tokens", 0) or 0
    output_tokens = _get(usage, "output_tokens", 0) or 0
    details = _get(usage, "input_tokens_details")
    cache_read = (_get(details, "cached_tokens", 0) or 0) if details is not None else 0
    cache_write = (_get(details, "cache_write_tokens", 0) or 0) if details is not None else 0
    details_out = _get(usage, "output_tokens_details")
    reasoning_tokens = (
        (_get(details_out, "reasoning_tokens", 0) or 0) if details_out is not None else 0
    )
    return _ResponsesUsage(input_tokens, output_tokens, reasoning_tokens, cache_read, cache_write)


def _set_responses_usage_attrs(span: trace.Span, usage: _ResponsesUsage) -> None:
    # OpenAI's ``input_tokens`` already INCLUDES cached tokens
    # (``cached_tokens`` is an inclusive sub-count, matching the semconv
    # token model) — unlike Anthropic, whose ``input_tokens`` excludes
    # them and gets them re-added in struct_sdk.anthropic. Report as-is.
    span.set_attribute("gen_ai.usage.input_tokens", usage.input_tokens)
    span.set_attribute("gen_ai.usage.output_tokens", usage.output_tokens)
    # Reasoning tokens are a SUBSET of ``output_tokens`` (chain-of-thought /
    # extended thinking), not an additional bucket — surfaced here purely
    # for observability, never for cost (``output_tokens`` already prices
    # them at the output rate). ``gen_ai.usage.reasoning.output_tokens`` is
    # the OTel GenAI semconv name; nested style matches ``cache_read`` below.
    if usage.reasoning_tokens:
        span.set_attribute("gen_ai.usage.reasoning.output_tokens", usage.reasoning_tokens)
    if usage.cache_read:
        # Nested-key naming (``cache_read.input_tokens``) matches the
        # Anthropic emitter — Struct's ingest views key on this exact
        # name. Deliberately NOT the incubating flat semconv name
        # ``gen_ai.usage.cache_read_input_tokens``: ingest compatibility
        # beats semconv purity here.
        span.set_attribute("gen_ai.usage.cache_read.input_tokens", usage.cache_read)
    if usage.cache_write:
        # gpt-5.6 family charges for cache writes (1.25x input). Nested-key
        # name matches the Anthropic emitter / Struct ingest views.
        span.set_attribute("gen_ai.usage.cache_creation.input_tokens", usage.cache_write)


def _response_failure(
    response: Any, *, event_type: Optional[str] = None,
) -> Optional[tuple[str, str]]:
    """Return ``(error_type, error_message)`` when a Responses ``Response``
    reports a terminal provider failure, else None."""
    try:
        error = _get(response, "error")
        status = _get(response, "status")
        if error is None and status != "failed" and event_type != "response.failed":
            return None
        code = _get(error, "code") if error is not None else None
        err_type = code if isinstance(code, str) and code else "response_failed"
        message = _get(error, "message") if error is not None else None
        err_msg = message if isinstance(message, str) and message else err_type
        return err_type, err_msg
    except Exception:
        return None


def _extract_bounded_choice_parts(output_items: Any) -> tuple[list[dict[str, Any]], int]:
    """Extract choice parts from ``response.output`` with every text/argument
    field capped via ``_CappedText`` so a terminal ``Response`` object never
    needs to be retained on a stream accumulator."""
    parts: list[dict[str, Any]] = []
    buffered = 0
    for item in (output_items or ()):
        item_type = _get(item, "type")
        if item_type == "message":
            content = _get(item, "content")
            if content is None:
                continue
            if isinstance(content, str):
                buf = _CappedText()
                buf.add(content)
                parts.append({"type": "text", "content": buf.text()})
                buffered += buf.size
                continue
            for entry in content:
                if isinstance(entry, str):
                    buf = _CappedText()
                    buf.add(entry)
                    parts.append({"type": "text", "content": buf.text()})
                    buffered += buf.size
                else:
                    entry_type = _get(entry, "type")
                    if entry_type in ("input_text", "output_text"):
                        buf = _CappedText()
                        buf.add(_get(entry, "text", "") or "")
                        parts.append({"type": "text", "content": buf.text()})
                        buffered += buf.size
                    elif entry_type == "refusal":
                        buf = _CappedText()
                        buf.add(_get(entry, "refusal", "") or "")
                        parts.append({"type": "text", "content": buf.text()})
                        buffered += buf.size
                    else:
                        part = _content_entry_to_part(entry)
                        if part is not None:
                            parts.append(part)
        elif item_type == "function_call":
            raw_args = _get(item, "arguments")
            if isinstance(raw_args, str):
                buf = _CappedText()
                buf.add(raw_args)
                raw_args = buf.text()
                buffered += buf.size
            parts.append(_tool_call_part(_get(item, "name", ""), _get(item, "call_id"), raw_args))
    return parts, buffered


def _native_usage(response: Any, provider: str = "openai") -> dict[str, int]:
    """Usage for a framework that owns the call (a streamed response has none
    here), in either API's names: Responses ``input_tokens`` /
    ``output_tokens`` or Chat Completions ``prompt_tokens`` /
    ``completion_tokens``. Input tokens already include the cached tokens;
    output tokens include reasoning tokens, as on the patch's own span."""
    usage = getattr(response, "usage", None)
    if usage is None:
        return {}
    if getattr(usage, "input_tokens", None) is None and getattr(usage, "prompt_tokens", None) is not None:
        details = getattr(usage, "prompt_tokens_details", None)
        details_out = getattr(usage, "completion_tokens_details", None)
        reasoning = (getattr(details_out, "reasoning_tokens", 0) or 0) if details_out is not None else 0
        output_tokens = getattr(usage, "completion_tokens", 0) or 0
        if provider in _REASONING_OUTSIDE_COMPLETION:
            output_tokens += reasoning
        return {
            "input_tokens": getattr(usage, "prompt_tokens", 0) or 0,
            "output_tokens": output_tokens,
            "cache_read": (getattr(details, "cached_tokens", 0) or 0) if details is not None else 0,
            "cache_creation": 0,
            "reasoning": reasoning,
        }
    details = getattr(usage, "input_tokens_details", None)
    details_out = getattr(usage, "output_tokens_details", None)
    return {
        "input_tokens": getattr(usage, "input_tokens", 0) or 0,
        "output_tokens": getattr(usage, "output_tokens", 0) or 0,
        "cache_read": (getattr(details, "cached_tokens", 0) or 0) if details is not None else 0,
        "cache_creation": (getattr(details, "cache_write_tokens", 0) or 0) if details is not None else 0,
        "reasoning": (getattr(details_out, "reasoning_tokens", 0) or 0) if details_out is not None else 0,
    }


def _set_response_attrs(
    span: trace.Span, sdk: StructSDK, response: Any, otel_logger: Any = None,
    provider: str = "openai",
) -> None:
    usage = _extract_responses_usage(getattr(response, "usage", None))
    if usage is not None:
        _set_responses_usage_attrs(span, usage)

    if getattr(response, "model", None):
        span.set_attribute("gen_ai.response.model", response.model)
    if getattr(response, "id", None):
        span.set_attribute("gen_ai.response.id", response.id)

    finish_reason = _derive_finish_reason(response)
    if finish_reason:
        span.set_attribute("gen_ai.response.finish_reasons", [finish_reason])

    output_items = getattr(response, "output", None)

    # Populate pending tool_call ids for @struct.tool() auto-linkage.
    # Structural (not content) — always runs, like the Anthropic emitter.
    _record_pending_tool_calls(output_items)

    if sdk.capture_content:
        record_content(sdk, span, "gen_ai.output.messages", _to_output_messages(output_items, finish_reason))


def _derive_finish_reason(response: Any) -> Optional[str]:
    """Derive a finish-reason string from a Responses API response.

    Raw provider-derived values (``"completed"``, ``"incomplete:max_output_tokens"``,
    ...), mirroring the Anthropic emitter, which records the raw ``stop_reason``
    (``"end_turn"``, ...) rather than the spec-mapped names.
    """
    incomplete = _get(response, "incomplete_details")
    if incomplete is not None:
        reason = _get(incomplete, "reason", "") or ""
        return f"incomplete:{reason}" if reason else "incomplete"
    return _get(response, "status") or None


def _extract_pending_tool_calls(output_items: Any) -> list[tuple[str, str]]:
    pairs: list[tuple[str, str]] = []
    if not output_items:
        return pairs
    for item in output_items:
        item_type = _get(item, "type")
        name = _get(item, "name", "") or ""
        call_id = _get(item, "call_id", "") or ""
        if item_type == "function_call" and name and call_id:
            pairs.append((name, call_id))
    return pairs


def _record_pending_tool_calls(output_items: Any) -> None:
    """Queue every Responses ``function_call`` ``(name, call_id)`` for
    ``@struct.tool()`` spans.

    Uses ``call_id`` (the id a ``function_call_output`` item must echo), not
    the item's own ``id``, so the linkage matches what tool executors see.
    """
    _queue_pending_tool_calls(_extract_pending_tool_calls(output_items))


_MAX_PENDING_TOOL_CALLS = 256


def _queue_pending_tool_calls(pairs: list[tuple[str, str]]) -> None:
    """Bound implicit linkage; once positions are lost, never guess an ID."""
    from struct_sdk.core import _ambient_pending_tool_calls

    if not pairs:
        return
    _ambient_pending_tool_calls().enqueue(pairs, limit=_MAX_PENDING_TOOL_CALLS)


# ---------------------------------------------------------------------------
# Response attribute extraction — Chat Completions
# ---------------------------------------------------------------------------

class _ChatChoice(NamedTuple):
    """One returned choice, normalized from a ``ChatCompletion`` or from
    streamed chunks."""

    position: int  # the choice's ``index`` (``index`` would shadow tuple.index)
    finish_reason: Optional[str]
    parts: list[dict[str, Any]]
    tool_calls: list[tuple[str, str]]


# Raw Chat Completions finish_reason -> spec FinishReason. ``stop``,
# ``length`` and ``content_filter`` are already spec values.
_CHAT_FINISH_REASON_MAP = {
    "tool_calls": "tool_call",
    "function_call": "tool_call",
}


def _map_chat_finish_reason(raw: Optional[str]) -> str:
    if not raw:
        return "error"
    return _CHAT_FINISH_REASON_MAP.get(raw, raw)


def _set_chat_response_attrs(
    span: trace.Span, sdk: StructSDK, response: Any, otel_logger: Any = None,
    provider: str = "openai",
) -> None:
    service_tier = _get(response, "service_tier")
    if isinstance(service_tier, str) and service_tier:
        span.set_attribute("gen_ai.response.service_tier", service_tier)
    choices: list[_ChatChoice] = []
    for choice in _get(response, "choices") or ():
        parts, tool_calls = _chat_message_output(_get(choice, "message"), sdk.capture_content)
        choices.append(_ChatChoice(
            _get(choice, "index", 0) or 0, _get(choice, "finish_reason"), parts, tool_calls,
        ))
    _record_chat_output(
        span, sdk, otel_logger, provider,
        response_id=_get(response, "id"), model=_get(response, "model"),
        usage=_get(response, "usage"), choices=choices, completed=True,
    )


def _record_chat_output(
    span: trace.Span, sdk: StructSDK, otel_logger: Any, provider: str, *,
    response_id: Optional[str], model: Optional[str], usage: Any,
    choices: list[_ChatChoice], completed: bool,
) -> None:
    """Response telemetry for a Chat Completions result, streamed or not."""
    if usage is not None:
        _set_chat_usage_attrs(span, usage, provider)
    if model:
        span.set_attribute("gen_ai.response.model", model)
    if response_id:
        span.set_attribute("gen_ai.response.id", response_id)

    # Spec: one raw finish reason per generation; a generation whose finish
    # reason never arrived (stream cut before its final chunk) reports
    # ``error`` rather than being omitted.
    finish_reasons = [choice.finish_reason or "error" for choice in choices]
    if not finish_reasons and not completed:
        finish_reasons = ["error"]
    if finish_reasons:
        span.set_attribute("gen_ai.response.finish_reasons", finish_reasons)

    # Structural (not content) — always runs, like the Responses path.
    _queue_pending_tool_calls([pair for choice in choices for pair in choice.tool_calls])

    if not sdk.capture_content:
        return
    # Spec: a cut-short operation records output only for what it produced;
    # never an empty answer.
    if not completed:
        choices = [choice for choice in choices if choice.parts]
    if choices:
        record_content(sdk, span, "gen_ai.output.messages", _to_chat_output_messages(choices))


#: Providers whose ``completion_tokens`` EXCLUDE reasoning tokens. xAI reports
#: them only under ``completion_tokens_details``; OpenAI counts them in both.
_REASONING_OUTSIDE_COMPLETION = frozenset({"x_ai"})


def _set_chat_usage_attrs(span: trace.Span, usage: Any, provider: str) -> None:
    # ``prompt_tokens`` INCLUDES cached tokens (inclusive sub-count, the
    # semconv token model) — report as-is, like the Responses path.
    span.set_attribute("gen_ai.usage.input_tokens", _get(usage, "prompt_tokens", 0) or 0)
    output_tokens = _get(usage, "completion_tokens", 0) or 0
    reasoning_tokens = _get(_get(usage, "completion_tokens_details") or {}, "reasoning_tokens", 0) or 0
    if provider in _REASONING_OUTSIDE_COMPLETION:
        # Output tokens are inclusive of reasoning, as on OpenAI.
        output_tokens += reasoning_tokens
    span.set_attribute("gen_ai.usage.output_tokens", output_tokens)
    if reasoning_tokens:
        span.set_attribute("gen_ai.usage.reasoning.output_tokens", reasoning_tokens)
    cache_read = _get(_get(usage, "prompt_tokens_details") or {}, "cached_tokens", 0) or 0
    if cache_read:
        span.set_attribute("gen_ai.usage.cache_read.input_tokens", cache_read)


def _chat_message_output(
    message: Any, capture: bool,
) -> tuple[list[dict[str, Any]], list[tuple[str, str]]]:
    """Spec parts (only when ``capture``) and ``(name, id)`` tool calls (always:
    they are structural) of one returned chat message."""
    parts: list[dict[str, Any]] = []
    tool_calls: list[tuple[str, str]] = []
    if message is None:
        return parts, tool_calls
    if capture:
        content = _get(message, "content")
        if isinstance(content, str) and content:
            parts.append({"type": "text", "content": content})
        refusal = _get(message, "refusal")
        if isinstance(refusal, str) and refusal:
            parts.append({"type": "text", "content": refusal})
    for call in _get(message, "tool_calls") or ():
        name, call_id, arguments, parse_json = _chat_tool_call_fields(call)
        if capture:
            parts.append(_tool_call_part(name, call_id, arguments, parse_json=parse_json))
        if name and call_id:
            tool_calls.append((name, call_id))
    function_call = _get(message, "function_call")
    if capture and function_call is not None:
        fc_name = _get(function_call, "name")
        fc_args = _get(function_call, "arguments")
        if fc_name or fc_args is not None:
            parts.append(_tool_call_part(fc_name, None, fc_args))
    return parts, tool_calls


def _chat_tool_call_fields(call: Any) -> tuple[Optional[str], Optional[str], Any, bool]:
    """``(name, id, raw arguments/input, parse_json)`` of one chat ``tool_calls`` entry."""
    function = _get(call, "function")
    if function is not None:
        return _get(function, "name"), _get(call, "id"), _get(function, "arguments"), True
    custom = _get(call, "custom")
    if custom is not None:
        return _get(custom, "name"), _get(call, "id"), _get(custom, "input"), False
    return None, _get(call, "id"), None, True


# ---------------------------------------------------------------------------
# Responses-item -> spec parts MAPPER
# ---------------------------------------------------------------------------
#
# Two item flavors flow through here:
#   - ``input`` items are always plain dicts (the persisted Responses context
#     window, verbatim, e.g. ``{"type":"message","role":"user","content":[...]}``).
#   - ``response.output`` items are SDK objects (``ResponseOutputMessage`` etc.);
#     ``_get`` reads either shape uniformly.
# ``instructions``/``tools`` are the plain ``kwargs`` values.


def _get(item: Any, key: str, default: Any = None) -> Any:
    """Read ``key`` from an item that may be a dict or an SDK object."""
    if isinstance(item, dict):
        return item.get(key, default)
    return getattr(item, key, default)


def _parse_image_url(image_url: str) -> dict[str, Any]:
    """Map an image URL (Responses ``input_image.image_url`` or Chat
    ``image_url.url``) to a spec image part.

    A ``data:<mime>;base64,<data>`` URL becomes a truncated ``blob`` part; any
    other URL becomes a ``uri`` part. Never embeds the full base64 payload.
    """
    if isinstance(image_url, str) and image_url.startswith("data:"):
        try:
            header, _, data = image_url.partition(",")
            # header == "data:<mime>;base64"
            mime = header[len("data:"):].split(";", 1)[0] or None
            return {
                "type": "blob",
                "modality": "image",
                "content": data[:256] + "...",
                "mime_type": mime,
            }
        except Exception:  # noqa: BLE001 — malformed data URL falls through to uri
            pass
    return {"type": "uri", "modality": "image", "uri": image_url or ""}


def _content_entry_to_part(entry: Any) -> Optional[dict[str, Any]]:
    """Map ONE entry inside a Responses ``message.content`` list to a spec part.

    ``input_text``/``output_text`` -> text; ``refusal`` -> text; ``input_image``
    -> blob/uri (via ``_parse_image_url``). Unknown entry types map to a bare
    ``{"type": <type>}`` marker (never dropped silently).
    """
    if isinstance(entry, str):
        return {"type": "text", "content": entry}
    entry_type = _get(entry, "type")
    if entry_type in ("input_text", "output_text"):
        return {"type": "text", "content": _get(entry, "text", "") or ""}
    if entry_type == "refusal":
        return {"type": "text", "content": _get(entry, "refusal", "") or ""}
    if entry_type == "input_image":
        return _parse_image_url(_get(entry, "image_url", "") or "")
    if entry_type == "output_image":
        # Rare on output; treat like an image reference when a url is present.
        url = _get(entry, "image_url", "") or ""
        return _parse_image_url(url) if url else {"type": "output_image"}
    return {"type": entry_type or "unknown"}


def _message_content_to_parts(content: Any) -> list[dict[str, Any]]:
    """Map a Responses ``message.content`` (str or list of entries) to parts."""
    if content is None:
        return []
    if isinstance(content, str):
        return [{"type": "text", "content": content}]
    parts: list[dict[str, Any]] = []
    for entry in content:
        part = _content_entry_to_part(entry)
        if part is not None:
            parts.append(part)
    return parts


def _tool_call_part(
    name: Optional[str], call_id: Optional[str], raw_args: Any,
    *, parse_json: bool = True,
) -> dict[str, Any]:
    """A spec ``tool_call`` part. ``arguments`` is a JSON string on the wire
    for function calls (parsed to a dict when we can, matching the Anthropic
    ``tool_call`` shape) and free-form text for custom tool calls."""
    part: dict[str, Any] = {"type": "tool_call", "name": name or ""}
    if call_id:
        part["id"] = call_id
    if raw_args is not None:
        if parse_json and isinstance(raw_args, str):
            try:
                part["arguments"] = json.loads(raw_args) if raw_args else {}
            except (ValueError, TypeError):
                part["arguments"] = raw_args
        else:
            part["arguments"] = raw_args
    return part


def _function_call_parts(item: Any) -> list[dict[str, Any]]:
    """Map a top-level ``function_call`` item to a single ``tool_call`` part."""
    return [_tool_call_part(_get(item, "name", ""), _get(item, "call_id"), _get(item, "arguments"))]


def _input_item_to_message(item: Any) -> Optional[tuple[str, list[dict[str, Any]]]]:
    """Map ONE Responses ``input`` item to an OTel GenAI ``(role, parts)`` message.

    Returns None for items that are no message (``reasoning``, ``compaction`` —
    and ``reasoning.encrypted_content`` is NEVER read/emitted).

    - ``message`` -> its role with content parts.
    - ``function_call`` (top-level) -> ``assistant`` + a tool_call part.
    - ``function_call_output`` (top-level) -> ``tool`` + a ``tool_call_response`` part.
    """
    item_type = _get(item, "type")
    # ``type`` is optional on message items (EasyInputMessageParam: just
    # ``role`` + ``content``), the shape the OpenAI Agents SDK sends.
    if item_type == "message" or (item_type is None and _get(item, "role")):
        role = _get(item, "role", "user") or "user"
        return role, _message_content_to_parts(_get(item, "content"))
    if item_type == "function_call":
        return "assistant", _function_call_parts(item)
    if item_type == "function_call_output":
        part: dict[str, Any] = {"type": "tool_call_response"}
        call_id = _get(item, "call_id")
        if call_id:
            part["id"] = call_id
        part["response"] = _get(item, "output", "")
        return "tool", [part]
    # reasoning / compaction / unknown assistant-side items: no message.
    return None


def _output_item_to_choice_parts(item: Any) -> list[dict[str, Any]]:
    """Map ONE ``response.output`` item to the assistant's choice parts.

    ``message``/``output_text`` -> text parts; ``function_call`` -> tool_call
    part; ``reasoning``/``compaction`` -> skipped (never emit encrypted content).
    """
    item_type = _get(item, "type")
    if item_type == "message":
        return _message_content_to_parts(_get(item, "content"))
    if item_type == "function_call":
        return _function_call_parts(item)
    return []


def _chat_message_to_role_and_parts(message: Any) -> tuple[str, list[dict[str, Any]]]:
    """Map ONE Chat Completions message (``{"role", "content", "tool_calls",
    "tool_call_id"}``, dict or SDK object) to ``(role, parts)``.

    Not used by the Responses patch itself; the OpenAI Agents SDK's Chat
    Completions and LiteLLM models trace their messages in this shape.
    """
    role = _get(message, "role", "user") or "user"
    content = _get(message, "content")
    if role == "tool":
        part: dict[str, Any] = {"type": "tool_call_response"}
        call_id = _get(message, "tool_call_id")
        if call_id:
            part["id"] = call_id
        part["response"] = content
        return "tool", [part]
    parts: list[dict[str, Any]] = []
    if isinstance(content, str):
        if content:
            parts.append({"type": "text", "content": content})
    elif isinstance(content, list):
        for entry in content:
            entry_type = _get(entry, "type")
            if isinstance(entry, str):
                parts.append({"type": "text", "content": entry})
            elif entry_type == "text":
                parts.append({"type": "text", "content": _get(entry, "text", "") or ""})
            elif entry_type == "refusal":
                parts.append({"type": "text", "content": _get(entry, "refusal", "") or ""})
            elif entry_type == "image_url":
                image = _get(entry, "image_url")
                parts.append(_parse_image_url(_get(image, "url", "") if image is not None else ""))
            else:
                parts.append({"type": entry_type or "unknown"})
    # A refusal is the message's top-level ``refusal`` field, not a content
    # entry (content is null then); it is the answer the caller sees.
    refusal = _get(message, "refusal")
    if isinstance(refusal, str) and refusal:
        parts.append({"type": "text", "content": refusal})
    for call in _get(message, "tool_calls") or []:
        function = _get(call, "function")
        tool_call: dict[str, Any] = {
            "type": "tool_call",
            "name": (_get(function, "name", "") if function is not None else "") or "",
        }
        call_id = _get(call, "id")
        if call_id:
            tool_call["id"] = call_id
        raw_args = _get(function, "arguments") if function is not None else None
        if isinstance(raw_args, str):
            try:
                tool_call["arguments"] = json.loads(raw_args) if raw_args else {}
            except (ValueError, TypeError):
                tool_call["arguments"] = raw_args
        elif raw_args is not None:
            tool_call["arguments"] = raw_args
        parts.append(tool_call)
    return role, parts


def _normalize_input(input_items: Any) -> list[Any]:
    """Normalize the ``input`` kwarg to a list of items.

    A bare string ``input`` is one user message; a list passes through; anything
    else yields an empty list (no events).
    """
    if isinstance(input_items, str):
        return [{"type": "message", "role": "user",
                 "content": [{"type": "input_text", "text": input_items}]}]
    if isinstance(input_items, list):
        return input_items
    return []


def _last_user_parts(input_items: Any) -> Optional[list[dict[str, Any]]]:
    """Spec parts of the LAST ``user`` message in ``input`` (for parent propagation)."""
    for item in reversed(_normalize_input(input_items)):
        if _get(item, "type") in ("message", None) and (_get(item, "role") == "user"):
            return _message_content_to_parts(_get(item, "content"))
    return None


def _propagate_user_prompt_to_parent(sdk: StructSDK, input_items: Any) -> None:
    """Stamp the last user message on the parent invoke_agent span (write-once)."""
    if not (sdk.emit_events or sdk.emit_span_content):
        return  # content capture off: the prompt is content too
    try:
        propagate_user_prompt_to_parent(_last_user_parts(input_items))
    except Exception:
        pass  # Never break the application for telemetry


# ---------------------------------------------------------------------------
# Chat-message -> spec parts MAPPER
# ---------------------------------------------------------------------------
#
# Request ``messages`` are usually plain dicts; ``_get`` also reads SDK objects
# (a ``ChatCompletionMessage`` appended back into the history).


def _chat_content_to_parts(content: Any) -> list[dict[str, Any]]:
    """Map a chat message ``content`` (str or list of content parts) to parts.

    ``text`` / ``refusal`` -> text; ``image_url`` -> blob/uri. Unknown part
    types (``input_audio``, ``file``) map to a bare ``{"type": <type>}`` marker.
    """
    if isinstance(content, str):
        return [{"type": "text", "content": content}]
    parts: list[dict[str, Any]] = []
    for entry in _sequence(content) or ():
        if isinstance(entry, str):
            parts.append({"type": "text", "content": entry})
            continue
        entry_type = _get(entry, "type")
        if entry_type == "text":
            parts.append({"type": "text", "content": _get(entry, "text", "") or ""})
        elif entry_type == "refusal":
            parts.append({"type": "text", "content": _get(entry, "refusal", "") or ""})
        elif entry_type == "image_url":
            image = _get(entry, "image_url")
            url = image if isinstance(image, str) else _get(image, "url", "")
            parts.append(_parse_image_url(url or ""))
        else:
            parts.append({"type": entry_type or "unknown"})
    return parts


def _chat_message_to_message(message: Any) -> tuple[str, list[dict[str, Any]]]:
    """Map ONE chat message to an OTel GenAI ``(role, parts)`` message.

    - ``system`` / ``developer`` / ``user`` -> its role with content parts.
    - ``assistant`` -> content parts plus one ``tool_call`` part per ``tool_calls``
      entry (and the legacy ``function_call``).
    - ``tool`` -> a ``tool_call_response`` part echoing ``tool_call_id``.
    """
    role = _get(message, "role", "user") or "user"
    if role == "tool":
        part: dict[str, Any] = {"type": "tool_call_response"}
        call_id = _get(message, "tool_call_id")
        if call_id:
            part["id"] = call_id
        part["response"] = _get(message, "content", "")
        return "tool", [part]
    parts = _chat_content_to_parts(_get(message, "content"))
    if role == "assistant":
        for call in _sequence(_get(message, "tool_calls")) or ():
            name, call_id, arguments, parse_json = _chat_tool_call_fields(call)
            parts.append(_tool_call_part(name, call_id, arguments, parse_json=parse_json))
        function_call = _get(message, "function_call")
        if function_call is not None:
            fc_name = _get(function_call, "name")
            fc_args = _get(function_call, "arguments")
            if fc_name or fc_args is not None:
                parts.append(_tool_call_part(fc_name, None, fc_args))
    return role, parts


def _propagate_chat_user_prompt_to_parent(sdk: StructSDK, messages: Any) -> None:
    """Stamp the last user message on the parent invoke_agent span (write-once)."""
    if not (sdk.emit_events or sdk.emit_span_content):
        return  # content capture off: the prompt is content too
    try:
        for message in reversed(messages):
            if _get(message, "role") == "user":
                propagate_user_prompt_to_parent(_chat_content_to_parts(_get(message, "content")))
                return
    except Exception:
        pass  # Never break the application for telemetry


# ---------------------------------------------------------------------------
# Content conversion — Responses items to OTel GenAI messages
# ---------------------------------------------------------------------------

# Raw Responses status -> spec finish_reason for the choice event.
_FINISH_REASON_MAP = {
    "completed": "stop",
    "incomplete": "length",
    "in_progress": "stop",
    "failed": "error",
    "cancelled": "stop",
}


def _map_choice_finish_reason(raw: Optional[str]) -> str:
    """Map a raw Responses status/derived reason to a spec choice finish reason."""
    if not raw:
        return "stop"
    # ``incomplete:max_output_tokens`` (and any ``incomplete:*``) -> length.
    base = raw.split(":", 1)[0]
    return _FINISH_REASON_MAP.get(base, "stop")


# ---------------------------------------------------------------------------
# Span-content serializers (SPAN_ONLY / SPAN_AND_EVENT)
# ---------------------------------------------------------------------------

def _to_input_messages(input_items: Any) -> str:
    """Serialize the Responses ``input`` to the spec ``gen_ai.input.messages`` form.

    Each mappable item becomes ``{"role": ..., "parts": [...]}``. Items with no
    message event (reasoning/compaction) are skipped.
    """
    try:
        result = []
        for item in _normalize_input(input_items):
            mapped = _input_item_to_message(item)
            if mapped is None:
                continue
            role, parts = mapped
            result.append({"role": role, "parts": parts})
        return truncate_and_serialize(result)
    except Exception:
        return json.dumps([], default=str)


def _to_chat_input_messages(messages: Any) -> str:
    """Serialize chat ``messages`` to the spec ``gen_ai.input.messages`` form.

    System and developer messages stay here: they are part of the chat
    history, which the spec records in ``gen_ai.input.messages``, not in
    ``gen_ai.system_instructions``.
    """
    try:
        result = []
        for message in messages:
            role, parts = _chat_message_to_message(message)
            result.append({"role": role, "parts": parts})
        return truncate_and_serialize(result)
    except Exception:
        return json.dumps([], default=str)


def _to_system_instructions(instructions: Any) -> str:
    """Serialize Responses ``instructions`` to the spec ``system_instructions`` form."""
    try:
        if isinstance(instructions, str):
            return truncate_and_serialize([{"type": "text", "content": instructions}])
        if instructions:
            return truncate_and_serialize([{"type": "text", "content": str(instructions)}])
        return json.dumps([], default=str)
    except Exception:
        return json.dumps([], default=str)


def _to_output_messages(output_items: Any, finish_reason: Optional[str]) -> str:
    """Serialize ``response.output`` to the spec ``gen_ai.output.messages`` form."""
    try:
        parts: list[dict[str, Any]] = []
        for item in (output_items or []):
            parts.extend(_output_item_to_choice_parts(item))
        return _parts_to_output_messages(parts, finish_reason)
    except Exception:
        return json.dumps([], default=str)


def _parts_to_output_messages(parts: list[dict[str, Any]], finish_reason: Optional[str]) -> str:
    """The Responses call's one assistant output message, from its spec parts
    (a stream's parts were capped as its terminal event was read)."""
    try:
        msg: dict[str, Any] = {"role": "assistant", "parts": parts}
        if finish_reason:
            msg["finish_reason"] = _map_choice_finish_reason(finish_reason)
        return truncate_and_serialize([msg])
    except Exception:
        return json.dumps([], default=str)


def _to_chat_output_messages(choices: list[_ChatChoice]) -> str:
    """Serialize chat choices to ``gen_ai.output.messages``: one message per
    choice, in choice-index order, with the spec finish reason."""
    try:
        return truncate_and_serialize([
            {
                "role": "assistant",
                "parts": choice.parts,
                "finish_reason": _map_chat_finish_reason(choice.finish_reason),
            }
            for choice in sorted(choices, key=lambda choice: choice.position)
        ])
    except Exception:
        return json.dumps([], default=str)


# ---------------------------------------------------------------------------
# API bindings — what differs between the Responses and Chat Completions paths
# ---------------------------------------------------------------------------

class _Api(NamedTuple):
    site: str  # _safe/_contain site prefix
    set_request_attrs: Callable[..., None]
    set_response_attrs: Callable[..., None]
    new_accumulator: Callable[[Any], Any]


_RESPONSES = _Api(
    "openai.create", _set_responses_request_attrs, _set_response_attrs, _ResponsesStreamAccumulator,
)
_CHAT = _Api(
    "openai.chat.create", _set_chat_request_attrs, _set_chat_response_attrs, _ChatStreamAccumulator,
)
