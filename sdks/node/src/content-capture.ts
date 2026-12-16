export enum ContentCaptureMode {
  None = "none",
  EventOnly = "event_only",
  SpanOnly = "span_only",
  SpanAndEvent = "span_and_event",
}

export function emitEventsFor(mode: ContentCaptureMode): boolean {
  return mode === ContentCaptureMode.EventOnly || mode === ContentCaptureMode.SpanAndEvent;
}

export function emitSpanContentFor(mode: ContentCaptureMode): boolean {
  return mode === ContentCaptureMode.SpanOnly || mode === ContentCaptureMode.SpanAndEvent;
}

export function captureContentFor(mode: ContentCaptureMode): boolean {
  return mode !== ContentCaptureMode.None;
}
