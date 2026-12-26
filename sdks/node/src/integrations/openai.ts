import {
  SpanKind,
  context as otelContext,
  trace,
  type Span,
  type Tracer,
} from "@opentelemetry/api";
import type { Logger } from "@opentelemetry/api-logs";

import {
  ensurePendingToolCallsSlot,
  getAgentSpan,
  getSessionId,
  isGenAiSuppressed,
  propagateProviderToParent,
  pushPendingToolCalls,
} from "../context.js";
import type { StructSDK } from "../core.js";
import {
  emitOpenAIChoiceEvent,
  emitOpenAIInputMessageEvents,
} from "../events.js";
import {
  detectProviderFromResource,
  isBedrockHost,
  isSnowflakeHost,
  isVertexHost,
  propagateUserPromptToParent,
  recordSpanError,
  type ProviderClassNameRule,
  type ProviderHostRule,
} from "../genai-content.js";
import { instrumentCall } from "../instrument.js";
import { loadCopies } from "./load.js";
import { createOwnershipSlot } from "./shared-ownership.js";
import { getSharedRegistry } from "./weak-registry.js";
import { GEN_AI, STRUCT } from "../semconv.js";
import {
  deriveFinishReason,
  isTerminalResponse,
  iterFunctionCalls,
  lastUserParts,
  safeJsonForTool,
  toInputMessages,
  toOutputMessages,
  toSystemInstructions,
} from "./openai-content.js";

const STRUCT_WRAPPED = Symbol.for("struct.wrapped");
const STRUCT_ORIGINAL = Symbol.for("struct.original");

interface WrappableMethod {
  [STRUCT_WRAPPED]?: true;
  [STRUCT_ORIGINAL]?: Function;
}

interface PatchContext {
  tracer: Tracer;
  sdk: StructSDK;
  logger: Logger | undefined;
}

const patchSlot = createOwnershipSlot<PatchContext>("openai");

const activePatchCtx = {
  get value(): PatchContext | undefined {
    return patchSlot.get();
  },
  set value(ctx: PatchContext | undefined) {
    patchSlot.set(ctx);
  },
};

interface CreateParams {
  model?: string;
  max_output_tokens?: number;
  temperature?: number;
  top_p?: number;
  input?: unknown;
  instructions?: unknown;
  tools?: unknown[];
  stream?: boolean;
}

interface ResponseUsage {
  input_tokens?: number;
  output_tokens?: number;
  input_tokens_details?: { cached_tokens?: number; cache_write_tokens?: number };
  output_tokens_details?: { reasoning_tokens?: number };
}

interface ResponseObject {
  id?: string;
  model?: string;
  status?: string;
  incomplete_details?: { reason?: string } | null;
  output?: unknown;
  usage?: ResponseUsage;
}

function childParentContext() {
  const agentSpan = getAgentSpan();
  return agentSpan
    ? trace.setSpan(otelContext.active(), agentSpan)
    : otelContext.active();
}

function setActiveContext(sdk: StructSDK): void {
  activePatchCtx.value = {
    tracer: sdk.getTracer("struct-sdk-openai"),
    sdk,
    logger: sdk.emitEvents ? sdk.getLogger("struct-sdk-openai") : undefined,
  };
}

/** Patch one already-loaded `openai` module copy synchronously. */
export function patchCopy(sdk: StructSDK, openaiMod: unknown): boolean {
  const classes = collectResponsesClasses(openaiMod);
  if (classes.length === 0) return false;
  setActiveContext(sdk);
  if ((typeof openaiMod === "object" || typeof openaiMod === "function") && openaiMod !== null) {
    getSharedRegistry<object>("openai").add(openaiMod as object);
  }
  const patchedProtos = getSharedRegistry<Record<string, unknown>>("openai:patchedProtos");
  let wrappedAny = false;
  for (const cls of classes) {
    try {
      patchedProtos.add(cls.prototype);
      wrapMethod(cls.prototype, "create");
      wrappedAny = true;
    } catch {
      /* frozen or non-writable prototype — skip without throwing */
    }
  }
  return wrappedAny;
}

/** Rebind any previously patched `openai` copies or live patched prototypes to a newly initialized SDK without importing. */
export function rebind(sdk: StructSDK): boolean {
  const copies = getSharedRegistry<object>("openai").values();
  const hasLiveProtos = getSharedRegistry<Record<string, unknown>>("openai:patchedProtos").hasAny();
  if (copies.length === 0 && !hasLiveProtos) return false;
  setActiveContext(sdk);
  let patched = hasLiveProtos;
  for (const openaiMod of copies) {
    if (patchCopy(sdk, openaiMod)) patched = true;
  }
  return patched;
}

