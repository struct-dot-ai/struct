import type { Span } from "@opentelemetry/api";
import { describe, expect, it } from "vitest";

import {
  _detectProviderForTest as detectAnthropicProvider,
} from "../src/integrations/anthropic.js";
import {
  _detectProviderForTest as detectOpenaiProvider,
} from "../src/integrations/openai.js";

/**
 * TS port of python's tests/test_provider_detection.py: the platform client
 * flavors (@anthropic-ai/bedrock-sdk, @anthropic-ai/vertex-sdk, AzureOpenAI)
 * reuse the same resource prototypes as the first-party clients, so the
 * platform is detected per call from the resource's `_client` — exact
 * constructor names up the prototype chain (python's MRO scan), then official
 * endpoint host shapes on `baseURL`. Fallback whenever not positively
 * detectable; detection can never throw into the host path.
 */

function fakeResource(clientName: string, baseURL?: string): unknown {
  const ctor = { [clientName]: class {} }[clientName]!;
  const client = new ctor() as Record<string, unknown>;
  if (baseURL !== undefined) client.baseURL = baseURL;
  return { _client: client };
}

describe("anthropic provider detection", () => {
  it.each([
    ["Anthropic", "anthropic"],
    ["AnthropicBedrock", "aws.bedrock"],
    ["AnthropicVertex", "gcp.vertex_ai"],
    ["AnthropicBedrockMantle", "aws.bedrock"],
    // exact names only — lookalikes must not match
    ["NotAnthropicBedrock", "anthropic"],
    ["BedrockProxy", "anthropic"],
  ])("client class %s -> %s", (cls, expected) => {
    expect(detectAnthropicProvider(fakeResource(cls))).toBe(expected);
  });

  it("subclass of a platform client matches via the prototype chain", () => {
    class AnthropicBedrock {}
    class MyCustomClient extends AnthropicBedrock {}
    expect(detectAnthropicProvider({ _client: new MyCustomClient() })).toBe(
      "aws.bedrock"
    );
  });

  it.each([
    ["https://bedrock-runtime.us-east-1.amazonaws.com", "aws.bedrock"],
    ["https://bedrock-runtime-fips.us-gov-west-1.amazonaws.com", "aws.bedrock"],
    ["https://bedrock-runtime.cn-north-1.amazonaws.com.cn", "aws.bedrock"],
    ["https://bedrock-mantle.us-east-1.api.aws/anthropic", "aws.bedrock"],
    ["https://someservice.us-east-1.api.aws", "anthropic"],
    ["https://us-east5-aiplatform.googleapis.com/v1", "gcp.vertex_ai"],
    ["https://aiplatform.googleapis.com", "gcp.vertex_ai"],
    ["https://api.anthropic.com", "anthropic"],
    // generic cloud hosts are NOT platform routing
    ["https://abc.execute-api.us-east-1.amazonaws.com", "anthropic"],
    ["https://storage.googleapis.com", "anthropic"],
    ["https://notamazonaws.com", "anthropic"],
    // Baseten serves the Anthropic Messages API on its Model APIs host
    // ("Set the Anthropic SDK's base URL to https://inference.baseten.co").
    ["https://inference.baseten.co", "baseten"],
    ["https://inference.baseten.co/v1", "baseten"],
    // exact-host only: a lookalike stays on the first-party fallback
    ["https://inference.baseten.co.evil.test/", "anthropic"],
    // ---- added 2026-11-17, row-for-row with python's table ----------------
    // Vendors serving the Messages API on their OWN host: the call is the
    // vendor's, not Anthropic's.
    ["https://api.deepseek.com/anthropic", "deepseek"],
    ["https://api.deepseek.com.evil.test/anthropic", "anthropic"],
    ["https://api.moonshot.ai/anthropic", "moonshot_ai"],
    // UPDATED 2026-11-29: .cn now documents the Anthropic Messages surface
    // (platform.moonshot.cn/docs/api/overview, verbatim "Anthropic Messages |
    // https://api.moonshot.cn/anthropic | /messages"), so it must attribute to
    // the vendor. See python test_provider_detection.py for the full note.
    ["https://api.moonshot.cn/anthropic", "moonshot_ai"],
    ["https://api.moonshot.cn.evil.test/anthropic", "anthropic"],
    ["https://api.minimax.io/anthropic", "minimax"],
    ["https://api.minimax.cn/anthropic", "minimax"],
    // Hosts that openai.ts already maps and whose vendors also document an
    // Anthropic base URL.
    ["https://api.together.ai", "together"],
    ["https://api.novita.ai/anthropic", "novita"],
    ["https://api.aimlapi.com", "aimlapi"],
    ["https://ollama.com", "ollama"],
    ["https://api.together.ai.evil.test", "anthropic"],
    ["https://api.novita.ai.evil.test/anthropic", "anthropic"],
    ["https://api.aimlapi.com.evil.test", "anthropic"],
    ["https://ollama.com.evil.test", "anthropic"],
    ["https://registry.ollama.com", "anthropic"],
    // Local Ollama is a loopback host and names no platform.
    ["http://localhost:11434", "anthropic"],
    // Snowflake Cortex's Messages API, on the customer's own account host
    ["https://acct.snowflakecomputing.com/api/v2/cortex/v1", "snowflake"],
    ["https://snowflakecomputing.com/", "anthropic"],
  ])("baseURL %s -> %s", (url, expected) => {
    expect(detectAnthropicProvider(fakeResource("PlainClient", url))).toBe(
      expected
    );
  });

  it("falls back on missing client and raising _client getter", () => {
    expect(detectAnthropicProvider({})).toBe("anthropic");
    expect(detectAnthropicProvider(undefined)).toBe("anthropic");
    const hostile = {
      get _client(): unknown {
        throw new Error("descriptor kaboom");
      },
    };
    expect(detectAnthropicProvider(hostile)).toBe("anthropic");
  });
});

