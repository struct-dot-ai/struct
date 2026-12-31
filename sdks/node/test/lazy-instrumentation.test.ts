import { execFileSync, spawn } from "node:child_process";
import { existsSync, mkdtempSync, readdirSync, rmSync, statSync, writeFileSync } from "node:fs";
import * as nodeModule from "node:module";
import { tmpdir } from "node:os";
import * as path from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";

import {
  InMemorySpanExporter,
  SimpleSpanProcessor,
} from "@opentelemetry/sdk-trace-base";
import { afterEach, beforeAll, describe, expect, it, vi } from "vitest";

import { StructSDK } from "../src/core.js";
import { getGlobalState } from "../src/global-state.js";
import {
  autoInstrument,
  DISABLED_INSTRUMENTATIONS_ENV,
  patchedIntegrations,
  resolveEnabledIntegrations,
} from "../src/integrations/index.js";
import * as anthropicIntegration from "../src/integrations/anthropic.js";
import * as langchainIntegration from "../src/integrations/langchain.js";
import * as openaiIntegration from "../src/integrations/openai.js";
import { makeOpenAIClient } from "./helpers/mock-openai.js";
import { decodeTraces, itemsOf, OtlpSink } from "./helpers/otlp-sink.js";

const packageDir = fileURLToPath(new URL("..", import.meta.url));
const esmEntry = pathToFileURL(path.join(packageDir, "dist", "esm", "index.js")).href;
const cjsEntry = path.join(packageDir, "dist", "commonjs", "index.js");

function newestMtime(dir: string): number {
  let newest = 0;
  for (const entry of readdirSync(dir, { withFileTypes: true })) {
    const full = path.join(dir, entry.name);
    newest = Math.max(newest, entry.isDirectory() ? newestMtime(full) : statSync(full).mtimeMs);
  }
  return newest;
}

beforeAll(() => {
  const outputs = ["dist/esm/index.js", "dist/commonjs/index.js"].map((file) =>
    path.join(packageDir, file)
  );
  const sources = Math.max(
    newestMtime(path.join(packageDir, "src")),
    statSync(path.join(packageDir, "package.json")).mtimeMs
  );
  if (outputs.every((file) => existsSync(file) && statSync(file).mtimeMs >= sources)) return;
  execFileSync("npm", ["run", "build"], { cwd: packageDir, stdio: "pipe" });
}, 180_000);

afterEach(async () => {
  vi.unstubAllEnvs();
  await openaiIntegration.unpatch();
});

function runChild(
  args: string[],
  env: NodeJS.ProcessEnv = {}
): Promise<{ status: number | null; stdout: string; stderr: string }> {
  return new Promise((resolve) => {
    const child = spawn(process.execPath, args, {
      cwd: packageDir,
      env: { PATH: process.env.PATH, ...env },
    });
    let stdout = "";
    let stderr = "";
    child.stdout.on("data", (chunk: Buffer) => {
      stdout += chunk.toString();
    });
    child.stderr.on("data", (chunk: Buffer) => {
      stderr += chunk.toString();
    });
    const timer = setTimeout(() => child.kill("SIGKILL"), 25_000);
    child.on("close", (status) => {
      clearTimeout(timer);
      resolve({ status, stdout, stderr });
    });
  });
}

describe("resolveEnabledIntegrations", () => {
  it("enables all AI integrations by default", () => {
    expect([...resolveEnabledIntegrations(undefined, undefined)].sort()).toEqual([
      "anthropic",
      "langchain",
      "openai",
      "vercel-ai",
    ]);
  });

  it("disables all when instrumentations is false or enabled is false", () => {
    expect([...resolveEnabledIntegrations(false, undefined)]).toEqual([]);
    expect([...resolveEnabledIntegrations({ enabled: false }, undefined)]).toEqual([]);
  });

  it("disables individual libraries via InitOptions.instrumentations", () => {
    expect([...resolveEnabledIntegrations({ openai: false }, undefined)].sort()).toEqual([
      "anthropic",
      "langchain",
      "vercel-ai",
    ]);
    expect([...resolveEnabledIntegrations({ anthropic: false, langchain: false }, undefined)].sort()).toEqual([
      "openai",
      "vercel-ai",
    ]);
    expect([...resolveEnabledIntegrations({ vercelAi: false }, undefined)].sort()).toEqual([
      "anthropic",
      "langchain",
      "openai",
    ]);
    expect([...resolveEnabledIntegrations({ ai: false }, undefined)].sort()).toEqual([
      "anthropic",
      "langchain",
      "openai",
    ]);
  });

  it("honors STRUCT_DISABLED_INSTRUMENTATIONS (comma-separated, aliases, and *)", () => {
    expect([...resolveEnabledIntegrations(undefined, "openai")].sort()).toEqual([
      "anthropic",
      "langchain",
      "vercel-ai",
    ]);
    expect([...resolveEnabledIntegrations(undefined, " openai , ANTHROPIC , ")].sort()).toEqual([
      "langchain",
      "vercel-ai",
    ]);
    expect([...resolveEnabledIntegrations(undefined, "vercelAi")].sort()).toEqual([
      "anthropic",
      "langchain",
      "openai",
    ]);
    expect([...resolveEnabledIntegrations(undefined, "ai")].sort()).toEqual([
      "anthropic",
      "langchain",
      "openai",
    ]);
    expect([...resolveEnabledIntegrations(undefined, "vercel-ai")].sort()).toEqual([
      "anthropic",
      "langchain",
      "openai",
    ]);
    expect([...resolveEnabledIntegrations(undefined, "*")]).toEqual([]);
    expect([...resolveEnabledIntegrations(undefined, "openai, *")]).toEqual([]);
  });

  it("combines InitOptions.instrumentations and STRUCT_DISABLED_INSTRUMENTATIONS", () => {
    expect(
      [...resolveEnabledIntegrations({ openai: false }, "langchain, ai")].sort()
    ).toEqual(["anthropic"]);
  });

  it("isolates hostile outer and nested getters on InitOptions.instrumentations without unhandled rejections", async () => {
    const onRejection = vi.fn();
    process.on("unhandledRejection", onRejection);
    try {
      const outerHostile: Record<string, unknown> = {
        ingestKey: "pk-test",
        endpoint: "http://127.0.0.1:1",
      };
      Object.defineProperty(outerHostile, "instrumentations", {
        get() {
          throw new Error("hostile outer getter");
        },
      });
      const sdk1 = new StructSDK();
      expect(() => sdk1.init(outerHostile as never)).not.toThrow();
      expect(sdk1.initialized).toBe(true);
      await expect(sdk1.ready).resolves.toBeUndefined();
      await sdk1.shutdown(100);

      const nestedHostile: Record<string, unknown> = {};
      Object.defineProperty(nestedHostile, "enabled", {
        get() {
          throw new Error("hostile nested enabled getter");
        },
      });
      Object.defineProperty(nestedHostile, "openai", {
        get() {
          throw new Error("hostile nested openai getter");
        },
      });
      const sdk2 = new StructSDK();
      expect(() =>
        sdk2.init({
          ingestKey: "pk-test",
          endpoint: "http://127.0.0.1:1",
          instrumentations: nestedHostile as never,
        })
      ).not.toThrow();
      expect(sdk2.initialized).toBe(true);
      await expect(sdk2.ready).resolves.toBeUndefined();
      await sdk2.shutdown(100);

      await new Promise((resolve) => setImmediate(resolve));
      expect(onRejection).not.toHaveBeenCalled();
    } finally {
      process.off("unhandledRejection", onRejection);
    }
  });

  it("rolls back cjsHookInstalled on non-writable Module._load and survives frozen provider prototypes on rebind", async () => {
    const state = getGlobalState();
    const prevFlag = state.cjsHookInstalled;
    const modInternal = ((nodeModule as unknown as { Module?: Record<string, unknown> }).Module ??
      (nodeModule as unknown as Record<string, unknown>));
    const origDesc = Object.getOwnPropertyDescriptor(modInternal, "_load");

    // Seed a frozen fake OpenAI module copy to test rebind fault isolation.
    class FakeResponses {
      create() {
        return "ok";
      }
    }
    Object.freeze(FakeResponses.prototype);
    class FakeOpenAI {
      static Responses = FakeResponses;
    }

    const sdk = new StructSDK();
    sdk.init({ ingestKey: "pk-test", endpoint: "http://127.0.0.1:1", instrumentations: false });
    expect(() => openaiIntegration.patchCopy(sdk, { default: FakeOpenAI })).not.toThrow();

    state.cjsHookInstalled = false;
    Object.defineProperty(modInternal, "_load", {
      value: origDesc?.value,
      writable: false,
      configurable: true,
    });
    try {
      await expect(autoInstrument(sdk)).resolves.toBeUndefined();
      expect(state.cjsHookInstalled).toBe(false);
    } finally {
      if (origDesc) Object.defineProperty(modInternal, "_load", origDesc);
      state.cjsHookInstalled = prevFlag;
      await sdk.shutdown(100);
    }
  });
});