/**
 * Deactivate active OpenAI instrumentation. When `owner` is supplied (on shutdown),
 * only deactivates if `owner` is still the active SDK so another active SDK is untouched.
 */
export function deactivate(owner?: StructSDK): void {
  if (owner === undefined || activePatchCtx.value?.sdk === owner) {
    activePatchCtx.value = undefined;
  }
}

export async function patch(sdk: StructSDK): Promise<void> {
  // Every copy the app can call: in a CommonJS app, `require("openai")` is a different copy
  // from the one `import()` loads.
  const copies = await loadCopies("openai");
  setActiveContext(sdk);
  for (const openaiMod of copies) {
    patchCopy(sdk, openaiMod);
  }
}

export async function unpatch(): Promise<void> {
  activePatchCtx.value = undefined;
  const patchedProtos = getSharedRegistry<Record<string, unknown>>("openai:patchedProtos");
  for (const proto of patchedProtos.values()) {
    try {
      restoreMethod(proto, "create");
    } catch {
      /* frozen prototype */
    }
  }
  patchedProtos.clear();
}

/**
 * Collect the `Responses` class from the openai module. The default export
 * (`OpenAI`) exposes `OpenAI.Responses` as a static (client.js assigns it in
 * both v5 and v6). Older versions without the Responses API expose no such
 * static → returns []; patch() becomes a graceful no-op.
 */
export function collectResponsesClasses(
  copy: unknown
): Array<{ prototype: Record<string, unknown> }> {
  const classes: Array<{ prototype: Record<string, unknown> }> = [];
  if ((typeof copy !== "object" && typeof copy !== "function") || copy === null) return classes;
  const mod = copy as Record<string, unknown>;
  // An ESM namespace or CommonJS exports object, or a CommonJS `module.exports = OpenAI`.
  const OpenAI = (mod as { default?: unknown }).default ?? mod.OpenAI ?? (typeof copy === "function" ? copy : undefined);
  if (typeof OpenAI === "function") {
    const ctor = OpenAI as { Responses?: Function };
    if (typeof ctor.Responses === "function") {
      classes.push(
        ctor.Responses as unknown as { prototype: Record<string, unknown> }
      );
    }
  }
  return classes;
}

function wrapMethod(proto: Record<string, unknown>, methodName: string): void {
  const original = proto[methodName] as unknown;
  if (typeof original !== "function") return;
  const existing = original as WrappableMethod;
  if (existing[STRUCT_WRAPPED]) return;
  const wrapper = wrapCreate(original as CreateMethod);
  (wrapper as WrappableMethod)[STRUCT_WRAPPED] = true;
  (wrapper as WrappableMethod)[STRUCT_ORIGINAL] = original as Function;
  proto[methodName] = wrapper;
}

function restoreMethod(
  proto: Record<string, unknown>,
  methodName: string
): void {
  const current = proto[methodName] as WrappableMethod | undefined;
  if (current && current[STRUCT_WRAPPED] && current[STRUCT_ORIGINAL]) {
    proto[methodName] = current[STRUCT_ORIGINAL];
  }
}

type CreateMethod = (this: unknown, params: CreateParams, opts?: unknown) => unknown;

// Exact client class names (prototype chain covers subclasses) and official
// Azure endpoint host shapes. Parity: python openai.py.
const CLASS_NAME_RULES: readonly ProviderClassNameRule[] = [
  [new Set(["AzureOpenAI", "BaseAzureOpenAI"]), "azure.ai.openai"],
];

function isAzureHost(host: string): boolean {
  // Precise SERVICE suffixes only, incl. sovereign clouds (Azure Government
  // .us, Azure China .cn) — generic .azure.{com,us,cn} proxies must not
  // match. Parity: python openai.py's nine suffixes.
  return (
    host.endsWith(".openai.azure.com") ||
    host.endsWith(".openai.azure.us") ||
    host.endsWith(".openai.azure.cn") ||
    host.endsWith(".cognitiveservices.azure.com") ||
    host.endsWith(".cognitiveservices.azure.us") ||
    host.endsWith(".cognitiveservices.azure.cn") ||
    host.endsWith(".services.ai.azure.com") ||
    host.endsWith(".services.ai.azure.us") ||
    host.endsWith(".services.ai.azure.cn")
  );
}

