"use strict";
/**
 * Child process for `test/cjs-consumer.test.ts`: a CommonJS app using the SDK's built CommonJS
 * entry. Each model library is called once through `require()` (its CommonJS copy) and once
 * through `import()` (its ESM copy), each inside its own `struct.agent()`, with only provider
 * HTTP faked: OpenAI Responses `create`, Anthropic Messages `create`, and a LangChain chat model's
 * `invoke` and `stream`. Streams that return after their first chunk run one after another while
 * another stream completes normally; then, on a slower model, streams stopped after their first
 * chunk by `iterator.throw()`, `reader.cancel()` and `stream.cancel()`, while another slow stream
 * completes; then, on a three-chunk model, a refused `stream.cancel()`, piping into a writable
 * that fails, an aborted pipe, cancelling both `tee()` branches and a stream with a throwing
 * `locked` getter, with `preventCancel` and a single cancelled branch as controls, while another
 * stream completes; then a prompt piped into that model (a composed stream), stopped early by
 * returning and by cancelling its reader, while another chain completes; then a parallel runnable
 * holding that model and a lambda returning it, stopped the same ways while siblings complete; then
 * a lambda generator making 50 model calls before it yields, stopped after its first output while
 * a sibling completes, with the size of its stream's run set read inside it. The LangChain
 * handler's open runs are counted before and after. It then unpatches, re-patches and unpatches again, and prints one JSON line saying
 * whether each copy's methods were wrapped or restored at each step.
 * Usage: node cjs-openai-consumer.cjs <sdk entry> <ingest endpoint>
 */
const { getEventListeners } = require("node:events");
const path = require("node:path");

const [, , sdkEntry, endpoint] = process.argv;
const { StructSDK } = require(sdkEntry);
const structContext = require(path.join(path.dirname(sdkEntry), "context.js"));
const integrations = path.join(path.dirname(sdkEntry), "integrations");
const WRAPPED = Symbol.for("struct.wrapped");
const EARLY_RETURNS = 5;
const pause = (ms) => new Promise((resolve) => setTimeout(resolve, ms));

const openaiBody = {
  id: "resp_cjs",
  object: "response",
  created_at: 1_700_000_000,
  status: "completed",
  model: "gpt-5.5",
  output: [
    {
      type: "message",
      id: "msg_1",
      status: "completed",
      role: "assistant",
      content: [{ type: "output_text", text: "ok", annotations: [] }],
    },
  ],
  usage: { input_tokens: 12, output_tokens: 4, total_tokens: 16 },
  incomplete_details: null,
};
const anthropicBody = {
  id: "msg_cjs",
  type: "message",
  role: "assistant",
  model: "claude-sonnet-4-5",
  content: [{ type: "text", text: "ok" }],
  stop_reason: "end_turn",
  stop_sequence: null,
  usage: { input_tokens: 7, output_tokens: 2 },
};
const json = (body) => async () =>
  new Response(JSON.stringify(body), { status: 200, headers: { "content-type": "application/json" } });

const ctor = (copy, name) => copy.default ?? copy[name] ?? copy;

/** OpenAI's fake HTTP: the Responses body, or a 400 when the input asks to fail. */
const openaiFetch = async (_url, init) => {
  const request = JSON.parse(String(init?.body ?? "{}"));
  if (String(request.input).includes("fail")) {
    return new Response(JSON.stringify({ error: { message: "synthetic failure", type: "invalid_request_error" } }), {
      status: 400,
      headers: { "content-type": "application/json" },
    });
  }
  return json(openaiBody)();
};

/**
 * A LangChain chat model on `which` copy of @langchain/core that calls `client.responses.create`
 * (non-streaming) for both `invoke` and `stream`; streaming yields the answer in `chunks` chunks
 * (the last with the usage), each after `pauseMs`.
 */