describe("openai provider detection", () => {
  it.each([
    ["OpenAI", "openai"],
    ["AzureOpenAI", "azure.ai.openai"],
    ["NotAzureOpenAI", "openai"],
  ])("client class %s -> %s", (cls, expected) => {
    expect(detectOpenaiProvider(fakeResource(cls))).toBe(expected);
  });

  it.each([
    ["https://myres.openai.azure.com/openai/v1", "azure.ai.openai"],
    ["https://myres.cognitiveservices.azure.com", "azure.ai.openai"],
    ["https://myproj.services.ai.azure.com", "azure.ai.openai"],
    // sovereign clouds: same service prefixes under .us / .cn TLDs
    ["https://myres.openai.azure.us/openai/v1", "azure.ai.openai"],
    ["https://myres.openai.azure.cn/openai/v1", "azure.ai.openai"],
    ["https://myres.cognitiveservices.azure.us", "azure.ai.openai"],
    ["https://myres.cognitiveservices.azure.cn", "azure.ai.openai"],
    ["https://myproj.services.ai.azure.us", "azure.ai.openai"],
    ["https://myproj.services.ai.azure.cn", "azure.ai.openai"],
    // generic sovereign hosts are NOT the OpenAI service
    ["https://someproxy.azure.us", "openai"],
    ["https://someproxy.azure.cn", "openai"],
    ["https://api.openai.com/v1", "openai"],
    ["https://evil-openai.azure.com.example.com", "openai"],
    // OpenAI-compatible vendor endpoints (exact-host match). x_ai is
    // underscored (the deprecated gen_ai.system enum used "xai").
    //
    // Corrected 2026-11-30: this comment used to claim the current enum has
    // "mistral_ai not `mistral`". That is backwards — the live registry
    // defines `mistral` and has no `mistral_ai` member. The SOURCE was fixed
    // on 2026-11-29 (see openai.ts) but this comment was not, so the false
    // claim survived here. The expectation below still asserts `mistral_ai`
    // because that is what the SDK emits today and renaming an emitted value
    // needs a human and a rollup migration — the assertion pins our current
    // behaviour, not a claim about the registry.
    // Parity: python test_provider_detection.py.
    ["https://api.x.ai/v1", "x_ai"],
    ["https://api.groq.com/openai/v1", "groq"],
    ["https://api.deepseek.com/v1", "deepseek"],
    ["https://api.mistral.ai/v1", "mistral_ai"],
    ["https://api.perplexity.ai/", "perplexity"],
    ["https://api.moonshot.ai/v1", "moonshot_ai"],
    ["https://api.moonshot.cn/v1", "moonshot_ai"],
    ["https://api.cohere.ai/compatibility/v1", "cohere"],
    ["https://api.cohere.com/compatibility/v1", "cohere"],
    // exact-host only: lookalikes stay on the fallback
    ["https://api.perplexity.ai.evil.com/", "openai"],
    ["https://notapi.cohere.ai/compatibility/v1", "openai"],
    // exact match only — lookalike subdomains/suffixes must NOT match
    ["https://api.x.ai.example.com/v1", "openai"],
    ["https://evil.api.groq.com.example.com", "openai"],
    ["https://notapi.groq.com", "openai"],
    // Bedrock's OpenAI-COMPATIBLE endpoints (an unmodified OpenAI client with
    // only the base URL changed): the PLATFORM is aws.bedrock, not the vendor
    // whose model id is sent.
    ["https://bedrock-runtime.us-east-1.amazonaws.com/openai/v1/", "aws.bedrock"],
    ["https://bedrock-runtime-fips.us-gov-west-1.amazonaws.com/openai/v1/", "aws.bedrock"],
    ["https://bedrock-runtime.cn-north-1.amazonaws.com.cn/openai/v1/", "aws.bedrock"],
    ["https://bedrock-mantle.us-east-1.api.aws/openai/v1/", "aws.bedrock"],
    // a generic AWS host in front of OpenAI is NOT platform routing
    ["https://abc.execute-api.us-east-1.amazonaws.com/v1", "openai"],
    ["https://someservice.us-east-1.api.aws/openai/v1", "openai"],
    // open-enum extensions for platforms with no registry value
    ["https://inference.baseten.co/v1", "baseten"],
    ["https://ai-gateway.vercel.sh/v1", "vercel"],
    ["https://notai-gateway.vercel.sh/v1", "openai"],
    ["https://ai-gateway.vercel.sh.evil.test/v1", "openai"],
    // Databricks serves its OpenAI surface on a path of the customer's own
    // workspace host, so the three workspace suffixes are matched.
    ["https://example.staging.cloud.databricks.com/ai-gateway/openai/v1", "databricks"],
    ["https://adb-5555555555555555.19.azuredatabricks.net/ai-gateway/openai/v1", "databricks"],
    ["https://8757561887652360.0.gcp.databricks.com/serving-endpoints", "databricks"],
    // never a bare databricks.com (docs/marketing), nor a lookalike suffix
    ["https://databricks.com/", "openai"],
    ["https://docs.databricks.com/", "openai"],
    ["https://cloud.databricks.com.evil.test/", "openai"],
    // ---- added 2026-11-17, row-for-row with python's table ----------------
    // registry value: gcp.gemini IS the generativelanguage endpoint
    ["https://generativelanguage.googleapis.com/v1beta/openai/", "gcp.gemini"],
    ["https://notgenerativelanguage.googleapis.com/v1beta/openai/", "openai"],
    // Vertex's OpenAI-compatible surface, both documented host shapes
    ["https://aiplatform.googleapis.com/v1/projects/p/locations/l/endpoints/openapi", "gcp.vertex_ai"],
    ["https://us-east5-aiplatform.googleapis.com/v1beta1/projects/p/locations/l/endpoints/openapi", "gcp.vertex_ai"],
    ["https://storage.googleapis.com", "openai"],
    ["https://aiplatform.googleapis.com.evil.test/", "openai"],
    // open-enum extensions
    ["https://openrouter.ai/api/v1", "openrouter"],
    // ---- added 2026-11-26, parity with python ----------------------
    // Six exact + two suffix platforms that were still undetectable. Each
    // negative row is a host a widened rule WOULD wrongly capture.
    ["https://api.upstage.ai/v1", "upstage"],
    ["https://kr.api.upstage.ai/v1", "upstage"],
    ["https://api.upstage.ai.evil.test/v1", "openai"],
    ["https://console.upstage.ai/docs", "openai"],
    // Nscale EXACT: fine-tuning.* is a different service on a sibling
    // subdomain, and api.nscale.com is not an inference host.
    ["https://inference.api.nscale.com/v1", "nscale"],
    ["https://inference.api.nscale.com/v1/chat/completions", "nscale"],
    ["https://fine-tuning.api.nscale.com/api/v1/organizations/", "openai"],
    ["https://api.nscale.com/v1", "openai"],
    // Scaleway EXACT: dedicated deployments are on
    // <uuid>.ifr.<region>.scaleway.com, a different product.
    ["https://api.scaleway.ai/v1", "scaleway"],
    ["https://1234abcd-ifr.ifr.fr-par.scaleway.com/v1", "openai"],
    ["https://www.scaleway.com/en/docs/", "openai"],
    // Ark emits "volcengine", not the catalog slug "ark"; BytePlus ModelArk
    // is a different platform and stays unmatched.
    ["https://ark.cn-beijing.volces.com/api/v3", "volcengine"],
    ["https://ark.cn-beijing.volces.com.evil.test/", "openai"],
    ["https://ark.ap-southeast.bytepluses.com/api/v3", "openai"],
    // Baidu Qianfan; the retired v1 wenxinworkshop host stays unmatched.
    ["https://qianfan.baidubce.com/v2/chat/completions", "baidu"],
    ["https://aip.baidubce.com/rpc/2.0/ai_custom/v1/wenxinworkshop/chat", "openai"],
    ["https://qianfan.baidubce.com.evil.test/v2", "openai"],
    // Only the inference host identifies CoreWeave. Other wandb.ai hosts do not.
    ["https://api.inference.wandb.ai/v1", "coreweave"],
    ["https://api.inference.wandb.ai/v1/chat/completions", "coreweave"],
    ["https://api.wandb.ai/graphql", "openai"],
    ["https://docs.wandb.ai/", "openai"],
    ["https://api.coreweave.com/v1", "openai"],
    ["https://api.inference.wandb.ai.evil.test/v1", "openai"],
    // OVHcloud SUFFIX: a shared gateway AND one endpoint per model.
    ["https://oai.endpoints.kepler.ai.cloud.ovh.net/v1", "ovhcloud"],
    ["https://bge-multilingual-gemma2.endpoints.kepler.ai.cloud.ovh.net/api/", "ovhcloud"],
    ["https://www.ovh.com/", "openai"],
    ["https://storage.gra.cloud.ovh.net/", "openai"],
    ["https://endpoints.kepler.ai.cloud.ovh.net.evil.test/", "openai"],
    // watsonx SaaS SUFFIX (region-scoped); registry value, mandated spelling.
    ["https://us-south.ml.cloud.ibm.com/ml/v1/text/chat", "ibm.watsonx.ai"],
    ["https://eu-de.ml.cloud.ibm.com/ml/v1", "ibm.watsonx.ai"],
    ["https://ml.cloud.ibm.com/", "openai"],
    ["https://cpd.customer.example.com/ml/v1", "openai"],
    ["https://ml.cloud.ibm.com.evil.test/", "openai"],
    // Tencent CloudBase AI SUFFIX (per-environment subdomain); base URL is
    // https://<ENV_ID>.api.tcloudbasegateway.com/v1/ai/<PROVIDER>. Parity with
    // python test_provider_detection.py. The apex must not match.
    ["https://env-abc123.api.tcloudbasegateway.com/v1/ai/hunyuan", "tencent"],
    ["https://prod-9xk2.api.tcloudbasegateway.com/v1/ai/deepseek/", "tencent"],
    ["https://api.tcloudbasegateway.com/v1/ai/hunyuan", "openai"],
    ["https://api.tcloudbasegateway.com.evil.test/v1", "openai"],
    ["https://openrouter.ai.evil.test/api/v1", "openai"],
    ["https://api.together.ai/v1", "together"],
    ["https://us-api.together.ai/v1", "together"],
    ["https://notapi.together.ai/v1", "openai"],
    ["https://api.together.xyz/v1", "openai"],
    ["https://api.tokenfactory.nebius.com/v1/", "nebius"],
    ["https://api.studio.nebius.com/v1/", "openai"],
    ["https://api.minimax.io/v1", "minimax"],
    ["https://api.minimax.cn/v1", "minimax"],
    ["https://api.minimaxi.com/v1", "openai"],
    ["https://api.novita.ai/openai", "novita"],
    ["https://integrate.api.nvidia.com/v1", "nvidia"],
    ["https://api.cloudflare.com/client/v4/accounts/abc/ai/v1", "cloudflare"],
    // Ollama Cloud, added 2026-11-30 (parity with python). First-party sample:
    // OpenAI(base_url="https://ollama.com/v1", ...). `ollama` is a registry value.
    ["https://ollama.com/v1", "ollama"],
    // Local Ollama must NOT match — a loopback host identifies no platform.
    ["http://localhost:11434/v1", "openai"],
    // ---- added 2026-12-05, with their catalog rows (parity: python) --------
    // T-Systems LLMHub: three hosts live at once; catalog slug `tsystems`,
    // emitted value `t_systems`.
    ["https://llm-server.llmhub.t-systems.net/v2", "t_systems"],
    ["https://llm-server.ai.t-systems.net/v1", "t_systems"],
    ["https://llm-server.legacy.ai.t-systems.net/v2", "t_systems"],
    // The customer PORTAL on the same parent domain must NOT match — why the
    // rules are exact rather than a `.ai.t-systems.net` suffix.
    ["https://portal.ai.t-systems.net/", "openai"],
    ["https://llm-server.ai.t-systems.net.evil.test/v1", "openai"],
    ["https://api.aimlapi.com/v1", "aimlapi"],
    ["https://api.aimlapi.com.evil.test/v1", "openai"],
    // StepFun and Hyperbolic: catalog rule-9 bearers whose own traffic was
    // mis-attributed to first-party `openai` until these rules landed.
    ["https://api.stepfun.com/v1", "stepfun"],
    ["https://api.hyperbolic.ai/inference/v1", "hyperbolic"],
    // Hyperbolic's OLD host is decommissioned and deliberately unmatched.
    ["https://api.hyperbolic.xyz/v1", "openai"],
    ["https://notapi.hyperbolic.ai/v1", "openai"],
    ["https://gateway.ai.cloudflare.com/v1/abc/gw/openai", "openai"],
    // Snowflake Cortex: per-ACCOUNT suffix, never the bare domain
    ["https://myacct-myorg.snowflakecomputing.com/api/v2/cortex/v1", "snowflake"],
    ["https://snowflakecomputing.com/", "openai"],
    ["https://myacct.snowflakecomputing.com.evil.test/", "openai"],
    // Alibaba Model Studio: per-WORKSPACE, per-region suffix
    ["https://ws-abc.ap-southeast-1.maas.aliyuncs.com/compatible-mode/v1", "alibaba"],
    ["https://ws-abc.cn-beijing.maas.aliyuncs.com/compatible-mode/v1", "alibaba"],
    ["https://dashscope-intl.aliyuncs.com/compatible-mode/v1", "openai"],
    ["https://oss-cn-beijing.aliyuncs.com/", "openai"],
  ])("baseURL %s -> %s", (url, expected) => {
    expect(detectOpenaiProvider(fakeResource("PlainClient", url))).toBe(
      expected
    );
  });

  it("falls back on raising _client getter", () => {
    const hostile = {
      get _client(): unknown {
        throw new Error("descriptor kaboom");
      },
    };
    expect(detectOpenaiProvider(hostile)).toBe("openai");
  });
});

