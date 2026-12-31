import {
  context as otelContext,
  SpanStatusCode,
  trace,
  TraceFlags,
  type Attributes,
  type AttributeValue,
  type HrTime,
  type Span,
  type SpanContext,
} from "@opentelemetry/api";
import { hrTime, hrTimeDuration } from "@opentelemetry/core";
import type { ReadableSpan, SpanProcessor } from "@opentelemetry/sdk-trace-base";

import { getStore } from "./context.js";
import { defaultInternalLogger, safe, type InternalLogger } from "./core.js";
import type { StructTarget } from "./exporters.js";
import { getGlobalState } from "./global-state.js";
import { ERROR_TYPE, GEN_AI } from "./semconv.js";

/**
 * Other libraries record model calls too: Anthropic's package and OpenTelemetry's tracing of OpenAI.
 * Struct counts calls and tokens by labels on the records, so a call that Struct also records would count
 * twice. Struct gets both records, each when it ends, and one of them keeps the labels: Struct's own, with
 * the tokens and the kind of failure that the other one has by then. If it has no usage and an answer
 * is still coming, the other record can count instead.
 *
 * Nothing waits for the other record. One that has to count and that nothing ends goes out once the app has
 * dropped it, or at shutdown. The app's other exporters get each record as it was made.
 */

const MODEL_CALLS: ReadonlySet<unknown> = new Set(["chat", "text_completion", "generate_content"]);

/** What Struct counts by, next to the token counts. */
const LABELS = new Set<string>([GEN_AI.OPERATION_NAME, GEN_AI.PROVIDER_NAME, GEN_AI.REQUEST_MODEL, GEN_AI.RESPONSE_MODEL]);
/** What Anthropic's package calls the tokens that Struct has under USAGE_CACHE_CREATION_INPUT_TOKENS. */
const USAGE_CACHE_WRITE = "gen_ai.usage.cache_write.input_tokens";
const TOKEN_COUNTS = new Set<string>([
  GEN_AI.USAGE_INPUT_TOKENS,
  GEN_AI.USAGE_OUTPUT_TOKENS,
  GEN_AI.USAGE_CACHE_READ_INPUT_TOKENS,
  GEN_AI.USAGE_CACHE_CREATION_INPUT_TOKENS,
  USAGE_CACHE_WRITE,
  GEN_AI.USAGE_REASONING_OUTPUT_TOKENS,
]);

type Counts = Record<string, number>;

/** One of Struct's span processors, with the endpoint and the key that say whose data it sends. */
interface Sender {
  workspace: string;
  onEnd?: (span: ReadableSpan) => void;
}

/** A record of a model call: Struct's own, or another library's that may repeat it. */
interface CallRecord {
  own: boolean;
  enclosing?: boolean;
  call?: ModelCall;
  /** Those that get the record when it ends. */
  senders: Sender[];
  /** Weak, so that a record the app has dropped can go. */
  span?: WeakRef<ReadableSpan>;
}

/** What a workspace has got of a call. */
interface Sent {
  counts: Counts;
  session?: AttributeValue;
  /** Struct's record has gone out without labels, and no other one has them yet. */
  uncounted?: boolean;
  /** Another library's record went out with the labels, because the app's own processor held Struct's back. */
  byOther?: boolean;
}

/** A model call that Struct records. */
export interface ModelCall {
  model: string;
  /** The records that started for it and are still open. */
  open?: Set<CallRecord>;
  /** The tokens reported for each response. The empty key holds counts with no response ID. */
  tokens?: Map<string, Counts>;
  answer?: { endTime: HrTime; model?: AttributeValue; failure?: AttributeValue; cutShort: boolean };
  /** By workspace. */
  sent?: Map<string, Sent>;
}

interface State {
  /** An app's own processor may hand Struct a copy of a span, so the key is what a copy keeps. */
  records: WeakMap<SpanContext, CallRecord>;
  /** Open records that have to count, each with what Struct needs of it if nothing ends it. */
  due: Map<SpanContext, { record: CallRecord; copy: Unended }>;
}
type Unended = Omit<ReadableSpan, "endTime" | "duration" | "ended" | "events" | "links" | `dropped${string}`>;

