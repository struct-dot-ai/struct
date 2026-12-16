/**
 * A CommonJS app's `require("openai")` gets a chat span. A dual-published library has a CommonJS
 * copy and an ESM copy with separate classes; `import()` loads the ESM one, so patching only
 * that left a CommonJS app's model calls untraced (found in live verification). This runs the
 * SDK's built CommonJS entry in a child process, so the real CommonJS/ESM split is exercised:
 * the build happens once, here. A second child on the same build holds Struct's export queue
 * against an ingest that never finishes answering, measuring the heap after GC.
 */
import { spawn, spawnSync } from "node:child_process";
import { join } from "node:path";
import { fileURLToPath } from "node:url";

import { afterAll, beforeAll, describe, expect, it } from "vitest";

import { MAX_CONCURRENT_EXPORTS } from "../src/exporters.js";
import { decodeLogs, decodeTraces, itemsOf, OtlpSink } from "./helpers/otlp-sink.js";

const packageDir = fileURLToPath(new URL("..", import.meta.url));
let sink: OtlpSink;

beforeAll(async () => {
  const build = spawnSync("npm", ["run", "build"], {
    cwd: packageDir,
    encoding: "utf8",
    timeout: 120_000,
  });
  expect(build.status, build.stderr || build.stdout).toBe(0);
  sink = await OtlpSink.start();
}, 150_000);

afterAll(async () => {
  await sink?.close();
});

/** Runs a child `node` with `args`, calling `onLine` for each stdout line as it arrives. */
function runChild(
  args: string[],
  timeoutMs: number,
  onLine: (line: string) => void = () => undefined
): Promise<{ status: number | null; stdout: string; stderr: string }> {
  // Asynchronous: the receiver runs in this process and must keep answering.
  return new Promise((resolve) => {
    const child = spawn(process.execPath, args, { cwd: packageDir });
    let stdout = "";
    let stderr = "";
    let partial = "";
    child.stdout.on("data", (chunk: Buffer) => {
      stdout += chunk.toString();
      partial += chunk.toString();
      const lines = partial.split("\n");
      partial = lines.pop()!;
      for (const line of lines) onLine(line);
    });
    child.stderr.on("data", (chunk: Buffer) => {
      stderr += chunk.toString();
    });
    const timer = setTimeout(() => child.kill("SIGKILL"), timeoutMs);
    child.on("close", (status) => {
      clearTimeout(timer);
      resolve({ status, stdout, stderr });
    });
  });
}

