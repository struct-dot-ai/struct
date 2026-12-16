import type { Span } from "@opentelemetry/api";
import { describe, expect, it } from "vitest";

import { stampProviderOnce } from "../src/context.js";
import { PROVIDER_MAP } from "../src/integrations/langchain-content.js";

describe("stampProviderOnce", () => {
  it("is write-once even for write-only spans (no readable attributes)", () => {
    // The OTel API Span is write-only; a proxy/custom span may not expose
    // `attributes`. Write-once must still hold via the SDK-owned WeakSet.
    const writes: Array<[string, unknown]> = [];
    const span = {
      setAttribute: (k: string, v: unknown) => {
        writes.push([k, v]);
      },
    } as unknown as Span;

    stampProviderOnce(span, "aws.bedrock");
    stampProviderOnce(span, "openai");

    expect(writes).toEqual([["gen_ai.provider.name", "aws.bedrock"]]);
  });

  it("ignores missing span and empty provider", () => {
    expect(() => stampProviderOnce(undefined, "anthropic")).not.toThrow();
    const span = {
      setAttribute: () => {
        throw new Error("must not be called");
      },
    } as unknown as Span;
    expect(() => stampProviderOnce(span, undefined)).not.toThrow();
    expect(() => stampProviderOnce(span, "")).not.toThrow();
  });
});

describe("openai chat provider propagation", () => {
  it("stamps the chat span; agent propagation happens at the wrapper (see provider-detection.test.ts)", async () => {
    // TS twin of python openai.py's propagate_provider_to_parent call: the
    // agent layer is provider-agnostic, so the first chat call must stamp it.
    // openai.ts merged (#3280) after this propagation landed in anthropic.ts —
    // without this, TS OpenAI runs leave invoke_agent spans provider-less
    // while python stamps "openai" (cross-SDK drift, parity-topology-blind).
    const { _setChatRequestAttrsForTest } = await import(
      "../src/integrations/openai.js"
    );
    const chatWrites: Array<[string, unknown]> = [];
    const chatSpan = {
      setAttribute: (k: string, v: unknown) => {
        chatWrites.push([k, v]);
      },
    } as unknown as import("@opentelemetry/api").Span;

    _setChatRequestAttrsForTest(
      chatSpan,
      { model: "gpt-5" },
      { emitEvents: false, emitSpanContent: false } as never,
      undefined
    );
    // Chat-span attribute only: propagation moved to the wrapper (class rule:
    // detection => propagation BEFORE any chat-span telemetry), pinned by the
    // wrapper-level tests in provider-detection.test.ts.
    expect(chatWrites).toContainEqual(["gen_ai.provider.name", "openai"]);
  });
});

describe("stampProviderOnce atomicity under re-entrancy", () => {
  it("owned-span contract: sentinel write-once, retry after failed write", () => {
    // CONTRACT (see stampProviderOnce): agent spans are SDK-OWNED — the
    // hostile-reentrancy defenses were deliberately removed as unreachable.
    const writes: Array<[string, unknown]> = [];
    const span = {
      setAttribute: (k: string, v: unknown) => {
        writes.push([k, v]);
      },
    } as unknown as Span;
    stampProviderOnce(span, "aws.bedrock");
    stampProviderOnce(span, "openai");
    expect(writes).toEqual([["gen_ai.provider.name", "aws.bedrock"]]);
  });

  it("releases the reservation when the write throws", () => {
    const writes: Array<[string, unknown]> = [];
    let failNext = true;
    const span = {
      setAttribute(k: string, v: unknown) {
        if (failNext) {
          failNext = false;
          throw new Error("transient write failure");
        }
        writes.push([k, v]);
      },
    };
    stampProviderOnce(span as unknown as Span, "aws.bedrock");
    expect(writes).toEqual([]);
    stampProviderOnce(span as unknown as Span, "aws.bedrock");
    expect(writes).toEqual([["gen_ai.provider.name", "aws.bedrock"]]);
  });
});

describe("stampProviderOnce with hostile attributes property", () => {
  it("unreadable attributes does not prevent the first stamp", () => {
    const writes: Array<[string, unknown]> = [];
    const span = Object.defineProperty(
      {
        setAttribute: (k: string, v: unknown) => {
          writes.push([k, v]);
        },
      },
      "attributes",
      {
        get() {
          throw new Error("attributes kaboom");
        },
      }
    ) as unknown as Span;
    stampProviderOnce(span, "aws.bedrock");
    expect(writes).toEqual([["gen_ai.provider.name", "aws.bedrock"]]);
    stampProviderOnce(span, "openai");
    // WeakSet still enforces first-wins for object spans
    expect(writes).toEqual([["gen_ai.provider.name", "aws.bedrock"]]);
  });
});

describe("LangChain provider map", () => {
  it("AzureChatOpenAI maps to the semconv value", () => {
    expect(PROVIDER_MAP.AzureChatOpenAI).toBe("azure.ai.openai");
  });
});
