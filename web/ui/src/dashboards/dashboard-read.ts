import {
  useCallback,
  useEffect,
  useId,
  useLayoutEffect,
  useMemo,
  useRef,
  useState,
  useSyncExternalStore,
} from 'react';
import {
  hashKey,
  type QueryCache,
  type QueryKey,
  queryOptions,
  type QueryState,
  skipToken,
  useQueries,
  useQuery,
  useQueryClient,
} from '@tanstack/react-query';
import { epochMicros } from '../charts/telemetry-chart-time';
import type { DashboardRead } from './source';
import { errorStatus, refusal } from './source';
import type { NamesUnchecked } from './models';
import type { TelemetryQueryBudgetStop } from './models';
import type { TelemetryQueryRequest } from './models';
import type { TelemetryQueryResponse } from './models';

/** Reads a dashboard runs at once, and after a busy or rate-limit answer until every read it
 * has asked for has finished. */
const READS_AT_ONCE = 4;
const READS_AT_ONCE_WHEN_BUSY = 2;
/** A read Struct had no room for is tried again this many times, waiting this long in all. */
const BUSY_RETRIES = 3;
const BUSY_WAIT_MS = 20_000;
/** The wait when an answer names none; a busy answer's Retry-After header names this same 5 s. */
const BUSY_RETRY_MS = 5_000;
/** A read whose last try took this long or longer is slow: auto refresh reruns it only when it
 * came from rollups. */
export const SLOW_READ_MS = 3_000;

/** How long to wait before trying a read again, or undefined when it failed for another reason. */
function retryAfterMs(error: unknown) {
  const status = errorStatus(error);
  const code = refusal(error)?.code;
  if (
    !(status === 503 && code === 'telemetry_query_busy') &&
    !(status === 429 && code === 'telemetry_query_rate_limited')
  ) {
    return undefined;
  }
  const response = (
    error as {
      response?: {
        data?: { detail?: { retryAfterSeconds?: unknown } };
        headers?: Record<string, unknown>;
      };
    }
  ).response;
  const seconds = Number(
    response?.data?.detail?.retryAfterSeconds ?? response?.headers?.['retry-after']
  );
  return Number.isFinite(seconds) && seconds > 0 ? seconds * 1000 : BUSY_RETRY_MS;
}

function pause(ms: number, signal: AbortSignal) {
  return new Promise<void>((resolve, reject) => {
    const cancelled = () => {
      window.clearTimeout(timer);
      reject(new DOMException('Dashboard read cancelled', 'AbortError'));
    };
    const timer = window.setTimeout(() => {
      signal.removeEventListener('abort', cancelled);
      resolve();
    }, ms);
    signal.addEventListener('abort', cancelled, { once: true });
  });
}

export function makeReadQueue() {
  const pending: Array<() => void> = [];
  let running = 0;
  // Reads asked for and not yet answered, failed or cancelled: running, queued, or waiting to be
  // tried again. The lower limit holds until this is zero.
  let unfinished = 0;
  let limit = READS_AT_ONCE;
  const release = () => {
    running--;
    while (running < limit && pending.length > 0) {
      pending.shift()?.();
    }
  };
  const place = (signal: AbortSignal) =>
    new Promise<void>((resolve, reject) => {
      const abort = () => {
        const index = pending.indexOf(start);
        if (index >= 0) {
          pending.splice(index, 1);
        }
        reject(new DOMException('Dashboard read cancelled', 'AbortError'));
      };
      const start = () => {
        signal.removeEventListener('abort', abort);
        running++;
        resolve();
      };
      if (running < limit) {
        start();
      } else {
        pending.push(start);
        signal.addEventListener('abort', abort, { once: true });
      }
    });
  return async function enqueue<T>(signal: AbortSignal, load: () => Promise<T>) {
    signal.throwIfAborted();
    unfinished++;
    try {
      let retries = 0;
      let waited = 0;
      for (;;) {
        await place(signal);
        let wait: number | undefined;
        try {
          return await load();
        } catch (error) {
          wait = retryAfterMs(error);
          if (wait !== undefined) {
            // Struct had no room or the workspace is out of requests: run fewer reads at once.
            limit = READS_AT_ONCE_WHEN_BUSY;
          }
          if (
            wait === undefined ||
            signal.aborted ||
            retries >= BUSY_RETRIES ||
            waited + wait > BUSY_WAIT_MS
          ) {
            throw error;
          }
        } finally {
          release();
        }
        // The place is given back while this read waits to be tried again.
        retries++;
        waited += wait;
        await pause(wait, signal);
      }
    } finally {
      unfinished--;
      if (unfinished === 0) {
        limit = READS_AT_ONCE;
      }
    }
  };
}

