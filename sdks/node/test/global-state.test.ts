import { spawn } from "node:child_process";
import { mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { createServer } from "node:http";
import type { AddressInfo } from "node:net";
import { tmpdir } from "node:os";
import path from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";
import { gunzipSync } from "node:zlib";

import { afterAll, afterEach, describe, expect, it } from "vitest";

import { ContentCaptureMode } from "../src/content-capture.js";
import { resetContentCaptureNotice, StructSDK } from "../src/core.js";
import { enableRequestFlush, resetFlushablesForTests } from "../src/flush.js";
import { getGlobalState, STRUCT_STATE_KEY } from "../src/global-state.js";
import { LOAD_HOOK_STATUS_KEY } from "../src/observations/load-hook.js";
import { reactions } from "../src/observations/runtime/async-ending.js";
import { Health, processStreamId } from "../src/observations/runtime/health.js";
import { RUNTIME_SYMBOL } from "../src/observations/runtime/runtime.js";
import { transform } from "../src/observations/transform/index.js";
import { clearUnchangedFiles, recordUnchangedFile } from "../src/observations/transform/unchanged-files.js";
import { cleanupHarness, compile, configPackage, decode, ENVIRONMENT, SERVICE } from "./observations/runtime-harness.js";
import { decodeTraces, itemsOf, OtlpSink } from "./helpers/otlp-sink.js";

const RETIRED_SYMBOLS = [
  "struct.observations.health/1",
  "struct.observations.stream/1",
  "struct.observations.counters/1",
  "struct.observations.reactions/1",
  "struct.observations.compressions/1",
  "struct.observations.inflate/1",
  "struct.observations.transform.unchanged/1",
  "@struct-ai/sdk.flushables",
  "@struct-ai/sdk.requestFlush",
  "@struct-ai/sdk.requestFlushScheduled",
  "@struct-ai/sdk.contentCaptureNoticeLogged",
  "@struct-ai/sdk/register",
] as const;

describe("consolidated globalThis state registry", () => {
  afterEach(() => {
    resetFlushablesForTests();
    resetContentCaptureNotice();
    clearUnchangedFiles();
    Health.resetSharedForTests();
  });

  afterAll(() => {
    cleanupHarness();
  });

  it("keeps all collapsible Struct state under a single globalThis symbol without writing retired symbols", async () => {
    const holder = globalThis as unknown as Record<symbol, unknown>;
    for (const name of RETIRED_SYMBOLS) delete holder[Symbol.for(name)];

    const sdk = new StructSDK();
    sdk.init({
      ingestKey: "pk-test",
      endpoint: "http://127.0.0.1:1",
      contentCapture: ContentCaptureMode.EventOnly,
    });
    enableRequestFlush("1");
    const streamId = processStreamId();
    const health = Health.shared(() => undefined);
    const reactionCount = reactions();
    recordUnchangedFile("/app/src/example.ts", "parse_error", "bad syntax");

    const state = getGlobalState();
    expect(holder[STRUCT_STATE_KEY]).toBe(state);
    expect(state.flushables).toBeInstanceOf(Map);
    expect(state.requestFlush).toBe(true);
    expect(state.contentCaptureNoticeLogged).toBe(true);
    expect(state.observations?.stream).toBe(streamId);
    expect(state.observations?.health).toBe(health);
    expect(state.observations?.reactions).toBe(reactionCount);
    expect(state.observations?.unchangedFiles?.files).toHaveLength(1);

    for (const name of RETIRED_SYMBOLS) {
      expect(holder[Symbol.for(name)], `retired symbol ${name} must not be written`).toBeUndefined();
    }

    await sdk.shutdown(100);
  });

  it("preserves external cross-bundle Observations runtime and load-hook symbols", () => {
    expect(RUNTIME_SYMBOL).toBe(Symbol.for("struct.observations.runtime/1"));
    expect(LOAD_HOOK_STATUS_KEY).toBe(Symbol.for("struct.observations.load-hook/1"));
  });

  it("isolates frozen globalThis, frozen shared state, and throwing contextStorage getter across built ESM and CJS packages", async () => {
    const pkgDir = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
    const esmEntry = pathToFileURL(path.join(pkgDir, "dist", "esm", "index.js")).href;
    const cjsEntry = path.join(pkgDir, "dist", "commonjs", "index.js");
    const dir = mkdtempSync(path.join(tmpdir(), "struct-fault-iso-"));

    const buildBody = (mode: "freeze-global" | "freeze-state" | "throwing-getter") => `
      const unhandled = [];
      process.on("unhandledRejection", (e) => unhandled.push(String(e)));
      process.on("uncaughtException", (e) => unhandled.push(String(e)));

      const spans = [];
      const makeSpan = (name) => {
        const rec = { name, ends: 0 };
        spans.push(rec);
        const ctx = { traceId: "1".repeat(32), spanId: String(spans.length).padStart(16, "0"), traceFlags: 1 };
        return {
          spanContext: () => ctx,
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
      };
      const tracerProvider = {
        getTracer: () => ({
          startSpan: (name) => makeSpan(name),
          startActiveSpan: (name, ...rest) => rest[rest.length - 1](makeSpan(name)),
        }),
      };

      const STATE_KEY = Symbol.for("@struct-ai/sdk.state/1");
      if (${JSON.stringify(mode)} === "freeze-global") {
        Object.freeze(globalThis);
      }

      const sdk = new StructSDK();
      sdk.init({ tracerProvider, observations: false, instrumentations: false });
      await sdk.ready;

      if (${JSON.stringify(mode)} === "freeze-state") {
        if (!globalThis[STATE_KEY]) {
          Object.defineProperty(globalThis, STATE_KEY, { value: Object.create(null), configurable: true, writable: true });
        }
        Object.freeze(globalThis[STATE_KEY]);
      } else if (${JSON.stringify(mode)} === "throwing-getter") {
        const target = Object.create(null);
        Object.defineProperty(target, "contextStorage", {
          configurable: true,
          get() { throw new Error("hostile contextStorage getter"); },
          set() { throw new Error("hostile contextStorage setter"); },
        });
        Object.defineProperty(globalThis, STATE_KEY, { value: target, configurable: true, writable: true });
      }

      const sentinel = { tag: "sentinel-ok" };
      let okCalls = 0;
      const got = await sdk.agent({ name: "ok-agent" }, async () => {
        okCalls += 1;
        return sentinel;
      });

      const boom = new Error("customer-boom");
      let errCalls = 0;
      let caught = null;
      try {
        await sdk.agent({ name: "err-agent" }, async () => {
          errCalls += 1;
          throw boom;
        });
      } catch (e) {
        caught = e;
      }

      await sdk.shutdown(1000);
      await new Promise((r) => setTimeout(r, 20));
      console.log(JSON.stringify({
        okCalls,
        sameSentinel: got === sentinel,
        errCalls,
        sameError: caught === boom,
        spans,
        unhandled,
      }));
    `;

    const runFile = (file: string) =>
      new Promise<{ status: number | null; stdout: string; stderr: string }>((resolve) => {
        const child = spawn(process.execPath, [file], { cwd: pkgDir, env: { PATH: process.env.PATH } });
        let stdout = "";
        let stderr = "";
        child.stdout.on("data", (c: Buffer) => { stdout += c.toString(); });
        child.stderr.on("data", (c: Buffer) => { stderr += c.toString(); });
        const timer = setTimeout(() => child.kill("SIGKILL"), 20_000);
        child.on("close", (status) => { clearTimeout(timer); resolve({ status, stdout, stderr }); });
      });

    try {
      for (const mode of ["freeze-global", "freeze-state", "throwing-getter"] as const) {
        const esmFile = path.join(dir, `${mode}.mjs`);
        const cjsFile = path.join(dir, `${mode}.cjs`);
        writeFileSync(
          esmFile,
          `import { StructSDK } from ${JSON.stringify(esmEntry)};\n${buildBody(mode)}`
        );
        writeFileSync(
          cjsFile,
          `const { StructSDK } = require(${JSON.stringify(cjsEntry)});\n(async () => {\n${buildBody(mode)}\n})();`
        );

        for (const [dialect, file] of [["esm", esmFile], ["cjs", cjsFile]] as const) {
          const res = await runFile(file);
          expect(res.status, `${mode}/${dialect}: ${res.stderr}`).toBe(0);
          const out = JSON.parse(res.stdout.trim().split("\n").at(-1)!) as {
            okCalls: number;
            sameSentinel: boolean;
            errCalls: number;
            sameError: boolean;
            spans: Array<{ name: string; ends: number }>;
            unhandled: string[];
          };
          expect(out.okCalls, `${mode}/${dialect} okCalls`).toBe(1);
          expect(out.sameSentinel, `${mode}/${dialect} sameSentinel`).toBe(true);
          expect(out.errCalls, `${mode}/${dialect} errCalls`).toBe(1);
          expect(out.sameError, `${mode}/${dialect} sameError`).toBe(true);
          expect(out.unhandled, `${mode}/${dialect} unhandled`).toEqual([]);
          expect(out.spans.length, `${mode}/${dialect} spans`).toBe(2);
          for (const s of out.spans) {
            expect(s.ends, `${mode}/${dialect} span ${s.name} ends`).toBe(1);
          }
        }
      }
    } finally {
      rmSync(dir, { recursive: true, force: true });
    }
  }, 30_000);

  it("leaves http.Server's close() alone when a frozen globalThis keeps the built ESM and CJS packages from sharing state", async () => {
    const dist = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..", "dist");
    const script = `
      import { once } from "node:events";
      import { Server } from "node:http";
      import { createRequire } from "node:module";
      const nodeClose = Server.prototype.close;
      Object.freeze(globalThis);
      const esm = await import(${JSON.stringify(pathToFileURL(path.join(dist, "esm", "flush.js")).href)});
      const cjs = createRequire(import.meta.url)(${JSON.stringify(path.join(dist, "commonjs", "flush.js"))});
      for (const copy of [esm, cjs]) {
        copy.registerFlushable({ forceFlush: () => new Promise(() => {}) }, "log");
        copy.enableRequestFlush("1");
      }
      const server = new Server().listen(0, "127.0.0.1");
      await once(server, "listening");
      const startedAt = performance.now();
      await new Promise((resolve) => server.close(resolve));
      console.log(JSON.stringify({ unchanged: Server.prototype.close === nodeClose, ms: performance.now() - startedAt }));
    `;
    const child = spawn(process.execPath, ["--input-type=module", "-e", script], { env: { PATH: process.env.PATH }, timeout: 20_000 });
    let stdout = "";
    let stderr = "";
    child.stdout.on("data", (c: Buffer) => { stdout += c.toString(); });
    child.stderr.on("data", (c: Buffer) => { stderr += c.toString(); });
    const status = await new Promise((resolve) => child.on("close", resolve));
    expect(status, stderr).toBe(0);
    const { unchanged, ms } = JSON.parse(stdout) as { unchanged: boolean; ms: number };
    expect(unchanged).toBe(true);
    expect(ms).toBeLessThan(1_000);
  }, 30_000);

  it("isolates throwing shared integrations namespace and slot getters across OpenAI, Anthropic, and LangChain in built ESM and CJS packages", async () => {
    const pkgDir = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
    const esmEntry = pathToFileURL(path.join(pkgDir, "dist", "esm", "index.js")).href;
    const cjsEntry = path.join(pkgDir, "dist", "commonjs", "index.js");
    const dir = mkdtempSync(path.join(pkgDir, "node_modules", ".struct-int-getter-fault-"));

    const buildBody = (mode: "throwing-namespace" | "throwing-slots", isEsm: boolean) => `
      const unhandled = [];
      process.on("unhandledRejection", (e) => unhandled.push(String(e)));
      process.on("uncaughtException", (e) => unhandled.push(String(e)));

      const sdk = new StructSDK();
      sdk.init({ ingestKey: "pk-int-fault", endpoint: "http://127.0.0.1:1", serviceName: "int-fault", observations: false });
      await sdk.ready;

      ${isEsm ? `
      const { default: OpenAI } = await import("openai");
      const { default: Anthropic } = await import("@anthropic-ai/sdk");
      const { BaseChatModel } = await import("@langchain/core/language_models/chat_models");
      const { AIMessage, AIMessageChunk } = await import("@langchain/core/messages");
      const { ChatGenerationChunk } = await import("@langchain/core/outputs");
      const { RunnableLambda } = await import("@langchain/core/runnables");
      ` : `
      const OpenAIMod = require("openai");
      const OpenAI = OpenAIMod.default ?? OpenAIMod.OpenAI ?? OpenAIMod;
      const AnthropicMod = require("@anthropic-ai/sdk");
      const Anthropic = AnthropicMod.default ?? AnthropicMod.Anthropic ?? AnthropicMod;
      const { BaseChatModel } = require("@langchain/core/language_models/chat_models");
      const { AIMessage, AIMessageChunk } = require("@langchain/core/messages");
      const { ChatGenerationChunk } = require("@langchain/core/outputs");
      const { RunnableLambda } = require("@langchain/core/runnables");
      `}

      const STATE_KEY = Symbol.for("@struct-ai/sdk.state/1");
      const root = globalThis[STATE_KEY];
      if (${JSON.stringify(mode)} === "throwing-namespace") {
        Object.defineProperty(root, "integrations", {
          configurable: true,
          get() { throw new Error("hostile integrations namespace getter"); },
          set() { throw new Error("hostile integrations namespace setter"); },
        });
      } else {
        const ints = root.integrations;
        for (const slot of ["openai", "anthropic", "langchain", "langchainGenerators"]) {
          Object.defineProperty(ints, slot, {
            configurable: true,
            get() { throw new Error("hostile slot getter: " + slot); },
            set() { throw new Error("hostile slot setter: " + slot); },
          });
        }
      }

      // 1) OpenAI Responses: success + error
      let oaiOkCalls = 0;
      const oaiClientOk = new OpenAI({
        apiKey: "sk-test",
        maxRetries: 0,
        fetch: async () => {
          oaiOkCalls += 1;
          return new Response(JSON.stringify({
            id: "resp_ok",
            object: "response",
            model: "gpt-4o-mini",
            status: "completed",
            output: [{ type: "message", role: "assistant", content: [{ type: "output_text", text: "oai-ok" }] }],
            usage: { input_tokens: 2, output_tokens: 1, total_tokens: 3 },
          }), { status: 200, headers: { "content-type": "application/json" } });
        },
      });
      const oaiRes = await oaiClientOk.responses.create({ model: "gpt-4o-mini", input: "hi" });

      let oaiErrCalls = 0;
      const oaiBoom = new Error("oai-fetch-boom");
      const oaiClientErr = new OpenAI({
        apiKey: "sk-test",
        maxRetries: 0,
        fetch: async () => {
          oaiErrCalls += 1;
          throw oaiBoom;
        },
      });
      let oaiCaught = null;
      try {
        await oaiClientErr.responses.create({ model: "gpt-4o-mini", input: "hi" });
      } catch (e) {
        oaiCaught = e;
      }

      // 2) Anthropic Messages create + stream: success + error
      let antCreateCalls = 0;
      const antClientOk = new Anthropic({
        apiKey: "sk-ant-test",
        maxRetries: 0,
        fetch: async () => {
          antCreateCalls += 1;
          return new Response(JSON.stringify({
            id: "msg_ok",
            type: "message",
            role: "assistant",
            model: "claude-sonnet-4-5",
            content: [{ type: "text", text: "ant-ok" }],
            stop_reason: "end_turn",
            stop_sequence: null,
            usage: { input_tokens: 2, output_tokens: 1 },
          }), { status: 200, headers: { "content-type": "application/json" } });
        },
      });
      const antRes = await antClientOk.messages.create({ model: "claude-sonnet-4-5", max_tokens: 16, messages: [{ role: "user", content: "hi" }] });

      let antStreamCalls = 0;
      const ssePayload = [
        'event: message_start\\ndata: {"type":"message_start","message":{"id":"msg_s1","type":"message","role":"assistant","model":"claude-sonnet-4-5","content":[],"stop_reason":null,"stop_sequence":null,"usage":{"input_tokens":2,"output_tokens":0}}}\\n\\n',
        'event: content_block_start\\ndata: {"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}\\n\\n',
        'event: content_block_delta\\ndata: {"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"ant-stream-ok"}}\\n\\n',
        'event: content_block_stop\\ndata: {"type":"content_block_stop","index":0}\\n\\n',
        'event: message_delta\\ndata: {"type":"message_delta","delta":{"stop_reason":"end_turn","stop_sequence":null},"usage":{"output_tokens":3}}\\n\\n',
        'event: message_stop\\ndata: {"type":"message_stop"}\\n\\n',
      ].join("");
      const antClientStream = new Anthropic({
        apiKey: "sk-ant-test",
        maxRetries: 0,
        fetch: async () => {
          antStreamCalls += 1;
          return new Response(ssePayload, { status: 200, headers: { "content-type": "text/event-stream" } });
        },
      });
      const antStream = antClientStream.messages.stream({ model: "claude-sonnet-4-5", max_tokens: 16, messages: [{ role: "user", content: "hi" }] });
      let antStreamText = "";
      for await (const ev of antStream) {
        if (ev.type === "content_block_delta" && ev.delta?.type === "text_delta") {
          antStreamText += ev.delta.text;
        }
      }

      let antErrCalls = 0;
      const antBoom = new Error("ant-fetch-boom");
      const antClientErr = new Anthropic({
        apiKey: "sk-ant-test",
        maxRetries: 0,
        fetch: async () => {
          antErrCalls += 1;
          throw antBoom;
        },
      });
      let antCaught = null;
      try {
        await antClientErr.messages.create({ model: "claude-sonnet-4-5", max_tokens: 16, messages: [{ role: "user", content: "hi" }] });
      } catch (e) {
        antCaught = e;
      }

      // 3) LangChain invoke + stream: success + error
      let lcInvokeCalls = 0;
      let lcStreamCalls = 0;
      const lcBoom = new Error("lc-invoke-boom");
      class TestChatModel extends BaseChatModel {
        constructor(shouldFail = false) {
          super({});
          this.shouldFail = shouldFail;
        }
        _llmType() { return "test-chat"; }
        async _generate() {
          lcInvokeCalls += 1;
          if (this.shouldFail) throw lcBoom;
          return { generations: [{ text: "lc-invoke-ok", message: new AIMessage("lc-invoke-ok") }] };
        }
        async *_streamResponseChunks() {
          lcStreamCalls += 1;
          if (this.shouldFail) throw lcBoom;
          yield new ChatGenerationChunk({ text: "lc-", message: new AIMessageChunk("lc-") });
          yield new ChatGenerationChunk({ text: "stream-ok", message: new AIMessageChunk("stream-ok") });
        }
      }
      const lcModelOk = new TestChatModel(false);
      const lcInvokeRes = await lcModelOk.invoke("hi");
      let lcStreamText = "";
      for await (const chunk of await lcModelOk.stream("hi")) {
        lcStreamText += String(chunk.content);
      }

      let lcLambdaCalls = 0;
      const lcLambda = RunnableLambda.from(async (x) => {
        lcLambdaCalls += 1;
        return "lambda-" + x;
      });
      let lcLambdaText = "";
      for await (const chunk of await lcLambda.stream("ok")) {
        lcLambdaText += String(chunk);
      }

      const lcModelErr = new TestChatModel(true);
      let lcCaught = null;
      try {
        await lcModelErr.invoke("hi");
      } catch (e) {
        lcCaught = e;
      }

      await sdk.shutdown(1000);
      await new Promise((r) => setTimeout(r, 20));
      console.log(JSON.stringify({
        oaiOkCalls,
        oaiText: oaiRes.output_text,
        oaiErrCalls,
        oaiErrPreserved: oaiCaught === oaiBoom || oaiCaught?.cause === oaiBoom,
        antCreateCalls,
        antText: antRes.content[0].text,
        antStreamCalls,
        antStreamText,
        antErrCalls,
        antErrPreserved: antCaught === antBoom || antCaught?.cause === antBoom,
        lcInvokeCalls,
        lcInvokeText: String(lcInvokeRes.content),
        lcStreamCalls,
        lcStreamText,
        lcLambdaCalls,
        lcLambdaText,
        lcErrSame: lcCaught === lcBoom,
        unhandled,
      }));
    `;

    const runFile = (file: string) =>
      new Promise<{ status: number | null; stdout: string; stderr: string }>((resolve) => {
        const child = spawn(process.execPath, [file], { cwd: pkgDir, env: { PATH: process.env.PATH } });
        let stdout = "";
        let stderr = "";
        child.stdout.on("data", (c: Buffer) => { stdout += c.toString(); });
        child.stderr.on("data", (c: Buffer) => { stderr += c.toString(); });
        const timer = setTimeout(() => child.kill("SIGKILL"), 25_000);
        child.on("close", (status) => { clearTimeout(timer); resolve({ status, stdout, stderr }); });
      });

    try {
      for (const mode of ["throwing-namespace", "throwing-slots"] as const) {
        const esmFile = path.join(dir, `${mode}.mjs`);
        const cjsFile = path.join(dir, `${mode}.cjs`);
        writeFileSync(
          esmFile,
          `import { StructSDK } from ${JSON.stringify(esmEntry)};\n${buildBody(mode, true)}`
        );
        writeFileSync(
          cjsFile,
          `const { StructSDK } = require(${JSON.stringify(cjsEntry)});\n(async () => {\n${buildBody(mode, false)}\n})();`
        );

        for (const [dialect, file] of [["esm", esmFile], ["cjs", cjsFile]] as const) {
          const res = await runFile(file);
          expect(res.status, `${mode}/${dialect}: ${res.stderr}`).toBe(0);
          const out = JSON.parse(res.stdout.trim().split("\n").at(-1)!) as Record<string, unknown>;
          expect(out, `${mode}/${dialect}`).toEqual({
            oaiOkCalls: 1,
            oaiText: "oai-ok",
            oaiErrCalls: 1,
            oaiErrPreserved: true,
            antCreateCalls: 1,
            antText: "ant-ok",
            antStreamCalls: 1,
            antStreamText: "ant-stream-ok",
            antErrCalls: 1,
            antErrPreserved: true,
            lcInvokeCalls: 2,
            lcInvokeText: "lc-invoke-ok",
            lcStreamCalls: 1,
            lcStreamText: "lc-stream-ok",
            lcLambdaCalls: 1,
            lcLambdaText: "lambda-ok",
            lcErrSame: true,
            unhandled: [],
          });
        }
      }
    } finally {
      rmSync(dir, { recursive: true, force: true });
    }
  }, 60_000);

  it("preserves cross-dialect Observations token fencing when shared state root is frozen before observations exists", async () => {
    const pkgDir = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
    const esmEntry = pathToFileURL(path.join(pkgDir, "dist", "esm", "index.js")).href;
    const cjsEntry = path.join(pkgDir, "dist", "commonjs", "index.js");
    const dir = mkdtempSync(path.join(tmpdir(), "struct-obs-frozen-handoff-"));

    const targetFile = path.join(dir, "handoff-target.mjs");
    const rawSource = `export async function fetchPlan(gate) {\n  return await gate;\n}\n`;
    const guarded = transform(rawSource, {
      filename: "src/handoff-target.mjs",
      packageName: "@acme/handoff",
      pathInPackage: "src/handoff-target.mjs",
      format: "esm",
    });
    expect("unchanged" in guarded).toBe(false);
    if ("unchanged" in guarded) throw new Error(guarded.reason);
    writeFileSync(targetFile, guarded.code);

    const compiled = compile([
      {
        observation: "obs_frozen_handoff",
        definition: {
          target: { module: "@acme/handoff/src/handoff-target.mjs", symbol: "fetchPlan" },
          at: { event: "return" },
          capture: {
            value: { read: "result", type: "int" },
          },
          emit: {
            event: {
              name: "plan.handoff",
              attributes: {
                "plan.value": { field: "value" },
              },
            },
          },
        },
      },
    ]);
    const pkg = configPackage(compiled, [
      { id: "obs_frozen_handoff", definitions: [compiled[0]!.record.artifact.definition_id] },
    ]);

    try {
    for (const order of ["esm->cjs", "cjs->esm"] as const) {
      const batches: Uint8Array[] = [];
      let configPolls = 0;
      const server = createServer((req, res) => {
        const chunks: Buffer[] = [];
        req.on("data", (c: Buffer) => chunks.push(c));
        req.on("end", () => {
          const url = new URL(req.url ?? "/", "http://127.0.0.1");
          if (req.method === "POST" && url.pathname === "/v1/observations/batches") {
            const raw = Buffer.concat(chunks);
            const enc = req.headers["content-encoding"];
            batches.push(new Uint8Array(enc === "gzip" ? gunzipSync(raw) : raw));
            res.writeHead(202).end();
            return;
          }
          if (url.pathname.startsWith("/api/observations/runtime/artifacts/")) {
            res.writeHead(200, { "content-type": "application/gzip" });
            res.end(pkg.payload);
            return;
          }
          if (url.pathname.startsWith("/api/observations/runtime/config")) {
            configPolls += 1;
            res.writeHead(200, { "content-type": "application/json", etag: 'W/"art_handoff_1"' });
            res.end(
              JSON.stringify({
                format: "struct-config/1",
                scope: { tenantId: "t_1", service: SERVICE, environment: ENVIRONMENT, incarnation: "inc_1" },
                kind: "full",
                result: { revision: 1, artifactId: "art_handoff_1" },
                head: { revision: 1 },
                compressedBytes: pkg.compressedBytes,
                decodedBytes: pkg.decodedBytes,
                payloadSha256: pkg.payloadSha256,
                serverNow: new Date().toISOString(),
              })
            );
            return;
          }
          res.writeHead(200).end();
        });
      });

      await new Promise<void>((resolve) => server.listen(0, "127.0.0.1", resolve));
      const port = (server.address() as AddressInfo).port;
      const apiUrl = `http://127.0.0.1:${port}`;
      const runnerFile = path.join(dir, `runner-${order.replace("->", "-")}.mjs`);

      writeFileSync(
        runnerFile,
        `
        import { createRequire } from "node:module";
        const req = createRequire(import.meta.url);
        const esmMod = await import(${JSON.stringify(esmEntry)});
        const cjsMod = req(${JSON.stringify(cjsEntry)});
        const firstCtor = ${JSON.stringify(order)} === "esm->cjs" ? esmMod.StructSDK : cjsMod.StructSDK;
        const secondCtor = ${JSON.stringify(order)} === "esm->cjs" ? cjsMod.StructSDK : esmMod.StructSDK;

        // Freeze the shared state root BEFORE the observations namespace exists.
        const STATE_KEY = Symbol.for("@struct-ai/sdk.state/1");
        const frozenRoot = Object.freeze(Object.create(null));
        Object.defineProperty(globalThis, STATE_KEY, {
          value: frozenRoot,
          configurable: true,
          enumerable: false,
          writable: true,
        });

        const RUNTIME_KEY = Symbol.for("struct.observations.runtime/1");
        const targetMod = await import(${JSON.stringify(pathToFileURL(targetFile).href)});

        const waitRuntime = async (prevOwner) => {
          const deadline = Date.now() + 8000;
          while (Date.now() < deadline) {
            const owner = globalThis[RUNTIME_KEY]?.owner;
            if (owner && owner !== prevOwner) return owner;
            await new Promise((r) => setTimeout(r, 25));
          }
          throw new Error("timed out waiting for runtime start");
        };

        const waitBound = async (owner) => {
          const deadline = Date.now() + 8000;
          while (Date.now() < deadline) {
            if (owner.modules?.some((m) => m.slots?.some((s) => s !== 0))) return;
            await new Promise((r) => setTimeout(r, 25));
          }
          throw new Error("timed out waiting for observation binding");
        };

        const deferred = () => {
          let resolve;
          const promise = new Promise((r) => { resolve = r; });
          return { promise, resolve };
        };

        const sdkA = new firstCtor();
        sdkA.init({
          ingestKey: "sk-handoff",
          endpoint: ${JSON.stringify(apiUrl)},
          apiUrl: ${JSON.stringify(apiUrl)},
          serviceName: ${JSON.stringify(SERVICE)},
          environment: ${JSON.stringify(ENVIRONMENT)},
          instrumentations: false,
          observationPollIntervalMs: 500,
        });
        await sdkA.ready;
        const runtimeA = await waitRuntime(undefined);
        await waitBound(runtimeA);

        const gateA = deferred();
        const callA = targetMod.fetchPlan(gateA.promise);
        await sdkA.shutdown(2000);

        const sdkB = new secondCtor();
        sdkB.init({
          ingestKey: "sk-handoff",
          endpoint: ${JSON.stringify(apiUrl)},
          apiUrl: ${JSON.stringify(apiUrl)},
          serviceName: ${JSON.stringify(SERVICE)},
          environment: ${JSON.stringify(ENVIRONMENT)},
          instrumentations: false,
          observationPollIntervalMs: 500,
        });
        await sdkB.ready;
        const runtimeB = await waitRuntime(runtimeA);
        await waitBound(runtimeB);

        const gateB = deferred();
        const callB = targetMod.fetchPlan(gateB.promise);

        gateA.resolve(10);
        const resA = await callA;
        gateB.resolve(20);
        const resB = await callB;

        await sdkB.flush(3000);
        const retained = runtimeB.retained();
        await sdkB.shutdown(2000);

        console.log(JSON.stringify({ resA, resB, retained, rootHasObservations: "observations" in frozenRoot }));
        `
      );

      try {
        const run = await new Promise<{ status: number | null; stdout: string; stderr: string }>((resolve) => {
          const child = spawn(process.execPath, [runnerFile], { cwd: pkgDir, env: { PATH: process.env.PATH } });
          let stdout = "";
          let stderr = "";
          child.stdout.on("data", (c: Buffer) => { stdout += c.toString(); });
          child.stderr.on("data", (c: Buffer) => { stderr += c.toString(); });
          const timer = setTimeout(() => child.kill("SIGKILL"), 25_000);
          child.on("close", (status) => { clearTimeout(timer); resolve({ status, stdout, stderr }); });
        });

        expect(run.status, `${order}: ${run.stderr}`).toBe(0);
        const out = JSON.parse(run.stdout.trim().split("\n").at(-1)!) as {
          resA: number;
          resB: number;
          retained: { invocations: number; frames: number };
          rootHasObservations: boolean;
        };
        expect(out.resA, `${order} resA`).toBe(10);
        expect(out.resB, `${order} resB`).toBe(20);
        expect(out.retained, `${order} retained`).toEqual({ invocations: 0, frames: 0 });
        expect(out.rootHasObservations, `${order} root stayed frozen without observations`).toBe(false);
        expect(configPolls).toBeGreaterThanOrEqual(2);

        const events = batches.flatMap((b) => decode(b, compiled));
        expect(events.map((e) => e.fields["plan.value"]), `${order} captured values`).toEqual([{ int: "20" }]);
      } finally {
        await new Promise<void>((resolve) => server.close(() => resolve()));
      }
    }
    } finally {
      rmSync(dir, { recursive: true, force: true });
    }
  }, 60_000);

  it("keeps Vercel AI SDK ownership publication atomic when vercelAi slot is non-writable before init or frozen after ready", async () => {
    const pkgDir = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
    const esmEntry = pathToFileURL(path.join(pkgDir, "dist", "esm", "index.js")).href;
    const cjsEntry = path.join(pkgDir, "dist", "commonjs", "index.js");
    const dir = mkdtempSync(path.join(pkgDir, "node_modules", ".struct-vercel-atomic-"));
    const sink = await OtlpSink.start();

    try {
      for (const order of ["esm->cjs", "cjs->esm"] as const) {
        for (const mode of ["blocked-before-init", "frozen-after-ready", "non-writable-element"] as const) {
          const file = path.join(dir, `${order.replace("->", "-")}-${mode}.mjs`);
          writeFileSync(
            file,
            `
            import { createRequire } from "node:module";
            const req = createRequire(import.meta.url);
            const esmMod = await import(${JSON.stringify(esmEntry)});
            const cjsMod = req(${JSON.stringify(cjsEntry)});
            const firstCtor = ${JSON.stringify(order)} === "esm->cjs" ? esmMod.StructSDK : cjsMod.StructSDK;
            const secondCtor = ${JSON.stringify(order)} === "esm->cjs" ? cjsMod.StructSDK : esmMod.StructSDK;
            const { generateText } = await import("ai");

            const appOwned = { name: "app-owned-integration" };
            globalThis.AI_SDK_TELEMETRY_INTEGRATIONS = [appOwned];

            const STATE_KEY = Symbol.for("@struct-ai/sdk.state/1");
            if (${JSON.stringify(mode)} === "blocked-before-init") {
              const ints = Object.create(null);
              ints.generation = 0;
              Object.defineProperty(ints, "vercelAi", {
                configurable: true,
                get() { throw new Error("hostile vercelAi getter"); },
                set() { throw new Error("hostile vercelAi setter"); },
              });
              const root = Object.create(null);
              root.integrations = ints;
              Object.defineProperty(globalThis, STATE_KEY, { value: root, configurable: true, writable: true });
            }

            const makeModel = (label) => ({
              specificationVersion: "v3",
              provider: "mock.chat",
              modelId: label,
              supportedUrls: {},
              async doGenerate() {
                return {
                  content: [{ type: "text", text: "ok-" + label }],
                  finishReason: { unified: "stop", raw: "stop" },
                  usage: {
                    inputTokens: { total: 4, noCache: 4, cacheRead: 0, cacheWrite: 0 },
                    outputTokens: { total: 2, text: 2, reasoning: 0 },
                  },
                  warnings: [],
                };
              },
            });

            let sdk1Ref;
            let entry1Ref;
            let text1;
            let afterFirstShutdown;

            await (async () => {
              const sdk1 = new firstCtor();
              sdk1Ref = new WeakRef(sdk1);
              sdk1.init({
                ingestKey: "pk-v-atomic",
                endpoint: ${JSON.stringify(sink.endpoint)},
                serviceName: "vercel-atomic",
                observations: false,
                instrumentations: { openai: false, anthropic: false, langchain: false },
              });
              await sdk1.ready;

              if (${JSON.stringify(mode)} === "frozen-after-ready") {
                const ints = globalThis[STATE_KEY].integrations;
                entry1Ref = new WeakRef(ints.vercelAi.entry);
                Object.defineProperty(ints, "vercelAi", {
                  value: ints.vercelAi,
                  writable: false,
                  configurable: false,
                  enumerable: true,
                });
              } else if (${JSON.stringify(mode)} === "non-writable-element") {
                const list = globalThis.AI_SDK_TELEMETRY_INTEGRATIONS;
                const proxy = list[1];
                entry1Ref = new WeakRef(proxy);
                Object.defineProperty(list, 1, {
                  value: proxy,
                  writable: false,
                  configurable: true,
                  enumerable: true,
                });
              }

              const r1 = await generateText({ model: makeModel("cycle1"), prompt: "hi" });
              text1 = r1.text;
              await sdk1.shutdown(5000);
              afterFirstShutdown = globalThis.AI_SDK_TELEMETRY_INTEGRATIONS.slice();
            })();

            if (${JSON.stringify(mode)} === "frozen-after-ready") {
              for (let i = 0; i < 20; i++) {
                await new Promise((r) => setTimeout(r, 15));
                global.gc();
              }
            }
            const sdk1Collected = sdk1Ref ? sdk1Ref.deref() === undefined : false;
            const entry1Collected = entry1Ref ? entry1Ref.deref() === undefined : false;

            const sdk2 = new secondCtor();
            sdk2.init({
              ingestKey: "pk-v-atomic",
              endpoint: ${JSON.stringify(sink.endpoint)},
              serviceName: "vercel-atomic",
              observations: false,
              instrumentations: { openai: false, anthropic: false, langchain: false },
            });
            await sdk2.ready;
            if (${JSON.stringify(mode)} === "non-writable-element") {
              const list = globalThis.AI_SDK_TELEMETRY_INTEGRATIONS;
              if (list.length > 1) {
                Object.defineProperty(list, 1, {
                  value: list[1],
                  writable: false,
                  configurable: true,
                  enumerable: true,
                });
              }
            }
            const r2 = await generateText({ model: makeModel("cycle2"), prompt: "hi" });
            await sdk2.shutdown(5000);
            const afterSecondShutdown = globalThis.AI_SDK_TELEMETRY_INTEGRATIONS.slice();

            console.log(JSON.stringify({
              text1,
              text2: r2.text,
              len1: afterFirstShutdown.length,
              preserved1: afterFirstShutdown[0] === appOwned,
              len2: afterSecondShutdown.length,
              preserved2: afterSecondShutdown[0] === appOwned,
              sdk1Collected,
              entry1Collected,
            }));
            `
          );

          const beforeReqCount = sink.to("/v1/traces").length;
          const run = await new Promise<{ status: number | null; stdout: string; stderr: string }>((resolve) => {
            const child = spawn(process.execPath, ["--expose-gc", file], { cwd: pkgDir, env: { PATH: process.env.PATH } });
            let stdout = "";
            let stderr = "";
            child.stdout.on("data", (c: Buffer) => { stdout += c.toString(); });
            child.stderr.on("data", (c: Buffer) => { stderr += c.toString(); });
            const timer = setTimeout(() => child.kill("SIGKILL"), 25_000);
            child.on("close", (status) => { clearTimeout(timer); resolve({ status, stdout, stderr }); });
          });

          expect(run.status, `${order}/${mode}: ${run.stderr}`).toBe(0);
          const out = JSON.parse(run.stdout.trim().split("\n").at(-1)!) as {
            text1: string;
            text2: string;
            len1: number;
            preserved1: boolean;
            len2: number;
            preserved2: boolean;
            sdk1Collected: boolean;
            entry1Collected: boolean;
          };
          expect(out.text1, `${order}/${mode}`).toBe("ok-cycle1");
          expect(out.text2, `${order}/${mode}`).toBe("ok-cycle2");
          expect(out.len1, `${order}/${mode} len1`).toBe(1);
          expect(out.preserved1, `${order}/${mode} preserved1`).toBe(true);
          expect(out.len2, `${order}/${mode} len2`).toBe(1);
          expect(out.preserved2, `${order}/${mode} preserved2`).toBe(true);
          if (mode === "frozen-after-ready") {
            expect(out.sdk1Collected, `${order}/${mode} stopped SDK must be collected`).toBe(true);
            expect(out.entry1Collected, `${order}/${mode} stopped proxy/integration must be collected`).toBe(true);
          }

          const newSpans = sink
            .to("/v1/traces")
            .slice(beforeReqCount)
            .flatMap((r) => itemsOf(decodeTraces(r.body)));
          const c1Chats = newSpans.filter((s) => s.name === "chat cycle1");
          const c2Chats = newSpans.filter((s) => s.name === "chat cycle2");
          if (mode === "blocked-before-init") {
            expect(c1Chats.length, `${order}/${mode} cycle1`).toBe(0);
            expect(c2Chats.length, `${order}/${mode} cycle2`).toBe(0);
          } else if (mode === "frozen-after-ready") {
            expect(c1Chats.length, `${order}/${mode} cycle1`).toBe(1);
            expect(c2Chats.length, `${order}/${mode} cycle2`).toBe(0);
          } else {
            expect(c1Chats.length, `${order}/${mode} cycle1`).toBe(1);
            expect(c2Chats.length, `${order}/${mode} cycle2`).toBe(1);
          }
        }
      }
    } finally {
      rmSync(dir, { recursive: true, force: true });
      await sink.close();
    }
  }, 60_000);

  it("revokes and releases a locked materialized Vercel AI SDK registry entry in both dialect orders under GC", async () => {
    const pkgDir = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
    const esmEntry = pathToFileURL(path.join(pkgDir, "dist", "esm", "index.js")).href;
    const cjsEntry = path.join(pkgDir, "dist", "commonjs", "index.js");
    const dir = mkdtempSync(path.join(pkgDir, "node_modules", ".struct-vercel-locked-mat-"));
    const sink = await OtlpSink.start();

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
          const { generateText } = await import("ai");

          const appOwned = { name: "app-owned-locked" };
          globalThis.AI_SDK_TELEMETRY_INTEGRATIONS = [appOwned];

          const makeModel = (label) => ({
            specificationVersion: "v3",
            provider: "mock.chat",
            modelId: label,
            supportedUrls: {},
            async doGenerate() {
              return {
                content: [{ type: "text", text: "ok-" + label }],
                finishReason: { unified: "stop", raw: "stop" },
                usage: {
                  inputTokens: { total: 4, noCache: 4, cacheRead: 0, cacheWrite: 0 },
                  outputTokens: { total: 2, text: 2, reasoning: 0 },
                },
                warnings: [],
              };
            },
          });

          let sdkARef;
          let text1;
          let text2;
          let appIntact;

          await (async () => {
            const sdkA = new firstCtor();
            sdkARef = new WeakRef(sdkA);
            sdkA.init({
              ingestKey: "pk-v-locked",
              endpoint: ${JSON.stringify(sink.endpoint)},
              serviceName: "vercel-locked",
              observations: false,
              instrumentations: { openai: false, anthropic: false, langchain: false },
            });
            await sdkA.ready;

            // Materialize A on first call.
            const r1 = await generateText({ model: makeModel("mat1"), prompt: "hi" });
            text1 = r1.text;

            // Lock the materialized registry entry (non-writable, non-configurable) and freeze the array.
            const list = globalThis.AI_SDK_TELEMETRY_INTEGRATIONS;
            Object.defineProperty(list, 1, {
              value: list[1],
              writable: false,
              configurable: false,
              enumerable: true,
            });
            Object.freeze(list);

            // Initialize disabled opposite-dialect B and call again BEFORE shutting down A.
            const sdkB = new secondCtor();
            sdkB.init({
              ingestKey: "pk-v-locked-b",
              endpoint: ${JSON.stringify(sink.endpoint)},
              serviceName: "vercel-locked-b",
              observations: false,
              instrumentations: false,
            });
            await sdkB.ready;

            const r2 = await generateText({ model: makeModel("mat2"), prompt: "hi again" });
            text2 = r2.text;

            await sdkA.shutdown(5000);
            await sdkB.shutdown(5000);
            appIntact = globalThis.AI_SDK_TELEMETRY_INTEGRATIONS[0] === appOwned;
          })();

          for (let i = 0; i < 20; i++) {
            await new Promise((r) => setTimeout(r, 15));
            global.gc();
          }

          console.log(JSON.stringify({
            text1,
            text2,
            appIntact,
            sdkACollected: sdkARef.deref() === undefined,
          }));
          `
        );

        const beforeReqCount = sink.to("/v1/traces").length;
        const run = await new Promise<{ status: number | null; stdout: string; stderr: string }>((resolve) => {
          const child = spawn(process.execPath, ["--expose-gc", file], { cwd: pkgDir, env: { PATH: process.env.PATH } });
          let stdout = "";
          let stderr = "";
          child.stdout.on("data", (c: Buffer) => { stdout += c.toString(); });
          child.stderr.on("data", (c: Buffer) => { stderr += c.toString(); });
          const timer = setTimeout(() => child.kill("SIGKILL"), 25_000);
          child.on("close", (status) => { clearTimeout(timer); resolve({ status, stdout, stderr }); });
        });

        expect(run.status, `${order}: ${run.stderr}`).toBe(0);
        const out = JSON.parse(run.stdout.trim().split("\n").at(-1)!) as {
          text1: string;
          text2: string;
          appIntact: boolean;
          sdkACollected: boolean;
        };
        expect(out, order).toEqual({
          text1: "ok-mat1",
          text2: "ok-mat2",
          appIntact: true,
          sdkACollected: true,
        });

        const newSpans = sink
          .to("/v1/traces")
          .slice(beforeReqCount)
          .flatMap((r) => itemsOf(decodeTraces(r.body)));
        expect(newSpans.filter((s) => s.name === "chat mat1"), `${order} mat1`).toHaveLength(1);
        expect(newSpans.filter((s) => s.name === "chat mat2"), `${order} mat2 must emit 0 spans`).toHaveLength(0);
      }
    } finally {
      rmSync(dir, { recursive: true, force: true });
      await sink.close();
    }
  }, 60_000);

  it("deactivates and releases OpenAI, Anthropic, and LangChain when integration slots are locked non-writable in both dialect orders", async () => {
    const pkgDir = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
    const esmEntry = pathToFileURL(path.join(pkgDir, "dist", "esm", "index.js")).href;
    const cjsEntry = path.join(pkgDir, "dist", "commonjs", "index.js");
    const dir = mkdtempSync(path.join(pkgDir, "node_modules", ".struct-locked-slots-"));

    try {
      for (const order of ["esm->cjs", "cjs->esm"] as const) {
        for (const trigger of ["shutdown-a", "disabled-b"] as const) {
          const file = path.join(dir, `${order.replace("->", "-")}-${trigger}.mjs`);
          writeFileSync(
            file,
            `
            import { createRequire } from "node:module";
            const req = createRequire(import.meta.url);
            const esmMod = await import(${JSON.stringify(esmEntry)});
            const cjsMod = req(${JSON.stringify(cjsEntry)});
            const firstCtor = ${JSON.stringify(order)} === "esm->cjs" ? esmMod.StructSDK : cjsMod.StructSDK;
            const secondCtor = ${JSON.stringify(order)} === "esm->cjs" ? cjsMod.StructSDK : esmMod.StructSDK;

            // App-owned recording TracerProvider (stays alive after sdkA.shutdown()).
            const recordedSpans = [];
            const makeSpan = (name) => {
              const rec = { name, ends: 0 };
              recordedSpans.push(rec);
              const ctx = { traceId: "a".repeat(32), spanId: String(recordedSpans.length).padStart(16, "0"), traceFlags: 1 };
              return {
                spanContext: () => ctx,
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
            };
            const appProvider = {
              getTracer: () => ({
                startSpan: (name) => makeSpan(name),
                startActiveSpan: (name, ...rest) => rest[rest.length - 1](makeSpan(name)),
              }),
            };

            let sdkARef;
            let inFlightText = "";
            let spansBeforeAfterCalls = 0;
            let spansAfterDisabledCalls = 0;
            let inFlightSpanEnds = 0;
            let afterResults;

            await (async () => {
              const sdkA = new firstCtor();
              sdkARef = new WeakRef(sdkA);
              sdkA.init({
                tracerProvider: appProvider,
                observations: false,
                instrumentations: { vercelAi: false },
              });
              await sdkA.ready;

              const { default: OpenAI } = await import("openai");
              const { default: Anthropic } = await import("@anthropic-ai/sdk");
              const { BaseChatModel } = await import("@langchain/core/language_models/chat_models");
              const { AIMessage, AIMessageChunk } = await import("@langchain/core/messages");
              const { ChatGenerationChunk } = await import("@langchain/core/outputs");

              let releaseSecondChunk;
              const secondChunkGate = new Promise((r) => { releaseSecondChunk = r; });

              class TestChat extends BaseChatModel {
                constructor(gated = false) { super({}); this.gated = gated; }
                _llmType() { return "locked-slot-chat"; }
                async _generate() {
                  return { generations: [{ text: "lc-after-ok", message: new AIMessage("lc-after-ok") }] };
                }
                async *_streamResponseChunks() {
                  yield new ChatGenerationChunk({ text: "c1-", message: new AIMessageChunk("c1-") });
                  if (this.gated) await secondChunkGate;
                  yield new ChatGenerationChunk({ text: "c2", message: new AIMessageChunk("c2") });
                }
              }

              // Start an in-flight LangChain stream under A BEFORE locking slots & deactivating.
              const inFlightModel = new TestChat(true);
              const inFlightStream = await inFlightModel.stream("in-flight");
              const inFlightIter = inFlightStream[Symbol.asyncIterator]();
              const firstChunk = await inFlightIter.next();
              inFlightText += String(firstChunk.value?.content ?? "");

              // Lock openai, anthropic, and langchain slots non-writable/non-configurable with existing values.
              const STATE_KEY = Symbol.for("@struct-ai/sdk.state/1");
              const ints = globalThis[STATE_KEY].integrations;
              for (const slot of ["openai", "anthropic", "langchain"]) {
                Object.defineProperty(ints, slot, {
                  value: ints[slot],
                  writable: false,
                  configurable: false,
                  enumerable: true,
                });
              }

              let sdkB;
              if (${JSON.stringify(trigger)} === "shutdown-a") {
                await sdkA.shutdown(2000);
              } else {
                sdkB = new secondCtor();
                sdkB.init({
                  tracerProvider: appProvider,
                  observations: false,
                  instrumentations: false,
                });
                await sdkB.ready;
              }

              // Finish the already-running A stream: must still complete cleanly once.
              releaseSecondChunk();
              const secondChunk = await inFlightIter.next();
              inFlightText += String(secondChunk.value?.content ?? "");
              await inFlightIter.next();
              await new Promise((r) => setTimeout(r, 20));
              spansBeforeAfterCalls = recordedSpans.length;
              inFlightSpanEnds = recordedSpans[0]?.ends ?? -1;

              // Now invoke OpenAI, Anthropic, and LangChain (invoke + stream): 0 new Struct spans.
              const oai = new OpenAI({
                apiKey: "sk-test",
                maxRetries: 0,
                fetch: async () => new Response(JSON.stringify({
                  id: "resp_after",
                  object: "response",
                  model: "gpt-4o-mini",
                  status: "completed",
                  output: [{ type: "message", role: "assistant", content: [{ type: "output_text", text: "oai-after-ok" }] }],
                  usage: { input_tokens: 2, output_tokens: 1, total_tokens: 3 },
                }), { status: 200, headers: { "content-type": "application/json" } }),
              });
              const oaiRes = await oai.responses.create({ model: "gpt-4o-mini", input: "hi" });

              const ant = new Anthropic({
                apiKey: "sk-ant",
                maxRetries: 0,
                fetch: async () => new Response(JSON.stringify({
                  id: "msg_after",
                  type: "message",
                  role: "assistant",
                  model: "claude-sonnet-4-5",
                  content: [{ type: "text", text: "ant-after-ok" }],
                  stop_reason: "end_turn",
                  stop_sequence: null,
                  usage: { input_tokens: 2, output_tokens: 1 },
                }), { status: 200, headers: { "content-type": "application/json" } }),
              });
              const antRes = await ant.messages.create({ model: "claude-sonnet-4-5", max_tokens: 16, messages: [{ role: "user", content: "hi" }] });

              const afterModel = new TestChat(false);
              const lcInv = await afterModel.invoke("after");
              let lcStrText = "";
              for await (const ch of await afterModel.stream("after")) {
                lcStrText += String(ch.content);
              }

              spansAfterDisabledCalls = recordedSpans.length;
              afterResults = {
                oai: oaiRes.output_text,
                ant: antRes.content[0].text,
                lcInv: String(lcInv.content),
                lcStr: lcStrText,
              };

              if (sdkB) {
                await sdkA.shutdown(2000);
                await sdkB.shutdown(2000);
              }
            })();

            for (let i = 0; i < 20; i++) {
              await new Promise((r) => setTimeout(r, 15));
              global.gc();
            }

            console.log(JSON.stringify({
              inFlightText,
              inFlightSpanEnds,
              newSpansAfterDeactivate: spansAfterDisabledCalls - spansBeforeAfterCalls,
              afterResults,
              sdkACollected: sdkARef.deref() === undefined,
            }));
            `
          );

          const run = await new Promise<{ status: number | null; stdout: string; stderr: string }>((resolve) => {
            const child = spawn(process.execPath, ["--expose-gc", file], { cwd: pkgDir, env: { PATH: process.env.PATH } });
            let stdout = "";
            let stderr = "";
            child.stdout.on("data", (c: Buffer) => { stdout += c.toString(); });
            child.stderr.on("data", (c: Buffer) => { stderr += c.toString(); });
            const timer = setTimeout(() => child.kill("SIGKILL"), 25_000);
            child.on("close", (status) => { clearTimeout(timer); resolve({ status, stdout, stderr }); });
          });

          expect(run.status, `${order}/${trigger}: ${run.stderr}`).toBe(0);
          const out = JSON.parse(run.stdout.trim().split("\n").at(-1)!) as {
            inFlightText: string;
            inFlightSpanEnds: number;
            newSpansAfterDeactivate: number;
            afterResults: { oai: string; ant: string; lcInv: string; lcStr: string };
            sdkACollected: boolean;
          };
          expect(out, `${order}/${trigger}`).toEqual({
            inFlightText: "c1-c2",
            inFlightSpanEnds: 1,
            newSpansAfterDeactivate: 0,
            afterResults: {
              oai: "oai-after-ok",
              ant: "ant-after-ok",
              lcInv: "lc-after-ok",
              lcStr: "c1-c2",
            },
            sdkACollected: true,
          });
        }
      }
    } finally {
      rmSync(dir, { recursive: true, force: true });
    }
  }, 60_000);

  it("shares the 4096 Observations reaction cap and reaction_cap reporting across dialects when shared root is frozen before observations exists", async () => {
    const pkgDir = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
    const esmEntry = pathToFileURL(path.join(pkgDir, "dist", "esm", "index.js")).href;
    const cjsEntry = path.join(pkgDir, "dist", "commonjs", "index.js");
    const dir = mkdtempSync(path.join(tmpdir(), "struct-obs-frozen-cap-"));

    const targetFile = path.join(dir, "direct-promise-target.mjs");
    const rawSource = `export async function directPromise(gate) {\n  return gate;\n}\n`;
    const guarded = transform(rawSource, {
      filename: "src/direct-promise-target.mjs",
      packageName: "@acme/cap",
      pathInPackage: "src/direct-promise-target.mjs",
      format: "esm",
    });
    expect("unchanged" in guarded).toBe(false);
    if ("unchanged" in guarded) throw new Error(guarded.reason);
    writeFileSync(targetFile, guarded.code);

    const compiled = compile([
      {
        observation: "obs_frozen_cap",
        definition: {
          target: { module: "@acme/cap/src/direct-promise-target.mjs", symbol: "directPromise" },
          at: { event: "return" },
          capture: {
            value: { read: "result", type: "int" },
          },
          emit: {
            event: {
              name: "cap.return",
              attributes: {
                "cap.value": { field: "value" },
              },
            },
          },
        },
      },
    ]);
    const pkg = configPackage(compiled, [
      { id: "obs_frozen_cap", definitions: [compiled[0]!.record.artifact.definition_id] },
    ]);

    try {
      for (const order of ["esm->cjs", "cjs->esm"] as const) {
        const batches: Uint8Array[] = [];
        const deliveryHeaders: string[] = [];
        const server = createServer((req, res) => {
          const chunks: Buffer[] = [];
          req.on("data", (c: Buffer) => chunks.push(c));
          req.on("end", () => {
            const url = new URL(req.url ?? "/", "http://127.0.0.1");
            const dh = req.headers["x-struct-delivery"];
            if (typeof dh === "string") deliveryHeaders.push(dh);
            if (req.method === "POST" && url.pathname === "/v1/observations/batches") {
              const raw = Buffer.concat(chunks);
              const enc = req.headers["content-encoding"];
              batches.push(new Uint8Array(enc === "gzip" ? gunzipSync(raw) : raw));
              res.writeHead(202).end();
              return;
            }
            if (url.pathname.startsWith("/api/observations/runtime/artifacts/")) {
              res.writeHead(200, { "content-type": "application/gzip" });
              res.end(pkg.payload);
              return;
            }
            if (url.pathname.startsWith("/api/observations/runtime/config")) {
              res.writeHead(200, { "content-type": "application/json", etag: 'W/"art_cap_1"' });
              res.end(
                JSON.stringify({
                  format: "struct-config/1",
                  scope: { tenantId: "t_1", service: SERVICE, environment: ENVIRONMENT, incarnation: "inc_1" },
                  kind: "full",
                  result: { revision: 1, artifactId: "art_cap_1" },
                  head: { revision: 1 },
                  compressedBytes: pkg.compressedBytes,
                  decodedBytes: pkg.decodedBytes,
                  payloadSha256: pkg.payloadSha256,
                  serverNow: new Date().toISOString(),
                })
              );
              return;
            }
            res.writeHead(200).end();
          });
        });

        await new Promise<void>((resolve) => server.listen(0, "127.0.0.1", resolve));
        const port = (server.address() as AddressInfo).port;
        const apiUrl = `http://127.0.0.1:${port}`;
        const runnerFile = path.join(dir, `cap-${order.replace("->", "-")}.mjs`);

        writeFileSync(
          runnerFile,
          `
          import { createRequire } from "node:module";
          const req = createRequire(import.meta.url);
          const esmMod = await import(${JSON.stringify(esmEntry)});
          const cjsMod = req(${JSON.stringify(cjsEntry)});
          const firstCtor = ${JSON.stringify(order)} === "esm->cjs" ? esmMod.StructSDK : cjsMod.StructSDK;
          const secondCtor = ${JSON.stringify(order)} === "esm->cjs" ? cjsMod.StructSDK : esmMod.StructSDK;

          const STATE_KEY = Symbol.for("@struct-ai/sdk.state/1");
          const frozenRoot = Object.freeze(Object.create(null));
          Object.defineProperty(globalThis, STATE_KEY, { value: frozenRoot, configurable: true, writable: true });

          const RUNTIME_KEY = Symbol.for("struct.observations.runtime/1");
          const OBS_SLOT = Symbol.for("@struct-ai/sdk.observations.state/1");
          const targetMod = await import(${JSON.stringify(pathToFileURL(targetFile).href)});

          const waitRuntime = async (prev) => {
            const deadline = Date.now() + 8000;
            while (Date.now() < deadline) {
              const owner = globalThis[RUNTIME_KEY]?.owner;
              if (owner && owner !== prev) return owner;
              await new Promise((r) => setTimeout(r, 25));
            }
            throw new Error("timed out waiting for runtime");
          };
          const waitBound = async (owner) => {
            const deadline = Date.now() + 8000;
            while (Date.now() < deadline) {
              if (owner.modules?.some((m) => m.slots?.some((s) => s !== 0))) return;
              await new Promise((r) => setTimeout(r, 25));
            }
            throw new Error("timed out waiting for binding");
          };

          const sdkA = new firstCtor();
          sdkA.init({
            ingestKey: "sk-cap",
            endpoint: ${JSON.stringify(apiUrl)},
            apiUrl: ${JSON.stringify(apiUrl)},
            serviceName: ${JSON.stringify(SERVICE)},
            environment: ${JSON.stringify(ENVIRONMENT)},
            instrumentations: false,
            observationPollIntervalMs: 500,
          });
          await sdkA.ready;
          const runtimeA = await waitRuntime(undefined);
          await waitBound(runtimeA);

          const resolvers = [];
          const pendingA = [];
          for (let i = 0; i < 4096; i++) {
            let resolve;
            const p = new Promise((r) => { resolve = r; });
            resolvers.push(resolve);
            pendingA.push(targetMod.directPromise(p));
          }
          const sharedReactions = globalThis[RUNTIME_KEY][OBS_SLOT]?.reactions;
          const outstandingAfterFill = sharedReactions?.outstanding ?? -1;

          await sdkA.shutdown(2000);

          const sdkB = new secondCtor();
          sdkB.init({
            ingestKey: "sk-cap",
            endpoint: ${JSON.stringify(apiUrl)},
            apiUrl: ${JSON.stringify(apiUrl)},
            serviceName: ${JSON.stringify(SERVICE)},
            environment: ${JSON.stringify(ENVIRONMENT)},
            instrumentations: false,
            observationPollIntervalMs: 500,
          });
          await sdkB.ready;
          const runtimeB = await waitRuntime(runtimeA);
          await waitBound(runtimeB);

          // Cap is full: B must refuse reaction attachment, emit blocked_read, and increment capped.
          const cappedVal = await targetMod.directPromise(Promise.resolve(42));
          const outstandingAfterOverflow = sharedReactions?.outstanding ?? -1;
          const cappedCount = sharedReactions?.capped ?? -1;

          const keepalive = setInterval(() => {}, 500);
          try {
          // Trigger a config poll so X-Struct-Delivery reports refused.reaction_cap.
          await runtimeB.pollNow();
          await sdkB.flush(3000);

          // Settle all 4,096 of A's promises to release reaction capacity.
          for (let i = 0; i < resolvers.length; i++) resolvers[i](i);
          await Promise.all(pendingA);
          await new Promise((r) => setTimeout(r, 30));
          const outstandingAfterSettle = sharedReactions?.outstanding ?? -1;

          // Now capacity is free: B attaches a reaction and captures 99 cleanly.
          const recoveredVal = await targetMod.directPromise(Promise.resolve(99));
          await sdkB.flush(3000);
          await sdkB.shutdown(2000);

          console.log(JSON.stringify({
            outstandingAfterFill,
            cappedVal,
            outstandingAfterOverflow,
            cappedCount,
            outstandingAfterSettle,
            recoveredVal,
          }));
          } finally {
            clearInterval(keepalive);
          }
          `
        );

        try {
          const run = await new Promise<{ status: number | null; stdout: string; stderr: string }>((resolve) => {
            const child = spawn(process.execPath, [runnerFile], { cwd: pkgDir, env: { PATH: process.env.PATH } });
            let stdout = "";
            let stderr = "";
            child.stdout.on("data", (c: Buffer) => { stdout += c.toString(); });
            child.stderr.on("data", (c: Buffer) => { stderr += c.toString(); });
            const timer = setTimeout(() => child.kill("SIGKILL"), 30_000);
            child.on("close", (status) => { clearTimeout(timer); resolve({ status, stdout, stderr }); });
          });

          expect(run.status, `${order}: ${run.stderr}`).toBe(0);
          const out = JSON.parse(run.stdout.trim().split("\n").at(-1)!) as {
            outstandingAfterFill: number;
            cappedVal: number;
            outstandingAfterOverflow: number;
            cappedCount: number;
            outstandingAfterSettle: number;
            recoveredVal: number;
          };
          expect(out, order).toEqual({
            outstandingAfterFill: 4096,
            cappedVal: 42,
            outstandingAfterOverflow: 4096,
            cappedCount: 1,
            outstandingAfterSettle: 0,
            recoveredVal: 99,
          });

          const events = batches.flatMap((b) => decode(b, compiled));
          expect(events.map((e) => e.fields["cap.value"]), `${order} decoded values`).toEqual([
            { state: "blocked_read" },
            { int: "99" },
          ]);
          expect(
            deliveryHeaders.some((h) => h.includes("reaction_cap")),
            `${order} X-Struct-Delivery must report reaction_cap (headers=${JSON.stringify(deliveryHeaders)})`
          ).toBe(true);
        } finally {
          await new Promise<void>((resolve) => server.close(() => resolve()));
        }
      }
    } finally {
      rmSync(dir, { recursive: true, force: true });
    }
  }, 60_000);

  it("refuses Observations startup cleanly when neither shared state root nor guard registry can hold shared accounting", async () => {
    const pkgDir = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
    const esmEntry = pathToFileURL(path.join(pkgDir, "dist", "esm", "index.js")).href;
    const dir = mkdtempSync(path.join(tmpdir(), "struct-obs-refusal-"));
    let configRequests = 0;
    const server = createServer((req, res) => {
      const url = new URL(req.url ?? "/", "http://127.0.0.1");
      if (url.pathname.startsWith("/api/observations/runtime/config")) {
        configRequests += 1;
      }
      res.writeHead(200).end();
    });
    await new Promise<void>((resolve) => server.listen(0, "127.0.0.1", resolve));
    const apiUrl = `http://127.0.0.1:${(server.address() as AddressInfo).port}`;

    try {
      const targetFile = path.join(dir, "refusal-target.mjs");
      const guarded = transform(`export function compute(x) { return x * 3; }\n`, {
        filename: "src/refusal-target.mjs",
        packageName: "@acme/refusal",
        pathInPackage: "src/refusal-target.mjs",
        format: "esm",
      });
      if ("unchanged" in guarded) throw new Error(guarded.reason);
      writeFileSync(targetFile, guarded.code);

      const runner = path.join(dir, "runner.mjs");
      writeFileSync(
        runner,
        `
        const STATE_KEY = Symbol.for("@struct-ai/sdk.state/1");
        const RUNTIME_KEY = Symbol.for("struct.observations.runtime/1");
        Object.defineProperty(globalThis, STATE_KEY, { value: Object.freeze(Object.create(null)), configurable: true, writable: true });
        Object.defineProperty(globalThis, RUNTIME_KEY, { value: Object.freeze({ v: 2, modules: [] }), configurable: true, writable: true });

        const { StructSDK } = await import(${JSON.stringify(esmEntry)});
        const target = await import(${JSON.stringify(pathToFileURL(targetFile).href)});

        const sdk = new StructSDK();
        sdk.init({
          ingestKey: "sk-refusal",
          endpoint: ${JSON.stringify(apiUrl)},
          apiUrl: ${JSON.stringify(apiUrl)},
          serviceName: ${JSON.stringify(SERVICE)},
          environment: ${JSON.stringify(ENVIRONMENT)},
          instrumentations: false,
          observationPollIntervalMs: 500,
        });
        await sdk.ready;
        await new Promise((r) => setTimeout(r, 150));
        const value = target.compute(7);
        const hasOwner = globalThis[RUNTIME_KEY]?.owner !== undefined;
        await sdk.shutdown(1000);
        console.log(JSON.stringify({ value, hasOwner }));
        `
      );

      const run = await new Promise<{ status: number | null; stdout: string; stderr: string }>((resolve) => {
        const child = spawn(process.execPath, [runner], { cwd: pkgDir, env: { PATH: process.env.PATH } });
        let stdout = "";
        let stderr = "";
        child.stdout.on("data", (c: Buffer) => { stdout += c.toString(); });
        child.stderr.on("data", (c: Buffer) => { stderr += c.toString(); });
        const timer = setTimeout(() => child.kill("SIGKILL"), 15_000);
        child.on("close", (status) => { clearTimeout(timer); resolve({ status, stdout, stderr }); });
      });

      expect(run.status, run.stderr).toBe(0);
      expect(JSON.parse(run.stdout.trim().split("\n").at(-1)!)).toEqual({
        value: 21,
        hasOwner: false,
      });
      expect(configRequests).toBe(0);
    } finally {
      await new Promise<void>((resolve) => server.close(() => resolve()));
      rmSync(dir, { recursive: true, force: true });
    }
  }, 30_000);

  it("revokes autoInstrument dispatch and releases SDK A when shared root is frozen after ready before libraries load", async () => {
    const pkgDir = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
    const esmEntry = pathToFileURL(path.join(pkgDir, "dist", "esm", "index.js")).href;
    const cjsEntry = path.join(pkgDir, "dist", "commonjs", "index.js");
    const dir = mkdtempSync(path.join(pkgDir, "node_modules", ".struct-frozen-root-dispatch-"));

    try {
      for (const order of ["esm->cjs", "cjs->esm"] as const) {
        for (const trigger of ["shutdown-a", "disabled-b"] as const) {
          const file = path.join(dir, `${order.replace("->", "-")}-${trigger}.mjs`);
          writeFileSync(
            file,
            `
            import { createRequire } from "node:module";
            const req = createRequire(import.meta.url);
            const esmMod = await import(${JSON.stringify(esmEntry)});
            const cjsMod = req(${JSON.stringify(cjsEntry)});
            const firstCtor = ${JSON.stringify(order)} === "esm->cjs" ? esmMod.StructSDK : cjsMod.StructSDK;
            const secondCtor = ${JSON.stringify(order)} === "esm->cjs" ? cjsMod.StructSDK : esmMod.StructSDK;

            const recordedSpans = [];
            const appProvider = {
              getTracer: () => ({
                startSpan: (name) => {
                  const rec = { name, ends: 0 };
                  recordedSpans.push(rec);
                  return {
                    spanContext: () => ({ traceId: "b".repeat(32), spanId: String(recordedSpans.length).padStart(16, "0"), traceFlags: 1 }),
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
                startActiveSpan: (name, ...rest) => rest[rest.length - 1](appProvider.getTracer().startSpan(name)),
              }),
            };

            let sdkARef;
            let results;
            await (async () => {
              const sdkA = new firstCtor();
              sdkARef = new WeakRef(sdkA);
              sdkA.init({
                tracerProvider: appProvider,
                observations: false,
                instrumentations: { vercelAi: false },
              });
              await sdkA.ready;

              // Freeze the shared root BEFORE any AI libraries are loaded.
              const STATE_KEY = Symbol.for("@struct-ai/sdk.state/1");
              Object.freeze(globalThis[STATE_KEY]);

              let sdkB;
              if (${JSON.stringify(trigger)} === "shutdown-a") {
                await sdkA.shutdown(2000);
              } else {
                sdkB = new secondCtor();
                sdkB.init({
                  tracerProvider: appProvider,
                  observations: false,
                  instrumentations: false,
                });
                await sdkB.ready;
              }

              // Now load previously unused OpenAI, Anthropic, and LangChain modules and run calls.
              const { default: OpenAI } = await import("openai");
              const { default: Anthropic } = await import("@anthropic-ai/sdk");
              const { BaseChatModel } = await import("@langchain/core/language_models/chat_models");
              const { AIMessage, AIMessageChunk } = await import("@langchain/core/messages");
              const { ChatGenerationChunk } = await import("@langchain/core/outputs");

              const oai = new OpenAI({
                apiKey: "sk-test",
                maxRetries: 0,
                fetch: async () => new Response(JSON.stringify({
                  id: "resp_fr",
                  object: "response",
                  model: "gpt-4o-mini",
                  status: "completed",
                  output: [{ type: "message", role: "assistant", content: [{ type: "output_text", text: "oai-fr-ok" }] }],
                  usage: { input_tokens: 2, output_tokens: 1, total_tokens: 3 },
                }), { status: 200, headers: { "content-type": "application/json" } }),
              });
              const oaiRes = await oai.responses.create({ model: "gpt-4o-mini", input: "hi" });

              const ant = new Anthropic({
                apiKey: "sk-ant",
                maxRetries: 0,
                fetch: async () => new Response(JSON.stringify({
                  id: "msg_fr",
                  type: "message",
                  role: "assistant",
                  model: "claude-sonnet-4-5",
                  content: [{ type: "text", text: "ant-fr-ok" }],
                  stop_reason: "end_turn",
                  stop_sequence: null,
                  usage: { input_tokens: 2, output_tokens: 1 },
                }), { status: 200, headers: { "content-type": "application/json" } }),
              });
              const antRes = await ant.messages.create({ model: "claude-sonnet-4-5", max_tokens: 16, messages: [{ role: "user", content: "hi" }] });

              class TestChat extends BaseChatModel {
                _llmType() { return "fr-chat"; }
                async _generate() { return { generations: [{ text: "lc-fr-ok", message: new AIMessage("lc-fr-ok") }] }; }
                async *_streamResponseChunks() {
                  yield new ChatGenerationChunk({ text: "s1", message: new AIMessageChunk("s1") });
                }
              }
              const lcModel = new TestChat({});
              const lcInv = await lcModel.invoke("hi");
              let lcStr = "";
              for await (const ch of await lcModel.stream("hi")) lcStr += String(ch.content);

              results = { oai: oaiRes.output_text, ant: antRes.content[0].text, lcInv: String(lcInv.content), lcStr };
              if (sdkB) {
                await sdkA.shutdown(2000);
                await sdkB.shutdown(2000);
              }
            })();

            for (let i = 0; i < 20; i++) {
              await new Promise((r) => setTimeout(r, 15));
              global.gc();
            }

            console.log(JSON.stringify({
              results,
              spanCount: recordedSpans.length,
              sdkACollected: sdkARef.deref() === undefined,
            }));
            `
          );

          const run = await new Promise<{ status: number | null; stdout: string; stderr: string }>((resolve) => {
            const child = spawn(process.execPath, ["--expose-gc", file], { cwd: pkgDir, env: { PATH: process.env.PATH } });
            let stdout = "";
            let stderr = "";
            child.stdout.on("data", (c: Buffer) => { stdout += c.toString(); });
            child.stderr.on("data", (c: Buffer) => { stderr += c.toString(); });
            const timer = setTimeout(() => child.kill("SIGKILL"), 25_000);
            child.on("close", (status) => { clearTimeout(timer); resolve({ status, stdout, stderr }); });
          });

          expect(run.status, `${order}/${trigger}: ${run.stderr}`).toBe(0);
          expect(JSON.parse(run.stdout.trim().split("\n").at(-1)!), `${order}/${trigger}`).toEqual({
            results: { oai: "oai-fr-ok", ant: "ant-fr-ok", lcInv: "lc-fr-ok", lcStr: "s1" },
            spanCount: 0,
            sdkACollected: true,
          });
        }
      }
    } finally {
      rmSync(dir, { recursive: true, force: true });
    }
  }, 60_000);

  it("deactivates loaded OpenAI, Anthropic, and LangChain wrappers when state.integrations is frozen before disabled B initializes", async () => {
    const pkgDir = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
    const esmEntry = pathToFileURL(path.join(pkgDir, "dist", "esm", "index.js")).href;
    const cjsEntry = path.join(pkgDir, "dist", "commonjs", "index.js");
    const dir = mkdtempSync(path.join(pkgDir, "node_modules", ".struct-frozen-ints-ns-"));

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

          const recordedSpans = [];
          const appProvider = {
            getTracer: () => ({
              startSpan: (name) => {
                const rec = { name, ends: 0 };
                recordedSpans.push(rec);
                return {
                  spanContext: () => ({ traceId: "c".repeat(32), spanId: String(recordedSpans.length).padStart(16, "0"), traceFlags: 1 }),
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
              startActiveSpan: (name, ...rest) => rest[rest.length - 1](appProvider.getTracer().startSpan(name)),
            }),
          };

          const sdkA = new firstCtor();
          sdkA.init({
            tracerProvider: appProvider,
            observations: false,
            instrumentations: { vercelAi: false },
          });
          await sdkA.ready;

          const { default: OpenAI } = await import("openai");
          const { default: Anthropic } = await import("@anthropic-ai/sdk");
          const { BaseChatModel } = await import("@langchain/core/language_models/chat_models");
          const { AIMessage, AIMessageChunk } = await import("@langchain/core/messages");
          const { ChatGenerationChunk } = await import("@langchain/core/outputs");

          // Freeze the entire state.integrations namespace after all three integrations loaded.
          const STATE_KEY = Symbol.for("@struct-ai/sdk.state/1");
          Object.freeze(globalThis[STATE_KEY].integrations);

          // Initialize disabled opposite-dialect B: must still deactivate A's inner ownership boxes.
          const sdkB = new secondCtor();
          sdkB.init({
            tracerProvider: appProvider,
            observations: false,
            instrumentations: false,
          });
          await sdkB.ready;

          const oai = new OpenAI({
            apiKey: "sk-test",
            maxRetries: 0,
            fetch: async () => new Response(JSON.stringify({
              id: "resp_fins",
              object: "response",
              model: "gpt-4o-mini",
              status: "completed",
              output: [{ type: "message", role: "assistant", content: [{ type: "output_text", text: "oai-fins-ok" }] }],
              usage: { input_tokens: 2, output_tokens: 1, total_tokens: 3 },
            }), { status: 200, headers: { "content-type": "application/json" } }),
          });
          const oaiRes = await oai.responses.create({ model: "gpt-4o-mini", input: "hi" });

          const ant = new Anthropic({
            apiKey: "sk-ant",
            maxRetries: 0,
            fetch: async () => new Response(JSON.stringify({
              id: "msg_fins",
              type: "message",
              role: "assistant",
              model: "claude-sonnet-4-5",
              content: [{ type: "text", text: "ant-fins-ok" }],
              stop_reason: "end_turn",
              stop_sequence: null,
              usage: { input_tokens: 2, output_tokens: 1 },
            }), { status: 200, headers: { "content-type": "application/json" } }),
          });
          const antRes = await ant.messages.create({ model: "claude-sonnet-4-5", max_tokens: 16, messages: [{ role: "user", content: "hi" }] });

          class TestChat extends BaseChatModel {
            _llmType() { return "fins-chat"; }
            async _generate() { return { generations: [{ text: "lc-fins-ok", message: new AIMessage("lc-fins-ok") }] }; }
            async *_streamResponseChunks() {
              yield new ChatGenerationChunk({ text: "fs1", message: new AIMessageChunk("fs1") });
            }
          }
          const lcModel = new TestChat({});
          const lcInv = await lcModel.invoke("hi");
          let lcStr = "";
          for await (const ch of await lcModel.stream("hi")) lcStr += String(ch.content);

          await sdkA.shutdown(1000);
          await sdkB.shutdown(1000);
          console.log(JSON.stringify({
            oai: oaiRes.output_text,
            ant: antRes.content[0].text,
            lcInv: String(lcInv.content),
            lcStr,
            spanCount: recordedSpans.length,
          }));
          `
        );

        const run = await new Promise<{ status: number | null; stdout: string; stderr: string }>((resolve) => {
          const child = spawn(process.execPath, [file], { cwd: pkgDir, env: { PATH: process.env.PATH } });
          let stdout = "";
          let stderr = "";
          child.stdout.on("data", (c: Buffer) => { stdout += c.toString(); });
          child.stderr.on("data", (c: Buffer) => { stderr += c.toString(); });
          const timer = setTimeout(() => child.kill("SIGKILL"), 25_000);
          child.on("close", (status) => { clearTimeout(timer); resolve({ status, stdout, stderr }); });
        });

        expect(run.status, `${order}: ${run.stderr}`).toBe(0);
        expect(JSON.parse(run.stdout.trim().split("\n").at(-1)!), order).toEqual({
          oai: "oai-fins-ok",
          ant: "ant-fins-ok",
          lcInv: "lc-fins-ok",
          lcStr: "fs1",
          spanCount: 0,
        });
      }
    } finally {
      rmSync(dir, { recursive: true, force: true });
    }
  }, 60_000);

  it("transfers Vercel AI SDK ownership to enabled SDK B after shared root is frozen across both unmaterialized and materialized A proxies", async () => {
    const pkgDir = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
    const esmEntry = pathToFileURL(path.join(pkgDir, "dist", "esm", "index.js")).href;
    const cjsEntry = path.join(pkgDir, "dist", "commonjs", "index.js");
    const dir = mkdtempSync(path.join(pkgDir, "node_modules", ".struct-frozen-root-vercel-takeover-"));
    const sinkA = await OtlpSink.start();
    const sinkB = await OtlpSink.start();

    try {
      for (const order of ["esm->cjs", "cjs->esm"] as const) {
        for (const phase of ["unmaterialized", "materialized"] as const) {
          const file = path.join(dir, `${order.replace("->", "-")}-${phase}.mjs`);
          writeFileSync(
            file,
            `
            import { createRequire } from "node:module";
            const req = createRequire(import.meta.url);
            const esmMod = await import(${JSON.stringify(esmEntry)});
            const cjsMod = req(${JSON.stringify(cjsEntry)});
            const firstCtor = ${JSON.stringify(order)} === "esm->cjs" ? esmMod.StructSDK : cjsMod.StructSDK;
            const secondCtor = ${JSON.stringify(order)} === "esm->cjs" ? cjsMod.StructSDK : esmMod.StructSDK;
            const { generateText } = await import("ai");

            const makeModel = (label) => ({
              specificationVersion: "v3",
              provider: "mock.chat",
              modelId: label,
              supportedUrls: {},
              async doGenerate() {
                return {
                  content: [{ type: "text", text: "ok-" + label }],
                  finishReason: { unified: "stop", raw: "stop" },
                  usage: {
                    inputTokens: { total: 4, noCache: 4, cacheRead: 0, cacheWrite: 0 },
                    outputTokens: { total: 2, text: 2, reasoning: 0 },
                  },
                  warnings: [],
                };
              },
            });

            const sdkA = new firstCtor();
            sdkA.init({
              ingestKey: "pk-frv-a",
              endpoint: ${JSON.stringify(sinkA.endpoint)},
              serviceName: "frv-a",
              observations: false,
            });
            await sdkA.ready;

            let preText = null;
            if (${JSON.stringify(phase)} === "materialized") {
              const r0 = await generateText({ model: makeModel("pre-a"), prompt: "hi" });
              preText = r0.text;
            }

            // Freeze ONLY the shared root after A is ready (and optionally materialized).
            const STATE_KEY = Symbol.for("@struct-ai/sdk.state/1");
            Object.freeze(globalThis[STATE_KEY]);

            // Initialize enabled opposite-dialect B with separate sink B.
            const sdkB = new secondCtor();
            sdkB.init({
              ingestKey: "pk-frv-b",
              endpoint: ${JSON.stringify(sinkB.endpoint)},
              serviceName: "frv-b",
              observations: false,
            });
            await sdkB.ready;

            // Call BEFORE shutting down A, then shut down A, then call AFTER shutting down A.
            const r1 = await generateText({ model: makeModel("b-before-shutdown"), prompt: "hi" });
            await sdkA.shutdown(5000);
            const r2 = await generateText({ model: makeModel("b-after-shutdown"), prompt: "hi" });
            await sdkB.shutdown(5000);

            console.log(JSON.stringify({ preText, text1: r1.text, text2: r2.text }));
            `
          );

          const beforeA = sinkA.to("/v1/traces").length;
          const beforeB = sinkB.to("/v1/traces").length;
          const run = await new Promise<{ status: number | null; stdout: string; stderr: string }>((resolve) => {
            const child = spawn(process.execPath, [file], { cwd: pkgDir, env: { PATH: process.env.PATH } });
            let stdout = "";
            let stderr = "";
            child.stdout.on("data", (c: Buffer) => { stdout += c.toString(); });
            child.stderr.on("data", (c: Buffer) => { stderr += c.toString(); });
            const timer = setTimeout(() => child.kill("SIGKILL"), 25_000);
            child.on("close", (status) => { clearTimeout(timer); resolve({ status, stdout, stderr }); });
          });

          expect(run.status, `${order}/${phase}: ${run.stderr}`).toBe(0);
          expect(JSON.parse(run.stdout.trim().split("\n").at(-1)!), `${order}/${phase}`).toEqual({
            preText: phase === "materialized" ? "ok-pre-a" : null,
            text1: "ok-b-before-shutdown",
            text2: "ok-b-after-shutdown",
          });

          const spansA = sinkA
            .to("/v1/traces")
            .slice(beforeA)
            .flatMap((r) => itemsOf(decodeTraces(r.body)));
          const spansB = sinkB
            .to("/v1/traces")
            .slice(beforeB)
            .flatMap((r) => itemsOf(decodeTraces(r.body)));

          expect(spansA.filter((s) => s.name === "chat b-before-shutdown"), `${order}/${phase} A must not see takeover call 1`).toHaveLength(0);
          expect(spansA.filter((s) => s.name === "chat b-after-shutdown"), `${order}/${phase} A must not see takeover call 2`).toHaveLength(0);
          if (phase === "materialized") {
            expect(spansA.filter((s) => s.name === "chat pre-a"), `${order}/${phase} A pre-takeover`).toHaveLength(1);
          }
          expect(spansB.filter((s) => s.name === "chat b-before-shutdown"), `${order}/${phase} B call 1`).toHaveLength(1);
          expect(spansB.filter((s) => s.name === "chat b-after-shutdown"), `${order}/${phase} B call 2`).toHaveLength(1);
        }
      }
    } finally {
      rmSync(dir, { recursive: true, force: true });
      await sinkA.close();
      await sinkB.close();
    }
  }, 60_000);

  it("clears Vercel AI SDK ownership and releases SDK A even when AI_SDK_TELEMETRY_INTEGRATIONS getter or indexOf throws", async () => {
    const pkgDir = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
    const esmEntry = pathToFileURL(path.join(pkgDir, "dist", "esm", "index.js")).href;
    const cjsEntry = path.join(pkgDir, "dist", "commonjs", "index.js");
    const dir = mkdtempSync(path.join(pkgDir, "node_modules", ".struct-vercel-registry-fault-"));
    const sinkA = await OtlpSink.start();

    try {
      for (const order of ["esm->cjs", "cjs->esm"] as const) {
        for (const fault of ["throwing-getter", "throwing-indexOf"] as const) {
          for (const trigger of ["shutdown-a", "disabled-b"] as const) {
            const file = path.join(dir, `${order.replace("->", "-")}-${fault}-${trigger}.mjs`);
            writeFileSync(
              file,
              `
              import { createRequire } from "node:module";
              const req = createRequire(import.meta.url);
              const esmMod = await import(${JSON.stringify(esmEntry)});
              const cjsMod = req(${JSON.stringify(cjsEntry)});
              const firstCtor = ${JSON.stringify(order)} === "esm->cjs" ? esmMod.StructSDK : cjsMod.StructSDK;
              const secondCtor = ${JSON.stringify(order)} === "esm->cjs" ? cjsMod.StructSDK : esmMod.StructSDK;
              const { generateText } = await import("ai");

              const appOwned = { name: "app-owned-fault" };
              const backingList = [appOwned];
              globalThis.AI_SDK_TELEMETRY_INTEGRATIONS = backingList;

              const makeModel = (label) => ({
                specificationVersion: "v3",
                provider: "mock.chat",
                modelId: label,
                supportedUrls: {},
                async doGenerate() {
                  return {
                    content: [{ type: "text", text: "ok-" + label }],
                    finishReason: { unified: "stop", raw: "stop" },
                    usage: {
                      inputTokens: { total: 4, noCache: 4, cacheRead: 0, cacheWrite: 0 },
                      outputTokens: { total: 2, text: 2, reasoning: 0 },
                    },
                    warnings: [],
                  };
                },
              });

              let sdkARef;
              let text1;
              let text2;
              let sharedCleared;
              let appIntact;

              await (async () => {
                const sdkA = new firstCtor();
                sdkARef = new WeakRef(sdkA);
                sdkA.init({
                  ingestKey: "pk-vfault-a",
                  endpoint: ${JSON.stringify(sinkA.endpoint)},
                  serviceName: "vfault-a",
                  observations: false,
                  instrumentations: { openai: false, anthropic: false, langchain: false },
                });
                await sdkA.ready;

                const r1 = await generateText({ model: makeModel("before-fault"), prompt: "hi" });
                text1 = r1.text;

                if (${JSON.stringify(fault)} === "throwing-getter") {
                  Object.defineProperty(globalThis, "AI_SDK_TELEMETRY_INTEGRATIONS", {
                    configurable: true,
                    get() { throw new Error("hostile registry getter"); },
                    set() { throw new Error("hostile registry setter"); },
                  });
                } else {
                  Object.defineProperty(backingList, "indexOf", {
                    configurable: true,
                    writable: true,
                    value() { throw new Error("hostile indexOf"); },
                  });
                }

                let sdkB;
                if (${JSON.stringify(trigger)} === "shutdown-a") {
                  await sdkA.shutdown(5000);
                } else {
                  sdkB = new secondCtor();
                  sdkB.init({
                    ingestKey: "pk-vfault-b",
                    endpoint: ${JSON.stringify(sinkA.endpoint)},
                    serviceName: "vfault-b",
                    observations: false,
                    instrumentations: false,
                  });
                  await sdkB.ready;
                }

                // Restore registry access.
                if (${JSON.stringify(fault)} === "throwing-getter") {
                  Object.defineProperty(globalThis, "AI_SDK_TELEMETRY_INTEGRATIONS", {
                    configurable: true,
                    writable: true,
                    enumerable: true,
                    value: backingList,
                  });
                } else {
                  delete backingList.indexOf;
                }

                const STATE_KEY = Symbol.for("@struct-ai/sdk.state/1");
                sharedCleared = globalThis[STATE_KEY]?.integrations?.vercelAi === undefined;
                appIntact = backingList[0] === appOwned;

                // Subsequent call after restoring registry must emit 0 A spans.
                const r2 = await generateText({ model: makeModel("after-restore"), prompt: "hi" });
                text2 = r2.text;

                if (sdkB) {
                  await sdkA.shutdown(5000);
                  await sdkB.shutdown(5000);
                }
              })();

              for (let i = 0; i < 20; i++) {
                await new Promise((r) => setTimeout(r, 15));
                global.gc();
              }

              console.log(JSON.stringify({
                text1,
                text2,
                sharedCleared,
                appIntact,
                sdkACollected: sdkARef.deref() === undefined,
              }));
              `
            );

            const beforeA = sinkA.to("/v1/traces").length;
            const run = await new Promise<{ status: number | null; stdout: string; stderr: string }>((resolve) => {
              const child = spawn(process.execPath, ["--expose-gc", file], { cwd: pkgDir, env: { PATH: process.env.PATH } });
              let stdout = "";
              let stderr = "";
              child.stdout.on("data", (c: Buffer) => { stdout += c.toString(); });
              child.stderr.on("data", (c: Buffer) => { stderr += c.toString(); });
              const timer = setTimeout(() => child.kill("SIGKILL"), 25_000);
              child.on("close", (status) => { clearTimeout(timer); resolve({ status, stdout, stderr }); });
            });

            expect(run.status, `${order}/${fault}/${trigger}: ${run.stderr}`).toBe(0);
            expect(JSON.parse(run.stdout.trim().split("\n").at(-1)!), `${order}/${fault}/${trigger}`).toEqual({
              text1: "ok-before-fault",
              text2: "ok-after-restore",
              sharedCleared: true,
              appIntact: true,
              sdkACollected: true,
            });

            const spansA = sinkA
              .to("/v1/traces")
              .slice(beforeA)
              .flatMap((r) => itemsOf(decodeTraces(r.body)));
            expect(spansA.filter((s) => s.name === "chat before-fault")).toHaveLength(1);
            expect(spansA.filter((s) => s.name === "chat after-restore")).toHaveLength(0);
          }
        }
      }
    } finally {
      rmSync(dir, { recursive: true, force: true });
      await sinkA.close();
    }
  }, 90_000);
});