const state = (): State => (getGlobalState().modelCalls ??= { records: new WeakMap(), due: new Map() }) as State;
const recordOf = (span: { spanContext(): SpanContext }) => state().records.get(span.spanContext());

/** `processor`, which sends to `target`, with the labels on one record of each model call. */
export function countCallsOnce<P extends SpanProcessor>(processor: P, target: StructTarget, logger: InternalLogger): P {
  const onStart = processor.onStart.bind(processor);
  const onEnd = processor.onEnd.bind(processor);
  const shutdown = processor.shutdown.bind(processor);
  const send = (span: ReadableSpan, record: CallRecord | undefined): void => {
    let sent = span; // also after a fault: better counted twice than missing
    safe(() => (sent = asSent(span, record, sender.workspace)), "model_calls.send", logger);
    onEnd(sent);
  };
  const sender: Sender = {
    workspace: `${target.endpoint} ${target.ingestKey}`,
    onEnd: (span) => {
      if (!sender.onEnd) return;
      let record: CallRecord | undefined;
      safe(() => (record = ended(span)), "model_calls.end", logger);
      send(span, record);
    },
  };
  processor.onStart = (span, parentContext) => {
    if (sender.onEnd) safe(() => started(span, sender), "model_calls.start", logger);
    onStart(span, parentContext);
  };
  processor.onEnd = sender.onEnd!;
  processor.shutdown = () => {
    const sendDue = () => {
      for (const [context, { record, copy }] of state().due) {
        if (!record.senders.includes(sender)) continue;
        record.senders = record.senders.filter((other) => other !== sender);
        if (!record.senders.length) forget(context);
        safe(() => send(endNow(copy, record), record), "model_calls.send_due", logger);
      }
    };
    if (sender.onEnd) safe(sendDue, "model_calls.shutdown", logger);
    sender.onEnd = undefined;
    sender.workspace = "";
    return shutdown();
  };
  return processor;
}

/** `sender` will get `span`, which has started. During a call that Struct records, it may repeat that record. */
function started(span: Span | ReadableSpan, sender: Sender): void {
  if ((span.spanContext().traceFlags & TraceFlags.SAMPLED) === 0) return; // Struct won't get it
  let record = recordOf(span);
  if (!record) {
    const own = isStructs(span);
    const store = getStore();
    const call = own || store?.suppressGenAi === false ? undefined : store?.modelCall;
    record = { own, call, enclosing: !own && !call, senders: [] };
    if (own || call) record.span = new WeakRef(span as ReadableSpan);
    state().records.set(span.spanContext(), record);
    if (call) (call.open ??= new Set()).add(record);
  }
  record.senders.push(sender);
}

/**
 * Struct has started `span`, its record of a call to `model`. The call runs with the result in its context.
 * Without one, Struct won't get that record, so another library's is the only one.
 */
export function recordingCall(span: Span, model: string): ModelCall | undefined {
  const record = recordOf(span);
  if (!record) return undefined;
  const call = { model, open: new Set([record]) };
  record.call = call;
  // Another library's record may be open around the call.
  const around = trace.getSpan(otelContext.active());
  const known = around && recordOf(around);
  if (around && known?.enclosing && !state().due.has(around.spanContext()) &&
      known.senders.some((other) => record.senders.some((ours) => ours.workspace === other.workspace))) {
    known.call?.open?.delete(known);
    known.call = call;
    known.span = new WeakRef(around as Span & ReadableSpan);
    call.open.add(known);
  } else if (around && !known) state().records.set(around.spanContext(), { own: false, enclosing: true, call, senders: [] });
  return call;
}

/** Whether another library's record of `call` is still open. */
export const isOpenElsewhere = (call: ModelCall | undefined): boolean =>
  [...(call?.open ?? [])].some((record) => !record.own && !record.enclosing);

/** Notes what `span` says about its call: once, although each of Struct's processors gets it. */
function ended(span: ReadableSpan): CallRecord | undefined {
  const record = recordOf(span);
  if (!record) return undefined;
  record.senders = [];
  const { call } = record;
  if (!call) return undefined;
  forget(span.spanContext());
  if (!call.open?.delete(record) || record.own || !isSameCall(span, call)) return record;
  const tokens = (call.tokens ??= new Map());
  const id = responseId(span);
  tokens.set(id, higher(countsOf(span), tokens.get(id)));
  call.answer = {
    endTime: span.endTime,
    model: span.attributes[GEN_AI.RESPONSE_MODEL] ?? call.answer?.model,
    failure: failureOf(span),
    // The app sees no error when the server ends a stream too early, with HTTP 200.
    cutShort: String(span.attributes["http.response.status_code"]).startsWith("2"),
  };
  return record;
}