function responsesChatModel(libs, which, client, pauseMs = 0, chunks = 2) {
  const { BaseChatModel } = libs.chatModels[which];
  const { AIMessage, AIMessageChunk } = libs.messages[which];
  const { ChatGenerationChunk } = libs.outputs[which];
  const usage = { input_tokens: 12, output_tokens: 4, total_tokens: 16 };
  const call = async (messages) => {
    const input = messages.map((m) => m.content).join("\n");
    return (await client.responses.create({ model: "gpt-5.5", input })).output_text;
  };
  class ResponsesChatModel extends BaseChatModel {
    _llmType() {
      return "responses-test";
    }
    async _generate(messages) {
      const text = await call(messages);
      return { generations: [{ text, message: new AIMessage({ content: text, usage_metadata: usage }) }] };
    }
    async *_streamResponseChunks(messages) {
      const text = await call(messages);
      const size = Math.ceil(text.length / chunks);
      for (let i = 0; i < chunks; i += 1) {
        if (pauseMs > 0) await pause(pauseMs);
        const piece = text.slice(i * size, (i + 1) * size);
        const message =
          i === chunks - 1
            ? new AIMessageChunk({ content: piece, usage_metadata: usage })
            : new AIMessageChunk({ content: piece });
        yield new ChatGenerationChunk({ text: piece, message });
      }
    }
  }
  return new ResponsesChatModel({});
}

async function copies(specifier) {
  return { required: require(specifier), imported: await import(specifier) };
}

/** Whether each copy's patched methods carry Struct's wrapper. */
function wrappedState(libs) {
  const state = {};
  for (const which of ["required", "imported"]) {
    const OpenAI = ctor(libs.openai[which], "OpenAI");
    const Anthropic = ctor(libs.anthropic[which], "Anthropic");
    const cm = libs.callbacks[which].CallbackManager;
    const chatProto = libs.chatModels[which].BaseChatModel.prototype;
    state[which] = {
      openai: OpenAI.Responses.prototype.create[WRAPPED] === true,
      anthropic: Anthropic.Messages.prototype.create[WRAPPED] === true,
      langchainConfigure: cm.configure[WRAPPED] === true,
      langchainGenerate: chatProto.generate[WRAPPED] === true,
      langchainOwnStream: Object.prototype.hasOwnProperty.call(chatProto, "stream"),
    };
  }
  return state;
}