/**
 * The `meta` key a card's read outside `['dashboard-query', openId]` (an SLO panel's) sets to its
 * dashboard's `openId`, so auto refresh's first tick, and a change of its cadence, wait for it when
 * it is already running ({@link DashboardReads.ticked}).
 */
export const OPEN_READ_META = 'dashboardOpenId';

export type DashboardReads = {
  openId: string;
  read: DashboardRead;
  enqueue: ReturnType<typeof makeReadQueue>;
  generation: number;
  /** The dashboard's id as the API returned it: with it, each read is sent marked as this dashboard's. */
  dashboardId?: string;
  /** The key, in the dashboard's `panels`, of the panel whose card reads. */
  panel?: string;
  /** Auto refresh's tick as the reading card last saw it on screen. */
  tick?: number;
  /** The reading card's own reads: a variable picker's reads have none and follow no tick. */
  card?: CardReads;
  /** While auto refresh is on, the reads cards have started since its last tick, by query hash: the
   * next tick waits for them ({@link makeCardReads}). */
  ticked?: Set<string>;
};

/** The request as sent: marked with the dashboard and the reading card's panel. The
 * mark stays out of the query key, so identical requests still share one read, which carries the
 * first reader's mark: with no panel if that reader was a variable picker. */
function marked(scope: DashboardReads, request: TelemetryQueryRequest): TelemetryQueryRequest {
  if (!scope.dashboardId) {
    return request;
  }
  return {
    ...request,
    dashboard: scope.panel
      ? { id: scope.dashboardId, panel: scope.panel }
      : { id: scope.dashboardId },
  };
}

/** The unchecked names a read warns of. A marked read doesn't wait for name lookups, so the server
 * lists a name not answered yet as `pending`; the dashboard's names were checked when
 * it was saved, so `pending` alone is no reason to warn. Any other reason means a lookup failed: then
 * the list is kept whole, as for a read sent without a mark. */
function warnedNames(scope: DashboardReads, names: NamesUnchecked | null | undefined) {
  const pending = !!names?.names.length && names.names.every(({ reason }) => reason === 'pending');
  return scope.dashboardId && pending ? undefined : names;
}

class QueryValidationError extends Error {
  constructor(
    message: string,
    readonly boundDocument?: Record<string, unknown> | null
  ) {
    super(message);
  }
}

/** A valid query that could not run; the server still returns the document it bound. */
class QueryRunError extends Error {
  constructor(
    readonly boundDocument?: Record<string, unknown> | null,
    /** Set when the dashboard read budget stopped the read: which limit, and its message. */
    readonly budgetStop?: TelemetryQueryBudgetStop
  ) {
    super(budgetStop?.message ?? 'Could not run this query.');
  }
}

/** Why an answer without a result failed: the validator's first error, or a query that could not run.
 * A read the dashboard read budget stopped says which limit and what to narrow. */
export function readFailure(response: TelemetryQueryResponse) {
  const invalid = !response.ok && !response.error && response.errors?.[0];
  if (invalid) {
    return new QueryValidationError(invalid, response.boundDocument);
  }
  const stop = response.budgetStop;
  return new QueryRunError(
    response.boundDocument,
    stop?.code === 'telemetry_query_over_budget' ? stop : undefined
  );
}

/** The dashboard read budget's stop of a failed read, or undefined for any other failure:
 * reading it again gives the same answer until the window, the filter or the data change. */
export function overBudget(error: unknown): TelemetryQueryBudgetStop | undefined {
  return error instanceof QueryRunError ? error.budgetStop : undefined;
}

export function dashboardQueryErrorMessage(error: unknown) {
  const status = errorStatus(error);
  const reason = refusal(error);
  if (
    (status === 429 && reason?.code === 'telemetry_query_rate_limited') ||
    (status === 503 && reason?.code === 'telemetry_query_busy')
  ) {
    return reason.message;
  }
  if (status === 422) {
    return 'The server could not validate this query.';
  }
  if (status === 504) {
    return 'The query timed out.';
  }
  if (error instanceof QueryValidationError || error instanceof QueryRunError) {
    return error.message;
  }
  return 'Could not run this query.';
}