describe("in-process opt-out, shutdown ownership, and fallback behavior", () => {
  it("applies opt-out and shutdown ownership checks to already-patched instrumentation", async () => {
    const sdkA = new StructSDK();
    sdkA.init({ ingestKey: "pk-a", endpoint: "http://127.0.0.1:1" });
    const spansA = new InMemorySpanExporter();
    sdkA.addSpanProcessor(new SimpleSpanProcessor(spansA));
    await openaiIntegration.patch(sdkA);

    const client = makeOpenAIClient();
    await client.responses.create({ model: "gpt-5.5", input: "first" });
    expect(spansA.getFinishedSpans().filter((s) => s.name === "chat gpt-5.5")).toHaveLength(1);

    // Initializing SDK B with instrumentations: false deactivates SDK A's active OpenAI context.
    const sdkB = new StructSDK();
    sdkB.init({ ingestKey: "pk-b", endpoint: "http://127.0.0.1:1", instrumentations: false });
    await sdkB.ready;
    spansA.reset();
    await client.responses.create({ model: "gpt-5.5", input: "after-opt-out" });
    expect(spansA.getFinishedSpans()).toHaveLength(0);

    // Rebind to SDK C, then initialize SDK D; shutting down SDK C must NOT disable SDK D.
    const sdkC = new StructSDK();
    sdkC.init({ ingestKey: "pk-c", endpoint: "http://127.0.0.1:1" });
    await sdkC.ready;
    const sdkD = new StructSDK();
    sdkD.init({ ingestKey: "pk-d", endpoint: "http://127.0.0.1:1" });
    await sdkD.ready;
    const spansD = new InMemorySpanExporter();
    sdkD.addSpanProcessor(new SimpleSpanProcessor(spansD));
    await openaiIntegration.patch(sdkD);

    await sdkC.shutdown(100);
    await client.responses.create({ model: "gpt-5.5", input: "under-d" });
    expect(spansD.getFinishedSpans().filter((s) => s.name === "chat gpt-5.5")).toHaveLength(1);

    // Shutting down SDK D (the current owner) deactivates OpenAI instrumentation.
    spansD.reset();
    await sdkD.shutdown(100);
    await client.responses.create({ model: "gpt-5.5", input: "after-d-shutdown" });
    expect(spansD.getFinishedSpans()).toHaveLength(0);

    await sdkA.shutdown(100);
    await sdkB.shutdown(100);
  });

  it("bypasses LangChain suppression for new calls when LangChain is deactivated while keeping provider instrumentation active", async () => {
    const { BaseChatModel } = await import("@langchain/core/language_models/chat_models");
    const { AIMessage } = await import("@langchain/core/messages");

    const sdkA = new StructSDK();
    sdkA.init({ ingestKey: "pk-a", endpoint: "http://127.0.0.1:1" });
    await langchainIntegration.patch(sdkA);
    await openaiIntegration.patch(sdkA);

    const client = makeOpenAIClient();
    class OpenAiBackedChatModel extends BaseChatModel {
      _llmType() {
        return "openai-backed-test";
      }
      async _generate() {
        const resp = await client.responses.create({ model: "gpt-5.5", input: "from-chat-model" });
        return { generations: [{ text: resp.output_text, message: new AIMessage(resp.output_text) }] };
      }
    }

    // Now initialize SDK B with LangChain disabled and OpenAI enabled.
    const sdkB = new StructSDK();
    sdkB.init({
      ingestKey: "pk-b",
      endpoint: "http://127.0.0.1:1",
      instrumentations: { langchain: false, openai: true, anthropic: false, vercelAi: false },
    });
    await sdkB.ready;
    const spansB = new InMemorySpanExporter();
    sdkB.addSpanProcessor(new SimpleSpanProcessor(spansB));

    const model = new OpenAiBackedChatModel({});
    await model.invoke("hello");

    // LangChain is inactive so suppression MUST be bypassed and OpenAI must emit its chat span.
    const names = spansB.getFinishedSpans().map((s) => s.name);
    expect(names).toEqual(["chat gpt-5.5"]);

    await sdkA.shutdown(100);
    await sdkB.shutdown(100);
  });

  it("inherits SDK A's handler for nested returned-runnable streams after SDK B takes over", async () => {
    const { BaseChatModel } = await import("@langchain/core/language_models/chat_models");
    const { AIMessage, AIMessageChunk } = await import("@langchain/core/messages");
    const { ChatGenerationChunk } = await import("@langchain/core/outputs");
    const { RunnableLambda } = await import("@langchain/core/runnables");

    const sdkA = new StructSDK();
    sdkA.init({ ingestKey: "pk-a", endpoint: "http://127.0.0.1:1" });
    const spansA = new InMemorySpanExporter();
    sdkA.addSpanProcessor(new SimpleSpanProcessor(spansA));
    await langchainIntegration.patch(sdkA);
    const handlerA = langchainIntegration.getLangchainHandler()!;

    let releaseLambda!: () => void;
    const lambdaGate = new Promise<void>((resolve) => { releaseLambda = resolve; });
    let lambdaStarted!: () => void;
    const waitLambda = new Promise<void>((resolve) => { lambdaStarted = resolve; });
    let releaseChunk2!: () => void;
    const chunk2Gate = new Promise<void>((resolve) => { releaseChunk2 = resolve; });

    class ReturnedModel extends BaseChatModel {
      _llmType() { return "returned-model-test"; }
      async _generate() { return { generations: [{ text: "ok", message: new AIMessage("ok") }] }; }
      async *_streamResponseChunks() {
        yield new ChatGenerationChunk({ text: "x1", message: new AIMessageChunk("x1") });
        await chunk2Gate;
        yield new ChatGenerationChunk({ text: "x2", message: new AIMessageChunk("x2") });
      }
    }

    const innerModel = new ReturnedModel({});
    const returningLambda = RunnableLambda.from(async () => {
      lambdaStarted();
      await lambdaGate;
      return innerModel;
    });

    const streamPromise = returningLambda.stream("go");
    await waitLambda;

    // Take over with SDK B while A's RunnableLambda is paused before returning innerModel.
    const sdkB = new StructSDK();
    sdkB.init({ ingestKey: "pk-b", endpoint: "http://127.0.0.1:1" });
    await sdkB.ready;
    const spansB = new InMemorySpanExporter();
    sdkB.addSpanProcessor(new SimpleSpanProcessor(spansB));
    const handlerB = langchainIntegration.getLangchainHandler()!;
    expect(handlerB).not.toBe(handlerA);

    // Resume lambda so LangChain invokes innerModel.stream() inside A's run tree, then cancel after first chunk.
    releaseLambda();
    const streamA = await streamPromise;
    const reader = streamA.getReader();
    const first = await reader.read();
    expect(first.done).toBe(false);
    const cancelling = reader.cancel("stop");
    releaseChunk2();
    await cancelling;
    await new Promise((resolve) => setImmediate(resolve));

    expect(handlerA.openRuns).toBe(0);
    expect(handlerB.openRuns).toBe(0);
    expect(spansA.getFinishedSpans().filter((s) => s.name.startsWith("chat "))).toHaveLength(1);
    expect(spansB.getFinishedSpans()).toHaveLength(0);

    await sdkA.shutdown(100);
    await sdkB.shutdown(100);
  });

  it("preserves provider suppression for an in-flight composed stream when SDK B opts out of LangChain mid-stream", async () => {
    const { BaseChatModel } = await import("@langchain/core/language_models/chat_models");
    const { AIMessage, AIMessageChunk } = await import("@langchain/core/messages");
    const { ChatGenerationChunk } = await import("@langchain/core/outputs");
    const { RunnableLambda } = await import("@langchain/core/runnables");

    const sdkA = new StructSDK();
    sdkA.init({ ingestKey: "pk-a", endpoint: "http://127.0.0.1:1" });
    const spansA = new InMemorySpanExporter();
    sdkA.addSpanProcessor(new SimpleSpanProcessor(spansA));
    await langchainIntegration.patch(sdkA);
    await openaiIntegration.patch(sdkA);
    const handlerA = langchainIntegration.getLangchainHandler()!;

    let releaseUpstream!: () => void;
    const upstreamGate = new Promise<void>((resolve) => { releaseUpstream = resolve; });
    let upstreamStarted!: () => void;
    const waitUpstream = new Promise<void>((resolve) => { upstreamStarted = resolve; });
    let releaseChunk2!: () => void;
    const chunk2Gate = new Promise<void>((resolve) => { releaseChunk2 = resolve; });

    const client = makeOpenAIClient();
    class OpenAiStreamModel extends BaseChatModel {
      _llmType() { return "optout-midstream-test"; }
      async _generate() {
        const text = (await client.responses.create({ model: "gpt-5.5", input: "gen" })).output_text;
        return { generations: [{ text, message: new AIMessage(text) }] };
      }
      async *_streamResponseChunks() {
        const text = (await client.responses.create({ model: "gpt-5.5", input: "stream" })).output_text;
        yield new ChatGenerationChunk({ text: text.slice(0, 1), message: new AIMessageChunk(text.slice(0, 1)) });
        await chunk2Gate;
        yield new ChatGenerationChunk({ text: text.slice(1), message: new AIMessageChunk(text.slice(1)) });
      }
    }

    const upstream = RunnableLambda.from(async (x: string) => {
      upstreamStarted();
      await upstreamGate;
      return x;
    });
    const model = new OpenAiStreamModel({});
    const chain = upstream.pipe(model);

    const streamPromise = chain.stream("hello");
    await waitUpstream;

    // SDK B opts out of LangChain while keeping OpenAI enabled!
    const sdkB = new StructSDK();
    sdkB.init({
      ingestKey: "pk-b",
      endpoint: "http://127.0.0.1:1",
      instrumentations: { langchain: false, openai: true, anthropic: false, vercelAi: false },
    });
    await sdkB.ready;
    const spansB = new InMemorySpanExporter();
    sdkB.addSpanProcessor(new SimpleSpanProcessor(spansB));

    // Resume A's composed stream, read first chunk, and cancel: B must NOT emit a duplicate OpenAI span.
    releaseUpstream();
    const streamA = await streamPromise;
    const reader = streamA.getReader();
    await reader.read();
    const cancelling = reader.cancel("stop");
    releaseChunk2();
    await cancelling;
    await new Promise((resolve) => setImmediate(resolve));

    expect(handlerA.openRuns).toBe(0);
    expect(spansA.getFinishedSpans().filter((s) => s.name.startsWith("chat "))).toHaveLength(1);
    expect(spansB.getFinishedSpans()).toHaveLength(0);

    // A genuinely new direct call under B DOES emit its OpenAI provider span.
    await model.invoke("brand-new-under-b");
    expect(spansB.getFinishedSpans().map((s) => s.name)).toEqual(["chat gpt-5.5"]);

    await sdkA.shutdown(100);
    await sdkB.shutdown(100);
  });

  it("restores Anthropic create when stream is non-writable (partial installation)", async () => {
    const WRAPPED = Symbol.for("struct.wrapped");
    class PartialMessages {
      create() { return "orig-create"; }
      stream() { return "orig-stream"; }
    }
    const origCreate = PartialMessages.prototype.create;
    Object.defineProperty(PartialMessages.prototype, "stream", {
      value: PartialMessages.prototype.stream,
      writable: false,
      configurable: true,
    });
    class FakeAnthropic {
      static Messages = PartialMessages;
    }

    const sdk = new StructSDK();
    sdk.init({ ingestKey: "pk-partial", endpoint: "http://127.0.0.1:1", instrumentations: false });
    expect(anthropicIntegration.patchCopy(sdk, { default: FakeAnthropic })).toBe(true);
    expect((PartialMessages.prototype.create as unknown as Record<symbol, unknown>)[WRAPPED]).toBe(true);
    await anthropicIntegration.unpatch();
    expect(PartialMessages.prototype.create).toBe(origCreate);
    await sdk.shutdown(100);
  });

  it("keeps composed LangChain stream descendants on SDK A's handler when SDK B initializes mid-stream", async () => {
    const { BaseChatModel } = await import("@langchain/core/language_models/chat_models");
    const { AIMessage, AIMessageChunk } = await import("@langchain/core/messages");
    const { ChatGenerationChunk } = await import("@langchain/core/outputs");
    const { RunnableLambda } = await import("@langchain/core/runnables");

    const sdkA = new StructSDK();
    sdkA.init({ ingestKey: "pk-a", endpoint: "http://127.0.0.1:1" });
    const spansA = new InMemorySpanExporter();
    sdkA.addSpanProcessor(new SimpleSpanProcessor(spansA));
    await langchainIntegration.patch(sdkA);
    const handlerA = langchainIntegration.getLangchainHandler()!;

    let releaseUpstream!: () => void;
    const upstreamGate = new Promise<void>((resolve) => {
      releaseUpstream = resolve;
    });
    let upstreamStarted!: () => void;
    const waitUpstream = new Promise<void>((resolve) => {
      upstreamStarted = resolve;
    });
    let releaseSecondChunk!: () => void;
    const chunkGate = new Promise<void>((resolve) => {
      releaseSecondChunk = resolve;
    });

    class TwoChunkModel extends BaseChatModel {
      _llmType() {
        return "composed-test";
      }
      async _generate() {
        return { generations: [{ text: "ok", message: new AIMessage("ok") }] };
      }
      async *_streamResponseChunks() {
        yield new ChatGenerationChunk({ text: "c1", message: new AIMessageChunk("c1") });
        await chunkGate;
        yield new ChatGenerationChunk({ text: "c2", message: new AIMessageChunk("c2") });
      }
    }

    const upstream = RunnableLambda.from(async (input: string) => {
      upstreamStarted();
      await upstreamGate;
      return input;
    });
    const model = new TwoChunkModel({});
    const chain = upstream.pipe(model);

    const streamPromise = chain.stream("hello");
    await waitUpstream;

    // Initialize SDK B while A's composed stream is paused BEFORE the downstream model starts.
    const sdkB = new StructSDK();
    sdkB.init({ ingestKey: "pk-b", endpoint: "http://127.0.0.1:1" });
    await sdkB.ready;
    const spansB = new InMemorySpanExporter();
    sdkB.addSpanProcessor(new SimpleSpanProcessor(spansB));
    const handlerB = langchainIntegration.getLangchainHandler()!;
    expect(handlerB).not.toBe(handlerA);

    // Resume A's chain, read first chunk, then cancel A's stream.
    releaseUpstream();
    const streamA = await streamPromise;
    const readerA = streamA.getReader();
    const first = await readerA.read();
    expect(first.done).toBe(false);
    const cancelling = readerA.cancel("stop");
    releaseSecondChunk();
    await cancelling;
    await new Promise((resolve) => setImmediate(resolve));

    // A's descendant model run stayed on handler A (no duplicate injection into B), and both handlers have 0 open runs.
    expect(handlerA.openRuns).toBe(0);
    expect(handlerB.openRuns).toBe(0);
    expect(spansB.getFinishedSpans()).toHaveLength(0);
    expect(spansA.getFinishedSpans().filter((s) => s.name.startsWith("chat "))).toHaveLength(1);

    // An unrelated brand-new stream runs under SDK B and completes normally.
    const modelB = new TwoChunkModel({});
    let textB = "";
    for await (const chunk of await modelB.stream("world")) {
      textB += String(chunk.content);
    }
    expect(textB).toBe("c1c2");
    expect(handlerB.openRuns).toBe(0);
    expect(spansB.getFinishedSpans().filter((s) => s.name.startsWith("chat "))).toHaveLength(1);

    await sdkA.shutdown(100);
    await sdkB.shutdown(100);
  });

  it("pins the owning LangChain handler to in-flight streams across rebind so cancellation ends SDK A's spans", async () => {
    const { BaseChatModel } = await import("@langchain/core/language_models/chat_models");
    const { AIMessage, AIMessageChunk } = await import("@langchain/core/messages");
    const { ChatGenerationChunk } = await import("@langchain/core/outputs");

    const sdkA = new StructSDK();
    sdkA.init({ ingestKey: "pk-a", endpoint: "http://127.0.0.1:1" });
    const spansA = new InMemorySpanExporter();
    sdkA.addSpanProcessor(new SimpleSpanProcessor(spansA));
    await langchainIntegration.patch(sdkA);
    const handlerA = langchainIntegration.getLangchainHandler()!;

    let releaseSecond!: () => void;
    const gate = new Promise<void>((resolve) => {
      releaseSecond = resolve;
    });

    class SlowChatModel extends BaseChatModel {
      _llmType() {
        return "slow-test";
      }
      async _generate() {
        return { generations: [{ text: "ok", message: new AIMessage("ok") }] };
      }
      async *_streamResponseChunks() {
        yield new ChatGenerationChunk({ text: "first", message: new AIMessageChunk("first") });
        await gate;
        yield new ChatGenerationChunk({ text: "second", message: new AIMessageChunk("second") });
      }
    }

    const model = new SlowChatModel({});
    const stream = await model.stream("hello");
    const reader = stream.getReader();
    const first = await reader.read();
    expect(first.done).toBe(false);
    expect(handlerA.openRuns).toBeGreaterThan(0);

    // Initialize SDK B while SDK A's stream is still open (replaces active LangChain handler).
    const sdkB = new StructSDK();
    sdkB.init({ ingestKey: "pk-b", endpoint: "http://127.0.0.1:1" });
    await sdkB.ready;
    expect(langchainIntegration.getLangchainHandler()).not.toBe(handlerA);

    // Cancel SDK A's stream: its pinned handlerA must cancel its runs and end SDK A's span.
    const cancelling = reader.cancel("done");
    releaseSecond();
    await cancelling;
    await new Promise((resolve) => setImmediate(resolve));
    expect(handlerA.openRuns).toBe(0);
    expect(spansA.getFinishedSpans().length).toBeGreaterThan(0);

    await sdkA.shutdown(100);
    await sdkB.shutdown(100);
  });

  it("falls back to direct ESM patching when module.registerHooks is unavailable (Node 18/20), honoring opt-out and fencing stale fallback ownership", async () => {
    const sdk = new StructSDK();
    sdk.init({ ingestKey: "pk-fallback", endpoint: "http://127.0.0.1:1", instrumentations: false });
    patchedIntegrations.clear();
    await autoInstrument(sdk, { anthropic: false, langchain: false, vercelAi: false }, { _registerHooks: null });
    expect(patchedIntegrations.has("openai")).toBe(true);
    expect(patchedIntegrations.has("anthropic")).toBe(false);
    expect(patchedIntegrations.has("langchain")).toBe(false);
    expect(patchedIntegrations.has("vercel-ai")).toBe(false);
    await sdk.shutdown(100);

    // Race fencing: start fallback for SDK A, immediately disable with SDK B before A's fallback settles.
    const sdkA = new StructSDK();
    sdkA.init({ ingestKey: "pk-a", endpoint: "http://127.0.0.1:1", instrumentations: false });
    const spansA = new InMemorySpanExporter();
    sdkA.addSpanProcessor(new SimpleSpanProcessor(spansA));
    const pendingFallback = autoInstrument(sdkA, undefined, { _registerHooks: null });

    const sdkB = new StructSDK();
    sdkB.init({ ingestKey: "pk-b", endpoint: "http://127.0.0.1:1", instrumentations: false });
    await sdkB.ready;
    await pendingFallback;

    const client = makeOpenAIClient();
    await client.responses.create({ model: "gpt-5.5", input: "after-fenced-opt-out" });
    expect(spansA.getFinishedSpans()).toHaveLength(0);

    await sdkA.shutdown(100);
    await sdkB.shutdown(100);
  });
});

