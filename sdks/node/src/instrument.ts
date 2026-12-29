import {
  SpanKind,
  SpanStatusCode,
  context as otelContext,
  trace,
  type Context,
  type Span,
  type Tracer,
} from "@opentelemetry/api";

import { runWithContext, runWithStore, snapshotStore, type StructContext } from "./context.js";
import { safe, type InternalLogger } from "./core.js";
import { observeAnswer } from "./observe-answer.js";
import { recordingCall, type ModelCall } from "./other-records.js";

/**
 * Telemetry callbacks + span config a provider supplies to {@link instrumentCall}.
 * The callbacks are the ONLY provider-specific code; they run inside `safe()`
 * and may never reach the host call path.
 */
export interface CallInstrumentation {
  tracer: Tracer;
  spanName: string;
  spanKind: SpanKind;
  model: string;
  /** Resolves the parent context for the span (e.g. the enclosing agent span). */
  parentContext: () => Context;
  /** Prefix for `safe()` telemetry-failure sites, e.g. `"openai.create"`. */
  sitePrefix: string;
  internalLogger: InternalLogger;
  /** Set request-side attributes + emit request log events (given the span). */
  onStart: (span: Span) => void;
  /** Set response-side attributes + emit the choice event (given the span). */
  onSuccess: (span: Span, result: unknown) => void;
  /** Record an error on the span. */
  onError: (span: Span, err: unknown) => void;
}

/**
 * The single audited host boundary for provider `create()` instrumentation.
 *
 * STRUCTURAL GUARANTEE: `invoke()` (the host provider call) runs EXACTLY ONCE,
 * and its return value / thrown error reaches the caller UNCHANGED, regardless
 * of any telemetry failure. Nothing host-controllable — a customer's global
 * OTel `ContextManager`, a hostile response/thenable, a broken tracer — is ever
 * on the synchronous path that produces `invoke()`'s result:
 *
 *   - span creation is `safe()`-guarded; on failure we run `invoke()`
 *     uninstrumented and return it;
 *   - all telemetry (request attrs/events, response attrs/events, error
 *     recording, span end) runs in `safe()` satellites that degrade to
 *     "no telemetry" on any throw;
 *   - `invoke()` itself is NOT wrapped in `otelContext.with(...)` or any other
 *     host-controllable operation — log-record→span linkage is carried by the
 *     explicit span passed to the emitters, not by ambient context.
 *
 * New providers supply only the telemetry callbacks, so they add no new way to
 * break the host. Mirrors struct-sdk-python's generator sandwich in
 * `_create_common` / `_wrap_create`.
 */