// OpenAI-compatible vendor endpoints served through the openai client. Values
// are the OTel gen_ai.provider.name well-known enum (semconv-genai registry):
// note "x_ai" (underscored — the deprecated gen_ai.system enum used "xai").
// Fixed API hosts, so exact-match — a lookalike like "api.x.ai.evil.com" must
// not match.
// Parity: python openai.py's _OPENAI_COMPATIBLE_HOSTS.
//
// ⚠️ CORRECTED 2026-11-29: this comment used to assert the registry uses
// "mistral_ai" (not "mistral"). That is backwards. The attribute moved repos
// (the core-repo registry.yaml path now 404s) and the live file,
// open-telemetry/semantic-conventions-genai model/gen-ai/registry.yaml, lists
// `- id: mistral` / `value: "mistral"` among its 17 gen_ai.provider.name
// values; "mistral_ai" is not among them. The VALUE below is left unchanged on
// purpose — renaming an emitted attribute retires a live GenAiProvider rollup
// series — so only the false claim is fixed. See the longer note in python
// openai.py. The registry also now defines "moonshot_ai" and "ollama".
const OPENAI_COMPATIBLE_HOSTS: ReadonlyMap<string, string> = new Map([
  ["api.x.ai", "x_ai"],
  ["api.groq.com", "groq"],
  ["api.deepseek.com", "deepseek"],
  // Off-registry; see the ⚠️ note above before "fixing" it.
  ["api.mistral.ai", "mistral_ai"],
  // Enum values verified 2026-10-01 against each vendor's own API docs.
  ["api.perplexity.ai", "perplexity"],
  ["api.moonshot.ai", "moonshot_ai"],
  ["api.moonshot.cn", "moonshot_ai"],
  // Cohere's OpenAI-compatible endpoint is api.cohere.ai/compatibility/v1;
  // its docs also use api.cohere.com for the same path.
  ["api.cohere.ai", "cohere"],
  ["api.cohere.com", "cohere"],
  // Open-enum EXTENSIONS (no registry value exists for these platforms), each
  // host read off the vendor's own docs on 2026-11-16:
  //   Baseten, verbatim: "Set the OpenAI client's base URL to
  //   https://inference.baseten.co/v1". (Dedicated deployments use
  //   model-<id>.api.baseten.co, whose label is customer-chosen — deliberately
  //   NOT matched, since it carries no platform meaning.)
  ["inference.baseten.co", "baseten"],
  //   Vercel AI Gateway, verbatim: "The Chat Completions API is available at
  //   the following base URL: https://ai-gateway.vercel.sh/v1".
  ["ai-gateway.vercel.sh", "vercel"],
  // ---- added 2026-11-17, row-for-row with python openai.py ---------------
  // REGISTRY value: gcp.gemini is defined as exactly this endpoint. Google's
  // OpenAI-compatibility page, verbatim:
  // base_url="https://generativelanguage.googleapis.com/v1beta/openai/".
  ["generativelanguage.googleapis.com", "gcp.gemini"],
  // Open-enum EXTENSIONS (the registry defines no value for these):
  //   OpenRouter, verbatim: baseURL: 'https://openrouter.ai/api/v1'.
  ["openrouter.ai", "openrouter"],
  //   Together, verbatim: base_url="https://api.together.ai/v1", plus "To keep
  //   inference processing in the United States, set the base URL to
  //   https://us-api.together.ai/v1". The legacy api.together.xyz is NOT
  //   listed: absent from that page today, so unverified.
  ["api.together.ai", "together"],
  ["us-api.together.ai", "together"],
  //   Nebius Token Factory (the renamed AI Studio), base URL
  //   "https://api.tokenfactory.nebius.com/v1/".
  ["api.tokenfactory.nebius.com", "nebius"],
  //   MiniMax, verbatim: "export OPENAI_BASE_URL=https://api.minimax.io/v1";
  //   its China platform documents https://api.minimax.cn/v1.
  ["api.minimax.io", "minimax"],
  ["api.minimax.cn", "minimax"],
  //   Novita, verbatim: base_url="https://api.novita.ai/openai".
  ["api.novita.ai", "novita"],
  //   NVIDIA's hosted NIM API, listed as "https://integrate.api.nvidia.com".
  ["integrate.api.nvidia.com", "nvidia"],
  //   Cloudflare Workers AI, verbatim: baseURL:
  //   `https://api.cloudflare.com/client/v4/accounts/${env.CLOUDFLARE_ACCOUNT_ID}/ai/v1`.
  //   gateway.ai.cloudflare.com (AI Gateway) is a different product, not listed.
  ["api.cloudflare.com", "cloudflare"],
  // Only the hosted service has this fixed domain. Local instances can run on any host.
  ["ollama.com", "ollama"],
  // Match the global and Korean inference endpoints separately. These rules label
  // calls instrumented by the SDK. They do not add coverage for embedding requests.
  ["api.upstage.ai", "upstage"],
  ["kr.api.upstage.ai", "upstage"],
  //   Nscale: "https://inference.api.nscale.com/v1". EXACT, not a suffix —
  //   fine-tuning.api.nscale.com is a different service on a sibling subdomain.
  ["inference.api.nscale.com", "nscale"],
  //   Scaleway: "https://api.scaleway.ai/v1". EXACT — Managed Inference serves
  //   dedicated deployments on <uuid>.ifr.<region>.scaleway.com.
  ["api.scaleway.ai", "scaleway"],
  // Use the provider name for the Ark endpoint. BytePlus ModelArk is a separate service.
  ["ark.cn-beijing.volces.com", "volcengine"],
  // Baidu Qianfan serves chat completions under /v2 on this host.
  ["qianfan.baidubce.com", "baidu"],
  // Match only the CoreWeave inference endpoint. Other wandb.ai hosts
  // also serve requests unrelated to model inference.
  ["api.inference.wandb.ai", "coreweave"],
  // Match exact inference hosts to avoid attributing unrelated services on sibling domains.
  //   T-Systems LLMHub — catalog slug `tsystems`, emitted value `t_systems`.
  //   THREE hosts live at once; the legacy one runs "until 28 February 2027"
  //   and both non-llmhub hosts are discontinued "from 1 March 2027", so all
  //   three are needed now. A suffix on .ai.t-systems.net would wrongly claim
  //   portal.ai.t-systems.net, the customer portal, which is not inference.
  ["llm-server.llmhub.t-systems.net", "t_systems"],
  ["llm-server.ai.t-systems.net", "t_systems"],
  ["llm-server.legacy.ai.t-systems.net", "t_systems"],
  //   AI/ML API — "OpenAI-compatible base URL https://api.aimlapi.com/v1".
  //   The same host also documents an Anthropic-protocol path.
  ["api.aimlapi.com", "aimlapi"],
  //   StepFun and Hyperbolic — carried in the catalog only as rule-9
  //   collision-safety bearers, but their own traffic was being mis-attributed
  //   to first-party "openai". Hyperbolic's older api.hyperbolic.xyz is
  //   decommissioned ("now return 404") and deliberately NOT matched.
  ["api.stepfun.com", "stepfun"],
  ["api.hyperbolic.ai", "hyperbolic"],
]);