/** What `workspace` gets of `span`, which has ended or never will. */
function asSent(span: ReadableSpan, record: CallRecord | undefined, workspace: string): ReadableSpan {
  const call = record?.call;
  if (!call || (!record.own && !isSameCall(span, call))) return span;
  const sent = (call.sent ??= new Map<string, Sent>());
  const before = sent.get(workspace);
  // An app's own processor may have kept the end of a record from Struct.
  const willGet = ({ span: other, senders }: CallRecord) =>
    other?.deref()?.ended === false && senders.some((sender) => sender.onEnd && sender.workspace === workspace);
  const stillOpen = (own: boolean) => [...(call.open ?? [])].filter((other) => other.own === own && willGet(other));

  if (record.own) {
    if (before?.byOther) return withoutLabels(span);
    const counts = atLeast(countsOf(span), call, responseId(span));
    const mayFollow = !failureOf(span) && !call.answer?.failure && !hasTokens(counts);
    const late = mayFollow ? stillOpen(false).filter((other) => isSameCall(other.span?.deref(), call)) : [];
    late.forEach(keep);
    const now: Sent = { counts, uncounted: late.length > 0 };
    sent.set(workspace, now);
    // Not at once: the app's own processor may come after this one and hide it.
    const noteSession = () => void (now.session = span.attributes[GEN_AI.CONVERSATION_ID]);
    queueMicrotask(() => safe(noteSession, "model_calls.session", defaultInternalLogger));
    if (now.uncounted) return withoutLabels(span);
    if (!call.answer) return span;
    const { model, failure, cutShort } = call.answer;
    const attributes = () => ({ ...(model !== undefined && { [GEN_AI.RESPONSE_MODEL]: model }), ...span.attributes, ...counts });
    return changed(span, attributes, cutShort ? failure : undefined);
  }

  if (!before) {
    const own = stillOpen(true);
    own.forEach(keep);
    if (own.length > 0) return withoutLabels(span);
    sent.set(workspace, { counts: countsOf(span), byOther: true });
    return span;
  }
  if (!before.uncounted || !record.span) return withoutLabels(span);
  const counts = atLeast(before.counts, call);
  const left = Object.fromEntries(Object.entries(counts).map(([key, count]) => [key, count - (before.counts[key] ?? 0)]));
  sent.set(workspace, { ...before, counts, uncounted: false });
  const session = before.session !== undefined && { [GEN_AI.CONVERSATION_ID]: before.session };
  return changed(span, () => ({ ...span.attributes, ...left, ...session }));
}

/** Keeps what Struct needs of an open record that has to count, in case nothing ends it. It doesn't hold on to the span. */
function keep(record: CallRecord): void {
  const span = record.span?.deref();
  if (!span || state().due.has(span.spanContext())) return;
  const context = span.spanContext();
  record.senders = record.senders.filter((sender) => sender.onEnd);
  const { name, kind, parentSpanContext, startTime, attributes, resource, instrumentationScope } = span;
  const status = { code: span.status.code }; // without its text, like any failure's
  const copy = { spanContext: () => context, name, kind, parentSpanContext, startTime, status, attributes, resource, instrumentationScope };
  state().due.set(context, { record, copy });
  dropped?.register(span, context, context);
}

const dropped = typeof FinalizationRegistry === "function" ? new FinalizationRegistry(sendDropped) : undefined;
function forget(context: SpanContext): void {
  if (state().due.delete(context)) dropped?.unregister(context);
}
function sendDropped(context: SpanContext): void {
  const kept = state().due.get(context);
  state().due.delete(context);
  const send = () => kept?.record.senders.forEach((sender) => sender.onEnd?.(endNow(kept.copy, kept.record)));
  safe(send, "model_calls.dropped", defaultInternalLogger);
}