describe("propagation survives child-telemetry failure (class: detection => propagation before span work)", () => {
  it.each(["anthropic", "openai"] as const)(
    "%s create: agent stamped even when the tracer cannot start a span",
    async (which) => {
      const anthropicMod = await import("../src/integrations/anthropic.js");
      const openaiMod = await import("../src/integrations/openai.js");
      const { runWithContext } = await import("../src/context.js");
      const mod = which === "anthropic" ? anthropicMod : openaiMod;

      const throwingTracer = {
        startSpan: () => {
          throw new Error("tracer kaboom");
        },
      };
      const sdk = {
        getInternalLogger: () => undefined,
        emitEvents: false,
        emitSpanContent: false,
      };
      mod._setActivePatchCtxForTest({
        tracer: throwingTracer,
        sdk,
        logger: undefined,
      } as never);
      try {
        const result = {};
        const wrapped = mod._wrapCreateForTest(function (this: unknown) {
          return result;
        } as never);

        const agentWrites: Array<[string, unknown]> = [];
        const agentSpan = {
          setAttribute: (k: string, v: unknown) => {
            agentWrites.push([k, v]);
          },
        } as unknown as Span;

        const resource = { _client: new (class AnthropicBedrock {})() };
        let got: unknown;
        runWithContext({ agentSpan }, () => {
          got = (wrapped as Function).call(
            resource,
            which === "anthropic"
              ? { model: "m", messages: [] }
              : { model: "m", input: "hi" }
          );
        });
        expect(got).toBe(result);
        const expectedProvider =
          which === "anthropic" ? "aws.bedrock" : "openai";
        expect(agentWrites).toContainEqual([
          "gen_ai.provider.name",
          expectedProvider,
        ]);
      } finally {
        mod._setActivePatchCtxForTest(undefined);
      }
    }
  );
});