// A Databricks WORKSPACE host (open-enum extension "databricks"): Databricks
// serves its OpenAI-compatible surface on a path of the customer's own
// workspace host, so this is a suffix rule. Its docs pass that host to the
// OpenAI client verbatim as
// base_url="https://example.staging.cloud.databricks.com/ai-gateway/openai/v1".
// The three per-workspace shapes, from the platform's own docs on 2026-11-16:
// <workspace>.cloud.databricks.com (AWS), adb-<id>.<n>.azuredatabricks.net
// (Azure Databricks, plus the legacy regional form) and
// <id>.<n>.gcp.databricks.com (GCP). Never a bare databricks.com, where the
// docs and marketing site live. Parity: python openai.py's _is_databricks_host.
function isDatabricksHost(host: string): boolean {
  return (
    host.endsWith(".cloud.databricks.com") ||
    host.endsWith(".gcp.databricks.com") ||
    host.endsWith(".azuredatabricks.net")
  );
}

// An Alibaba Model Studio WORKSPACE host (extension "alibaba"): its
// OpenAI-compatible endpoint is workspace- and region-scoped, documented on
// 2026-11-17 in six regional forms of one shape, verbatim for Singapore:
// https://{WorkspaceId}.ap-southeast-1.maas.aliyuncs.com/compatible-mode/v1.
// The legacy dashscope[-intl].aliyuncs.com hosts are deliberately NOT matched —
// they are no longer on that page, so they are unverified. The suffix is
// ".maas.aliyuncs.com", not ".aliyuncs.com", so a generic Alibaba host
// (oss-cn-beijing.aliyuncs.com) cannot match. Parity: python openai.py's
// _is_alibaba_model_studio_host.
function isAlibabaModelStudioHost(host: string): boolean {
  return host.endsWith(".maas.aliyuncs.com");
}