/** The app's own processors haven't seen it end and may hide something, so only what a call counts by goes out. */
function endNow(copy: Unended, { own, call }: CallRecord): ReadableSpan {
  const answer = own ? call?.answer : undefined;
  const endTime = answer?.endTime ?? hrTime();
  const attributes = attributesWhere(copy, isLabel);
  const nothingElse = { events: [], links: [], droppedAttributesCount: 0, droppedEventsCount: 0, droppedLinksCount: 0 };
  const span = { ...copy, ...nothingElse, attributes, endTime, duration: hrTimeDuration(copy.startTime, endTime), ended: true };
  return changed(span, () => attributes, answer?.failure);
}

function responseId(span: ReadableSpan): string {
  const id = span.attributes[GEN_AI.RESPONSE_ID];
  return typeof id === "string" ? id.trim() : "";
}

function higher(counts: Counts, other?: Counts): Counts {
  for (const [key, count] of Object.entries(other ?? {})) counts[key] = Math.max(counts[key] ?? 0, count);
  return counts;
}

function atLeast(known: Counts, { tokens }: ModelCall, id = ""): Counts {
  if (!tokens) return known;
  const totals = id ? higher({ ...known }, tokens.get(id)) : {};
  for (const [response, counts] of tokens) {
    if (!response || response === id) continue;
    for (const [key, count] of Object.entries(counts)) totals[key] = (totals[key] ?? 0) + count;
  }
  return higher(higher(totals, tokens.get("")), known);
}

function countsOf({ attributes }: ReadableSpan): Counts {
  const counts: Counts = {};
  for (const [key, count] of Object.entries(attributes))
    if (TOKEN_COUNTS.has(key) && typeof count === "number") counts[key] = count;
  const written = counts[USAGE_CACHE_WRITE] ?? counts[GEN_AI.USAGE_CACHE_CREATION_INPUT_TOKENS];
  if (written !== undefined) counts[USAGE_CACHE_WRITE] = counts[GEN_AI.USAGE_CACHE_CREATION_INPUT_TOKENS] = written;
  return counts;
}

const hasTokens = (counts: Counts): boolean =>
  !!counts[GEN_AI.USAGE_INPUT_TOKENS] || !!counts[GEN_AI.USAGE_OUTPUT_TOKENS];

/** The kind of failure. Its text can quote a prompt, so it stays on the record that has it. */
const failureOf = ({ status, attributes }: Unended): AttributeValue | undefined =>
  status.code === SpanStatusCode.ERROR ? attributes[ERROR_TYPE] || "_OTHER" : undefined;

/**
 * `span` with other `attributes`, and with a `failure` that it doesn't know itself. Like any record in the queue,
 * it is read when it goes out: until then, another processor of the app's can hide something in it.
 */
function changed(span: ReadableSpan, attributes: () => Attributes, failure?: AttributeValue): ReadableSpan {
  if (!failure || failureOf(span)) return Object.create(span, { attributes: { get: attributes } });
  const get = () => ({ ...attributes(), [ERROR_TYPE]: failure });
  return Object.create(span, { attributes: { get }, status: { value: { code: SpanStatusCode.ERROR, message: String(failure) } } });
}

const withoutLabels = (span: ReadableSpan): ReadableSpan =>
  changed(span, () => attributesWhere(span, (key) => !isLabel(key)));

const isLabel = (key: string): boolean => LABELS.has(key) || TOKEN_COUNTS.has(key);
const attributesWhere = ({ attributes }: Unended, test: (key: string) => boolean): Attributes =>
  Object.fromEntries(Object.entries(attributes).filter(([key]) => test(key)));

// Datadog's spans, for one, have no attributes and no scope to read.
const operationOf = (span: Partial<ReadableSpan>): unknown => span.attributes?.[GEN_AI.OPERATION_NAME];
const isStructs = (span: Partial<ReadableSpan>): boolean => !!span.instrumentationScope?.name.startsWith("struct-sdk");

function isSameCall(span: ReadableSpan | undefined, call: ModelCall): boolean {
  if (!span || call.model === undefined || !MODEL_CALLS.has(operationOf(span))) return false;
  return span.attributes[GEN_AI.REQUEST_MODEL] === call.model;
}