function readOptions(
  cache: QueryCache,
  scope: DashboardReads,
  request?: TelemetryQueryRequest | null,
  retried?: Retried,
  leadsTo?: LeadsTo
) {
  // A retried read stays the card's own until auto refresh moves it on; then it is shared again.
  const key = (at: number): QueryKey => [
    'dashboard-query',
    scope.openId,
    scope.generation,
    request,
    at,
    ...(retried && at <= retried.tick ? retried.key : []),
  ];
  const decision = request ? readTick(cache, scope, request, key, leadsTo) : undefined;
  return {
    decision,
    options: queryOptions({
      queryKey: key(decision?.at ?? 0),
      queryFn: request
        ? ({ signal, queryKey }) => {
            // A card's read holds auto refresh's next tick from the moment it starts, whatever
            // started it ({@link makeCardReads}).
            if (scope.card) {
              scope.ticked?.add(hashKey(queryKey));
            }
            return scope.enqueue(signal, async () => {
              // The request alone, as the browser saw it: not the wait for a place in the queue,
              // nor the pauses between busy answers.
              const { response, requestMs } = await scope.read(signal, async (options, api) => {
                const started = performance.now();
                try {
                  const answer = await api.queryTelemetry(marked(scope, request), options);
                  return {
                    ...answer,
                    data: { response: answer.data, requestMs: performance.now() - started },
                  };
                } catch (error) {
                  throw timed(error, performance.now() - started);
                }
              });
              if (!response.ok || response.error || !response.result) {
                throw timed(readFailure(response), requestMs);
              }
              return {
                result: response.result,
                namesUnchecked: warnedNames(scope, response.namesUnchecked),
                evalTime: response.evalTime,
                boundDocument: response.boundDocument,
                /** Where each query read from, and the rows ClickHouse read. */
                plan: response.plan,
                /** How long the request took, as the browser saw it: its last try's, when retried. */
                requestMs,
                /** The wider step Struct read a time series at, past the buckets a dashboard draws
                 *: the result's buckets are this wide, not the document's step. */
                stepWidened: response.stepWidened,
              };
            });
          }
        : skipToken,
      retry: false,
      staleTime: Infinity,
      gcTime: 30_000,
      // A card keeps its failure until Refresh, a new window or new choices: a failed read has no
      // data, so React Query would otherwise run it again when the network or the tab comes back,
      // or when another card asking for the same request first comes into view.
      refetchOnWindowFocus: false,
      refetchOnReconnect: false,
      retryOnMount: false,
    }),
  };
}

const failuresDropped = new WeakSet<QueryCache>();

/** Drops a failed dashboard read as soon as no card shows it, once per query cache. A failure a
 * card still shows is kept for any card that asks for the same request (`retryOnMount` is off);
 * one that no card shows must not be kept, or its request would not be read again when a card
 * comes back to it: after a window or variable change and back, or when its section opens again. */
function useUnshownFailuresDropped() {
  const cache = useQueryClient().getQueryCache();
  useEffect(() => {
    if (failuresDropped.has(cache)) {
      return;
    }
    failuresDropped.add(cache);
    cache.subscribe((event) => {
      if (
        event.type === 'observerRemoved' &&
        event.query.queryKey[0] === 'dashboard-query' &&
        event.query.state.status === 'error' &&
        event.query.getObserversCount() === 0
      ) {
        cache.remove(event.query);
      }
    });
  }, [cache]);
}

/** Where a read read from, as its answer's plan says: each query's source, why it
 * read raw rows, and when it read a rollup, from when the rollups it read hold that query's data. */
export type PlanEntry = {
  query: string;
  source: string;
  reason?: string | null;
  rollupsFrom?: string | null;
};

export function planEntries(plan: unknown): PlanEntry[] {
  const queries = plan && typeof plan === 'object' ? (plan as { queries?: unknown }).queries : [];
  return Array.isArray(queries)
    ? queries.filter(
        (entry): entry is PlanEntry =>
          !!entry &&
          typeof (entry as PlanEntry).query === 'string' &&
          typeof (entry as PlanEntry).source === 'string'
      )
    : [];
}