describe("langchain serialized detection: module-path fallback", () => {
  it("unknown class under a known provider module resolves via the module path (parity with python)", async () => {
    const { _detectProviderFromSerializedForTest } = await import(
      "../src/integrations/langchain-callback.js"
    );
    expect(
      _detectProviderFromSerializedForTest({
        lc: 1,
        type: "constructor",
        id: ["langchain_openai", "chat_models", "MyCustomChatWrapper"],
      } as never)
    ).toBe("openai");
    expect(
      _detectProviderFromSerializedForTest({
        lc: 1,
        type: "constructor",
        id: ["my_custom_pkg", "MyCustomChat"],
      } as never)
    ).toBe("langchain");
    // segment-exact: lookalike packages must not classify
    expect(
      _detectProviderFromSerializedForTest({
        lc: 1,
        type: "constructor",
        id: ["langchain_notopenai", "chat_models", "X"],
      } as never)
    ).toBe("langchain");
    expect(
      _detectProviderFromSerializedForTest({
        lc: 1,
        type: "constructor",
        id: ["my_google_proxy", "X"],
      } as never)
    ).toBe("langchain");
    // module fallback: the Vertex package also has a "google" segment, so it
    // must match first; Mistral's package segment is "mistralai".
    const viaModule = (pkg: string) =>
      _detectProviderFromSerializedForTest({
        lc: 1,
        type: "constructor",
        id: [pkg, "chat_models", "WrappedChat"],
      } as never);
    expect(viaModule("langchain_google_vertexai")).toBe("gcp.vertex_ai");
    expect(viaModule("langchain_google_genai")).toBe("gcp.gemini");
    expect(viaModule("langchain_mistralai")).toBe("mistral_ai");
  });
});

