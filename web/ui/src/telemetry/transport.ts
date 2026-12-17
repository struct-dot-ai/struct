import type { ExploreDocument } from './explore-document';

/** What a read's transport needs from Explore: the signal that cancels it. */
export type ExploreRequest = { signal?: AbortSignal };
/** A transport's answer: the JSON body as `data`. */
export type ExploreAnswer<T> = Promise<{ data: T }>;

/**
 * An app's call to its server: `load` sends one request with what the transport hands it (the
 * signal, a scoped credential), and the answer's `data` comes back once the app checked the scope.
 */
export type ExploreTransport = <T>(
  signal: AbortSignal,
  load: (request: ExploreRequest) => Promise<{ data: T }>
) => Promise<T>;

/**
 * Explore's one read: the page sends every read through it, so a refusal's delay holds them all.
 * `load` gets the request and the app's telemetry routes.
 */
export type ExploreRead = <T>(
  signal: AbortSignal,
  load: (request: ExploreRequest, api: ExploreApi) => Promise<{ data: T }>
) => Promise<T>;

export type TelemetryQueryAnswer = {
  ok: boolean;
  errors?: string[];
  error?: string | null;
  result?: Record<string, unknown> | null;
  evalTime?: string | null;
  namesUnchecked?: {
    names: Array<{ name: string; signal?: string; reason?: string }>;
    hint: string;
  } | null;
};

export type TelemetryDescribeParams = {
  signal: 'traces' | 'logs' | 'metrics';
  search?: string | null;
  service?: string | null;
  field?: string | null;
  page?: number;
  pageSize?: number;
  lookback?: '1h' | '24h' | '7d';
};

export type TelemetryServicesAnswer = {
  since: string;
  services: Array<{
    serviceName: string;
    traces?: object | null;
    logs?: object | null;
    metrics?: object | null;
  }>;
  truncated: boolean;
};

export type TelemetryMetricLabelsBody = {
  metric: string;
  filter?: string | null;
  start: string;
  end: string;
  valuesOf?: string | null;
};

export type TelemetryMetricLabelsAnswer = {
  metric?: string | null;
  labels?: Array<{ name: string; values?: string[] | null; valueCount?: number | null }>;
  values?: string[] | null;
  error?: string | null;
  didYouMean?: string[] | null;
};

/** The telemetry routes Explore reads, each `(input, request) => { data }`. */
export type ExploreApi = {
  queryTelemetry: (
    body: { document: ExploreDocument },
    request?: ExploreRequest
  ) => ExploreAnswer<TelemetryQueryAnswer>;
  describeTelemetry: (
    params: TelemetryDescribeParams,
    request?: ExploreRequest
  ) => ExploreAnswer<unknown>;
  listTelemetryServices: (
    params: { since_seconds?: number },
    request?: ExploreRequest
  ) => ExploreAnswer<TelemetryServicesAnswer>;
  readMetricLabels: (
    body: TelemetryMetricLabelsBody,
    request?: ExploreRequest
  ) => ExploreAnswer<TelemetryMetricLabelsAnswer>;
};

/** Records one usage event, where the app records any. */
export type ExploreTracker =
  | ((name: string, properties: Record<string, unknown>) => void)
  | undefined;

let tracker: ExploreTracker;

/** Sets where telemetry reads' usage events go; Explore's provider sets its source's `track`. */
export function setExploreTracker(track: ExploreTracker) {
  tracker = track;
}

/** Records one usage event; a tracker that throws never breaks a read. */
export function trackExplore(name: string, properties: Record<string, unknown>) {
  try {
    tracker?.(name, properties);
  } catch {
    return;
  }
}

/** A failed request's HTTP answer, from an axios-style `response` or a `status` of its own. */
export function failedResponse(
  error: unknown
): { status: number; data: unknown; retryAfter: unknown } | null {
  if (typeof error !== 'object' || error === null) return null;
  const { response } = error as { response?: unknown };
  if (typeof response === 'object' && response !== null) {
    const { status, data, headers } = response as {
      status?: unknown;
      data?: unknown;
      headers?: Record<string, unknown>;
    };
    if (typeof status === 'number') {
      return { status, data, retryAfter: headers?.['retry-after'] };
    }
  }
  const { status, data, retryAfter } = error as {
    status?: unknown;
    data?: unknown;
    retryAfter?: unknown;
  };
  return typeof status === 'number' ? { status, data, retryAfter } : null;
}

/** A read that was cancelled: an aborted fetch or a cancelled axios request. */
export function isCancelled(error: unknown): boolean {
  if (typeof error !== 'object' || error === null) return false;
  const { name, __CANCEL__ } = error as { name?: unknown; __CANCEL__?: unknown };
  return __CANCEL__ === true || name === 'AbortError' || name === 'CanceledError';
}

/** The server's words for a failed call: `error`, `detail`, or `detail.message`, else `fallback`. */
export function errorMessage(error: unknown, fallback: string): string {
  const data = failedResponse(error)?.data as Record<string, unknown> | undefined;
  const detail = data?.detail as { message?: unknown } | undefined;
  for (const message of [data?.error, data?.detail, detail?.message]) {
    if (typeof message === 'string' && message.length > 0) {
      return message;
    }
  }
  // An error with a status of its own (not an HTTP client's `response`) carries the server's words.
  if (error instanceof Error && !('response' in error) && failedResponse(error) && !data) {
    return error.message || fallback;
  }
  return fallback;
}