// An OVHcloud AI Endpoints host (extension "ovhcloud"). OVHcloud serves both a
// shared OpenAI-compatible gateway and one endpoint PER MODEL on the same
// suffix, so this is a suffix rule. From its live unauthenticated Catalog API
// on 2026-11-26 (33 entries), every endpoint URL has the shape
// https://<model>.endpoints.kepler.ai.cloud.ovh.net/... — e.g.
// bge-multilingual-gemma2.endpoints.kepler.ai.cloud.ovh.net, the model armed at
// 2027-01-21 — alongside the gateway oai.endpoints.kepler.ai.cloud.ovh.net.
// The suffix is the full ".endpoints.kepler.ai.cloud.ovh.net", never ".ovh.net"
// or ".cloud.ovh.net", which would capture every unrelated OVH service.
function isOvhcloudHost(host: string): boolean {
  return host.endsWith(".endpoints.kepler.ai.cloud.ovh.net");
}

// Match regional watsonx.ai SaaS hosts such as us-south.ml.cloud.ibm.com.
// The leading dot excludes the bare domain. Custom deployments use other hosts.
function isWatsonxHost(host: string): boolean {
  return host.endsWith(".ml.cloud.ibm.com");
}

// Tencent CloudBase AI (open-enum value "tencent"), added 2026-12-04 alongside
// the catalog's `tencent` platform. Parity: python openai.py's
// _is_tencent_cloudbase_host. CloudBase gives every environment its own
// subdomain, so this must be a suffix rule and cannot go in
// OPENAI_COMPATIBLE_HOSTS — verbatim from docs.cloudbase.net/ai/model/
// openai-sdk-access, the base URL is
// https://<ENV_ID>.api.tcloudbasegateway.com/v1/ai/<PROVIDER>, where the env id
// is customer-specific. The leading dot is load-bearing: a bare
// api.tcloudbasegateway.com is the gateway apex, not an inference endpoint.
// It earns a rule because CloudBase publishes firm FUTURE retirement dates on
// chat models (seven literals fire in the catalog today, the nearest three days
// out) and rehosts other vendors' models under BARE ids other platforms also
// serve (kimi-k2.6, glm-5.1, step-5-preview, qwen3.5-plus) — precisely the
// literals whose platform a trace cannot express while this reads as "openai".
function isTencentCloudBaseHost(host: string): boolean {
  return host.endsWith(".api.tcloudbasegateway.com");
}


const HOST_RULES: readonly ProviderHostRule[] = [
  [isAzureHost, "azure.ai.openai"],
  [isBedrockHost, "aws.bedrock"],
  [isVertexHost, "gcp.vertex_ai"],
  [isDatabricksHost, "databricks"],
  [isSnowflakeHost, "snowflake"],
  [isAlibabaModelStudioHost, "alibaba"],
  [isOvhcloudHost, "ovhcloud"],
  [isWatsonxHost, "ibm.watsonx.ai"],
  [isTencentCloudBaseHost, "tencent"],
  // One (predicate, provider) entry per fixed vendor host — the detector
  // returns the first matching rule's value.
  ...[...OPENAI_COMPATIBLE_HOSTS].map(
    ([vendorHost, provider]): ProviderHostRule => [
      (host: string) => host === vendorHost,
      provider,
    ]
  ),
];

function detectProvider(resource: unknown): string {
  return detectProviderFromResource(
    resource,
    CLASS_NAME_RULES,
    HOST_RULES,
    "openai"
  );
}

/** @internal */
export const _detectProviderForTest = detectProvider;

