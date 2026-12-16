/**
 * Reusable fault-injection fixtures for SDK fault-isolation tests.
 *
 * These helpers wrap real OTel objects (exporters, tracers, spans) so a chosen
 * operation raises a configured exception. They are used by tests that verify
 * the SDK swallows downstream failures instead of propagating them to user
 * code.
 *
 * Mirrors `tests/fault_injection.py` in the Python SDK.
 */
import {
  context as otelContext,
  trace,
  type Attributes,
  type AttributeValue,
  type Context,
  type Exception,
  type Link,
  type Span,
  type SpanContext,
  type SpanOptions,
  type SpanStatus,
  type TimeInput,
  type Tracer,
} from "@opentelemetry/api";
import {
  ExportResultCode,
  type ExportResult,
} from "@opentelemetry/core";
import type { ReadableLogRecord } from "@opentelemetry/sdk-logs";
import type { LogRecordExporter } from "@opentelemetry/sdk-logs";
import type {
  ReadableSpan,
  SpanExporter,
} from "@opentelemetry/sdk-trace-base";

/**
 * SpanExporter whose export() raises a configured exception.
 *
 * If `shutdownThrows` is set, `shutdown()` rejects with it as well — used to
 * verify the SDK swallows exporter-shutdown faults at process-exit time.
 */
export class ThrowingSpanExporter implements SpanExporter {
  exportCalls = 0;
  shutdownCalls = 0;

  constructor(
    private readonly exportError: Error = new Error("boom"),
    private readonly shutdownThrows: Error | undefined = undefined
  ) {}

  export(
    _spans: ReadableSpan[],
    resultCallback: (result: ExportResult) => void
  ): void {
    this.exportCalls += 1;
    // OTel exporters report failure via the result callback; throwing
    // synchronously is also a real-world failure mode worth exercising. We
    // surface it via the callback so the BatchSpanProcessor can observe a
    // rejected export without the call site having to handle a sync throw.
    resultCallback({ code: ExportResultCode.FAILED, error: this.exportError });
  }

  async shutdown(): Promise<void> {
    this.shutdownCalls += 1;
    if (this.shutdownThrows) {
      throw this.shutdownThrows;
    }
  }
}

/**
 * SpanExporter whose export() blocks for `delayMs` (default 60s).
 *
 * Used to verify the SDK enforces a timeout on provider.shutdown() rather
 * than waiting forever for a dead ingest endpoint. (T12 wires this into
 * shutdown-timeout tests; T8 only needs the type.)
 */
export class HangingSpanExporter implements SpanExporter {
  exportCalls = 0;
  shutdownCalls = 0;

  constructor(
    private readonly delayMs: number = 60000,
    private readonly hangOnShutdown: boolean = true
  ) {}

  export(
    _spans: ReadableSpan[],
    resultCallback: (result: ExportResult) => void
  ): void {
    this.exportCalls += 1;
    const t = setTimeout(() => {
      resultCallback({ code: ExportResultCode.SUCCESS });
    }, this.delayMs);
    t.unref?.();
  }

  async shutdown(): Promise<void> {
    this.shutdownCalls += 1;
    if (this.hangOnShutdown) {
      await new Promise<void>((resolve) => {
        const t = setTimeout(resolve, this.delayMs);
        t.unref?.();
      });
    }
  }
}

/** LogRecordExporter whose export() raises a configured exception. */
export class ThrowingLogRecordExporter implements LogRecordExporter {
  exportCalls = 0;
  shutdownCalls = 0;

  constructor(
    private readonly exportError: Error = new Error("boom"),
    private readonly shutdownThrows: Error | undefined = undefined
  ) {}

  export(
    _logs: ReadableLogRecord[],
    resultCallback: (result: ExportResult) => void
  ): void {
    this.exportCalls += 1;
    resultCallback({ code: ExportResultCode.FAILED, error: this.exportError });
  }

  async shutdown(): Promise<void> {
    this.shutdownCalls += 1;
    if (this.shutdownThrows) {
      throw this.shutdownThrows;
    }
  }
}

/** LogRecordExporter whose export() blocks for `delayMs` (default 60s). */
export class HangingLogRecordExporter implements LogRecordExporter {
  exportCalls = 0;
  shutdownCalls = 0;

  constructor(
    private readonly delayMs: number = 60000,
    private readonly hangOnShutdown: boolean = true
  ) {}

  export(
    _logs: ReadableLogRecord[],
    resultCallback: (result: ExportResult) => void
  ): void {
    this.exportCalls += 1;
    const t = setTimeout(() => {
      resultCallback({ code: ExportResultCode.SUCCESS });
    }, this.delayMs);
    t.unref?.();
  }