async function main() {
  const sdk = new StructSDK();
  sdk.init({ ingestKey: "pk-test", endpoint, serviceName: "cjs-consumer" });
  await sdk.ready;

  const libs = {
    openai: await copies("openai"),
    anthropic: await copies("@anthropic-ai/sdk"),
    callbacks: await copies("@langchain/core/callbacks/manager"),
    chatModels: await copies("@langchain/core/language_models/chat_models"),
    testing: await copies("@langchain/core/utils/testing"),
    messages: await copies("@langchain/core/messages"),
    outputs: await copies("@langchain/core/outputs"),
    prompts: await copies("@langchain/core/prompts"),
    runnables: await copies("@langchain/core/runnables"),
    tools: await copies("@langchain/core/tools"),
  };
  const results = {};
  for (const which of ["required", "imported"]) {
    const OpenAI = ctor(libs.openai[which], "OpenAI");
    const openai = new OpenAI({ apiKey: "sk-test-not-real", fetch: openaiFetch, maxRetries: 0 });
    const Anthropic = ctor(libs.anthropic[which], "Anthropic");
    const anthropic = new Anthropic({ apiKey: "sk-ant-test-not-real", fetch: json(anthropicBody), maxRetries: 0 });
    const { FakeListChatModel } = libs.testing[which];
    const model = new FakeListChatModel({ responses: ["first answer", "second answer"] });

    const openaiText = await sdk.agent({ name: `openai-${which}` }, async () =>
      (await openai.responses.create({ model: "gpt-5.5", input: "hi" })).output_text
    );
    const anthropicText = await sdk.agent({ name: `anthropic-${which}` }, async () =>
      (await anthropic.messages.create({ model: "claude-sonnet-4-5", max_tokens: 16, messages: [{ role: "user", content: "hi" }] }))
        .content[0].text
    );
    const invoked = await sdk.agent({ name: `langchain-invoke-${which}` }, async () => (await model.invoke("hi")).content);
    const streamed = await sdk.agent({ name: `langchain-stream-${which}` }, async () => {
      let text = "";
      for await (const chunk of await model.stream("hi")) text += chunk.content;
      return text;
    });
    // Provider-backed LangChain: a chat model on this copy of @langchain/core whose calls go to
    // this copy of `openai`, which Struct also patched, so suppression must keep the provider's
    // own span out. (@langchain/openai here depends on a different `openai` major from the SDK's,
    // so it would call a copy the SDK never loads; this model calls the patched one directly.)
    const providerModel = responsesChatModel(libs, which, openai);
    const providerInvoked = await sdk.agent({ name: `lc-provider-invoke-${which}` }, async () =>
      (await providerModel.invoke("summarize order 7")).content
    );
    const providerStreamed = await sdk.agent({ name: `lc-provider-stream-${which}` }, async () => {
      let text = "";
      for await (const chunk of await providerModel.stream("summarize order 7")) text += chunk.content;
      return text;
    });
    const providerEarly = await sdk.agent({ name: `lc-provider-early-${which}` }, async () => {
      for await (const chunk of await providerModel.stream("summarize order 7")) return chunk.content;
      return "";
    });
    const providerError = await sdk.agent({ name: `lc-provider-fail-${which}` }, async () => {
      try {
        await providerModel.invoke("fail this call");
        return "no error";
      } catch (err) {
        return `${err.constructor.name}: ${err.status}`;
      }
    });
    // Early returns, one after another, while another stream completes normally (slowly, so the
    // two overlap): each early return must end its own chat run and leave the other one alone.
    const handler = require(path.join(integrations, "langchain.js")).getLangchainHandler();
    const runsBefore = handler.openRuns;
    const [earlyReturns, concurrentStreamed] = await Promise.all([
      (async () => {
        const texts = [];
        for (let i = 0; i < EARLY_RETURNS; i += 1) {
          texts.push(
            await sdk.agent({ name: `lc-early-${which}-${i}` }, async () => {
              for await (const chunk of await providerModel.stream("summarize order 7")) return chunk.content;
              return "";
            })
          );
        }
        return texts;
      })(),
      sdk.agent({ name: `lc-concurrent-${which}` }, async () => {
        let text = "";
        for await (const chunk of await providerModel.stream("summarize order 7")) {
          await pause(30);
          text += chunk.content;
        }
        return text;
      }),
    ]);
    // Other ways to stop a stream after its first chunk, on a slower model, while another slow
    // stream completes: the iterator's throw() (its error passes through), the reader's cancel()
    // and the stream's own cancel().
    const slowModel = responsesChatModel(libs, which, openai, 20);
    const sentinel = new Error("caller stopped");
    const [cancelled, concurrentSlow] = await Promise.all([
      (async () => {
        const out = { thrown: [], readerCancelled: [], streamCancelled: [] };
        for (let i = 0; i < 3; i += 1) {
          out.thrown.push(
            await sdk.agent({ name: `lc-throw-${which}-${i}` }, async () => {
              const iterator = (await slowModel.stream("summarize order 7"))[Symbol.asyncIterator]();
              await iterator.next();
              try {
                await iterator.throw(sentinel);
                return "no error";
              } catch (err) {
                return err === sentinel;
              }
            })
          );
          out.readerCancelled.push(
            await sdk.agent({ name: `lc-reader-cancel-${which}-${i}` }, async () => {
              const reader = (await slowModel.stream("summarize order 7")).getReader();
              const first = await reader.read();
              await reader.cancel("caller is done");
              return first.value.content;
            })
          );
          out.streamCancelled.push(
            await sdk.agent({ name: `lc-stream-cancel-${which}-${i}` }, async () => {
              const stream = await slowModel.stream("summarize order 7");
              const reader = stream.getReader();
              const first = await reader.read();
              reader.releaseLock();
              await stream.cancel("caller is done");
              return first.value.content;
            })
          );
        }
        return out;
      })(),
      sdk.agent({ name: `lc-concurrent-slow-${which}` }, async () => {
        let text = "";
        for await (const chunk of await slowModel.stream("summarize order 7")) text += chunk.content;
        return text;
      }),
    ]);
    // stream.cancel() while a reader holds the lock rejects without cancelling: the caller
    // catches it and reads on, and the run must end normally.
    const lockedCancel = await sdk.agent({ name: `lc-locked-cancel-${which}` }, async () => {
      const stream = await slowModel.stream("summarize order 7");
      const reader = stream.getReader();
      let text = (await reader.read()).value.content;
      let error;
      try {
        await stream.cancel("too early");
      } catch (err) {
        error = err;
      }
      for (;;) {
        const { done, value } = await reader.read();
        if (done) break;
        text += value.content;
      }
      return { text, error: error instanceof TypeError ? "TypeError" : String(error) };
    });
    // Native piping and tee(), on a three-chunk model, while another stream completes.
    const model3 = responsesChatModel(libs, which, openai, 20, 3);
    const failingWritable = (refused, onFirst) => {
      let first;
      const writable = new WritableStream({
        write(chunk) {
          if (first !== undefined) return;
          first = chunk.content;
          onFirst?.();
          if (refused) throw refused;
        },
      });
      return { writable, first: () => first };
    };
    const readAll = async (reader) => {
      let text = "";
      for (;;) {
        const { done, value } = await reader.read();
        if (done) return text;
        text += value.content;
      }
    };
    const [piping, pipeSibling] = await Promise.all([
      (async () => {
        const out = {};
        out.pipeRejected = await sdk.agent({ name: `lc-pipe-reject-${which}` }, async () => {
          const refused = new Error("writer refused");
          const sink = failingWritable(refused);
          try {
            await (await model3.stream("summarize order 7")).pipeTo(sink.writable);
            return "no error";
          } catch (err) {
            return { first: sink.first(), same: err === refused };
          }
        });
        out.pipeAborted = await sdk.agent({ name: `lc-pipe-abort-${which}` }, async () => {
          const controller = new AbortController();
          const reason = new Error("caller aborted");
          const sink = failingWritable(undefined, () => controller.abort(reason));
          try {
            await (await model3.stream("summarize order 7")).pipeTo(sink.writable, { signal: controller.signal });
            return "no error";
          } catch (err) {
            return { first: sink.first(), same: err === reason };
          }
        });
        out.teeCancelled = await sdk.agent({ name: `lc-tee-cancel-${which}` }, async () => {
          const [left, right] = (await model3.stream("summarize order 7")).tee();
          const reader = left.getReader();
          const first = (await reader.read()).value.content;
          await Promise.all([reader.cancel("done"), right.cancel("done")]);
          return first;
        });
        out.hostileLocked = await sdk.agent({ name: `lc-hostile-locked-${which}` }, async () => {
          const stream = await model3.stream("summarize order 7");
          const reader = stream.getReader();
          const first = (await reader.read()).value.content;
          reader.releaseLock();
          Object.defineProperty(stream, "locked", {
            get() {
              throw new Error("hostile locked getter");
            },
          });
          const cancelled = await stream.cancel("done");
          return { first, fulfilled: cancelled === undefined };
        });
        // Controls: neither stops the source, so the run ends normally, with its usage.
        out.preventCancel = await sdk.agent({ name: `lc-prevent-cancel-${which}` }, async () => {
          const refused = new Error("writer refused");
          const stream = await model3.stream("summarize order 7");
          const sink = failingWritable(refused);
          let same;
          try {
            await stream.pipeTo(sink.writable, { preventCancel: true });
          } catch (err) {
            same = err === refused;
          }
          await readAll(stream.getReader());
          return { first: sink.first(), same };
        });
        out.oneBranch = await sdk.agent({ name: `lc-one-branch-${which}` }, async () => {
          const [left, right] = (await model3.stream("summarize order 7")).tee();
          // One branch's cancel() settles only once the other branch cancels too: not awaited.
          void left.cancel("done");
          return readAll(right.getReader());
        });
        return out;
      })(),
      sdk.agent({ name: `lc-pipe-sibling-${which}` }, async () => readAll((await model3.stream("summarize order 7")).getReader())),
    ]);
    // A composed stream: a prompt piped into the slow model, which LangChain streams through the
    // model's transform(), never its stream().
    const chain = libs.prompts[which].ChatPromptTemplate.fromTemplate("summarize order {order}").pipe(model3);
    const [chainStopped, chainSibling] = await Promise.all([
      (async () => {
        const out = { returned: [], cancelled: [] };
        for (let i = 0; i < 3; i += 1) {
          out.returned.push(
            await sdk.agent({ name: `lc-chain-return-${which}-${i}` }, async () => {
              for await (const chunk of await chain.stream({ order: "7" })) return chunk.content;
              return "";
            })
          );
          out.cancelled.push(
            await sdk.agent({ name: `lc-chain-cancel-${which}-${i}` }, async () => {
              const reader = (await chain.stream({ order: "7" })).getReader();
              const first = (await reader.read()).value.content;
              await reader.cancel("done");
              return first;
            })
          );
        }
        return out;
      })(),
      sdk.agent({ name: `lc-chain-sibling-${which}` }, async () => readAll((await chain.stream({ order: "7" })).getReader())),
    ]);
    // Runnables that build their own stream(): a parallel runnable holding the model, and a lambda
    // returning that runnable.
    const { RunnableLambda, RunnableMap } = libs.runnables[which];
    const parallel = RunnableMap.from({ answer: model3 });
    const viaLambda = RunnableLambda.from(() => parallel);
    const answers = async (stream) => {
      let text = "";
      for await (const chunk of stream) text += chunk.answer?.content ?? "";
      return text;
    };
    const [ownStreamsStopped, ownStreamSiblings] = await Promise.all([
      (async () => {
        const out = {};
        for (const [label, runnable] of [
          ["parallel", parallel],
          ["lambda", viaLambda],
        ]) {
          out[label] = { returned: [], cancelled: [] };
          for (let i = 0; i < 2; i += 1) {
            out[label].returned.push(
              await sdk.agent({ name: `lc-${label}-return-${which}-${i}` }, async () => {
                for await (const chunk of await runnable.stream("summarize order 7")) return chunk.answer.content;
                return "";
              })
            );
            out[label].cancelled.push(
              await sdk.agent({ name: `lc-${label}-cancel-${which}-${i}` }, async () => {
                const reader = (await runnable.stream("summarize order 7")).getReader();
                const first = (await reader.read()).value.answer.content;
                await reader.cancel("done");
                return first;
              })
            );
          }
        }
        return out;
      })(),
      Promise.all([
        sdk.agent({ name: `lc-parallel-sibling-${which}` }, async () => answers(await parallel.stream("summarize order 7"))),
        sdk.agent({ name: `lc-lambda-sibling-${which}` }, async () => answers(await viaLambda.stream("summarize order 7"))),
      ]),
    ]);

    // A long stream: a lambda generator making 50 model calls before it yields. Its stream's run
    // set must hold only live runs, and stopping it must empty that set.
    const ownership = {};
    const busyWorker = RunnableLambda.from(async function* () {
      for (let i = 0; i < 50; i += 1) await model.invoke("hi");
      ownership.set = structContext.getStore()?.streamRuns;
      ownership.sizeAfterCalls = ownership.set?.size ?? -1;
      yield "first";
      yield "second";
    });
    const [busyFirst, busySibling] = await Promise.all([
      sdk.agent({ name: `lc-busy-return-${which}` }, async () => {
        for await (const chunk of await busyWorker.stream("go")) return chunk;
        return "";
      }),
      sdk.agent({ name: `lc-busy-sibling-${which}` }, async () => {
        let text = "";
        for await (const chunk of await parallel.stream("summarize order 7")) text += chunk.answer?.content ?? "";
        return text;
      }),
    ]);
    const busy = { first: busyFirst, sibling: busySibling, sizeAfterCalls: ownership.sizeAfterCalls, sizeAfterStop: ownership.set?.size ?? -1 };
    // A parallel runnable holding the model and a tool slower than the model's first chunk, under a
    // checkpoint namespace: stopping after that chunk cancels the tool's run while the tool keeps
    // going; its namespace entry must not outlive it.
    const slowTool = new libs.tools[which].DynamicTool({
      name: "lookup",
      description: "slow lookup",
      func: async () => {
        await pause(150);
        return "found";
      },
    });
    const withTool = RunnableMap.from({ answer: model3, lookup: slowTool });
    const nsConfig = { metadata: { langgraph_checkpoint_ns: "lookup:1" } };
    const nsBefore = handler.checkpointNsSpans;
    const toolStopped = [];
    for (let i = 0; i < 2; i += 1) {
      toolStopped.push(
        await sdk.agent({ name: `lc-tool-return-${which}-${i}` }, async () => {
          for await (const chunk of await withTool.stream("summarize order 7", nsConfig)) {
            if (chunk.answer) return chunk.answer.content;
          }
          return "";
        })
      );
      toolStopped.push(
        await sdk.agent({ name: `lc-tool-cancel-${which}-${i}` }, async () => {
          const reader = (await withTool.stream("summarize order 7", nsConfig)).getReader();
          for (;;) {
            const { value } = await reader.read();
            if (value?.answer) {
              await reader.cancel("done");
              return value.answer.content;
            }
          }
        })
      );
    }
    await pause(300); // the cancelled tools finish meanwhile
    const toolSibling = await sdk.agent({ name: `lc-tool-sibling-${which}` }, async () => {
      const out = { answer: "", lookup: "" };
      for await (const chunk of await withTool.stream("summarize order 7", nsConfig)) {
        if (chunk.answer) out.answer += chunk.answer.content;
        if (chunk.lookup) out.lookup += chunk.lookup;
      }
      return out;
    });
    const toolNs = { stopped: toolStopped, before: nsBefore, after: handler.checkpointNsSpans };

    // Aborts through `{ signal }`: after the first chunk is buffered and before another pull, and
    // during a pending pull, on the model, a prompt-to-model chain and a parallel runnable, while
    // another stream completes; then one signal shared by ten complete streams.
    const firstText = (chunk) => (typeof chunk?.content === "string" ? chunk.content : chunk?.answer?.content);
    const [aborts, abortSibling] = await Promise.all([
      (async () => {
        const out = {};
        for (const [label, runnable, input] of [
          ["model", model3, "summarize order 7"],
          ["chain", chain, { order: "7" }],
          ["parallel", parallel, "summarize order 7"],
        ]) {
          out[label] = {};
          out[label].buffered = await sdk.agent({ name: `lc-abort-buffered-${label}-${which}` }, async () => {
            const controller = new AbortController();
            const reason = new Error("caller aborted");
            const stream = await runnable.stream(input, { signal: controller.signal });
            // The first chunk is already buffered: it still reads; the next pull fails.
            controller.abort(reason);
            const reader = stream.getReader();
            const first = firstText((await reader.read()).value);
            try {
              await reader.read();
              return "no error";
            } catch (err) {
              return { first, same: err === reason };
            }
          });
          out[label].pending = await sdk.agent({ name: `lc-abort-pending-${label}-${which}` }, async () => {
            const controller = new AbortController();
            const reason = new Error("caller aborted");
            const reader = (await runnable.stream(input, { signal: controller.signal })).getReader();
            const first = firstText((await reader.read()).value);
            const pending = reader.read();
            controller.abort(reason);
            try {
              await pending;
              return "no error";
            } catch (err) {
              return { first, same: err === reason };
            }
          });
        }
        return out;
      })(),
      sdk.agent({ name: `lc-abort-sibling-${which}` }, async () => readAll((await model3.stream("summarize order 7")).getReader())),
    ]);
    const shared = new AbortController();
    const listenersBefore = getEventListeners(shared.signal, "abort").length;
    for (let i = 0; i < 10; i += 1) await readAll((await model3.stream("summarize order 7", { signal: shared.signal })).getReader());
    const abortListeners = { before: listenersBefore, after: getEventListeners(shared.signal, "abort").length };

    // Options whose `signal` getter answers once and throws after: the stream reads them once,
    // and Struct must not read them again.
    let lambdaCalls = 0;
    const counted = RunnableLambda.from(async () => {
      lambdaCalls += 1;
      return "done";
    });
    let signalReads = 0;
    const hostileOptions = {};
    Object.defineProperty(hostileOptions, "signal", {
      enumerable: true,
      get() {
        signalReads += 1;
        if (signalReads > 1) throw new Error("hostile signal getter");
        return undefined;
      },
    });
    const hostileSignal = await sdk.agent({ name: `lc-hostile-signal-${which}` }, async () => {
      const values = [];
      for await (const value of await counted.stream("x", hostileOptions)) values.push(value);
      return { values, calls: lambdaCalls };
    });

    // Timeouts: the first chunk is buffered, the timeout expires, the buffered chunk still reads
    // and the next pull fails with the timeout's own error; given alone, with a signal, and bound.
    const timeouts = {};
    for (const [label, runnable, options] of [
      ["given", model3, { timeout: 100 }],
      ["withSignal", model3, { timeout: 100, signal: new AbortController().signal }],
      ["bound", model3.withConfig({ timeout: 100 }), undefined],
    ]) {
      timeouts[label] = await sdk.agent({ name: `lc-timeout-${label}-${which}` }, async () => {
        const reader = (await runnable.stream("summarize order 7", options)).getReader();
        await pause(150);
        const first = (await reader.read()).value.content;
        try {
          await reader.read();
          return "no error";
        } catch (err) {
          return { first, error: err?.name };
        }
      });
    }

    // An abort while the stream is still setting up: a lambda whose run has started, returning a
    // plain value later, beside a normal sibling.
    const [setupAborts, setupSibling] = await Promise.all([
      (async () => {
        const out = [];
        for (let i = 0; i < 2; i += 1) {
          out.push(
            await sdk.agent({ name: `lc-setup-abort-${which}-${i}` }, async () => {
              let started;
              const running = new Promise((resolve) => {
                started = resolve;
              });
              const delayed = RunnableLambda.from(async () => {
                started();
                await pause(100);
                return "late value";
              });
              const controller = new AbortController();
              const reason = new Error("caller aborted");
              const streaming = delayed.stream("x", { signal: controller.signal });
              await running;
              controller.abort(reason);
              let outcome;
              try {
                await streaming;
                outcome = "stream returned";
              } catch (err) {
                outcome = err === reason ? "same error" : String(err);
              }
              await pause(150); // the lambda body finishes meanwhile
              return outcome;
            })
          );
        }
        return out;
      })(),
      sdk.agent({ name: `lc-setup-sibling-${which}` }, async () => readAll((await model3.stream("summarize order 7")).getReader())),
    ]);
    const runsAfter = handler.openRuns;
    const directAfter = await sdk.agent({ name: `direct-after-${which}` }, async () =>
      (await openai.responses.create({ model: "gpt-5.5", input: "hi" })).output_text
    );
    const providerMethodWrapped = Object.getPrototypeOf(openai.responses).create[WRAPPED] === true;
    results[which] = {
      openaiText,
      anthropicText,
      invoked,
      streamed,
      providerInvoked,
      providerStreamed,
      providerEarly,
      providerError,
      earlyReturns,
      concurrentStreamed,
      cancelled,
      concurrentSlow,
      lockedCancel,
      piping,
      pipeSibling,
      chainStopped,
      chainSibling,
      ownStreamsStopped,
      ownStreamSiblings,
      busy,
      toolNs,
      toolSibling,
      aborts,
      abortSibling,
      abortListeners,
      hostileSignal,
      timeouts,
      setupAborts,
      setupSibling,
      runsBefore,
      runsAfter,
      directAfter,
      providerMethodWrapped,
    };
  }

  const anthropicIntegration = require(path.join(integrations, "anthropic.js"));
  const openaiIntegration = require(path.join(integrations, "openai.js"));
  const langchainIntegration = require(path.join(integrations, "langchain.js"));
  const unpatchAll = async () => {
    await anthropicIntegration.unpatch();
    await openaiIntegration.unpatch();
    await langchainIntegration.unpatch();
  };
  const states = { patched: wrappedState(libs) };
  await unpatchAll();
  states.unpatched = wrappedState(libs);
  await anthropicIntegration.patch(sdk);
  await openaiIntegration.patch(sdk);
  await langchainIntegration.patch(sdk);
  states.repatched = wrappedState(libs);
  await unpatchAll();
  states.unpatchedAgain = wrappedState(libs);

  await sdk.shutdown(10_000);
  console.log(JSON.stringify({ results, states }));
}

main().then(
  () => process.exit(0),
  (err) => {
    console.error(err);
    process.exit(1);
  }
);