export function wrapCreate(original: CreateMethod): CreateMethod {
  return function wrappedCreate(
    this: unknown,
    params: CreateParams,
    opts?: unknown
  ): unknown {
    const patchCtx = activePatchCtx.value;
    if (!patchCtx) {
      return (original as Function).call(this, params, opts);
    }
    // CLASS RULE: detection => propagation, immediately and on EVERY path —
    // before suppression/streaming returns AND before any chat-span telemetry
    // that could fail (a broken tracer or throwing chat-span attribute write
    // must not leave a healthy agent span unattributed). Both calls are
    // internally guarded; write-once makes repeats harmless.
    const provider = detectProvider(this);
    propagateProviderToParent(provider);
    if (isGenAiSuppressed()) {
      // A framework layer owns this chat span — run the call, emit no span.
      return (original as Function).call(this, params, opts);
    }
    // Preflight reads touch CALLER-owned `params` — a Proxy / lazy request
    // object can have throwing getters, and a throw here (before
    // instrumentCall's guards) would prevent the OpenAI call entirely.
    // Degrade: exactly one plain, uninstrumented original.call.
    let streaming = false;
    let model = "unknown";
    try {
      streaming = !!(params && params.stream === true);
      model = params?.model ?? "unknown";
    } catch {
      return (original as Function).call(this, params, opts);
    }
    // Streaming is out of scope: pass through untouched, emit no span. The SDK
    // must never consume/buffer a caller's stream. `responses.stream()` routes
    // here internally with stream:true too, so this covers it.
    if (streaming) {
      // Stream passthrough: no chat span; agent already attributed above.
      return (original as Function).call(this, params, opts);
    }

    const { tracer, sdk, logger } = patchCtx;

    // All host-boundary safety lives in the shared instrumentCall harness: the
    // host call runs exactly once, nothing host-controllable wraps it, and every
    // telemetry side-effect degrades via safe(). This provider only supplies the
    // telemetry callbacks.
    return instrumentCall(() => (original as Function).call(this, params, opts), {
      tracer,
      spanName: `chat ${model}`,
      spanKind: SpanKind.CLIENT,
      parentContext: childParentContext,
      call: "OpenAI's responses.create()",
      sitePrefix: "openai.create",
      internalLogger: sdk.getInternalLogger(),
      onStart: (span) => setChatRequestAttrs(span, params, sdk, logger, provider),
      onSuccess: (span, result) =>
        setChatResponseAttrs(span, sdk, result as ResponseObject, logger, provider),
      onError: (span, err) => recordSpanError(span, err, sdk.emitSpanContent),
    });
  };
}

function setChatRequestAttrs(
  span: Span,
  params: CreateParams | undefined,
  sdk: StructSDK,
  logger: Logger | undefined,
  provider = "openai"
): void {
  span.setAttribute(GEN_AI.OPERATION_NAME, "chat");
  span.setAttribute(GEN_AI.PROVIDER_NAME, provider);

  const model = params?.model ?? "unknown";
  span.setAttribute(GEN_AI.REQUEST_MODEL, model);

  const sessionId = getSessionId();
  if (sessionId) span.setAttribute(GEN_AI.CONVERSATION_ID, sessionId);

  // Responses names its output cap `max_output_tokens`; semconv is
  // `gen_ai.request.max_tokens` (same key the Anthropic emitter uses). Truthy
  // check mirrors python (`if kwargs.get("max_output_tokens")`); temp/top_p use
  // `!= null` so 0 is recorded (mirrors python `is not None`).
  if (params?.max_output_tokens) {
    span.setAttribute(GEN_AI.REQUEST_MAX_TOKENS, params.max_output_tokens);
  }
  if (params?.temperature != null) {
    span.setAttribute(GEN_AI.REQUEST_TEMPERATURE, params.temperature);
  }
  if (params?.top_p != null) {
    span.setAttribute(GEN_AI.REQUEST_TOP_P, params.top_p);
  }

  const input = params?.input;
  const instructions = params?.instructions;
  if (typeof input === "string") {
    span.setAttribute(STRUCT.INPUT_MESSAGE_COUNT, 1);
  } else if (Array.isArray(input)) {
    span.setAttribute(STRUCT.INPUT_MESSAGE_COUNT, input.length);
  }

  // Parent-prompt preview is CONTENT — never emit it in ContentCaptureMode.None.
  // Deliberately kept in EventOnly: the agent-span prompt preview
  // is Struct's shipped behavior in both SDKs and what the waterfall UI reads.
  if (sdk.captureContent) {
    propagateUserPromptToParent(lastUserParts(input));
  }

  if (sdk.emitEvents && logger) {
    emitOpenAIInputMessageEvents(logger, input, instructions, span, provider);
  }

  if (sdk.emitSpanContent) {
    if (input !== undefined && input !== null) {
      span.setAttribute(GEN_AI.INPUT_MESSAGES, toInputMessages(input));
    }
    if (instructions) {
      span.setAttribute(
        GEN_AI.SYSTEM_INSTRUCTIONS,
        toSystemInstructions(instructions)
      );
    }
    if (params?.tools && Array.isArray(params.tools)) {
      span.setAttribute(GEN_AI.TOOL_DEFINITIONS, safeJsonForTool(params.tools));
    }
  }
}