/** What a read read from, as its span says it: `rollup` when every query plan
 * names a rollup, though a rollup plan may still read raw rows for the partial buckets at its edges;
 * `raw` when one names raw rows, the span's `raw` and `mixed` alike; nothing when it lists none. */
export function readSource(plan: unknown) {
  const entries = planEntries(plan);
  if (!entries.length) {
    return undefined;
  }
  return entries.some(({ source }) => source === 'raw') ? 'raw' : 'rollup';
}

/** Whether rollups hold a read's queries over the `seconds` before the read's time, as its answer says
 *: every plan entry names a rollup, and the rollups it read hold its query from
 * (`rollupsFrom`) that window's start or earlier. A read of that window then reads raw rows only for
 * the partial buckets at its edges and, at its end, the time this read read raw there; anything
 * else, an answer without `rollupsFrom` included, says no. */
export function rollupsHold(
  answer: { plan?: unknown; evalTime?: string | null } | undefined,
  seconds: number
) {
  const at = epochMicros(answer?.evalTime ?? '');
  const entries = planEntries(answer?.plan);
  if (at === undefined || !entries.length) {
    return false;
  }
  const start = at - BigInt(seconds) * 1_000_000n;
  return entries.every(({ source, rollupsFrom }) => {
    const held =
      source !== 'raw' && typeof rollupsFrom === 'string' ? epochMicros(rollupsFrom) : undefined;
    return held !== undefined && held <= start;
  });
}

/** How long a failed read's last try took, by its error: the request alone, as the browser saw it. */
const failedAfter = new WeakMap<object, number>();

function timed<T>(error: T, ms: number): T {
  if (error && typeof error === 'object') {
    failedAfter.set(error, ms);
  }
  return error;
}

export function failedAfterMs(error: unknown) {
  return error && typeof error === 'object' ? failedAfter.get(error) : undefined;
}

/** Whether auto refresh reruns a read on a tick: its last answer came from rollups,
 * or its last try took less than {@link SLOW_READ_MS} whatever it read. A failure has no source: it
 * is tried again when it failed that fast, unless the dashboard read budget stopped it
 * ({@link overBudget}), which answers the same, however fast, until the window, the filter or the
 * data change. A read still running is left to finish. */
export function rerunsOnTick({ status, data, error }: QueryState<unknown, unknown>) {
  if (status === 'pending') {
    return false;
  }
  if (status === 'error') {
    return !overBudget(error) && (failedAfterMs(error) ?? 0) < SLOW_READ_MS;
  }
  const { plan, requestMs = 0 } = data as { plan?: unknown; requestMs?: number };
  return readSource(plan) === 'rollup' || requestMs < SLOW_READ_MS;
}

/**
 * What one card reads, for auto refresh and for its mark.
 *
 * - `ticks` holds a record per request the card reads, by generation and request, so Refresh or
 *   a new window or choice starts a new record: `at`, the tick the read's key carries, and `seen`,
 *   the last tick the card decided the read for. The card's tick follows auto refresh only while
 *   the card is on screen. A request met for the first time takes the newest read of it in the
 *   cache (a twin card's, or one this card left), else the card's tick and a new read. Each tick
 *   the card sees, it decides each read once (`seen` becomes that tick): the read moves to it
 *   (`at` becomes that tick, a new key, a new read) when {@link rerunsOnTick}, and otherwise keeps
 *   its key, and so its answer. A read whose answer led the card to a read still running (a
 *   picked trace's selection, while its trace is read) keeps its key too: moving it would replace
 *   that answer, close the read it led to and cancel it.
 * - `ticked`, one per open, holds every read a card starts while auto refresh is on: the read
 *   adds itself when it starts, whatever started it (the card's first view or its section
 *   opening, a tick, a read a tick led to such as the trace a reread selection picks, a new
 *   window or choice, Refresh, Try again, the card's return to view), and stays through the
 *   pauses after busy answers, being the same read. It also holds the reads running when auto
 *   refresh was turned on. A tick runs only when none of them is still running or queued, and
 *   then empties it. A read that starts between that check and the tick's render (a trace whose
 *   selection had just answered) is covered by the rule above: its selection keeps its key. A
 *   card that takes a read another card started adds nothing, as that card added it. A variable
 *   picker's reads are left out: their keys hold no tick, so a tick never moves them.
 * - `shown` holds, by reading hook, the queries the hook observes, which the mark sums up.
 *
 * Rendering never changes these. A render decides each read from them and from the cache
 * ({@link readTick}), and the reading hook records the decision in a layout effect, once React has
 * committed that render. A render React repeats (StrictMode) decides the same twice from the same
 * records; a render React throws away records nothing, so no key moves and no read is counted for a
 * render nobody saw. After each commit of the card, `prune` drops the records of requests no hook
 * observes any more; a card off screen still observes what it holds, so its records stay, and a
 * slow read that ticks leave alone keeps the record that keeps its answer.
 */