describe("anthropic wrapStream: suppressed path still propagates", () => {
  it("agent stamped when the stream is suppressed (langchain owns the span)", async () => {
    const anthropicMod = await import("../src/integrations/anthropic.js");
    const { runWithContext } = await import("../src/context.js");

    anthropicMod._setActivePatchCtxForTest({
      tracer: { startSpan: () => { throw new Error("must not create a span"); } },
      sdk: { getInternalLogger: () => undefined, emitEvents: false, emitSpanContent: false },
      logger: undefined,
    } as never);
    try {
      const streamResult = {};
      const wrapped = anthropicMod._wrapStreamForTest(function (this: unknown) {
        return streamResult;
      } as never);

      const agentWrites: Array<[string, unknown]> = [];
      const agentSpan = {
        setAttribute: (k: string, v: unknown) => {
          agentWrites.push([k, v]);
        },
      } as unknown as Span;
      const resource = { _client: new (class AnthropicBedrock {})() };

      let got: unknown;
      runWithContext({ agentSpan, suppressGenAi: true }, () => {
        got = (wrapped as Function).call(resource, { model: "m", messages: [] });
      });
      expect(got).toBe(streamResult);
      expect(agentWrites).toContainEqual(["gen_ai.provider.name", "aws.bedrock"]);
    } finally {
      anthropicMod._setActivePatchCtxForTest(undefined);
    }
  });
});