  async shutdown(): Promise<void> {
    this.shutdownCalls += 1;
    if (this.hangOnShutdown) {
      await new Promise<void>((resolve) => {
        const t = setTimeout(resolve, this.delayMs);
        t.unref?.();
      });
    }
  }
}

/** Method names that {@link ThrowingSpan} can break. */
export type BreakableSpanMethod =
  | "setAttribute"
  | "setAttributes"
  | "setStatus"
  | "recordException"
  | "addEvent"
  | "end";

/**
 * Wraps a real {@link Span}; raises a configured exception when a chosen
 * method is called. All other methods proxy through to the real span so the
 * trace stays well-formed when only one operation fails.
 *
 * Implements the OTel `Span` interface so OTel context plumbing
 * (`trace.setSpan(ctx, span)` etc.) treats it like any other span.
 */
export class ThrowingSpan implements Span {
  brokenCalls = 0;

  constructor(
    private readonly real: Span,
    private readonly methodToBreak: BreakableSpanMethod,
    private readonly err: Error = new Error("boom")
  ) {}

  private maybeBreak(name: BreakableSpanMethod): void {
    if (name === this.methodToBreak) {
      this.brokenCalls += 1;
      throw this.err;
    }
  }

  spanContext(): SpanContext {
    return this.real.spanContext();
  }

  setAttribute(key: string, value: AttributeValue): this {
    this.maybeBreak("setAttribute");
    this.real.setAttribute(key, value);
    return this;
  }

  setAttributes(attributes: Attributes): this {
    this.maybeBreak("setAttributes");
    this.real.setAttributes(attributes);
    return this;
  }

  addEvent(
    name: string,
    attributesOrStartTime?: Attributes | TimeInput,
    startTime?: TimeInput
  ): this {
    this.maybeBreak("addEvent");
    this.real.addEvent(name, attributesOrStartTime, startTime);
    return this;
  }

  addLink(link: Link): this {
    this.real.addLink(link);
    return this;
  }

  addLinks(links: Link[]): this {
    this.real.addLinks(links);
    return this;
  }

  setStatus(status: SpanStatus): this {
    this.maybeBreak("setStatus");
    this.real.setStatus(status);
    return this;
  }

  updateName(name: string): this {
    this.real.updateName(name);
    return this;
  }

  end(endTime?: TimeInput): void {
    this.maybeBreak("end");
    this.real.end(endTime);
  }

  isRecording(): boolean {
    return this.real.isRecording();
  }

  recordException(exception: Exception, time?: TimeInput): void {
    this.maybeBreak("recordException");
    this.real.recordException(exception, time);
  }
}

/**
 * Wrap a real tracer so its returned spans pass through `spanFactory`.
 *
 * Both `startSpan` and `startActiveSpan` delegate to `realTracer`; the
 * resulting span is wrapped via `spanFactory(realSpan)`. For
 * `startActiveSpan`, the wrapped span is what the callback receives and what
 * is set as the active span on the OTel context.
 */
export function makeThrowingTracer(
  realTracer: Tracer,
  spanFactory: (real: Span) => Span
): Tracer {
  const wrapped: Tracer = {
    startSpan(name: string, options?: SpanOptions, context?: Context): Span {
      const realSpan = realTracer.startSpan(name, options, context);
      return spanFactory(realSpan);
    },
    startActiveSpan: ((
      name: string,
      arg2: SpanOptions | ((span: Span) => unknown),
      arg3?: Context | ((span: Span) => unknown),
      arg4?: (span: Span) => unknown
    ): unknown => {
      let opts: SpanOptions | undefined;
      let ctx: Context | undefined;
      let fn: (span: Span) => unknown;
      if (typeof arg2 === "function") {
        fn = arg2;
      } else if (typeof arg3 === "function") {
        opts = arg2;
        fn = arg3;
      } else {
        opts = arg2;
        ctx = arg3;
        // arg4 is the callback in this overload.
        if (typeof arg4 !== "function") {
          throw new TypeError("startActiveSpan: callback is required");
        }
        fn = arg4;
      }
      const realSpan = realTracer.startSpan(name, opts, ctx);
      const wrappedSpan = spanFactory(realSpan);
      const activeCtx = trace.setSpan(ctx ?? otelContext.active(), wrappedSpan);
      return otelContext.with(activeCtx, () => fn(wrappedSpan));
    }) as Tracer["startActiveSpan"],
  };
  return wrapped;
}