export function instrumentCall(
  invoke: () => unknown,
  inst: CallInstrumentation
): unknown {
  const { tracer, spanName, spanKind, parentContext, sitePrefix, internalLogger } =
    inst;

  let span: Span | undefined;
  let spanCtx: Context | undefined;
  let modelCall: ModelCall | undefined;
  safe(
    () => {
      const parentCtx = parentContext();
      span = tracer.startSpan(spanName, { kind: spanKind }, parentCtx);
      spanCtx = trace.setSpan(parentCtx, span);
      modelCall = recordingCall(span, inst.model);
    },
    `${sitePrefix}.start_span`,
    internalLogger
  );

  if (!span || !spanCtx) {
    // Span creation failed partway (custom tracer / broken context manager /
    // hostile Context.setValue). If the span WAS created before the failure,
    // end it best-effort so it can't leak un-ended forever; then run the host
    // call uninstrumented — never blocked by our telemetry.
    const created = span;
    if (created) {
      safe(() => created.end(), `${sitePrefix}.span_end`, internalLogger);
    }
    return invoke();
  }
  const liveSpan = span;
  const liveSpanCtx = spanCtx;
  const storeSnapshot = snapshotStore();

  safe(
    () => inst.onStart(liveSpan),
    `${sitePrefix}.set_request_attrs`,
    internalLogger
  );

  // Run the host call with the chat span active in the ambient context, so a
  // span the CUSTOMER's own tracer creates during the call (their HTTP/fetch
  // instrumentation) nests under `chat` instead of becoming a sibling.
  //
  // GUARDED against a hostile global ContextManager: `otelContext.with` runs
  // customer-controlled code that can misbehave in every direction — throw on
  // context enter, throw on exit AFTER the callback ran, silently SKIP the
  // callback, or call it MORE THAN ONCE. The `invoked` flag makes runInvoke
  // idempotent (a double-calling manager can't duplicate the request) and the
  // unconditional post-`with` check runs the call whenever the manager skipped
  // it (silently or by throwing on enter). Exit-throw-after-call does NOT
  // retry: `invoked` is already true. Net: the host call runs EXACTLY ONCE, no
  // matter what the manager does.
  let invoked = false;
  let rawResult: unknown;
  let threw = false;
  let thrownErr: unknown;
  const runInvoke = (): void => {
    if (invoked) return; // idempotent — hostile managers may call twice
    invoked = true;
    try {
      rawResult = runWithContext({ modelCall, suppressGenAi: undefined }, invoke);
    } catch (err) {
      threw = true;
      thrownErr = err;
    }
  };
  try {
    otelContext.with(liveSpanCtx, runInvoke);
  } catch {
    /* enter/exit threw — the post-check below decides; never rethrow ours */
  }
  if (!invoked) runInvoke(); // manager skipped the callback (silently or via throw)
  if (threw) {
    finalizeError(liveSpan, thrownErr, inst, storeSnapshot);
    throw thrownErr; // the host's own error, unchanged
  }

  return observeResult(liveSpan, rawResult, inst, storeSnapshot);
}

function finalizeSuccess(
  span: Span,
  result: unknown,
  inst: CallInstrumentation,
  store: StructContext | undefined
): void {
  const { sitePrefix, internalLogger } = inst;
  safe(
    () =>
      runWithStore(store, () => {
        safe(
          () => inst.onSuccess(span, result),
          `${sitePrefix}.set_response_attrs`,
          internalLogger
        );
        safe(
          () => span.setStatus({ code: SpanStatusCode.OK }),
          `${sitePrefix}.set_ok_status`,
          internalLogger
        );
        safe(() => span.end(), `${sitePrefix}.span_end`, internalLogger);
      }),
    `${sitePrefix}.finalize`,
    internalLogger
  );
}

function finalizeError(
  span: Span,
  err: unknown,
  inst: CallInstrumentation,
  store: StructContext | undefined
): void {
  const { sitePrefix, internalLogger } = inst;
  safe(
    () =>
      runWithStore(store, () => {
        safe(
          () => inst.onError(span, err),
          `${sitePrefix}.record_error`,
          internalLogger
        );
        safe(
          () => span.end(),
          `${sitePrefix}.span_end_on_error`,
          internalLogger
        );
      }),
    `${sitePrefix}.finalize_error`,
    internalLogger
  );
}

/**
 * Observe the host call's return value for telemetry and hand it back UNCHANGED.
 * The provider's `APIPromise` is never replaced with a native `Promise` (which
 * would strip `.withResponse()` etc.), and a raw response is left to the caller.
 */
function observeResult(
  span: Span,
  rawResult: unknown,
  inst: CallInstrumentation,
  store: StructContext | undefined
): unknown {
  const { sitePrefix, internalLogger } = inst;
  observeAnswer(
    rawResult,
    {
      parsed: (result) => finalizeSuccess(span, result, inst, store),
      unseen: (endTime) => {
        safe(
          () => span.setStatus({ code: SpanStatusCode.OK }),
          `${sitePrefix}.set_ok_status`,
          internalLogger
        );
        safe(() => span.end(endTime), `${sitePrefix}.span_end`, internalLogger);
      },
      failed: (err) => finalizeError(span, err, inst, store),
    },
    sitePrefix,
    internalLogger
  );
  return rawResult;
}