describe("a CommonJS app on the SDK's CommonJS build", () => {
  it("gets one chat span per OpenAI, Anthropic and LangChain call through require() and import(), and unpatch restores both copies", async () => {
    const consumer = fileURLToPath(new URL("./helpers/cjs-openai-consumer.cjs", import.meta.url));
    const entry = join(packageDir, "dist", "commonjs", "index.js");
    const run = await runChild([consumer, entry, sink.endpoint], 30_000);
    expect(run.status, run.stderr).toBe(0);
    const report = JSON.parse(run.stdout.trim().split("\n").at(-1)!) as {
      results: Record<string, Record<string, unknown>>;
      states: Record<string, Record<string, Record<string, boolean>>>;
    };

    const spans = sink.to("/v1/traces").flatMap((r) => itemsOf(decodeTraces(r.body)));
    /** Exactly one inference span in the agent's trace, a descendant of the agent span. */
    const onlyChat = (agentName: string) => {
      const agent = spans.find((s) => s.name === `invoke_agent ${agentName}`);
      expect(agent, agentName).toBeDefined();
      const chats = spans.filter((s) => s.traceId === agent!.traceId && s.name.startsWith("chat "));
      expect(chats, agentName).toHaveLength(1);
      // Its parent chain reaches the agent span.
      const byId = new Map(spans.map((s) => [s.spanId, s]));
      let cursor = chats[0];
      while (cursor && cursor.spanId !== agent!.spanId) cursor = byId.get(cursor.parentSpanId);
      expect(cursor?.spanId, `${agentName}: chat span descends from the agent`).toBe(agent!.spanId);
      return chats[0]!;
    };
    /** A usage attribute summed over every span in the agent's trace: usage counted once. */
    const usage = (agentName: string, kind: "input" | "output") => {
      const agent = spans.find((s) => s.name === `invoke_agent ${agentName}`)!;
      return spans
        .filter((s) => s.traceId === agent.traceId)
        .reduce((sum, s) => sum + Number(s.attributes[`gen_ai.usage.${kind}_tokens`] ?? 0), 0);
    };
    const inputTokens = (agentName: string) => usage(agentName, "input");
    for (const which of ["required", "imported"]) {
      // The host calls' results and errors are unchanged.
      expect(report.results[which]).toEqual({
        openaiText: "ok",
        anthropicText: "ok",
        invoked: "first answer",
        streamed: "second answer",
        providerInvoked: "ok",
        providerStreamed: "ok",
        providerEarly: "o",
        providerError: "BadRequestError: 400",
        earlyReturns: ["o", "o", "o", "o", "o"],
        concurrentStreamed: "ok",
        cancelled: { thrown: [true, true, true], readerCancelled: ["o", "o", "o"], streamCancelled: ["o", "o", "o"] },
        concurrentSlow: "ok",
        lockedCancel: { text: "ok", error: "TypeError" },
        piping: {
          pipeRejected: { first: "o", same: true },
          pipeAborted: { first: "o", same: true },
          teeCancelled: "o",
          hostileLocked: { first: "o", fulfilled: true },
          preventCancel: { first: "o", same: true },
          oneBranch: "ok",
        },
        pipeSibling: "ok",
        chainStopped: { returned: ["o", "o", "o"], cancelled: ["o", "o", "o"] },
        chainSibling: "ok",
        ownStreamsStopped: {
          parallel: { returned: ["o", "o"], cancelled: ["o", "o"] },
          lambda: { returned: ["o", "o"], cancelled: ["o", "o"] },
        },
        ownStreamSiblings: ["ok", "ok"],
        // The run set held only the lambda's own live run after 50 finished model calls, and
        // nothing once stopped.
        busy: { first: "first", sibling: "ok", sizeAfterCalls: 1, sizeAfterStop: 0 },
        // Cancelled tool runs leave no checkpoint-namespace entry behind once their tools finish.
        toolNs: { stopped: ["o", "o", "o", "o"], before: 0, after: 0 },
        toolSibling: { answer: "ok", lookup: "found" },
        // Aborts through `{ signal }`: the caller's own error, each time.
        aborts: Object.fromEntries(
          ["model", "chain", "parallel"].map((label) => [
            label,
            { buffered: { first: "o", same: true }, pending: { first: "o", same: true } },
          ])
        ),
        abortSibling: "ok",
        // Ten complete streams on one signal leave no listener on it.
        abortListeners: { before: 0, after: 0 },
        // A signal getter that throws on its second read: the stream works, its body runs once.
        hostileSignal: { values: ["done"], calls: 1 },
        timeouts: {
          given: { first: "o", error: "TimeoutError" },
          withSignal: { first: "o", error: "TimeoutError" },
          bound: { first: "o", error: "TimeoutError" },
        },
        // An abort while setting up rejects with the caller's own error and returns no stream.
        setupAborts: ["same error", "same error"],
        setupSibling: "ok",
        // Every early return or cancellation ended its own runs, the composed stream's sequence
        // included: nothing retained.
        runsBefore: 0,
        runsAfter: 0,
        directAfter: "ok",
        providerMethodWrapped: true,
      });
      // Provider-backed LangChain: one inference span (LangChain's), the patched provider's own
      // span suppressed, usage once; a failure emits one span too.
      for (const name of [
        `lc-provider-invoke-${which}`,
        `lc-provider-stream-${which}`,
        `lc-concurrent-${which}`,
        `lc-concurrent-slow-${which}`,
        `lc-pipe-sibling-${which}`,
        `lc-chain-sibling-${which}`,
        `lc-parallel-sibling-${which}`,
        `lc-lambda-sibling-${which}`,
        `lc-busy-sibling-${which}`,
        `lc-abort-sibling-${which}`,
        `lc-setup-sibling-${which}`,
      ]) {
        expect(onlyChat(name).name, name).not.toBe("chat gpt-5.5");
        expect(inputTokens(name), name).toBe(12);
      }
      expect(onlyChat(`lc-provider-fail-${which}`).name).not.toBe("chat gpt-5.5");
      // A cancel() refused while a reader holds the lock, `preventCancel`, and one cancelled tee()
      // branch leave the run alone: it ends normally, exported once, not an error, with its usage.
      for (const name of [`lc-locked-cancel-${which}`, `lc-prevent-cancel-${which}`, `lc-one-branch-${which}`]) {
        const chat = onlyChat(name);
        expect(chat.name, name).not.toBe("chat gpt-5.5");
        expect(spans.filter((s) => s.spanId === chat.spanId), name).toHaveLength(1);
        expect(chat.statusCode, name).not.toBe(2);
        expect(usage(name, "input"), name).toBe(12);
        expect(usage(name, "output"), name).toBe(4);
      }
      // An early stream return or a cancellation: LangChain sends no end callback, so Struct ends
      // the stream's own chat span: exported exactly once, unset status, no provider twin.
      const stopped = [
        `lc-provider-early-${which}`,
        ...[0, 1, 2, 3, 4].map((i) => `lc-early-${which}-${i}`),
        ...[0, 1, 2].flatMap((i) => [
          `lc-throw-${which}-${i}`,
          `lc-reader-cancel-${which}-${i}`,
          `lc-stream-cancel-${which}-${i}`,
        ]),
        `lc-pipe-reject-${which}`,
        `lc-pipe-abort-${which}`,
        `lc-tee-cancel-${which}`,
        `lc-hostile-locked-${which}`,
        ...[0, 1, 2].flatMap((i) => [`lc-chain-return-${which}-${i}`, `lc-chain-cancel-${which}-${i}`]),
        ...["parallel", "lambda"].flatMap((label) =>
          [0, 1].flatMap((i) => [`lc-${label}-return-${which}-${i}`, `lc-${label}-cancel-${which}-${i}`])
        ),
        ...["model", "chain", "parallel"].flatMap((label) => [
          `lc-abort-buffered-${label}-${which}`,
          `lc-abort-pending-${label}-${which}`,
        ]),
        ...["given", "withSignal", "bound"].map((label) => `lc-timeout-${label}-${which}`),
      ];
      // A cancelled tool's span ends once, at the cancellation: its late end finds no run.
      for (const name of [0, 1].flatMap((i) => [`lc-tool-return-${which}-${i}`, `lc-tool-cancel-${which}-${i}`])) {
        const agent = spans.find((s) => s.name === `invoke_agent ${name}`)!;
        const tools = spans.filter((s) => s.traceId === agent.traceId && s.name.startsWith("execute_tool"));
        expect(tools, name).toHaveLength(1);
        expect(tools[0]!.statusCode, name).toBe(0);
      }
      for (const name of stopped) {
        const chat = onlyChat(name);
        expect(chat.name, name).not.toBe("chat gpt-5.5");
        expect(spans.filter((s) => s.spanId === chat.spanId), name).toHaveLength(1);
        expect(chat.statusCode, name).toBe(0);
      }
      // No suppression leaks into a direct provider call afterwards.
      const direct = onlyChat(`direct-after-${which}`);
      expect(direct.name).toBe("chat gpt-5.5");
      expect(direct.attributes["gen_ai.usage.input_tokens"]).toBe(12);
      const openai = onlyChat(`openai-${which}`);
      expect(openai.name).toBe("chat gpt-5.5");
      expect(openai.attributes["gen_ai.usage.input_tokens"]).toBe(12);
      expect(openai.attributes["gen_ai.usage.output_tokens"]).toBe(4);
      const anthropic = onlyChat(`anthropic-${which}`);
      expect(anthropic.name).toBe("chat claude-sonnet-4-5");
      expect(anthropic.attributes["gen_ai.usage.input_tokens"]).toBe(7);
      expect(anthropic.attributes["gen_ai.usage.output_tokens"]).toBe(2);
      onlyChat(`langchain-invoke-${which}`);
      onlyChat(`langchain-stream-${which}`);
    }

    // Both copies wrapped after init(), restored by unpatch(), again after a second round.
    const all = (value: boolean) => ({
      openai: value,
      anthropic: value,
      langchainConfigure: value,
      langchainGenerate: value,
      langchainOwnStream: value,
    });
    for (const which of ["required", "imported"]) {
      expect(report.states.patched![which], `patched ${which}`).toEqual(all(true));
      expect(report.states.unpatched![which], `unpatched ${which}`).toEqual(all(false));
      expect(report.states.repatched![which], `repatched ${which}`).toEqual(all(true));
      expect(report.states.unpatchedAgain![which], `unpatched again ${which}`).toEqual(all(false));
    }
  }, 40_000);

  it("holds a bounded export queue against an ingest that never finishes answering, releasing expired batches", async () => {
    const trickling = await OtlpSink.start({ then: "trickle" });
    try {
      const consumer = fileURLToPath(new URL("./helpers/export-queue-consumer.cjs", import.meta.url));
      let requestsAtShutdown: number | undefined;
      const run = await runChild(
        ["--expose-gc", consumer, join(packageDir, "dist", "commonjs"), trickling.endpoint],
        40_000,
        (line) => {
          if (line === "end responses") {
            trickling.setThen("ok");
            trickling.finishTrickles();
          }
          if (line === "shutdown returned") requestsAtShutdown = trickling.requests.length;
        }
      );
      expect(run.status, run.stderr).toBe(0);
      const report = JSON.parse(run.stdout.trim().split("\n").at(-1)!) as {
        spans: number;
        maxActive: number;
        maxWaiting: number;
        waitingAtStop: number;
        waitingAfterExpiry: number;
        waitingAfterShutdown: number;
        heap: number[];
        heapAfterExpiry: number;
        shutdownMs: number;
        flushes: number;
        maxFlushWaiters: number;
        flushWaitersAfterExpiry: number;
        activeAfterResponses: number;
        recoveredFlushMs: number;
      };
      expect(report.spans, JSON.stringify(report)).toBeGreaterThan(10_000);
      // Never more than 10 exports on the wire; until the responses end, none finishes, so never
      // more than 10 requests besides the recovered spans' own.
      expect(report.maxActive).toBeLessThanOrEqual(MAX_CONCURRENT_EXPORTS);
      const isRecovery = (body: Buffer) =>
        itemsOf(decodeTraces(body)).some((s) => s.name.startsWith("recovered "));
      expect(trickling.requests.filter((r) => !isRecovery(r.body)).length).toBeLessThanOrEqual(
        MAX_CONCURRENT_EXPORTS
      );
      // Over 30 flushes against exports that never finish: each flush that times out detaches
      // from them, so at most two flushes stay attached to each export running or waiting, and
      // none once the flushes have timed out.
      expect(report.flushes).toBeGreaterThanOrEqual(30);
      expect(report.maxFlushWaiters).toBeLessThanOrEqual(2 * (MAX_CONCURRENT_EXPORTS + 20));
      expect(report.flushWaitersAfterExpiry).toBe(0);
      // Once ingest finishes its responses, flushing recovers: the 100 new spans export at once.
      expect(report.activeAfterResponses).toBe(0);
      expect(report.recoveredFlushMs).toBeLessThan(1_000);
      const recovered = trickling
        .to("/v1/traces")
        .flatMap((r) => itemsOf(decodeTraces(r.body)))
        .filter((s) => s.name.startsWith("recovered "));
      expect(recovered).toHaveLength(100);
      // The waiting queue fills to its limit and never past it.
      expect(report.maxWaiting).toBe(20);
      // Retained heap plateaus: from 4 s to 8 s it grows by less than 8 MB (each 1 s window
      // otherwise added up to 100 batches of 100 spans with 1 KB each).
      expect(report.heap.length).toBeGreaterThanOrEqual(4);
      expect(report.heap.at(-1)! - report.heap[1]!).toBeLessThan(8 * 1024 * 1024);
      // Expired batches are released: once spans stop, the queue drains by timeout.
      expect(report.waitingAfterExpiry).toBeLessThanOrEqual(1);
      expect(report.heapAfterExpiry).toBeLessThan(report.heap.at(-1)!);
      // Shutdown is bounded, fails what still waits, and starts no request afterwards.
      expect(report.shutdownMs).toBeLessThan(2_000);
      expect(report.waitingAfterShutdown).toBe(0);
      expect(requestsAtShutdown).toBeDefined();
      expect(trickling.requests.length).toBe(requestsAtShutdown);
    } finally {
      await trickling.close();
    }
  }, 60_000);

  const exitModes = {
    open: { when: "with its connections to an ingest that never finishes answering closed", ingest: "trickle" },
    retry: { when: "with retries scheduled after a 503 with Retry-After cancelled", ingest: "503:9" },
    "setup-late": { when: "sending nothing when its transport finishes setting up after the deadline", ingest: "ok" },
    "setup-early": { when: "exporting when its transport finishes setting up before the deadline", ingest: "ok" },
  } as const;
  for (const [mode, { when, ingest: action }] of Object.entries(exitModes)) {
    it(`ends by itself after shutdown, ${when}`, async () => {
      const ingest = await OtlpSink.start({ then: action });
      try {
        const consumer = fileURLToPath(new URL("./helpers/shutdown-exit-consumer.cjs", import.meta.url));
        let startedAt: number | undefined;
        const run = await runChild(
          [consumer, join(packageDir, "dist", "commonjs"), ingest.endpoint, mode],
          15_000,
          (line) => {
            if (line === "shutdown started") startedAt = performance.now();
          }
        );
        const exitedAt = performance.now();
        expect(run.status, run.stderr).toBe(0);
        // Verify delivery at the receiver and the shutdown boundary at the sender.
        // Reading the child's stdout can overtake a pending server read.
        const expected = mode === "setup-late" ? 0 : 1;
        for (const path of ["/v1/traces", "/v1/logs", "/v1/metrics"]) expect(ingest.to(path), path).toHaveLength(expected);
        expect(ingest.requests).toHaveLength(3 * expected);
        const report = JSON.parse(run.stdout.trim().split("\n").at(-1)!) as {
          sockets: string[];
          shutdownMs: number[];
          atShutdown: { started: number; flushed: number };
        };
        expect(report.atShutdown).toEqual({ started: 3 * expected, flushed: 3 * expected });
        // The 500 ms budget plus process teardown: no response or retry held the process.
        expect(exitedAt - startedAt!, JSON.stringify(report)).toBeLessThan(1_500);
        expect(report.sockets).toEqual([]);
        if (mode === "open") {
          for (let i = 0; i < 20 && ingest.closedTrickles < 3; i += 1) {
            await new Promise((resolve) => setTimeout(resolve, 50));
          }
          expect(ingest.closedTrickles).toBe(3);
        }
      } finally {
        await ingest.close();
      }
    }, 30_000);
  }

  it("keeps drains and memory bounded while new resources keep settling against an ingest that never finishes answering", async () => {
    const trickling = await OtlpSink.start({ then: "trickle" });
    try {
      const consumer = fileURLToPath(new URL("./helpers/resource-churn-consumer.cjs", import.meta.url));
      const run = await runChild(
        ["--expose-gc", consumer, join(packageDir, "dist", "commonjs"), trickling.endpoint],
        40_000,
        (line) => {
          if (line === "end responses") {
            trickling.setThen("ok");
            trickling.finishTrickles();
          }
        }
      );
      expect(run.status, run.stderr).toBe(0);
      const report = JSON.parse(run.stdout.trim().split("\n").at(-1)!) as {
        records: number;
        maxQueued: number;
        maxHeld: number;
        heap: number[];
        queuedAfterResponses: number;
        freshFlushMs: number;
        shutdownMs: number;
      };
      const summary = JSON.stringify(report);
      expect(report.records, summary).toBeGreaterThan(2_000);
      // A drain per settling resource would queue hundreds; they share one.
      expect(report.maxQueued, summary).toBeLessThanOrEqual(4);
      expect(report.maxHeld, summary).toBeLessThanOrEqual(10);
      // Heap after GC plateaus: from 4 s to 6 s it grows by less than 8 MB.
      expect(report.heap.at(-1)! - report.heap[1]!, summary).toBeLessThan(8 * 1024 * 1024);
      // Once ingest answers again, the queue empties and new records export exactly once.
      expect(report.queuedAfterResponses, summary).toBe(0);
      expect(report.freshFlushMs, summary).toBeLessThan(1_000);
      expect(report.shutdownMs, summary).toBeLessThan(1_000);
      const freshSpans = trickling
        .to("/v1/traces")
        .flatMap((r) => itemsOf(decodeTraces(r.body)))
        .filter((s) => s.name.startsWith("fresh "));
      const freshLogs = trickling
        .to("/v1/logs")
        .flatMap((r) => itemsOf(decodeLogs(r.body)))
        .filter((l) => String(l.body).startsWith("fresh "));
      for (const names of [freshSpans.map((s) => s.name), freshLogs.map((l) => String(l.body))]) {
        expect(names).toHaveLength(50);
        expect(new Set(names).size).toBe(50);
      }
    } finally {
      await trickling.close();
    }
  }, 60_000);

  it("lets closed processors on a resource that never settles be collected, while a live one still exports", async () => {
    const ingest = await OtlpSink.start();
    try {
      const consumer = fileURLToPath(new URL("./helpers/closed-owner-consumer.cjs", import.meta.url));
      const run = await runChild(["--expose-gc", consumer, join(packageDir, "dist", "commonjs"), ingest.endpoint], 40_000);
      expect(run.status, run.stderr).toBe(0);
      const report = JSON.parse(run.stdout.trim().split("\n").at(-1)!) as {
        closedCreated: number;
        closedCollected: number;
        heap: number[];
      };
      const summary = JSON.stringify(report);
      // 60 processors shut down and dropped: (nearly) all collected, heap flat across rounds.
      expect(report.closedCreated, summary).toBe(60);
      expect(report.closedCollected, summary).toBeGreaterThanOrEqual(56);
      expect(report.heap.at(-1)! - report.heap[0]!, summary).toBeLessThan(2 * 1024 * 1024);
      // Only the live owner exports: its 5 + 1 spans and records, once, with the settled attribute.
      const traceBatches = ingest.to("/v1/traces").flatMap((r) => decodeTraces(r.body));
      const logBatches = ingest.to("/v1/logs").flatMap((r) => decodeLogs(r.body));
      const spanNames = traceBatches.flatMap((b) => b.items.map((s) => s.name)).sort();
      const logNames = logBatches.flatMap((b) => b.items.map((l) => String(l.body))).sort();
      const expected = [...Array(5).fill("closed 70"), "live span"].sort();
      expect(spanNames).toEqual(expected);
      expect(logNames).toEqual([...Array(5).fill("closed 70"), "live record"].sort());
      for (const batch of [...traceBatches, ...logBatches]) expect(batch.resource["cloud.region"]).toBe("eu-west-1");
    } finally {
      await ingest.close();
    }
  }, 60_000);
});