export function makeCardReads() {
  const ticks = new Map<string, { at: number; seen: number }>();
  const shown = new Map<string, Array<{ hash: string; id: string }>>();
  const listeners = new Set<() => void>();
  return {
    ticks,
    show(hook: string, reads: Array<{ hash: string; id: string }> | undefined) {
      if (reads?.length) {
        shown.set(hook, reads);
      } else if (!shown.delete(hook)) {
        return;
      }
      listeners.forEach((listener) => listener());
    },
    hashes: () => [...new Set([...shown.values()].flat().map(({ hash }) => hash))],
    prune() {
      const observed = new Set([...shown.values()].flat().map(({ id }) => id));
      for (const id of ticks.keys()) {
        if (!observed.has(id)) {
          ticks.delete(id);
        }
      }
    },
    subscribe(listener: () => void) {
      listeners.add(listener);
      return () => void listeners.delete(listener);
    },
  };
}

export type CardReads = ReturnType<typeof makeCardReads>;

/** A card's decision for one read on its current tick: the record to keep once the render commits,
 * whose `at` the read's key carries. */
type TickDecision = { id: string; at: number; seen: number };

/** The request a read's answer leads its card to read next, if any: a picked trace's trace. */
export type LeadsTo = (answer: unknown) => TelemetryQueryRequest | undefined;

/** Whether a read of exactly this request is running or queued, at any tick or retry. */
function reading(cache: QueryCache, scope: DashboardReads, request: TelemetryQueryRequest) {
  const requestHash = hashKey([request]);
  return cache
    .findAll({ queryKey: ['dashboard-query', scope.openId, scope.generation] })
    .some(
      (query) => query.state.fetchStatus !== 'idle' && hashKey([query.queryKey[3]]) === requestHash
    );
}

/** Decides, without changing anything, the tick a card's read of `request` is keyed at
 * ({@link makeCardReads} says how). */
function readTick(
  cache: QueryCache,
  scope: DashboardReads,
  request: TelemetryQueryRequest,
  key: (at: number) => QueryKey,
  leadsTo?: LeadsTo
): TickDecision | undefined {
  const { card, tick = 0 } = scope;
  if (!card) {
    return undefined;
  }
  const id = hashKey([scope.generation, request]);
  const kept = card.ticks.get(id);
  let at = kept?.at;
  if (at === undefined) {
    const requestHash = hashKey([request]);
    const ats = cache
      .findAll({
        queryKey: ['dashboard-query', scope.openId, scope.generation],
        predicate: (query) =>
          query.queryKey.length === 5 && hashKey([query.queryKey[3]]) === requestHash,
      })
      .map((query) => query.queryKey[4] as number)
      .filter((taken) => taken <= tick);
    at = ats.length ? Math.max(...ats) : tick;
  }
  let seen = kept?.seen ?? at;
  if (seen < tick) {
    seen = tick;
    const last = cache.get(hashKey(key(at)));
    const next = last?.state.data === undefined ? undefined : leadsTo?.(last.state.data);
    if (!last || (rerunsOnTick(last.state) && !(next && reading(cache, scope, next)))) {
      at = tick;
    }
  }
  return { id, at, seen };
}

/** A card's retried reads: their own key, and the tick the card was on when it retried them. */
type Retried = { key: readonly [string, string, number]; tick: number };

type CardRecord = ReturnType<typeof readOptions>;

/** Records this hook's tick decisions once the render commits, and tells the card which queries the
 * hook observes ({@link makeCardReads}). `reads` are the hook's reads of a request, not its empty
 * places. */