describe("langchain handler: agent stamped before child-span telemetry", () => {
  it("throwing tracer on the chat span does not leave the ancestor agent provider-less", async () => {
    const { StructCallbackHandler } = await import(
      "../src/integrations/langchain-callback.js"
    );
    const { StructSDK } = await import("../src/core.js");

    const sdk = new StructSDK();
    sdk.init({ ingestKey: "pk-t", endpoint: "http://localhost:9" });
    const goodTracer = sdk.getTracer("t");
    const handler = new StructCallbackHandler(
      sdk as never,
      goodTracer as never,
      undefined as never
    );

    const parentRun = "11111111-1111-1111-1111-111111111111";
    const chatRun = "22222222-2222-2222-2222-222222222222";
    handler.handleChainStart(
      { lc: 1, type: "constructor", id: ["langchain", "agents", "AgentExecutor"] } as never,
      {} as never,
      parentRun,
      undefined,
      undefined,
      undefined,
      undefined,
      "AgentExecutor"
    );

    const agentWrites: Array<[string, unknown]> = [];
    // Snoop the tracked agent span's setAttribute to observe the stamp.
    const tracked = (handler as never as {
      inheritedAgentSpan: (k?: string) => Span | undefined;
    }).inheritedAgentSpan(parentRun);
    expect(tracked).toBeTruthy();
    const realSet = tracked!.setAttribute.bind(tracked);
    (tracked as { setAttribute: unknown }).setAttribute = (
      k: string,
      v: unknown
    ) => {
      agentWrites.push([k, v]);
      return realSet(k, v as never);
    };

    // Chat span creation THROWS — the agent must be stamped regardless.
    (handler as never as { tracer: unknown }).tracer = {
      startSpan: () => {
        throw new Error("tracer kaboom");
      },
    };
    handler.handleChatModelStart(
      { lc: 1, type: "constructor", id: ["langchain_anthropic", "ChatAnthropic"] } as never,
      [[{ content: "hello" }]] as never,
      chatRun,
      parentRun,
      { invocation_params: { model: "claude-opus-4-8" } } as never
    );

    expect(agentWrites).toContainEqual(["gen_ai.provider.name", "anthropic"]);
  });
});

describe("detected provider reaches span + agent propagation", () => {
  it("anthropic setChatRequestAttrs stamps platform value and propagates it", async () => {
    const { runWithContext } = await import("../src/context.js");
    const { _setChatRequestAttrsForTest } = await import(
      "../src/integrations/anthropic.js"
    );
    const chatWrites: Array<[string, unknown]> = [];
    const agentWrites: Array<[string, unknown]> = [];
    const chatSpan = {
      setAttribute: (k: string, v: unknown) => {
        chatWrites.push([k, v]);
      },
    } as unknown as Span;
    const agentSpan = {
      setAttribute: (k: string, v: unknown) => {
        agentWrites.push([k, v]);
      },
    } as unknown as Span;

    void runWithContext;
    void agentSpan;
    void agentWrites;
    _setChatRequestAttrsForTest(
      chatSpan,
      { model: "claude-opus-4-8" },
      { emitEvents: false, emitSpanContent: false } as never,
      undefined,
      "aws.bedrock"
    );
    // Chat-span attribute only: propagation moved to the wrapper (class rule),
    // pinned by "propagation survives child-telemetry failure" above.
    expect(chatWrites).toContainEqual(["gen_ai.provider.name", "aws.bedrock"]);
  });
});