describe("lazy AI-library auto-instrumentation (real child processes)", () => {
  it("ESM init() does not eagerly load any AI library, and lazily instruments only what the app imports", async () => {
    const sink = await OtlpSink.start();
    try {
      const script = `
        import { registerHooks } from "node:module";
        const loadedUrls = [];
        registerHooks({
          load(url, context, next) {
            loadedUrls.push(url);
            return next(url, context);
          },
        });
        const aiLoaded = () => {
          const matched = new Set();
          for (const url of loadedUrls) {
            if (url.includes("/node_modules/openai/")) matched.add("openai");
            if (url.includes("/node_modules/@anthropic-ai/")) matched.add("anthropic");
            if (url.includes("/node_modules/@langchain/core/")) matched.add("langchain");
            if (url.includes("/node_modules/ai/")) matched.add("ai");
            if (url.includes("/node_modules/@ai-sdk/otel/")) matched.add("@ai-sdk/otel");
          }
          return [...matched].sort();
        };

        const beforeExitCount = process.listenerCount("beforeExit");
        const { StructSDK } = await import(${JSON.stringify(esmEntry)});
        const sdk = new StructSDK();
        sdk.init({ ingestKey: "pk-test", endpoint: ${JSON.stringify(sink.endpoint)}, serviceName: "lazy-esm" });
        await sdk.ready;

        const afterInitLoaded = aiLoaded();
        const afterInitBeforeExit = process.listenerCount("beforeExit") - beforeExitCount;

        // Now lazily import ONLY openai and make one call.
        const { default: OpenAI } = await import("openai");
        const afterOpenaiLoaded = aiLoaded();
        const openaiBody = {
          id: "resp_lazy",
          object: "response",
          created_at: 1700000000,
          status: "completed",
          model: "gpt-5.5",
          output: [{ type: "message", id: "m1", status: "completed", role: "assistant", content: [{ type: "output_text", text: "lazy-ok", annotations: [] }] }],
          usage: { input_tokens: 5, output_tokens: 2, total_tokens: 7 },
          incomplete_details: null,
        };
        const client = new OpenAI({
          apiKey: "sk-test",
          maxRetries: 0,
          fetch: async () => new Response(JSON.stringify(openaiBody), { status: 200, headers: { "content-type": "application/json" } }),
        });
        const text = await sdk.agent({ name: "lazy-agent" }, async () =>
          (await client.responses.create({ model: "gpt-5.5", input: "hi" })).output_text
        );
        await sdk.shutdown(5000);
        console.log(JSON.stringify({ afterInitLoaded, afterOpenaiLoaded, afterInitBeforeExit, text }));
      `;
      const run = await runChild(["--input-type=module", "-e", script]);
      expect(run.status, run.stderr).toBe(0);
      const report = JSON.parse(run.stdout.trim().split("\n").at(-1)!) as {
        afterInitLoaded: string[];
        afterOpenaiLoaded: string[];
        afterInitBeforeExit: number;
        text: string;
      };
      expect(report.afterInitLoaded).toEqual([]);
      expect(report.afterOpenaiLoaded).toEqual(["openai"]);
      expect(report.afterInitBeforeExit).toBe(0);
      expect(report.text).toBe("lazy-ok");

      const spans = sink.to("/v1/traces").flatMap((r) => itemsOf(decodeTraces(r.body)));
      expect(spans.map((s) => s.name).sort()).toEqual(["chat gpt-5.5", "invoke_agent lazy-agent"]);
    } finally {
      await sink.close();
    }
  }, 30_000);

  it("CJS init() does not eagerly load unused AI libraries, patches pre-loaded and lazily required libraries", async () => {
    const sink = await OtlpSink.start();
    try {
      const script = `
        const aiCached = () => {
          const matched = new Set();
          for (const key of Object.keys(require.cache)) {
            const p = key.replace(/\\\\/g, "/");
            if (p.includes("/node_modules/openai/")) matched.add("openai");
            if (p.includes("/node_modules/@anthropic-ai/")) matched.add("anthropic");
            if (p.includes("/node_modules/@langchain/core/")) matched.add("langchain");
            if (p.includes("/node_modules/ai/")) matched.add("ai");
            if (p.includes("/node_modules/@ai-sdk/otel/")) matched.add("@ai-sdk/otel");
          }
          return [...matched].sort();
        };

        // Pre-load openai BEFORE init(); do not load anthropic, langchain, or ai.
        const openaiMod = require("openai");
        const OpenAI = openaiMod.default ?? openaiMod.OpenAI ?? openaiMod;
        const { StructSDK } = require(${JSON.stringify(cjsEntry)});
        const sdk = new StructSDK();
        sdk.init({ ingestKey: "pk-test", endpoint: ${JSON.stringify(sink.endpoint)}, serviceName: "lazy-cjs" });

        (async () => {
          await sdk.ready;
          const afterInitCached = aiCached();
          const WRAPPED = Symbol.for("struct.wrapped");
          const preloadedWrapped = OpenAI.Responses.prototype.create[WRAPPED] === true;

          // Now lazily require @anthropic-ai/sdk AFTER init().
          const anthropicMod = require("@anthropic-ai/sdk");
          const Anthropic = anthropicMod.default ?? anthropicMod.Anthropic ?? anthropicMod;
          const afterAnthropicCached = aiCached();
          const lazyWrapped = Anthropic.Messages.prototype.create[WRAPPED] === true;

          const anthropicBody = {
            id: "msg_lazy",
            type: "message",
            role: "assistant",
            model: "claude-sonnet-4-5",
            content: [{ type: "text", text: "ok" }],
            stop_reason: "end_turn",
            stop_sequence: null,
            usage: { input_tokens: 4, output_tokens: 1 },
          };
          const client = new Anthropic({
            apiKey: "sk-ant-test",
            maxRetries: 0,
            fetch: async () => new Response(JSON.stringify(anthropicBody), { status: 200, headers: { "content-type": "application/json" } }),
          });
          await sdk.agent({ name: "cjs-lazy" }, () =>
            client.messages.create({ model: "claude-sonnet-4-5", max_tokens: 16, messages: [{ role: "user", content: "hi" }] })
          );
          await sdk.shutdown(5000);
          console.log(JSON.stringify({ afterInitCached, afterAnthropicCached, preloadedWrapped, lazyWrapped }));
        })();
      `;
      const run = await runChild(["-e", script]);
      expect(run.status, run.stderr).toBe(0);
      const report = JSON.parse(run.stdout.trim().split("\n").at(-1)!) as {
        afterInitCached: string[];
        afterAnthropicCached: string[];
        preloadedWrapped: boolean;
        lazyWrapped: boolean;
      };
      expect(report.afterInitCached).toEqual(["openai"]);
      expect(report.afterAnthropicCached).toEqual(["anthropic", "openai"]);
      expect(report.preloadedWrapped).toBe(true);
      expect(report.lazyWrapped).toBe(true);

      const spans = sink.to("/v1/traces").flatMap((r) => itemsOf(decodeTraces(r.body)));
      expect(spans.map((s) => s.name).sort()).toEqual([
        "chat claude-sonnet-4-5",
        "invoke_agent cjs-lazy",
      ]);
    } finally {
      await sink.close();
    }
  }, 30_000);

  it("uses async Vercel AI fallback under --no-experimental-require-module without eagerly loading other unused peers", async () => {
    const sink = await OtlpSink.start();
    try {
      const res = await runChild([
        "--no-experimental-require-module",
        "--input-type=module",
        "-e",
        `
        import { StructSDK } from ${JSON.stringify(esmEntry)};
        const sdk = new StructSDK();
        sdk.init({
          ingestKey: "pk-no-req-mod",
          endpoint: ${JSON.stringify(sink.endpoint)},
          serviceName: "no-req-mod",
          observations: false,
        });
        await sdk.ready;
        const { generateText } = await import("ai");
        const mockModel = {
          specificationVersion: "v3",
          provider: "mock.chat",
          modelId: "no-req-mod-model",
          supportedUrls: {},
          async doGenerate() {
            return {
              content: [{ type: "text", text: "no-req-mod-ok" }],
              finishReason: { unified: "stop", raw: "stop" },
              usage: {
                inputTokens: { total: 4, noCache: 4, cacheRead: 0, cacheWrite: 0 },
                outputTokens: { total: 2, text: 2, reasoning: 0 },
              },
              warnings: [],
            };
          },
        };
        const r = await generateText({ model: mockModel, prompt: "hi" });
        await sdk.shutdown(5000);
        console.log(JSON.stringify({
          requireModule: process.features?.require_module,
          text: r.text,
        }));
        `,
      ]);
      expect(res.status, res.stderr).toBe(0);
      expect(JSON.parse(res.stdout.trim().split("\n").at(-1)!)).toEqual({
        requireModule: false,
        text: "no-req-mod-ok",
      });
      const spans = sink.to("/v1/traces").flatMap((r) => itemsOf(decodeTraces(r.body)));
      expect(spans.filter((s) => s.name === "chat no-req-mod-model")).toHaveLength(1);
    } finally {
      await sink.close();
    }
  }, 30_000);

  it("lazily materializes Vercel AI SDK integration on first call without loading ai or @ai-sdk/otel at init()", async () => {
    const sink = await OtlpSink.start();
    try {
      const script = `
        import { registerHooks } from "node:module";
        const loadedUrls = [];
        registerHooks({
          load(url, context, next) {
            loadedUrls.push(url);
            return next(url, context);
          },
        });
        const loaded = () =>
          ["ai", "@ai-sdk/otel"].filter((pkg) =>
            loadedUrls.some((u) => u.includes("/node_modules/" + pkg + "/"))
          );

        const { StructSDK } = await import(${JSON.stringify(esmEntry)});
        const sdk = new StructSDK();
        sdk.init({ ingestKey: "pk-test", endpoint: ${JSON.stringify(sink.endpoint)}, serviceName: "lazy-ai" });
        await sdk.ready;
        const afterInit = loaded();

        const { generateText } = await import("ai");
        const { MockLanguageModelV4 } = await import("ai/test");
        const model = new MockLanguageModelV4({
          provider: "openai.responses",
          modelId: "gpt-4.1-mini",
          doGenerate: async () => ({
            warnings: [],
            response: { id: "resp_1", modelId: "gpt-4.1-mini", timestamp: new Date(0) },
            content: [{ type: "text", text: "hello" }],
            finishReason: { unified: "stop", raw: "stop" },
            usage: {
              inputTokens: { total: 3, noCache: 3, cacheRead: 0, cacheWrite: 0 },
              outputTokens: { total: 1, text: 1, reasoning: 0 },
            },
          }),
        });
        const result = await sdk.agent({ name: "ai-lazy-agent" }, () =>
          generateText({ model, prompt: "hi", maxRetries: 0 })
        );
        const afterCall = loaded();
        await sdk.shutdown(5000);
        console.log(JSON.stringify({ afterInit, afterCall, text: result.text }));
      `;
      const run = await runChild(["--input-type=module", "-e", script]);
      expect(run.status, run.stderr).toBe(0);
      const report = JSON.parse(run.stdout.trim().split("\n").at(-1)!) as {
        afterInit: string[];
        afterCall: string[];
        text: string;
      };
      expect(report.afterInit).toEqual([]);
      expect(report.afterCall).toEqual(["ai", "@ai-sdk/otel"]);
      expect(report.text).toBe("hello");

      const spans = sink.to("/v1/traces").flatMap((r) => itemsOf(decodeTraces(r.body)));
      expect(spans.some((s) => s.name === "invoke_agent ai-lazy-agent")).toBe(true);
      expect(spans.some((s) => s.name === "chat gpt-4.1-mini")).toBe(true);
    } finally {
      await sink.close();
    }
  }, 30_000);

  it("ESM --import preload intercepts static import OpenAI from 'openai' in app entry without loading unused peers", async () => {
    const sink = await OtlpSink.start();
    const dir = mkdtempSync(path.join(packageDir, "node_modules", ".esm-preload-test-"));
    try {
      const preloadFile = path.join(dir, "preload.mjs");
      const appFile = path.join(dir, "app.mjs");
      writeFileSync(
        preloadFile,
        `
        import { registerHooks } from "node:module";
        const loadedUrls = [];
        globalThis.__loadedUrls = loadedUrls;
        registerHooks({
          load(url, ctx, next) {
            loadedUrls.push(url);
            return next(url, ctx);
          },
        });
        import { struct } from ${JSON.stringify(esmEntry)};
        struct.init({ ingestKey: "pk-test", endpoint: ${JSON.stringify(sink.endpoint)}, serviceName: "preload-esm" });
        await struct.ready;
        `
      );
      writeFileSync(
        appFile,
        `
        import OpenAI from "openai";
        import { struct } from ${JSON.stringify(esmEntry)};
        const body = {
          id: "resp_preload",
          object: "response",
          created_at: 1700000000,
          status: "completed",
          model: "gpt-5.5",
          output: [{ type: "message", id: "m1", status: "completed", role: "assistant", content: [{ type: "output_text", text: "preload-ok", annotations: [] }] }],
          usage: { input_tokens: 6, output_tokens: 2, total_tokens: 8 },
          incomplete_details: null,
        };
        const client = new OpenAI({
          apiKey: "sk-test",
          maxRetries: 0,
          fetch: async () => new Response(JSON.stringify(body), { status: 200, headers: { "content-type": "application/json" } }),
        });
        const text = await struct.agent({ name: "preload-agent" }, async () =>
          (await client.responses.create({ model: "gpt-5.5", input: "hi" })).output_text
        );
        await struct.shutdown(5000);
        const unused = ["@anthropic-ai/", "@langchain/core/", "/node_modules/ai/", "/node_modules/@ai-sdk/otel/"].filter((p) =>
          globalThis.__loadedUrls.some((u) => u.includes(p))
        );
        console.log(JSON.stringify({ text, unused }));
        `
      );
      const run = await runChild(["--import", preloadFile, appFile]);
      expect(run.status, run.stderr).toBe(0);
      const report = JSON.parse(run.stdout.trim().split("\n").at(-1)!) as { text: string; unused: string[] };
      expect(report).toEqual({ text: "preload-ok", unused: [] });
      const spans = sink.to("/v1/traces").flatMap((r) => itemsOf(decodeTraces(r.body)));
      expect(spans.map((s) => s.name).sort()).toEqual(["chat gpt-5.5", "invoke_agent preload-agent"]);
    } finally {
      rmSync(dir, { recursive: true, force: true });
      await sink.close();
    }
  }, 30_000);

  it("mixed ESM and CJS copies share ownership and opt-out state", async () => {
    const sinkA = await OtlpSink.start();
    const sinkB = await OtlpSink.start();
    try {
      const script = `
        import { createRequire } from "node:module";
        const req = createRequire(import.meta.url);
        const { StructSDK: EsmSDK } = await import(${JSON.stringify(esmEntry)});
        const { StructSDK: CjsSDK } = req(${JSON.stringify(cjsEntry)});

        const sdkA = new EsmSDK();
        sdkA.init({ ingestKey: "pk-a", endpoint: ${JSON.stringify(sinkA.endpoint)}, serviceName: "esm-copy" });
        await sdkA.ready;

        const openaiMod = req("openai");
        const OpenAI = openaiMod.default ?? openaiMod.OpenAI ?? openaiMod;
        const body = {
          id: "resp_mix",
          object: "response",
          created_at: 1700000000,
          status: "completed",
          model: "gpt-5.5",
          output: [{ type: "message", id: "m1", status: "completed", role: "assistant", content: [{ type: "output_text", text: "ok", annotations: [] }] }],
          usage: { input_tokens: 3, output_tokens: 1, total_tokens: 4 },
          incomplete_details: null,
        };
        const client = new OpenAI({
          apiKey: "sk-test",
          maxRetries: 0,
          fetch: async () => new Response(JSON.stringify(body), { status: 200, headers: { "content-type": "application/json" } }),
        });

        await client.responses.create({ model: "gpt-5.5", input: "before-opt-out" });
        const vercelBefore = (globalThis.AI_SDK_TELEMETRY_INTEGRATIONS ?? []).length;

        // CJS copy disables all instrumentations — must deactivate ESM copy's wrapper and Vercel registry entry.
        const sdkB = new CjsSDK();
        sdkB.init({ ingestKey: "pk-b", endpoint: ${JSON.stringify(sinkB.endpoint)}, serviceName: "cjs-copy", instrumentations: false });
        await sdkB.ready;
        const vercelAfter = (globalThis.AI_SDK_TELEMETRY_INTEGRATIONS ?? []).length;

        await client.responses.create({ model: "gpt-5.5", input: "after-opt-out" });
        await sdkA.shutdown(5000);
        await sdkB.shutdown(5000);
        console.log(JSON.stringify({ vercelBefore, vercelAfter }));
      `;
      const run = await runChild(["--input-type=module", "-e", script]);
      expect(run.status, run.stderr).toBe(0);
      const report = JSON.parse(run.stdout.trim().split("\n").at(-1)!) as { vercelBefore: number; vercelAfter: number };
      expect(report.vercelBefore).toBe(1);
      expect(report.vercelAfter).toBe(0);

      const spansA = sinkA.to("/v1/traces").flatMap((r) => itemsOf(decodeTraces(r.body)));
      const spansB = sinkB.to("/v1/traces").flatMap((r) => itemsOf(decodeTraces(r.body)));
      // Exactly one span before CJS opted out; zero spans after.
      expect(spansA.map((s) => s.name)).toEqual(["chat gpt-5.5"]);
      expect(spansB).toEqual([]);
    } finally {
      await sinkA.close();
      await sinkB.close();
    }
  }, 30_000);

  it("bundled Vercel AI SDK without node_modules/ai emits inference spans when @ai-sdk/otel is available", async () => {
    const esbuild = await import("esbuild");
    const sink = await OtlpSink.start();
    const dir = mkdtempSync(path.join(tmpdir(), "struct-bundled-ai-"));
    try {
      const entryFile = path.join(dir, "app.mjs");
      const outFile = path.join(dir, "bundle.mjs");
      writeFileSync(
        entryFile,
        `
        import { generateText } from "ai";
        import { MockLanguageModelV4 } from "ai/test";
        import { StructSDK } from ${JSON.stringify(esmEntry)};

        const sdk = new StructSDK();
        sdk.init({ ingestKey: "pk-test", endpoint: ${JSON.stringify(sink.endpoint)}, serviceName: "bundled-ai" });
        await sdk.ready;

        const model = new MockLanguageModelV4({
          provider: "openai.responses",
          modelId: "gpt-4.1-mini",
          doGenerate: async () => ({
            warnings: [],
            response: { id: "resp_bundled", modelId: "gpt-4.1-mini", timestamp: new Date(0) },
            content: [{ type: "text", text: "bundled-ai-ok" }],
            finishReason: { unified: "stop", raw: "stop" },
            usage: {
              inputTokens: { total: 4, noCache: 4, cacheRead: 0, cacheWrite: 0 },
              outputTokens: { total: 2, text: 2, reasoning: 0 },
            },
          }),
        });
        const result = await generateText({ model, prompt: "hi", maxRetries: 0 });
        await sdk.shutdown(5000);
        console.log(JSON.stringify({ text: result.text }));
        `
      );
      await esbuild.build({
        entryPoints: [entryFile],
        outfile: outFile,
        bundle: true,
        format: "esm",
        platform: "node",
        banner: {
          js: 'import { createRequire as __structTestCreateRequire } from "node:module"; const require = __structTestCreateRequire(import.meta.url);',
        },
        nodePaths: [path.join(packageDir, "node_modules")],
        external: [esmEntry, "node:*"],
      });
      // Run from /tmp with NO node_modules/ai accessible via cwd; @struct-ai/sdk resolves @ai-sdk/otel from its own tree.
      const run = await new Promise<{ status: number | null; stdout: string; stderr: string }>((resolve) => {
        const child = spawn(process.execPath, [outFile], {
          cwd: dir,
          env: { PATH: process.env.PATH },
        });
        let stdout = "";
        let stderr = "";
        child.stdout.on("data", (chunk: Buffer) => { stdout += chunk.toString(); });
        child.stderr.on("data", (chunk: Buffer) => { stderr += chunk.toString(); });
        const timer = setTimeout(() => child.kill("SIGKILL"), 25_000);
        child.on("close", (status) => { clearTimeout(timer); resolve({ status, stdout, stderr }); });
      });
      expect(run.status, run.stderr).toBe(0);
      const report = JSON.parse(run.stdout.trim().split("\n").at(-1)!) as { text: string };
      expect(report.text).toBe("bundled-ai-ok");
      const spans = sink.to("/v1/traces").flatMap((r) => itemsOf(decodeTraces(r.body)));
      expect(spans.filter((s) => s.name === "chat gpt-4.1-mini")).toHaveLength(1);
    } finally {
      rmSync(dir, { recursive: true, force: true });
      await sink.close();
    }
  }, 30_000);

  it("ESM and CJS public subpath openai/client are intercepted lazily without loading unused peers", async () => {
    const sink = await OtlpSink.start();
    try {
      const esmScript = `
        import { registerHooks } from "node:module";
        const loadedUrls = [];
        registerHooks({
          load(url, ctx, next) {
            loadedUrls.push(url);
            return next(url, ctx);
          },
        });
        const { StructSDK } = await import(${JSON.stringify(esmEntry)});
        const sdk = new StructSDK();
        sdk.init({ ingestKey: "pk-sub", endpoint: ${JSON.stringify(sink.endpoint)}, serviceName: "subpath-esm" });
        await sdk.ready;
        const { OpenAI } = await import("openai/client");
        const body = {
          id: "resp_sub_esm",
          object: "response",
          created_at: 1700000000,
          status: "completed",
          model: "gpt-5.5",
          output: [{ type: "message", id: "m1", status: "completed", role: "assistant", content: [{ type: "output_text", text: "sub-esm-ok", annotations: [] }] }],
          usage: { input_tokens: 4, output_tokens: 2, total_tokens: 6 },
          incomplete_details: null,
        };
        const client = new OpenAI({
          apiKey: "sk-test",
          maxRetries: 0,
          fetch: async () => new Response(JSON.stringify(body), { status: 200, headers: { "content-type": "application/json" } }),
        });
        const text = (await client.responses.create({ model: "gpt-5.5", input: "hi" })).output_text;
        await sdk.shutdown(5000);
        const unused = ["@anthropic-ai/", "@langchain/core/", "/node_modules/ai/", "/node_modules/@ai-sdk/otel/"].filter((p) =>
          loadedUrls.some((u) => u.includes(p))
        );
        console.log(JSON.stringify({ text, unused }));
      `;
      const esmRun = await runChild(["--input-type=module", "-e", esmScript]);
      expect(esmRun.status, esmRun.stderr).toBe(0);
      expect(JSON.parse(esmRun.stdout.trim().split("\n").at(-1)!)).toEqual({ text: "sub-esm-ok", unused: [] });

      const cjsScript = `
        const { StructSDK } = require(${JSON.stringify(cjsEntry)});
        const sdk = new StructSDK();
        sdk.init({ ingestKey: "pk-sub", endpoint: ${JSON.stringify(sink.endpoint)}, serviceName: "subpath-cjs" });
        (async () => {
          await sdk.ready;
          const { OpenAI } = require("openai/client");
          const body = {
            id: "resp_sub_cjs",
            object: "response",
            created_at: 1700000000,
            status: "completed",
            model: "gpt-5.5",
            output: [{ type: "message", id: "m1", status: "completed", role: "assistant", content: [{ type: "output_text", text: "sub-cjs-ok", annotations: [] }] }],
            usage: { input_tokens: 4, output_tokens: 2, total_tokens: 6 },
            incomplete_details: null,
          };
          const client = new OpenAI({
            apiKey: "sk-test",
            maxRetries: 0,
            fetch: async () => new Response(JSON.stringify(body), { status: 200, headers: { "content-type": "application/json" } }),
          });
          const text = (await client.responses.create({ model: "gpt-5.5", input: "hi" })).output_text;
          await sdk.shutdown(5000);
          const unused = ["@anthropic-ai/", "@langchain/core/", "/node_modules/ai/"].filter((p) =>
            Object.keys(require.cache).some((k) => k.replace(/\\\\/g, "/").includes(p))
          );
          console.log(JSON.stringify({ text, unused }));
        })();
      `;
      const cjsRun = await runChild(["-e", cjsScript]);
      expect(cjsRun.status, cjsRun.stderr).toBe(0);
      expect(JSON.parse(cjsRun.stdout.trim().split("\n").at(-1)!)).toEqual({ text: "sub-cjs-ok", unused: [] });

      const spans = sink.to("/v1/traces").flatMap((r) => itemsOf(decodeTraces(r.body)));
      expect(spans.filter((s) => s.name === "chat gpt-5.5")).toHaveLength(2);
    } finally {
      await sink.close();
    }
  }, 30_000);

  it("shared AsyncLocalStorage bridges LangChain stream cleanup and provider suppression across ESM and CJS SDK copies", async () => {
    const sinkB = await OtlpSink.start();
    try {
      const script = `
        import { createRequire } from "node:module";
        const req = createRequire(import.meta.url);
        const { StructSDK: EsmSDK } = await import(${JSON.stringify(esmEntry)});
        const { StructSDK: CjsSDK } = req(${JSON.stringify(cjsEntry)});

        // Load ALL LangChain modules and OpenAI under ESM SDK A so A installs every wrapper.
        const sdkA = new EsmSDK();
        sdkA.init({ ingestKey: "pk-a", endpoint: "http://127.0.0.1:1", serviceName: "ctx-a" });
        await sdkA.ready;
        const { default: OpenAI } = await import("openai");
        const { BaseChatModel } = await import("@langchain/core/language_models/chat_models");
        const { AIMessage, AIMessageChunk } = await import("@langchain/core/messages");
        const { ChatGenerationChunk } = await import("@langchain/core/outputs");
        await import("@langchain/core/utils/stream");
        await import("@langchain/core/runnables");

        // Now initialize CJS SDK B; cached wrappers come from A, handler and ownership belong to B.
        const sdkB = new CjsSDK();
        sdkB.init({ ingestKey: "pk-b", endpoint: ${JSON.stringify(sinkB.endpoint)}, serviceName: "ctx-b" });
        await sdkB.ready;
        const lcCjs = req(${JSON.stringify(path.join(packageDir, "dist", "commonjs", "integrations", "langchain.js"))});

        const openaiBody = {
          id: "resp_cross",
          object: "response",
          created_at: 1700000000,
          status: "completed",
          model: "gpt-5.5",
          output: [{ type: "message", id: "m1", status: "completed", role: "assistant", content: [{ type: "output_text", text: "ok", annotations: [] }] }],
          usage: { input_tokens: 8, output_tokens: 2, total_tokens: 10 },
          incomplete_details: null,
        };
        const openaiClient = new OpenAI({
          apiKey: "sk-test",
          maxRetries: 0,
          fetch: async () => new Response(JSON.stringify(openaiBody), { status: 200, headers: { "content-type": "application/json" } }),
        });

        class CrossCopyModel extends BaseChatModel {
          _llmType() { return "cross-copy-test"; }
          async _generate() {
            const text = (await openaiClient.responses.create({ model: "gpt-5.5", input: "invoke" })).output_text;
            return { generations: [{ text, message: new AIMessage(text) }] };
          }
          async *_streamResponseChunks() {
            const text = (await openaiClient.responses.create({ model: "gpt-5.5", input: "stream" })).output_text;
            yield new ChatGenerationChunk({ text: text[0], message: new AIMessageChunk(text[0]) });
            await new Promise((r) => setTimeout(r, 80));
            yield new ChatGenerationChunk({ text: text.slice(1), message: new AIMessageChunk(text.slice(1)) });
          }
        }

        const model = new CrossCopyModel({});
        // 1. invoke: B's LangChain model calls A-wrapped OpenAI -> exactly 1 chat span (LangChain suppresses OpenAI).
        const invoked = (await model.invoke("hi")).content;
        // 2. cancel paused stream -> A's stream wrapper records streamRuns into shared ALS so B cancels its run.
        const r1 = (await model.stream("cancel")).getReader();
        const c1 = (await r1.read()).value.content;
        await r1.cancel("done");
        // 3. abort paused stream
        const ac = new AbortController();
        const reason = new Error("abort-cross");
        const r2 = (await model.stream("abort", { signal: ac.signal })).getReader();
        const c2 = (await r2.read()).value.content;
        const pending2 = r2.read();
        ac.abort(reason);
        let abortedSame = false;
        try { await pending2; } catch (err) { abortedSame = err === reason; }
        // 4. sibling stream completes normally
        let sibling = "";
        for await (const chunk of await model.stream("full")) sibling += chunk.content;

        const openRuns = lcCjs.getLangchainHandler()?.openRuns ?? -1;
        await sdkB.shutdown(5000);
        await sdkA.shutdown(100);
        console.log(JSON.stringify({ invoked, c1, c2, abortedSame, sibling, openRuns }));
      `;
      const run = await runChild(["--input-type=module", "-e", script]);
      expect(run.status, run.stderr).toBe(0);
      expect(JSON.parse(run.stdout.trim().split("\n").at(-1)!)).toEqual({
        invoked: "ok",
        c1: "o",
        c2: "o",
        abortedSame: true,
        sibling: "ok",
        openRuns: 0,
      });
      const spans = sinkB.to("/v1/traces").flatMap((r) => itemsOf(decodeTraces(r.body)));
      // 4 logical calls (invoke + cancel + abort + sibling); zero duplicate OpenAI "chat gpt-5.5" twins!
      const chats = spans.filter((s) => s.name.startsWith("chat "));
      expect(chats).toHaveLength(4);
      expect(chats.some((s) => s.name === "chat gpt-5.5")).toBe(false);
    } finally {
      await sinkB.close();
    }
  }, 30_000);

  it("ESM load hook contains TextDecoder.prototype.decode failures without breaking host import", async () => {
    const script = `
      const uncaught = [];
      const unhandled = [];
      process.on("uncaughtException", (err) => uncaught.push(String(err)));
      process.on("unhandledRejection", (err) => unhandled.push(String(err)));
      const { StructSDK } = await import(${JSON.stringify(esmEntry)});
      const sdk = new StructSDK();
      sdk.init({ ingestKey: "pk-td", endpoint: "http://127.0.0.1:1", serviceName: "td-fault" });
      await sdk.ready;

      const origDecode = TextDecoder.prototype.decode;
      let structDecodeThrew = 0;
      TextDecoder.prototype.decode = function (...args) {
        if ((new Error().stack ?? "").includes("/integrations/index.js")) {
          structDecodeThrew++;
          throw new Error("hostile TextDecoder.decode");
        }
        return origDecode.apply(this, args);
      };
      let OpenAI;
      try {
        ({ default: OpenAI } = await import("openai"));
      } finally {
        TextDecoder.prototype.decode = origDecode;
      }
      const body = {
        id: "resp_td", object: "response", created_at: 1700000000, status: "completed", model: "gpt-5.5",
        output: [{ type: "message", id: "m1", status: "completed", role: "assistant", content: [{ type: "output_text", text: "td-ok", annotations: [] }] }],
        usage: { input_tokens: 3, output_tokens: 1, total_tokens: 4 }, incomplete_details: null,
      };
      const client = new OpenAI({
        apiKey: "sk-test",
        maxRetries: 0,
        fetch: async () => new Response(JSON.stringify(body), { status: 200, headers: { "content-type": "application/json" } }),
      });
      const text = (await client.responses.create({ model: "gpt-5.5", input: "hi" })).output_text;
      await sdk.shutdown(500);
      console.log(JSON.stringify({ text, structDecodeThrew, uncaught, unhandled }));
    `;
    const run = await runChild(["--input-type=module", "-e", script]);
    expect(run.status, run.stderr).toBe(0);
    const report = JSON.parse(run.stdout.trim().split("\n").at(-1)!) as {
      text: string;
      structDecodeThrew: number;
      uncaught: string[];
      unhandled: string[];
    };
    expect(report.text).toBe("td-ok");
    expect(report.structDecodeThrew).toBeGreaterThanOrEqual(1);
    expect(report.uncaught).toEqual([]);
    expect(report.unhandled).toEqual([]);
  }, 30_000);

  it("opposite-dialect unpatch() removes OpenAI and Anthropic wrappers without prior rebinding", async () => {
    const script = `
      import { createRequire } from "node:module";
      const req = createRequire(import.meta.url);
      const { StructSDK: EsmSDK } = await import(${JSON.stringify(esmEntry)});
      const oaiCjs = req(${JSON.stringify(path.join(packageDir, "dist", "commonjs", "integrations", "openai.js"))});
      const antCjs = req(${JSON.stringify(path.join(packageDir, "dist", "commonjs", "integrations", "anthropic.js"))});

      const sdk = new EsmSDK();
      sdk.init({ ingestKey: "pk-esm", endpoint: "http://127.0.0.1:1", serviceName: "esm-only" });
      await sdk.ready;
      const { default: OpenAI } = await import("openai");
      const { default: Anthropic } = await import("@anthropic-ai/sdk");

      const WRAPPED = Symbol.for("struct.wrapped");
      const before = {
        openai: OpenAI.Responses.prototype.create[WRAPPED] === true,
        anthropic: Anthropic.Messages.prototype.create[WRAPPED] === true,
      };
      // CommonJS copy unpatches directly without ever calling init() or rebind().
      await oaiCjs.unpatch();
      await antCjs.unpatch();
      const after = {
        openai: OpenAI.Responses.prototype.create[WRAPPED] === true,
        anthropic: Anthropic.Messages.prototype.create[WRAPPED] === true,
      };
      await sdk.shutdown(500);
      console.log(JSON.stringify({ before, after }));
    `;
    const run = await runChild(["--input-type=module", "-e", script]);
    expect(run.status, run.stderr).toBe(0);
    expect(JSON.parse(run.stdout.trim().split("\n").at(-1)!)).toEqual({
      before: { openai: true, anthropic: true },
      after: { openai: false, anthropic: false },
    });
  }, 30_000);

  it("fault-isolates throwing RegExp.prototype.test during ESM matching without breaking OpenAI import or responses", async () => {
    const res = await runChild(["--input-type=module", "-e", `
      import { StructSDK } from ${JSON.stringify(esmEntry)};
      const unhandled = [];
      process.on("unhandledRejection", (e) => unhandled.push(String(e)));
      process.on("uncaughtException", (e) => unhandled.push(String(e)));

      const sdk = new StructSDK();
      sdk.init({ ingestKey: "pk-re-fault", endpoint: "http://127.0.0.1:1", serviceName: "re-fault" });
      await sdk.ready;

      const origTest = RegExp.prototype.test;
      let faultCount = 0;
      RegExp.prototype.test = function (str) {
        if (typeof str === "string" && str.includes("/node_modules/openai/")) {
          faultCount += 1;
          throw new Error("hostile RegExp.prototype.test");
        }
        return origTest.call(this, str);
      };

      let OpenAI;
      try {
        ({ default: OpenAI } = await import("openai"));
      } finally {
        RegExp.prototype.test = origTest;
      }

      const body = {
        id: "resp_re_fault",
        object: "response",
        model: "gpt-4o-mini",
        status: "completed",
        output: [{ type: "message", role: "assistant", content: [{ type: "output_text", text: "hostile-regexp-ok" }] }],
        usage: { input_tokens: 3, output_tokens: 2, total_tokens: 5 },
      };
      const client = new OpenAI({
        apiKey: "sk-test",
        maxRetries: 0,
        fetch: async () => new Response(JSON.stringify(body), { status: 200, headers: { "content-type": "application/json" } }),
      });
      const r = await client.responses.create({ model: "gpt-4o-mini", input: "hi" });
      await sdk.shutdown(1000);
      await new Promise((done) => setTimeout(done, 20));
      console.log(JSON.stringify({ faultCount, text: r.output_text, unhandled }));
    `]);
    expect(res.status, res.stderr).toBe(0);
    const out = JSON.parse(res.stdout.trim().split("\n").at(-1)!) as {
      faultCount: number;
      text: string;
      unhandled: string[];
    };
    expect(out.faultCount).toBeGreaterThan(0);
    expect(out.text).toBe("hostile-regexp-ok");
    expect(out.unhandled).toEqual([]);
  }, 30_000);

  it("matches @anthropic-ai/sdk/client subpath in both CJS and ESM without loading unused peers", async () => {
    const sink = await OtlpSink.start();
    const dir = mkdtempSync(path.join(tmpdir(), "struct-anthropic-client-"));
    try {
      const pkgDir = path.join(dir, "node_modules", "@anthropic-ai", "sdk");
      execFileSync("mkdir", ["-p", pkgDir]);
      writeFileSync(
        path.join(pkgDir, "package.json"),
        JSON.stringify({
          name: "@anthropic-ai/sdk",
          version: "0.74.0",
          exports: {
            "./client": {
              import: "./client.mjs",
              require: "./client.js",
            },
          },
        })
      );
      writeFileSync(
        path.join(pkgDir, "client.mjs"),
        `
        class Messages {
          async create(params) {
            return {
              id: "msg_client_esm",
              type: "message",
              role: "assistant",
              model: params.model,
              content: [{ type: "text", text: "ant-client-esm-ok" }],
              stop_reason: "end_turn",
              stop_sequence: null,
              usage: { input_tokens: 4, output_tokens: 2 },
            };
          }
          stream() { return null; }
        }
        export class Anthropic {
          constructor() { this.messages = new Messages(); }
        }
        Anthropic.Messages = Messages;
        `
      );
      writeFileSync(
        path.join(pkgDir, "client.js"),
        `
        class Messages {
          async create(params) {
            return {
              id: "msg_client_cjs",
              type: "message",
              role: "assistant",
              model: params.model,
              content: [{ type: "text", text: "ant-client-cjs-ok" }],
              stop_reason: "end_turn",
              stop_sequence: null,
              usage: { input_tokens: 5, output_tokens: 2 },
            };
          }
          stream() { return null; }
        }
        class Anthropic {
          constructor() { this.messages = new Messages(); }
        }
        Anthropic.Messages = Messages;
        exports.Anthropic = Anthropic;
        `
      );
      writeFileSync(
        path.join(dir, "run-esm.mjs"),
        `
        import { StructSDK } from ${JSON.stringify(esmEntry)};
        const sdk = new StructSDK();
        sdk.init({ ingestKey: "pk-ac", endpoint: ${JSON.stringify(sink.endpoint)}, serviceName: "ac-esm", instrumentations: { openai: false, langchain: false, vercelAi: false } });
        await sdk.ready;
        const { Anthropic } = await import("@anthropic-ai/sdk/client");
        const client = new Anthropic();
        const res = await client.messages.create({ model: "claude-sonnet-4-5", max_tokens: 16, messages: [{ role: "user", content: "hi" }] });
        await sdk.shutdown(5000);
        console.log(JSON.stringify({ text: res.content[0].text }));
        `
      );
      writeFileSync(
        path.join(dir, "run-cjs.cjs"),
        `
        const { StructSDK } = require(${JSON.stringify(cjsEntry)});
        const sdk = new StructSDK();
        sdk.init({ ingestKey: "pk-ac", endpoint: ${JSON.stringify(sink.endpoint)}, serviceName: "ac-cjs", instrumentations: { openai: false, langchain: false, vercelAi: false } });
        (async () => {
          await sdk.ready;
          const { Anthropic } = require("@anthropic-ai/sdk/client");
          const client = new Anthropic();
          const res = await client.messages.create({ model: "claude-sonnet-4-5", max_tokens: 16, messages: [{ role: "user", content: "hi" }] });
          await sdk.shutdown(5000);
          console.log(JSON.stringify({ text: res.content[0].text }));
        })();
        `
      );
      const runInDir = (file: string) =>
        new Promise<{ status: number | null; stdout: string; stderr: string }>((resolve) => {
          const child = spawn(process.execPath, [file], { cwd: dir, env: { PATH: process.env.PATH } });
          let stdout = "";
          let stderr = "";
          child.stdout.on("data", (c: Buffer) => { stdout += c.toString(); });
          child.stderr.on("data", (c: Buffer) => { stderr += c.toString(); });
          const timer = setTimeout(() => child.kill("SIGKILL"), 20_000);
          child.on("close", (status) => { clearTimeout(timer); resolve({ status, stdout, stderr }); });
        });

      const esmRun = await runInDir(path.join(dir, "run-esm.mjs"));
      expect(esmRun.status, esmRun.stderr).toBe(0);
      expect(JSON.parse(esmRun.stdout.trim().split("\n").at(-1)!)).toEqual({ text: "ant-client-esm-ok" });

      const cjsRun = await runInDir(path.join(dir, "run-cjs.cjs"));
      expect(cjsRun.status, cjsRun.stderr).toBe(0);
      expect(JSON.parse(cjsRun.stdout.trim().split("\n").at(-1)!)).toEqual({ text: "ant-client-cjs-ok" });

      const spans = sink.to("/v1/traces").flatMap((r) => itemsOf(decodeTraces(r.body)));
      expect(spans.filter((s) => s.name === "chat claude-sonnet-4-5")).toHaveLength(2);
    } finally {
      rmSync(dir, { recursive: true, force: true });
      await sink.close();
    }
  }, 30_000);

  it("CJS public subpaths openai/client.js, openai/azure, and @anthropic-ai/sdk/index.js are intercepted lazily without loading unused peers", async () => {
    const sink = await OtlpSink.start();
    try {
      const script = `
        const { StructSDK } = require(${JSON.stringify(cjsEntry)});
        const sdk = new StructSDK();
        sdk.init({ ingestKey: "pk-subcjs", endpoint: ${JSON.stringify(sink.endpoint)}, serviceName: "subpaths-cjs" });
        (async () => {
          await sdk.ready;
          const { OpenAI } = require("openai/client.js");
          const { AzureOpenAI } = require("openai/azure");
          const antMod = require("@anthropic-ai/sdk/index.js");
          const Anthropic = antMod.default ?? antMod.Anthropic ?? antMod;

          const oaiBody = {
            id: "resp_s", object: "response", created_at: 1700000000, status: "completed", model: "gpt-5.5",
            output: [{ type: "message", id: "m1", status: "completed", role: "assistant", content: [{ type: "output_text", text: "ok", annotations: [] }] }],
            usage: { input_tokens: 4, output_tokens: 2, total_tokens: 6 }, incomplete_details: null,
          };
          const antBody = {
            id: "msg_s", type: "message", role: "assistant", model: "claude-sonnet-4-5",
            content: [{ type: "text", text: "ok" }], stop_reason: "end_turn", stop_sequence: null,
            usage: { input_tokens: 5, output_tokens: 2 },
          };
          const oaiFetch = async () => new Response(JSON.stringify(oaiBody), { status: 200, headers: { "content-type": "application/json" } });
          const antFetch = async () => new Response(JSON.stringify(antBody), { status: 200, headers: { "content-type": "application/json" } });

          const c1 = new OpenAI({ apiKey: "sk-test", maxRetries: 0, fetch: oaiFetch });
          const c2 = new AzureOpenAI({ apiKey: "sk-test", endpoint: "https://example.openai.azure.com", apiVersion: "2025-03-01-preview", maxRetries: 0, fetch: oaiFetch });
          const c3 = new Anthropic({ apiKey: "sk-ant-test", maxRetries: 0, fetch: antFetch });

          const r1 = (await c1.responses.create({ model: "gpt-5.5", input: "1" })).output_text;
          const r2 = (await c2.responses.create({ model: "gpt-5.5", input: "2" })).output_text;
          const r3 = (await c3.messages.create({ model: "claude-sonnet-4-5", max_tokens: 16, messages: [{ role: "user", content: "3" }] })).content[0].text;
          await sdk.shutdown(5000);

          const unused = ["@langchain/core/", "/node_modules/ai/"].filter((p) =>
            Object.keys(require.cache).some((k) => k.replace(/\\\\/g, "/").includes(p))
          );
          console.log(JSON.stringify({ r1, r2, r3, unused }));
        })();
      `;
      const run = await runChild(["-e", script]);
      expect(run.status, run.stderr).toBe(0);
      expect(JSON.parse(run.stdout.trim().split("\n").at(-1)!)).toEqual({
        r1: "ok",
        r2: "ok",
        r3: "ok",
        unused: [],
      });
      const spans = sink.to("/v1/traces").flatMap((r) => itemsOf(decodeTraces(r.body)));
      expect(spans.map((s) => s.name).sort()).toEqual([
        "chat claude-sonnet-4-5",
        "chat gpt-5.5",
        "chat gpt-5.5",
      ]);
    } finally {
      await sink.close();
    }
  }, 30_000);

  it("cross-dialect agent preserves write-once gen_ai.provider.name and cross-dialect LangChain unpatch restores cleanly", async () => {
    const sinkB = await OtlpSink.start();
    try {
      const script = `
        import { createRequire } from "node:module";
        const req = createRequire(import.meta.url);
        const { StructSDK: EsmSDK } = await import(${JSON.stringify(esmEntry)});
        const { StructSDK: CjsSDK } = req(${JSON.stringify(cjsEntry)});
        const lcCjs = req(${JSON.stringify(path.join(packageDir, "dist", "commonjs", "integrations", "langchain.js"))});

        // ESM SDK A loads OpenAI and LangChain first.
        const sdkA = new EsmSDK();
        sdkA.init({ ingestKey: "pk-a", endpoint: "http://127.0.0.1:1", serviceName: "prov-a" });
        await sdkA.ready;
        const { default: OpenAI } = await import("openai");
        const { CallbackManager } = await import("@langchain/core/callbacks/manager");
        const { BaseChatModel } = await import("@langchain/core/language_models/chat_models");

        // CJS SDK B initializes and loads Anthropic.
        const sdkB = new CjsSDK();
        sdkB.init({ ingestKey: "pk-b", endpoint: ${JSON.stringify(sinkB.endpoint)}, serviceName: "prov-b" });
        await sdkB.ready;
        const antMod = req("@anthropic-ai/sdk");
        const Anthropic = antMod.default ?? antMod.Anthropic ?? antMod;

        const oaiBody = {
          id: "resp_p", object: "response", created_at: 1700000000, status: "completed", model: "gpt-5.5",
          output: [{ type: "message", id: "m1", status: "completed", role: "assistant", content: [{ type: "output_text", text: "ok", annotations: [] }] }],
          usage: { input_tokens: 3, output_tokens: 1, total_tokens: 4 }, incomplete_details: null,
        };
        const antBody = {
          id: "msg_p", type: "message", role: "assistant", model: "claude-sonnet-4-5",
          content: [{ type: "text", text: "ok" }], stop_reason: "end_turn", stop_sequence: null,
          usage: { input_tokens: 3, output_tokens: 1 },
        };
        const oai = new OpenAI({ apiKey: "sk-test", maxRetries: 0, fetch: async () => new Response(JSON.stringify(oaiBody), { status: 200, headers: { "content-type": "application/json" } }) });
        const ant = new Anthropic({ apiKey: "sk-ant-test", maxRetries: 0, fetch: async () => new Response(JSON.stringify(antBody), { status: 200, headers: { "content-type": "application/json" } }) });

        // Agent under B calls ESM-wrapped OpenAI first, then CJS-wrapped Anthropic: write-once provider must stay "openai".
        await sdkB.agent({ name: "mixed-provider-agent" }, async () => {
          await oai.responses.create({ model: "gpt-5.5", input: "first" });
          await ant.messages.create({ model: "claude-sonnet-4-5", max_tokens: 16, messages: [{ role: "user", content: "second" }] });
        });

        // Cross-dialect unpatch from CJS B must restore ESM A's LangChain wrappers and remove the stream shadow.
        const WRAPPED = Symbol.for("struct.wrapped");
        const wrappedBefore = CallbackManager.configure[WRAPPED] === true;
        const ownStreamBefore = Object.prototype.hasOwnProperty.call(BaseChatModel.prototype, "stream");
        await lcCjs.unpatch();
        const wrappedAfter = CallbackManager.configure[WRAPPED] === true;
        const ownStreamAfter = Object.prototype.hasOwnProperty.call(BaseChatModel.prototype, "stream");

        await sdkB.shutdown(5000);
        await sdkA.shutdown(100);
        console.log(JSON.stringify({ wrappedBefore, ownStreamBefore, wrappedAfter, ownStreamAfter }));
      `;
      const run = await runChild(["--input-type=module", "-e", script]);
      expect(run.status, run.stderr).toBe(0);
      expect(JSON.parse(run.stdout.trim().split("\n").at(-1)!)).toEqual({
        wrappedBefore: true,
        ownStreamBefore: true,
        wrappedAfter: false,
        ownStreamAfter: false,
      });
      const spans = sinkB.to("/v1/traces").flatMap((r) => itemsOf(decodeTraces(r.body)));
      const agent = spans.find((s) => s.name === "invoke_agent mixed-provider-agent");
      expect(agent).toBeDefined();
      expect(agent!.attributes["gen_ai.provider.name"]).toBe("openai");
    } finally {
      await sinkB.close();
    }
  }, 30_000);

  it("older-engine ESM fallback exercises OpenAI, Anthropic, and LangChain end-to-end with shutdown and B takeover", async () => {
    const sinkA = await OtlpSink.start();
    const sinkB = await OtlpSink.start();
    try {
      const script = `
        import { StructSDK } from ${JSON.stringify(esmEntry)};
        import { autoInstrument } from ${JSON.stringify(pathToFileURL(path.join(packageDir, "dist", "esm", "integrations", "index.js")).href)};
        import { getLangchainHandler } from ${JSON.stringify(pathToFileURL(path.join(packageDir, "dist", "esm", "integrations", "langchain.js")).href)};

        const sdkA = new StructSDK();
        sdkA.init({ ingestKey: "pk-a", endpoint: ${JSON.stringify(sinkA.endpoint)}, serviceName: "fb-a", instrumentations: false });
        // Drive the older-engine fallback directly (no module.registerHooks) with OpenAI, Anthropic, AND LangChain enabled.
        await autoInstrument(sdkA, { vercelAi: false }, { _registerHooks: null });

        const { default: OpenAI } = await import("openai");
        const { default: Anthropic } = await import("@anthropic-ai/sdk");
        const { BaseChatModel } = await import("@langchain/core/language_models/chat_models");
        const { AIMessage, AIMessageChunk } = await import("@langchain/core/messages");
        const { ChatGenerationChunk } = await import("@langchain/core/outputs");
        const { RunnableLambda } = await import("@langchain/core/runnables");

        const oaiBody = {
          id: "resp_fb", object: "response", created_at: 1700000000, status: "completed", model: "gpt-5.5",
          output: [{ type: "message", id: "m1", status: "completed", role: "assistant", content: [{ type: "output_text", text: "fb-oai", annotations: [] }] }],
          usage: { input_tokens: 3, output_tokens: 1, total_tokens: 4 }, incomplete_details: null,
        };
        const antBody = {
          id: "msg_fb", type: "message", role: "assistant", model: "claude-sonnet-4-5",
          content: [{ type: "text", text: "fb-ant" }], stop_reason: "end_turn", stop_sequence: null,
          usage: { input_tokens: 4, output_tokens: 1 },
        };
        const oai = new OpenAI({ apiKey: "sk-test", maxRetries: 0, fetch: async () => new Response(JSON.stringify(oaiBody), { status: 200, headers: { "content-type": "application/json" } }) });
        const ant = new Anthropic({ apiKey: "sk-ant-test", maxRetries: 0, fetch: async () => new Response(JSON.stringify(antBody), { status: 200, headers: { "content-type": "application/json" } }) });

        const t1 = (await oai.responses.create({ model: "gpt-5.5", input: "a" })).output_text;
        const t2 = (await ant.messages.create({ model: "claude-sonnet-4-5", max_tokens: 16, messages: [{ role: "user", content: "a" }] })).content[0].text;

        class FallbackChatModel extends BaseChatModel {
          _llmType() { return "fb-lc"; }
          async _generate(messages) {
            if (String(messages[0]?.content) === "fail") throw new Error("lc-fail");
            const text = (await oai.responses.create({ model: "gpt-5.5", input: "via-lc" })).output_text;
            return { generations: [{ text, message: new AIMessage(text) }] };
          }
          async *_streamResponseChunks() {
            const text = (await oai.responses.create({ model: "gpt-5.5", input: "stream-lc" })).output_text;
            yield new ChatGenerationChunk({ text: text.slice(0, 2), message: new AIMessageChunk(text.slice(0, 2)) });
            await new Promise((r) => setTimeout(r, 80));
            yield new ChatGenerationChunk({ text: text.slice(2), message: new AIMessageChunk(text.slice(2)) });
          }
        }
        const model = new FallbackChatModel({});
        const lcInvoked = (await model.invoke("ok")).content;
        let lcFailedMsg = "";
        try { await model.invoke("fail"); } catch (e) { lcFailedMsg = e.message; }
        const chain = RunnableLambda.from((x) => x).pipe(model);
        const reader = (await chain.stream("hi")).getReader();
        const firstChunk = (await reader.read()).value.content;
        await reader.cancel("done");
        const openRunsA = getLangchainHandler()?.openRuns ?? -1;

        // SDK B takes over via fallback with OpenAI enabled and Anthropic/LangChain opted out, then A shuts down.
        const sdkB = new StructSDK();
        sdkB.init({ ingestKey: "pk-b", endpoint: ${JSON.stringify(sinkB.endpoint)}, serviceName: "fb-b", instrumentations: false });
        await autoInstrument(sdkB, { anthropic: false, langchain: false, vercelAi: false }, { _registerHooks: null });
        await sdkA.shutdown(5000);

        const t3 = (await oai.responses.create({ model: "gpt-5.5", input: "b" })).output_text;
        const t4 = (await ant.messages.create({ model: "claude-sonnet-4-5", max_tokens: 16, messages: [{ role: "user", content: "b" }] })).content[0].text;
        await sdkB.shutdown(5000);
        console.log(JSON.stringify({ t1, t2, lcInvoked, lcFailedMsg, firstChunk, openRunsA, t3, t4 }));
      `;
      const run = await runChild(["--input-type=module", "-e", script]);
      expect(run.status, run.stderr).toBe(0);
      expect(JSON.parse(run.stdout.trim().split("\n").at(-1)!)).toEqual({
        t1: "fb-oai",
        t2: "fb-ant",
        lcInvoked: "fb-oai",
        lcFailedMsg: "lc-fail",
        firstChunk: "fb",
        openRunsA: 0,
        t3: "fb-oai",
        t4: "fb-ant",
      });
      const spansA = sinkA.to("/v1/traces").flatMap((r) => itemsOf(decodeTraces(r.body)));
      const spansB = sinkB.to("/v1/traces").flatMap((r) => itemsOf(decodeTraces(r.body)));
      // Direct OpenAI (1) + direct Anthropic (1) + LangChain invoke/fail/cancel (3, suppressing OpenAI twins).
      expect(spansA.filter((s) => s.name === "chat gpt-5.5")).toHaveLength(1);
      expect(spansA.filter((s) => s.name === "chat claude-sonnet-4-5")).toHaveLength(1);
      expect(spansA.filter((s) => s.name.startsWith("chat ") && s.name !== "chat gpt-5.5" && s.name !== "chat claude-sonnet-4-5")).toHaveLength(3);
      expect(spansB.map((s) => s.name)).toEqual(["chat gpt-5.5"]);
    } finally {
      await sinkA.close();
      await sinkB.close();
    }
  }, 30_000);

  it("CJS absolute path require(require.resolve('openai')) is intercepted lazily without loading unused peers", async () => {
    const sink = await OtlpSink.start();
    try {
      const script = `
        const { StructSDK } = require(${JSON.stringify(cjsEntry)});
        const sdk = new StructSDK();
        sdk.init({ ingestKey: "pk-abs", endpoint: ${JSON.stringify(sink.endpoint)}, serviceName: "abs-cjs" });
        (async () => {
          await sdk.ready;
          const absPath = require.resolve("openai");
          const openaiMod = require(absPath);
          const OpenAI = openaiMod.default ?? openaiMod.OpenAI ?? openaiMod;
          const body = {
            id: "resp_abs",
            object: "response",
            created_at: 1700000000,
            status: "completed",
            model: "gpt-5.5",
            output: [{ type: "message", id: "m1", status: "completed", role: "assistant", content: [{ type: "output_text", text: "abs-ok", annotations: [] }] }],
            usage: { input_tokens: 4, output_tokens: 2, total_tokens: 6 },
            incomplete_details: null,
          };
          const client = new OpenAI({
            apiKey: "sk-test",
            maxRetries: 0,
            fetch: async () => new Response(JSON.stringify(body), { status: 200, headers: { "content-type": "application/json" } }),
          });
          const text = (await client.responses.create({ model: "gpt-5.5", input: "hi" })).output_text;
          await sdk.shutdown(5000);
          const unused = ["@anthropic-ai/", "@langchain/core/", "/node_modules/ai/"].filter((p) =>
            Object.keys(require.cache).some((k) => k.replace(/\\\\/g, "/").includes(p))
          );
          console.log(JSON.stringify({ text, unused }));
        })();
      `;
      const run = await runChild(["-e", script]);
      expect(run.status, run.stderr).toBe(0);
      expect(JSON.parse(run.stdout.trim().split("\n").at(-1)!)).toEqual({ text: "abs-ok", unused: [] });
      const spans = sink.to("/v1/traces").flatMap((r) => itemsOf(decodeTraces(r.body)));
      expect(spans.map((s) => s.name)).toEqual(["chat gpt-5.5"]);
    } finally {
      await sink.close();
    }
  }, 30_000);

  it("mixed ESM and CJS copies transfer active ownership for cached ESM peers and survive SDK A shutdown", async () => {
    const sinkA = await OtlpSink.start();
    const sinkB = await OtlpSink.start();
    try {
      const script = `
        import { createRequire } from "node:module";
        const req = createRequire(import.meta.url);
        const { StructSDK: EsmSDK } = await import(${JSON.stringify(esmEntry)});
        const { StructSDK: CjsSDK } = req(${JSON.stringify(cjsEntry)});

        const sdkA = new EsmSDK();
        sdkA.init({ ingestKey: "pk-a", endpoint: ${JSON.stringify(sinkA.endpoint)}, serviceName: "esm-a" });
        await sdkA.ready;

        // Dynamically import ESM OpenAI under ESM SDK A.
        const { default: OpenAI } = await import("openai");
        const body = {
          id: "resp_xfer",
          object: "response",
          created_at: 1700000000,
          status: "completed",
          model: "gpt-5.5",
          output: [{ type: "message", id: "m1", status: "completed", role: "assistant", content: [{ type: "output_text", text: "ok", annotations: [] }] }],
          usage: { input_tokens: 3, output_tokens: 1, total_tokens: 4 },
          incomplete_details: null,
        };
        const client = new OpenAI({
          apiKey: "sk-test",
          maxRetries: 0,
          fetch: async () => new Response(JSON.stringify(body), { status: 200, headers: { "content-type": "application/json" } }),
        });

        await client.responses.create({ model: "gpt-5.5", input: "under-a" });

        // Initialize CJS SDK B with OpenAI enabled: must take ownership of the cached ESM OpenAI copy.
        const sdkB = new CjsSDK();
        sdkB.init({ ingestKey: "pk-b", endpoint: ${JSON.stringify(sinkB.endpoint)}, serviceName: "cjs-b" });
        await sdkB.ready;

        await client.responses.create({ model: "gpt-5.5", input: "under-b-before-a-shutdown" });
        await sdkA.shutdown(5000);
        await client.responses.create({ model: "gpt-5.5", input: "under-b-after-a-shutdown" });
        await sdkB.shutdown(5000);
        console.log(JSON.stringify({ ok: true }));
      `;
      const run = await runChild(["--input-type=module", "-e", script]);
      expect(run.status, run.stderr).toBe(0);
      const spansA = sinkA.to("/v1/traces").flatMap((r) => itemsOf(decodeTraces(r.body)));
      const spansB = sinkB.to("/v1/traces").flatMap((r) => itemsOf(decodeTraces(r.body)));
      expect(spansA.filter((s) => s.name === "chat gpt-5.5")).toHaveLength(1);
      expect(spansB.filter((s) => s.name === "chat gpt-5.5")).toHaveLength(2);
    } finally {
      await sinkA.close();
      await sinkB.close();
    }
  }, 30_000);

  it("split-loaded LangChain utils/stream (ESM SDK A) and chat_models (CJS SDK B) share generatorOf for cancel and abort cleanup", async () => {
    const sinkB = await OtlpSink.start();
    try {
      const script = `
        import { createRequire } from "node:module";
        const req = createRequire(import.meta.url);
        const { StructSDK: EsmSDK } = await import(${JSON.stringify(esmEntry)});
        const { StructSDK: CjsSDK } = req(${JSON.stringify(cjsEntry)});

        // ESM SDK A initializes and loads ONLY @langchain/core/utils/stream first.
        const sdkA = new EsmSDK();
        sdkA.init({ ingestKey: "pk-a", endpoint: "http://127.0.0.1:1", serviceName: "split-a" });
        await sdkA.ready;
        await import("@langchain/core/utils/stream");

        // CJS SDK B takes over, then loads ESM chat_models / messages / outputs.
        const sdkB = new CjsSDK();
        sdkB.init({ ingestKey: "pk-b", endpoint: ${JSON.stringify(sinkB.endpoint)}, serviceName: "split-b" });
        await sdkB.ready;
        const { BaseChatModel } = await import("@langchain/core/language_models/chat_models");
        const { AIMessage, AIMessageChunk } = await import("@langchain/core/messages");
        const { ChatGenerationChunk } = await import("@langchain/core/outputs");
        const lcCjs = req(${JSON.stringify(path.join(packageDir, "dist", "commonjs", "integrations", "langchain.js"))});

        class PausedModel extends BaseChatModel {
          _llmType() { return "split-test"; }
          async _generate() { return { generations: [{ text: "ok", message: new AIMessage("ok") }] }; }
          async *_streamResponseChunks() {
            yield new ChatGenerationChunk({ text: "a", message: new AIMessageChunk("a") });
            await new Promise((r) => setTimeout(r, 80));
            yield new ChatGenerationChunk({ text: "b", message: new AIMessageChunk("b") });
          }
        }

        const model = new PausedModel({});
        // 1. Reader cancel after first chunk
        const r1 = (await model.stream("cancel-me")).getReader();
        const first1 = (await r1.read()).value.content;
        await r1.cancel("done");
        // 2. Abort signal after first chunk
        const ac = new AbortController();
        const abortReason = new Error("caller-aborted");
        const r2 = (await model.stream("abort-me", { signal: ac.signal })).getReader();
        const first2 = (await r2.read()).value.content;
        const pending2 = r2.read();
        ac.abort(abortReason);
        let abortedSame = false;
        try { await pending2; } catch (err) { abortedSame = err === abortReason; }
        // 3. Fully consumed sibling completes normally
        let siblingText = "";
        for await (const chunk of await model.stream("sibling")) siblingText += chunk.content;

        const openRuns = lcCjs.getLangchainHandler()?.openRuns ?? -1;
        await sdkB.shutdown(5000);
        await sdkA.shutdown(100);
        console.log(JSON.stringify({ first1, first2, abortedSame, siblingText, openRuns }));
      `;
      const run = await runChild(["--input-type=module", "-e", script]);
      expect(run.status, run.stderr).toBe(0);
      expect(JSON.parse(run.stdout.trim().split("\n").at(-1)!)).toEqual({
        first1: "a",
        first2: "a",
        abortedSame: true,
        siblingText: "ab",
        openRuns: 0,
      });
      const spans = sinkB.to("/v1/traces").flatMap((r) => itemsOf(decodeTraces(r.body)));
      expect(spans.filter((s) => s.name.startsWith("chat "))).toHaveLength(3);
    } finally {
      await sinkB.close();
    }
  }, 30_000);

  it("cancels saved CallbackManager runs when LangChain is disabled in SDK B while keeping independent provider instrumentation active", async () => {
    const dir = mkdtempSync(path.join(packageDir, "node_modules", ".struct-saved-mgr-disabled-"));
    try {
      for (const order of ["esm->cjs", "cjs->esm"] as const) {
        const file = path.join(dir, `${order.replace("->", "-")}.mjs`);
        writeFileSync(
          file,
          `
          import { createRequire } from "node:module";
          const req = createRequire(import.meta.url);
          const esmMod = await import(${JSON.stringify(esmEntry)});
          const cjsMod = req(${JSON.stringify(cjsEntry)});
          const firstCtor = ${JSON.stringify(order)} === "esm->cjs" ? esmMod.StructSDK : cjsMod.StructSDK;
          const secondCtor = ${JSON.stringify(order)} === "esm->cjs" ? cjsMod.StructSDK : esmMod.StructSDK;

          const makeRecorder = () => {
            const spans = [];
            const provider = {
              getTracer: () => ({
                startSpan: (name) => {
                  const rec = { name, ends: 0 };
                  spans.push(rec);
                  return {
                    spanContext: () => ({ traceId: "d".repeat(32), spanId: String(spans.length).padStart(16, "0"), traceFlags: 1 }),
                    setAttribute() { return this; },
                    setAttributes() { return this; },
                    addEvent() { return this; },
                    addLink() { return this; },
                    addLinks() { return this; },
                    setStatus() { return this; },
                    updateName() { return this; },
                    end() { rec.ends += 1; },
                    isRecording: () => true,
                    recordException() {},
                  };
                },
                startActiveSpan: (name, ...rest) => rest[rest.length - 1](provider.getTracer().startSpan(name)),
              }),
            };
            return { spans, provider };
          };

          const recA = makeRecorder();
          const recB = makeRecorder();

          const sdkA = new firstCtor();
          sdkA.init({
            tracerProvider: recA.provider,
            observations: false,
            instrumentations: { openai: false, anthropic: false, vercelAi: false },
          });
          await sdkA.ready;

          const { CallbackManager } = await import("@langchain/core/callbacks/manager");
          const { BaseChatModel } = await import("@langchain/core/language_models/chat_models");
          const { AIMessageChunk } = await import("@langchain/core/messages");
          const { ChatGenerationChunk } = await import("@langchain/core/outputs");

          const savedMgrFromA = await CallbackManager.configure();
          const handlerA = globalThis[Symbol.for("@struct-ai/sdk.state/1")]?.integrations?.langchain?.handler;

          // Initialize opposite-dialect B with langchain: false, keeping openai enabled.
          const sdkB = new secondCtor();
          sdkB.init({
            tracerProvider: recB.provider,
            observations: false,
            instrumentations: { langchain: false, anthropic: false, vercelAi: false },
          });
          await sdkB.ready;

          class DelayedStreamModel extends BaseChatModel {
            _llmType() { return "delayed-saved-mgr"; }
            async _generate() { return { generations: [] }; }
            async *_streamResponseChunks() {
              yield new ChatGenerationChunk({ text: "chunk-1", message: new AIMessageChunk("chunk-1") });
              await new Promise((r) => setTimeout(r, 400));
              yield new ChatGenerationChunk({ text: "chunk-2", message: new AIMessageChunk("chunk-2") });
            }
          }

          const model = new DelayedStreamModel({});
          const stream = await model.stream("hello", { callbacks: savedMgrFromA });
          const iter = stream[Symbol.asyncIterator]();
          const first = await iter.next();
          await iter.return();
          await new Promise((r) => setTimeout(r, 50));

          const openA = handlerA?.runs?.size ?? -1;

          // Verify independent OpenAI provider instrumentation in B still works normally.
          const { default: OpenAI } = await import("openai");
          const oai = new OpenAI({
            apiKey: "sk-test",
            maxRetries: 0,
            fetch: async () => new Response(JSON.stringify({
              id: "resp_b_indep",
              object: "response",
              model: "gpt-4o-mini",
              status: "completed",
              output: [{ type: "message", role: "assistant", content: [{ type: "output_text", text: "b-oai-ok" }] }],
              usage: { input_tokens: 2, output_tokens: 1, total_tokens: 3 },
            }), { status: 200, headers: { "content-type": "application/json" } }),
          });
          const oaiRes = await oai.responses.create({ model: "gpt-4o-mini", input: "hi" });

          await sdkA.shutdown(2000);
          await sdkB.shutdown(2000);

          console.log(JSON.stringify({
            firstText: String(first.value?.content ?? ""),
            openA,
            spansA: recA.spans,
            spansB: recB.spans,
            oaiText: oaiRes.output_text,
          }));
          `
        );

        const res = await runChild([file]);
        expect(res.status, `${order}: ${res.stderr}`).toBe(0);
        const out = JSON.parse(res.stdout.trim().split("\n").at(-1)!) as {
          firstText: string;
          openA: number;
          spansA: Array<{ name: string; ends: number }>;
          spansB: Array<{ name: string; ends: number }>;
          oaiText: string;
        };
        expect(out.firstText, `${order} firstText`).toBe("chunk-1");
        expect(out.openA, `${order} openA`).toBe(0);
        expect(out.spansA, `${order} spansA`).toHaveLength(1);
        expect(out.spansA[0]!.ends, `${order} spanA ends`).toBe(1);
        expect(out.spansB, `${order} spansB should have only the independent OpenAI span`).toEqual([
          { name: "chat gpt-4o-mini", ends: 1 },
        ]);
        expect(out.oaiText, `${order} oaiText`).toBe("b-oai-ok");
      }
    } finally {
      rmSync(dir, { recursive: true, force: true });
    }
  }, 45_000);

  it("cancels runs on their actual owning handler when a pre-configured CallbackManager from SDK A is passed to stream() under SDK B", async () => {
    const sinkA = await OtlpSink.start();
    const sinkB = await OtlpSink.start();
    try {
      const res = await runChild([
        "--input-type=module",
        "-e",
        `
        import { StructSDK } from ${JSON.stringify(esmEntry)};

        const sdkA = new StructSDK();
        sdkA.init({
          ingestKey: "pk-saved-mgr-a",
          endpoint: ${JSON.stringify(sinkA.endpoint)},
          serviceName: "saved-mgr-a",
          observations: false,
          instrumentations: { openai: false, anthropic: false, vercelAi: false },
        });
        await sdkA.ready;

        const { CallbackManager } = await import("@langchain/core/callbacks/manager");
        const { BaseChatModel } = await import("@langchain/core/language_models/chat_models");
        const { AIMessageChunk } = await import("@langchain/core/messages");
        const { ChatGenerationChunk } = await import("@langchain/core/outputs");

        const savedMgrFromA = await CallbackManager.configure();
        const handlerA = globalThis[Symbol.for("@struct-ai/sdk.state/1")]?.integrations?.langchain?.handler;

        // Now SDK B initializes and takes over active LangChain state.
        const sdkB = new StructSDK();
        sdkB.init({
          ingestKey: "pk-saved-mgr-b",
          endpoint: ${JSON.stringify(sinkB.endpoint)},
          serviceName: "saved-mgr-b",
          observations: false,
          instrumentations: { openai: false, anthropic: false, vercelAi: false },
        });
        await sdkB.ready;
        const handlerB = globalThis[Symbol.for("@struct-ai/sdk.state/1")]?.integrations?.langchain?.handler;

        class SlowStreamModel extends BaseChatModel {
          _llmType() { return "slow-stream"; }
          async _generate() { return { generations: [] }; }
          async *_streamResponseChunks() {
            yield new ChatGenerationChunk({ text: "first-chunk", message: new AIMessageChunk("first-chunk") });
            await new Promise((r) => setTimeout(r, 500));
            yield new ChatGenerationChunk({ text: "second-chunk", message: new AIMessageChunk("second-chunk") });
          }
        }

        const model = new SlowStreamModel({});
        // Fresh context: pass the saved CallbackManager created under SDK A.
        const stream = await model.stream("hello", { callbacks: savedMgrFromA });
        const iter = stream[Symbol.asyncIterator]();
        const first = await iter.next();
        await iter.return();
        await new Promise((r) => setTimeout(r, 50));

        const openA = handlerA?.runs?.size ?? -1;
        const openB = handlerB?.runs?.size ?? -1;

        await sdkA.shutdown(5000);
        await sdkB.shutdown(5000);
        console.log(JSON.stringify({
          firstText: String(first.value?.content ?? ""),
          distinctHandlers: handlerA !== handlerB,
          openA,
          openB,
        }));
        `,
      ]);
      expect(res.status, res.stderr).toBe(0);
      const out = JSON.parse(res.stdout.trim().split("\n").at(-1)!) as {
        firstText: string;
        distinctHandlers: boolean;
        openA: number;
        openB: number;
      };
      expect(out).toEqual({
        firstText: "first-chunk",
        distinctHandlers: true,
        openA: 0,
        openB: 0,
      });

      const spansA = sinkA.to("/v1/traces").flatMap((r) => itemsOf(decodeTraces(r.body)));
      const spansB = sinkB.to("/v1/traces").flatMap((r) => itemsOf(decodeTraces(r.body)));
      expect(spansA.filter((s) => s.name.startsWith("chat "))).toHaveLength(1);
      expect(spansB).toHaveLength(0);
    } finally {
      await sinkA.close();
      await sinkB.close();
    }
  }, 30_000);

  it("restores CallbackManager.configure and _configureSync via opposite-dialect unpatch() even after callback module exports are released", async () => {
    const dir = mkdtempSync(path.join(packageDir, "node_modules", ".struct-lc-unpatch-gc-"));
    const scriptFile = path.join(dir, "lc-unpatch-gc.cjs");
    try {
      writeFileSync(
        scriptFile,
        `
        const { StructSDK } = require(${JSON.stringify(cjsEntry)});
        const esmPath = ${JSON.stringify(pathToFileURL(path.join(packageDir, "dist", "esm", "integrations", "langchain.js")).href)};

        async function run() {
          // Capture original CallbackManager methods before Struct wraps them.
          const preMod = require("@langchain/core/callbacks/manager");
          const CallbackManager = preMod.CallbackManager;
          const origConfigure = CallbackManager.configure;
          const origSync = CallbackManager._configureSync;

          const sdk = new StructSDK();
          sdk.init({
            ingestKey: "pk-unpatch-gc",
            endpoint: "http://127.0.0.1:1",
            serviceName: "unpatch-gc",
            observations: false,
            instrumentations: { openai: false, anthropic: false, vercelAi: false },
          });
          await sdk.ready;

          const wrappedAfterInit =
            CallbackManager.configure !== origConfigure &&
            CallbackManager._configureSync !== origSync;

          // Clear callback module exports tracking (simulating collected exports while CallbackManager stays live).
          const seen = globalThis[Symbol.for("@struct-ai/sdk.state/1")].integrations.seenCopies;
          seen["langchain:patchedCallbacks"].clear();
          seen["langchain:callbacks"].clear();

          // Call opposite-dialect ESM unpatch(): must restore from langchain:patchedCallbackManagers.
          const esmLc = await import(esmPath);
          await esmLc.unpatch();

          const restored =
            CallbackManager.configure === origConfigure &&
            CallbackManager._configureSync === origSync;
          const mgrRegistryCleared = seen["langchain:patchedCallbackManagers"].size === 0;

          await sdk.shutdown(1000);
          console.log(JSON.stringify({ wrappedAfterInit, restored, mgrRegistryCleared }));
        }
        run().catch((e) => { console.error(e); process.exit(1); });
        `
      );
      const res = await runChild([scriptFile]);
      expect(res.status, res.stderr).toBe(0);
      expect(JSON.parse(res.stdout.trim().split("\n").at(-1)!)).toEqual({
        wrappedAfterInit: true,
        restored: true,
        mgrRegistryCleared: true,
      });
    } finally {
      rmSync(dir, { recursive: true, force: true });
    }
  }, 30_000);

  it("transfers active ownership on SDK B takeover even after hot-reload unloads and GCs OpenAI and LangChain module exports", async () => {
    const sinkA = await OtlpSink.start();
    const sinkB = await OtlpSink.start();
    const dir = mkdtempSync(path.join(packageDir, "node_modules", ".struct-gc-takeover-"));
    const scriptFile = path.join(dir, "gc-takeover.cjs");
    try {
      writeFileSync(
        scriptFile,
        `
        const { StructSDK } = require(${JSON.stringify(cjsEntry)});

        function unloadMatching(substr) {
          for (const key of Object.keys(require.cache)) {
            const mod = require.cache[key];
            if (mod && Array.isArray(mod.children)) {
              mod.children = mod.children.filter((c) => !c.filename.includes(substr));
            }
            if (key.includes(substr)) {
              if (mod) {
                mod.parent = null;
                mod.children = [];
              }
              delete require.cache[key];
            }
          }
          if (Array.isArray(module.children)) {
            module.children = module.children.filter((c) => !c.filename.includes(substr));
          }
        }

        const mockOpenAiFetch = async () =>
          new Response(
            JSON.stringify({
              id: "resp_gc_b",
              object: "response",
              model: "gpt-4o-mini",
              status: "completed",
              output: [{ type: "message", role: "assistant", content: [{ type: "output_text", text: "gc-oai-ok" }] }],
              usage: { input_tokens: 4, output_tokens: 2, total_tokens: 6 },
            }),
            { status: 200, headers: { "content-type": "application/json" } }
          );

        async function run() {
          const sdkA = new StructSDK();
          sdkA.init({
            ingestKey: "pk-gc-a",
            endpoint: ${JSON.stringify(sinkA.endpoint)},
            serviceName: "gc-takeover-a",
            observations: false,
            instrumentations: { anthropic: false, vercelAi: false },
          });
          await sdkA.ready;

          let oaiClient;
          let lcModel;
          let oaiExportsRef;
          let oaiClientModRef;
          let lcRunExportsRef;

          // Load OpenAI and LangChain in separate one-shot anonymous IIFEs so V8 never
          // shares a lexical context slot between RetainedChatModel's closures and oaiExports.
          (() => {
            const oaiExports = require("openai");
            oaiExportsRef = new WeakRef(oaiExports);
            const oaiClientPath = require.resolve("openai/client");
            if (require.cache[oaiClientPath]) {
              oaiClientModRef = new WeakRef(require.cache[oaiClientPath].exports);
            }
            const OpenAI = oaiExports.default ?? oaiExports.OpenAI ?? oaiExports;
            oaiClient = new OpenAI({
              apiKey: "sk-test",
              maxRetries: 0,
              fetch: mockOpenAiFetch,
            });
          })();

          (() => {
            require("@langchain/core/callbacks/manager");
            const lcChat = require("@langchain/core/language_models/chat_models");
            const lcMsgs = require("@langchain/core/messages");
            const lcOutputs = require("@langchain/core/outputs");
            require("@langchain/core/utils/stream");
            const lcRun = require("@langchain/core/runnables");
            lcRunExportsRef = new WeakRef(lcRun);

            const BaseChatModel = lcChat.BaseChatModel;
            const AIMessage = lcMsgs.AIMessage;
            const AIMessageChunk = lcMsgs.AIMessageChunk;
            const ChatGenerationChunk = lcOutputs.ChatGenerationChunk;

            class RetainedChatModel extends BaseChatModel {
              _llmType() { return "retained-chat"; }
              async _generate() {
                return { generations: [{ text: "gc-lc-ok", message: new AIMessage("gc-lc-ok") }] };
              }
              async *_streamResponseChunks() {
                yield new ChatGenerationChunk({ text: "c1-", message: new AIMessageChunk("c1-") });
                yield new ChatGenerationChunk({ text: "c2", message: new AIMessageChunk("c2") });
              }
            }
            lcModel = new RetainedChatModel({});
          })();

          // Simulate hot-reload unloading old CJS module records while retained instances stay alive.
          unloadMatching("/node_modules/openai/");
          unloadMatching("/node_modules/@langchain/core/");

          // Force GC until the tracked module exports objects are collected.
          // Always yield to a new macrotask BEFORE calling global.gc() so ECMAScript's
          // WeakRef KeptObjects set from any prior deref() check is cleared first.
          for (let i = 0; i < 20; i++) {
            await new Promise((r) => setTimeout(r, 15));
            global.gc();
          }

          const seenCopies = globalThis[Symbol.for("@struct-ai/sdk.state/1")].integrations.seenCopies;
          const collected = {
            openai: oaiExportsRef.deref() === undefined,
            openaiClient: oaiClientModRef === undefined ? true : oaiClientModRef.deref() === undefined,
            lcRunnables: lcRunExportsRef.deref() === undefined,
            seenOpenaiCount: seenCopies.openai.values().length,
            seenOpenaiProtos: seenCopies["openai:patchedProtos"].values().length,
            seenLcProtos: seenCopies["langchain:patchedProtos"].values().length,
            seenLcCbMgrs: seenCopies["langchain:patchedCallbackManagers"].values().length,
          };

          // Initialize SDK B (takeover!) and shut down SDK A.
          const sdkB = new StructSDK();
          sdkB.init({
            ingestKey: "pk-gc-b",
            endpoint: ${JSON.stringify(sinkB.endpoint)},
            serviceName: "gc-takeover-b",
            observations: false,
            instrumentations: { anthropic: false, vercelAi: false },
          });
          await sdkB.ready;
          await sdkA.shutdown(2000);

          // Invoke retained OpenAI client and retained LangChain model (invoke + cancelled stream).
          const oaiRes = await oaiClient.responses.create({ model: "gpt-4o-mini", input: "after-gc" });
          const lcRes = await lcModel.invoke("after-gc");
          const lcStream = await lcModel.stream("cancel-me");
          const iter = lcStream[Symbol.asyncIterator]();
          const firstChunk = await iter.next();
          await iter.return();
          await new Promise((r) => setTimeout(r, 50));

          const handlerB = globalThis[Symbol.for("@struct-ai/sdk.state/1")]?.integrations?.langchain?.handler;
          const openRunsAfterCancel = handlerB?.runs?.size ?? -1;

          const unusedLoaded = Object.keys(require.cache).filter(
            (k) => k.includes("@anthropic-ai/") || k.includes("/node_modules/ai/") || k.includes("@ai-sdk/otel")
          );

          await sdkB.shutdown(5000);
          console.log(JSON.stringify({
            collected,
            oaiText: oaiRes.output_text,
            lcText: String(lcRes.content),
            firstChunk: String(firstChunk.value?.content ?? ""),
            openRunsAfterCancel,
            unusedLoaded,
          }));
        }
        run().catch((e) => { console.error(e); process.exit(1); });
        `
      );

      const res = await runChild(["--expose-gc", scriptFile]);
      expect(res.status, res.stderr).toBe(0);
      const out = JSON.parse(res.stdout.trim().split("\n").at(-1)!) as {
        collected: {
          openai: boolean;
          openaiClient: boolean;
          lcRunnables: boolean;
          seenOpenaiCount: number;
          seenOpenaiProtos: number;
          seenLcProtos: number;
          seenLcCbMgrs: number;
        };
        oaiText: string;
        lcText: string;
        firstChunk: string;
        openRunsAfterCancel: number;
        unusedLoaded: string[];
      };
      expect(out.collected.openai, "OpenAI module exports should be GC'd").toBe(true);
      expect(out.collected.openaiClient, "openai/client module exports should be GC'd").toBe(true);
      expect(out.collected.lcRunnables, "@langchain/core/runnables exports should be GC'd").toBe(true);
      expect(out.collected.seenOpenaiCount).toBe(0);
      expect(out.collected.seenOpenaiProtos).toBeGreaterThanOrEqual(1);
      expect(out.collected.seenLcProtos).toBeGreaterThanOrEqual(1);
      expect(out.collected.seenLcCbMgrs).toBeGreaterThanOrEqual(1);
      expect(out.oaiText).toBe("gc-oai-ok");
      expect(out.lcText).toBe("gc-lc-ok");
      expect(out.firstChunk).toBe("c1-");
      expect(out.openRunsAfterCancel).toBe(0);
      expect(out.unusedLoaded).toEqual([]);

      const spansA = sinkA.to("/v1/traces").flatMap((r) => itemsOf(decodeTraces(r.body)));
      const spansB = sinkB.to("/v1/traces").flatMap((r) => itemsOf(decodeTraces(r.body)));
      expect(spansA).toHaveLength(0);
      expect(spansB.filter((s) => s.name === "chat gpt-4o-mini")).toHaveLength(1);
      // One invoke + one cancelled stream chat span on LangChain model under B.
      expect(spansB.filter((s) => s.name.startsWith("chat ") && s.name !== "chat gpt-4o-mini")).toHaveLength(2);
    } finally {
      rmSync(dir, { recursive: true, force: true });
      await sinkA.close();
      await sinkB.close();
    }
  }, 45_000);

  it("WeakRegistry prunes collected entries via FinalizationRegistry without throwing even if Set.prototype.delete is replaced", async () => {
    const weakRegPath = pathToFileURL(path.join(packageDir, "dist", "esm", "integrations", "weak-registry.js")).href;
    const script = `
      const uncaught = [];
      process.on("uncaughtException", (err) => uncaught.push(String(err)));
      const { WeakRegistry } = await import(${JSON.stringify(weakRegPath)});
      const reg = new WeakRegistry();
      const retained = { keep: true };
      reg.add(retained);
      for (let i = 0; i < 200; i++) {
        reg.add({ copy: i });
      }
      const peak = reg.size;
      // Host replaces Set.prototype.delete after SDK load with a throwing implementation.
      const origDelete = Set.prototype.delete;
      Set.prototype.delete = function (value) {
        if (value instanceof WeakRef) throw new Error("hostile Set.prototype.delete");
        return origDelete.call(this, value);
      };
      try {
        for (let r = 0; r < 6; r++) {
          globalThis.gc();
          await new Promise((resolve) => setTimeout(resolve, 25));
        }
        console.log(JSON.stringify({ peak, afterGc: reg.size, stillLive: reg.values().includes(retained), uncaught }));
      } finally {
        Set.prototype.delete = origDelete;
      }
    `;
    const run = await runChild(["--expose-gc", "--input-type=module", "-e", script]);
    expect(run.status, run.stderr).toBe(0);
    const report = JSON.parse(run.stdout.trim().split("\n").at(-1)!) as {
      peak: number;
      afterGc: number;
      stillLive: boolean;
      uncaught: string[];
    };
    expect(report.peak).toBe(201);
    expect(report.afterGc).toBeLessThan(20);
    expect(report.stillLive).toBe(true);
    expect(report.uncaught).toEqual([]);
  }, 30_000);

  it("esbuild Node ESM bundle with externalized SDK and OpenAI gets one inference span and loads no unused peers", async () => {
    const esbuild = await import("esbuild");
    const sink = await OtlpSink.start();
    const dir = mkdtempSync(path.join(packageDir, "node_modules", ".esbuild-ai-test-"));
    try {
      const entryFile = path.join(dir, "app.mjs");
      const outFile = path.join(dir, "bundle.mjs");
      writeFileSync(
        entryFile,
        `
        import { registerHooks } from "node:module";
        const loadedUrls = [];
        registerHooks({
          load(url, ctx, next) {
            loadedUrls.push(url);
            return next(url, ctx);
          },
        });
        import { StructSDK } from ${JSON.stringify(esmEntry)};
        const sdk = new StructSDK();
        sdk.init({ ingestKey: "pk-test", endpoint: ${JSON.stringify(sink.endpoint)}, serviceName: "esbuild-esm" });
        await sdk.ready;
        const { default: OpenAI } = await import("openai");
        const body = {
          id: "resp_esbuild",
          object: "response",
          created_at: 1700000000,
          status: "completed",
          model: "gpt-5.5",
          output: [{ type: "message", id: "m1", status: "completed", role: "assistant", content: [{ type: "output_text", text: "bundled-ok", annotations: [] }] }],
          usage: { input_tokens: 9, output_tokens: 3, total_tokens: 12 },
          incomplete_details: null,
        };
        const client = new OpenAI({
          apiKey: "sk-test",
          maxRetries: 0,
          fetch: async () => new Response(JSON.stringify(body), { status: 200, headers: { "content-type": "application/json" } }),
        });
        const text = (await client.responses.create({ model: "gpt-5.5", input: "hi" })).output_text;
        await sdk.shutdown(5000);
        const unused = ["@anthropic-ai/", "@langchain/core/", "/node_modules/ai/"].filter((p) =>
          loadedUrls.some((u) => u.includes(p))
        );
        console.log(JSON.stringify({ text, unused }));
        `
      );
      await esbuild.build({
        entryPoints: [entryFile],
        outfile: outFile,
        bundle: true,
        format: "esm",
        platform: "node",
        external: [esmEntry, "openai", "node:*"],
      });
      const run = await runChild([outFile]);
      expect(run.status, run.stderr).toBe(0);
      const report = JSON.parse(run.stdout.trim().split("\n").at(-1)!) as { text: string; unused: string[] };
      expect(report).toEqual({ text: "bundled-ok", unused: [] });
      const spans = sink.to("/v1/traces").flatMap((r) => itemsOf(decodeTraces(r.body)));
      expect(spans.map((s) => s.name)).toEqual(["chat gpt-5.5"]);
    } finally {
      rmSync(dir, { recursive: true, force: true });
      await sink.close();
    }
  }, 30_000);

  it("loads CommonJS modules through an app's own import hooks as it does without Struct", async () => {
    const script = `
      import { registerHooks } from "node:module";
      const asked = [];
      let running = false;
      registerHooks({
        resolve(specifier, context, next) {
          if (!running) return next(specifier, context);
          asked.push(specifier);
          if (specifier === "app-config") return { url: "virtual:config", format: "commonjs", shortCircuit: true };
          if (specifier === "ms") return next(specifier, context);
          throw new Error("the app imports no " + specifier);
        },
        load(url, context, next) {
          if (url !== "virtual:config") return next(url, context);
          return { format: "commonjs", source: "module.exports = 'from the hook';", shortCircuit: true };
        },
      });
      if (process.argv[1] === "with Struct") {
        const { StructSDK } = await import(${JSON.stringify(esmEntry)});
        const sdk = new StructSDK();
        sdk.init({ ingestKey: "pk-test", endpoint: "http://127.0.0.1:1" });
        await sdk.ready;
      }
      running = true;
      const load = (name) => import(name).then((m) => m.default, String);
      const config = await load("app-config");
      const ms = await load("ms");
      console.log(JSON.stringify({ config, ms: typeof ms === "function" ? ms("1s") : ms, asked }));
    `;
    const outcome = async (mode: string) => {
      const run = await runChild(["--input-type=module", "-e", script, mode]);
      expect(run.status, run.stderr).toBe(0);
      return JSON.parse(run.stdout) as { config: string; ms: unknown; asked: string[] };
    };
    const withoutStruct = await outcome("without Struct");

    expect(withoutStruct.config).toBe("from the hook");
    expect(withoutStruct.ms).toBe(1000);
    expect(await outcome("with Struct")).toEqual(withoutStruct);
  }, 30_000);

  it("respects opt-out via InitOptions.instrumentations and STRUCT_DISABLED_INSTRUMENTATIONS", async () => {
    const script = `
      const { Module } = require("node:module");
      const originalLoad = Module._load;
      const { StructSDK } = require(${JSON.stringify(cjsEntry)});
      const mode = process.argv[1];
      const sdk = new StructSDK();
      if (mode === "all-off") {
        sdk.init({ ingestKey: "pk-test", endpoint: "http://127.0.0.1:1", instrumentations: false });
      } else if (mode === "openai-off") {
        sdk.init({ ingestKey: "pk-test", endpoint: "http://127.0.0.1:1", instrumentations: { openai: false } });
      } else {
        sdk.init({ ingestKey: "pk-test", endpoint: "http://127.0.0.1:1" });
      }
      (async () => {
        await sdk.ready;
        const hookInstalled = Module._load !== originalLoad;
        const openaiMod = require("openai");
        const OpenAI = openaiMod.default ?? openaiMod.OpenAI ?? openaiMod;
        const anthropicMod = require("@anthropic-ai/sdk");
        const Anthropic = anthropicMod.default ?? anthropicMod.Anthropic ?? anthropicMod;
        const WRAPPED = Symbol.for("struct.wrapped");
        const result = {
          hookInstalled,
          openaiWrapped: OpenAI.Responses.prototype.create[WRAPPED] === true,
          anthropicWrapped: Anthropic.Messages.prototype.create[WRAPPED] === true,
          vercelAiRegistered: Array.isArray(globalThis.AI_SDK_TELEMETRY_INTEGRATIONS) && globalThis.AI_SDK_TELEMETRY_INTEGRATIONS.length > 0,
        };
        await sdk.shutdown(100);
        console.log(JSON.stringify(result));
      })();
    `;

    const allOff = await runChild(["-e", script, "all-off"]);
    expect(allOff.status, allOff.stderr).toBe(0);
    expect(JSON.parse(allOff.stdout.trim())).toEqual({
      hookInstalled: false,
      openaiWrapped: false,
      anthropicWrapped: false,
      vercelAiRegistered: false,
    });

    const openaiOff = await runChild(["-e", script, "openai-off"]);
    expect(openaiOff.status, openaiOff.stderr).toBe(0);
    expect(JSON.parse(openaiOff.stdout.trim())).toEqual({
      hookInstalled: true,
      openaiWrapped: false,
      anthropicWrapped: true,
      vercelAiRegistered: true,
    });

    const envPartial = await runChild(["-e", script, "env"], {
      [DISABLED_INSTRUMENTATIONS_ENV]: "anthropic, ai",
    });
    expect(envPartial.status, envPartial.stderr).toBe(0);
    expect(JSON.parse(envPartial.stdout.trim())).toEqual({
      hookInstalled: true,
      openaiWrapped: true,
      anthropicWrapped: false,
      vercelAiRegistered: false,
    });

    const envWildcard = await runChild(["-e", script, "env"], {
      [DISABLED_INSTRUMENTATIONS_ENV]: "*",
    });
    expect(envWildcard.status, envWildcard.stderr).toBe(0);
    expect(JSON.parse(envWildcard.stdout.trim())).toEqual({
      hookInstalled: false,
      openaiWrapped: false,
      anthropicWrapped: false,
      vercelAiRegistered: false,
    });
  }, 30_000);
});