function useCardRecords(scope: DashboardReads, reads: CardRecord[]) {
  const hook = useId();
  const { card } = scope;
  useLayoutEffect(() => {
    for (const { decision } of reads) {
      if (card && decision) {
        card.ticks.set(decision.id, { at: decision.at, seen: decision.seen });
      }
    }
  });
  // Query hashes and record ids are JSON, which never holds a raw tab or line break.
  const observed = reads
    .map(({ options: { queryKey } }) => `${hashKey(queryKey)}\t${hashKey(queryKey.slice(2, 4))}`)
    .join('\n');
  useEffect(
    () =>
      card?.show(
        hook,
        observed
          ? observed.split('\n').map((line) => {
              const [hash, id] = line.split('\t');
              return { hash, id };
            })
          : undefined
      ),
    [card, hook, observed]
  );
  useEffect(() => () => card?.show(hook, undefined), [card, hook]);
}

/** Drops, after each commit of a card, the records of requests none of its hooks observes any more. */
export function useCardReadsPruned(card: CardReads) {
  useEffect(() => card.prune());
}

export function useDashboardRead(scope: DashboardReads, request?: TelemetryQueryRequest | null) {
  useUnshownFailuresDropped();
  const read = readOptions(useQueryClient().getQueryCache(), scope, request);
  useCardRecords(scope, request ? [read] : []);
  return useQuery(read.options);
}

/** How far back a metric picker's label read looks: as far as every picker read before pickers read by week. */
const LABEL_READ_MS = 7 * 24 * 60 * 60 * 1000;

/**
 * A metric label's most common values over the last 7 days, from the metric label read
 * (`POST /api/telemetry/metric-labels` with the label as `valuesOf`): the hourly metric rollup's whole hours, most
 * points first. Where a variable picker lists a metric label's options. It waits in the dashboard's
 * queue like every read, and is not marked: the query route alone takes a mark, and this read keeps the catalog's own
 * limits. As a dashboard read, it is read once and kept while shown; a failure is read again when the picker next
 * opens (`retryOnMount`).
 */
export function useDashboardMetricLabels(
  scope: DashboardReads,
  metric: string | undefined,
  label: string
) {
  return useQuery({
    queryKey: ['dashboard-metric-labels', scope.openId, metric, label],
    queryFn:
      metric === undefined
        ? skipToken
        : ({ signal }) =>
            scope.enqueue(signal, () => {
              const now = Date.now();
              const range = {
                start: new Date(now - LABEL_READ_MS).toISOString(),
                end: new Date(now).toISOString(),
              };
              return scope.read(signal, (options, api) =>
                api.readMetricLabels({ metric, valuesOf: label, ...range }, options)
              );
            }),
    retry: false,
    staleTime: Infinity,
    gcTime: 30_000,
    refetchOnWindowFocus: false,
    refetchOnReconnect: false,
  });
}

export function useDashboardReads(scope: DashboardReads, requests: TelemetryQueryRequest[]) {
  useUnshownFailuresDropped();
  const cache = useQueryClient().getQueryCache();
  const reads = requests.map((request) => readOptions(cache, scope, request));
  useCardRecords(scope, reads);
  return useQueries({ queries: reads.map(({ options }) => options) });
}

export function useDashboardPanelScope(scope: DashboardReads) {
  const panelId = useId();
  const [attempts, setAttempts] = useState<
    Record<string, { requestKey: string; attempt: number; tick: number }>
  >({});
  return {
    ...scope,
    retryFor: (group: string, requests: Array<TelemetryQueryRequest | null | undefined>) => {
      const requestKey = hashKey([scope.generation, requests]);
      const current = attempts[group];
      const attempt = current?.requestKey === requestKey ? current.attempt : 0;
      const retried: Retried | undefined = attempt
        ? { key: [panelId, group, attempt], tick: current.tick }
        : undefined;
      return {
        retried,
        retry: () =>
          setAttempts((previous) => ({
            ...previous,
            [group]: {
              requestKey,
              attempt: (previous[group]?.attempt ?? 0) + 1,
              tick: scope.tick ?? 0,
            },
          })),
      };
    },
  };
}

export type DashboardPanelScope = ReturnType<typeof useDashboardPanelScope>;

export function useDashboardPanelRead(
  scope: DashboardPanelScope,
  request: TelemetryQueryRequest,
  leadsTo?: LeadsTo
) {
  useUnshownFailuresDropped();
  const { retried, retry } = scope.retryFor('read', [request]);
  const read = readOptions(useQueryClient().getQueryCache(), scope, request, retried, leadsTo);
  useCardRecords(scope, [read]);
  return { read: useQuery(read.options), retry };
}