function setChatResponseAttrs(
  span: Span,
  sdk: StructSDK,
  response: ResponseObject,
  logger: Logger | undefined,
  provider = "openai"
): void {
  const usage = response?.usage;
  if (usage) {
    const inputTokens = usage.input_tokens ?? 0;
    const outputTokens = usage.output_tokens ?? 0;
    const details = usage.input_tokens_details;
    const cacheRead = details?.cached_tokens ?? 0;
    // OpenAI input_tokens ALREADY includes cached tokens — report as-is (NO
    // Anthropic-style add-back; that would double-count).
    span.setAttribute(GEN_AI.USAGE_INPUT_TOKENS, inputTokens);
    span.setAttribute(GEN_AI.USAGE_OUTPUT_TOKENS, outputTokens);
    const reasoningTokens = usage.output_tokens_details?.reasoning_tokens ?? 0;
    if (reasoningTokens) {
      // Subset of output_tokens (chain-of-thought) — observability only, never
      // added to cost. Emitted only when > 0.
      span.setAttribute(GEN_AI.USAGE_REASONING_OUTPUT_TOKENS, reasoningTokens);
    }
    if (cacheRead) {
      span.setAttribute(GEN_AI.USAGE_CACHE_READ_INPUT_TOKENS, cacheRead);
    }
    const cacheWrite = details?.cache_write_tokens ?? 0;
    if (cacheWrite) {
      // gpt-5.6 charges cache writes (1.25x input). Nested-key name matches the
      // Anthropic emitter / Struct ingest views. Emitted only when > 0.
      span.setAttribute(GEN_AI.USAGE_CACHE_CREATION_INPUT_TOKENS, cacheWrite);
    }
  }

  if (response?.model) span.setAttribute(GEN_AI.RESPONSE_MODEL, response.model);
  if (response?.id) span.setAttribute(GEN_AI.RESPONSE_ID, response.id);

  // A background (`queued`/`in_progress`) response is NOT terminal — the
  // generation hasn't finished, so there is no assistant message yet. Emitting
  // a terminal finish reason / choice event then would report a still-running
  // request as completed. Skip terminal telemetry until a terminal response is
  // observed; usage/model/id above are still recorded.
  const terminal = isTerminalResponse(response);
  const finishReason = deriveFinishReason(response);
  if (finishReason && terminal) {
    span.setAttribute(GEN_AI.RESPONSE_FINISH_REASONS, [finishReason]);
  }

  const output = response?.output;
  // Structural (not content) — always runs, like the Anthropic emitter.
  recordPendingToolCalls(output);

  if (sdk.emitEvents && logger && terminal) {
    // The choice emitter maps the finish reason to the spec name internally
    // via mapChoiceFinishReason — pass the RAW derived reason.
    emitOpenAIChoiceEvent(logger, output, finishReason, span, provider);
  }
  if (sdk.emitSpanContent && terminal) {
    span.setAttribute(GEN_AI.OUTPUT_MESSAGES, toOutputMessages(output, finishReason));
  }
}

function recordPendingToolCalls(output: unknown): void {
  const pairs = iterFunctionCalls(output);
  if (pairs.length === 0) return;
  ensurePendingToolCallsSlot();
  pushPendingToolCalls(pairs);
}


// ---------------------------------------------------------------------------
// Test-only exports — fault-isolation tests drive the wrapper directly.
// ---------------------------------------------------------------------------

/** @internal */
export type _PatchContextForTest = PatchContext;

/** @internal */
export function _wrapCreateForTest(original: CreateMethod): CreateMethod {
  return wrapCreate(original);
}

/** @internal */
export const _setChatRequestAttrsForTest = setChatRequestAttrs;


export function _setActivePatchCtxForTest(ctx: PatchContext | undefined): void {
  activePatchCtx.value = ctx;
}

/** @internal — version-compat tests assert the patch surface across openai releases. */
export function _collectResponsesClassesForTest(
  mod: Record<string, unknown>
): Array<{ prototype: Record<string, unknown> }> {
  return collectResponsesClasses(mod);
}
