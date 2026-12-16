import { describe, expect, it } from "vitest";

import { ContentCaptureMode } from "../src/content-capture.js";
import { pushPendingToolCalls } from "../src/context.js";
import { createTestHarness, findSpans, toolCallIds } from "./helpers/span-assertions.js";

describe("gen_ai.tool.call.id autofill", () => {
  it("single pending tool use → struct.tool picks the id", async () => {
    const { sdk, spanExporter } = createTestHarness();
    await sdk.agent({ name: "t" }, async () => {
      pushPendingToolCalls([["search", "toolu_AAA"]]);
      await sdk.tool({ name: "search" }, async () => {});
    });
    expect(toolCallIds(spanExporter)).toEqual(["toolu_AAA"]);
  });

  it("out-of-order invocation: each span gets its own id", async () => {
    const { sdk, spanExporter } = createTestHarness();
    await sdk.agent({ name: "t" }, async () => {
      pushPendingToolCalls([
        ["alpha", "toolu_A"],
        ["beta", "toolu_B"],
      ]);
      await sdk.tool({ name: "beta" }, async () => {});
      await sdk.tool({ name: "alpha" }, async () => {});
    });
    const byName: Record<string, string | undefined> = {};
    for (const span of findSpans(spanExporter, "execute_tool")) {
      byName[span.attributes["gen_ai.tool.name"] as string] = span.attributes[
        "gen_ai.tool.call.id"
      ] as string | undefined;
    }
    expect(byName).toEqual({ alpha: "toolu_A", beta: "toolu_B" });
  });

  it("same tool name twice → FIFO consumption", async () => {
    const { sdk, spanExporter } = createTestHarness();
    await sdk.agent({ name: "t" }, async () => {
      pushPendingToolCalls([
        ["search", "toolu_FIRST"],
        ["search", "toolu_SECOND"],
      ]);
      await sdk.tool({ name: "search" }, async () => {});
      await sdk.tool({ name: "search" }, async () => {});
    });
    expect(toolCallIds(spanExporter)).toEqual(["toolu_FIRST", "toolu_SECOND"]);
  });

  it("explicit tool_call_id overrides autofill, queue not consumed", async () => {
    const { sdk, spanExporter } = createTestHarness();
    await sdk.agent({ name: "t" }, async () => {
      pushPendingToolCalls([["search", "toolu_PENDING"]]);
      await sdk.tool({ name: "search", toolCallId: "toolu_EXPLICIT" }, async () => {});
      await sdk.tool({ name: "search" }, async () => {});
    });
    expect(toolCallIds(spanExporter)).toEqual(["toolu_EXPLICIT", "toolu_PENDING"]);
  });

  it("agent scope isolation: pending ids do not leak across sibling agents", async () => {
    const { sdk, spanExporter } = createTestHarness();
    await sdk.agent({ name: "first" }, async () => {
      pushPendingToolCalls([["search", "toolu_FIRST"]]);
      // no struct.tool call — id stays pending at end of agent scope
    });
    await sdk.agent({ name: "second" }, async () => {
      await sdk.tool({ name: "search" }, async () => {});
    });
    expect(toolCallIds(spanExporter)).toEqual([undefined]);
  });

  it("autofill works with ContentCaptureMode.None", async () => {
    const { sdk, spanExporter } = createTestHarness({
      contentCapture: ContentCaptureMode.None,
    });
    expect(sdk.emitEvents).toBe(false);
    await sdk.agent({ name: "t" }, async () => {
      pushPendingToolCalls([["search", "toolu_NOCAPTURE"]]);
      await sdk.tool({ name: "search" }, async () => {});
    });
    expect(toolCallIds(spanExporter)).toEqual(["toolu_NOCAPTURE"]);
  });
});