export function useDashboardPanelReads(
  scope: DashboardPanelScope,
  group: string,
  requests: Array<TelemetryQueryRequest | null | undefined>
) {
  useUnshownFailuresDropped();
  const cache = useQueryClient().getQueryCache();
  const { retried, retry } = scope.retryFor(group, requests);
  const planned = requests.map((request) => readOptions(cache, scope, request, retried));
  useCardRecords(
    scope,
    planned.filter((_, index) => requests[index])
  );
  const reads = useQueries({
    queries: planned.map(({ options }, index) =>
      requests[index] ? options : { ...options, queryKey: [...options.queryKey, index] }
    ),
  });
  return { reads, retry };
}

/** A query a card's panels observe, with the request it reads. */
export type CardRead = {
  hash: string;
  request: TelemetryQueryRequest;
  state: QueryState<unknown, unknown>;
};

/** The reads a card's panels observe, each once, in the order they asked: what its mark sums up. */
export function useCardReads(card: CardReads) {
  const cache = useQueryClient().getQueryCache();
  const subscribe = useCallback(
    (onChange: () => void) => {
      const stopCache = cache.subscribe(onChange);
      const stopCard = card.subscribe(onChange);
      return () => {
        stopCache();
        stopCard();
      };
    },
    [cache, card]
  );
  const last = useRef<CardRead[]>([]);
  return useSyncExternalStore(subscribe, () => {
    const reads = card.hashes().flatMap((hash) => {
      const query = cache.get(hash);
      return query
        ? [{ hash, request: query.queryKey[3] as TelemetryQueryRequest, state: query.state }]
        : [];
    });
    if (
      reads.length !== last.current.length ||
      reads.some(
        (read, index) =>
          read.hash !== last.current[index].hash || read.state !== last.current[index].state
      )
    ) {
      last.current = reads;
    }
    return last.current;
  });
}

/** The document the server ran for a request (variables bound), `failed` when its read failed without one, or nothing while it loads. */
export type BoundDocument = Record<string, unknown> | 'failed' | undefined;

/** The documents the server ran for these requests, each once a read of it answered. */
export function useBoundDocuments(
  scope: DashboardReads,
  requests: Array<TelemetryQueryRequest | null | undefined>
) {
  const cache = useQueryClient().getQueryCache();
  const subscribe = useCallback((onChange: () => void) => cache.subscribe(onChange), [cache]);
  // One kept answer per set of inputs. Until this render's effects run, React still checks the
  // previous render's snapshot on each cache change, such as a panel adding a Refresh's reads
  // while it renders; with one shared answer, the two snapshots replace each other's arrays and
  // the card is updated from inside the panel's render.
  const inputs = hashKey([scope.openId, scope.generation, requests]);
  const last = useMemo(() => ({ inputs, current: [] as BoundDocument[] }), [inputs]);
  return useSyncExternalStore(subscribe, () => {
    const bound = requests.map((request) => {
      if (!request) {
        return undefined;
      }
      const requestHash = hashKey([request]);
      const matching = cache.findAll({
        queryKey: ['dashboard-query', scope.openId, scope.generation],
        predicate: (query) => hashKey([query.queryKey[3]]) === requestHash,
      });
      const answered = matching
        .filter((query) => query.state.data !== undefined)
        .sort((a, b) => b.state.dataUpdatedAt - a.state.dataUpdatedAt)
        .map(
          (query) => (query.state.data as { boundDocument?: Record<string, unknown> }).boundDocument
        );
      if (answered.length > 0) {
        return answered.find(Boolean) ?? answered[0];
      }
      const failed = matching
        .filter((query) => query.state.status === 'error')
        .sort((a, b) => b.state.errorUpdatedAt - a.state.errorUpdatedAt)
        .map(({ state: { error } }) =>
          error instanceof QueryRunError || error instanceof QueryValidationError
            ? error.boundDocument
            : undefined
        );
      if (failed.length === 0) {
        return undefined;
      }
      return failed.find(Boolean) ?? 'failed';
    });
    if (
      bound.length !== last.current.length ||
      bound.some((document, index) => document !== last.current[index])
    ) {
      last.current = bound;
    }
    return last.current;
  });
}
