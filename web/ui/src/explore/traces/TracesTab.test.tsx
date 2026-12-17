import { QueryClient, QueryClientProvider } from '@tanstack/react-query';
import { act, cleanup, fireEvent, render, screen, waitFor, within } from '@testing-library/react';
import { beforeEach, expect, it, vi } from 'vitest';
import {
  type ApiAnswer,
  type ChartPlot,
  HttpError,
  HttpHeaders,
  logger,
  queryAnswer,
  queryTelemetry,
  type TelemetryQueryAnswer as TelemetryQueryResponse,
  WithExplore,
} from '../test/source';
import {
  DEFAULT_TRACES_MODE,
  parseExploreDocument,
  printDocument,
  spanLogsDocument,
  starterLogs,
  starterTraces,
  traceDocument,
  type ExploreDocument,
} from '../../telemetry/explore-document';
import { ExplorePage } from '../ExplorePage';
import { traceCountDocument } from './traces-documents';

const traceEvents = vi.fn<(name: string, properties: Record<string, unknown>) => void>();
beforeEach(() => {
  vi.spyOn(logger, 'trackEvent').mockImplementation(traceEvents);
});
const Plot = (({ spec }: { spec: { description: string } }) => (
  <div role="img" aria-label={spec.description} />
)) as unknown as ChartPlot;

const sdkQuery = vi.mocked(queryTelemetry);
const evalTime = '2026-11-28T11:00:00.654321Z';
const runWindow = { start: '2026-11-28T10:00:00.654322Z', end: '2026-11-28T11:00:00.654322Z' };
/** The run's window as the companion reads take it: its length in microseconds too. */
const countWindow = { ...runWindow, span: 3_600_000_000n };

function ok(result: Record<string, unknown>): ApiAnswer<TelemetryQueryResponse> {
  return {
    data: { ok: true, errors: [], result, evalTime },
    status: 200,
    statusText: 'OK',
    headers: {},
  };
}

const checkout = {
  traceId: 'trace-1',
  start: '2026-11-28T10:30:00.000000Z',
  duration: 240.5,
  rootName: 'POST /checkout',
  rootService: 'edge',
  hasRoot: true,
  spans: 3,
  errors: 1,
  services: ['checkout', 'edge'],
};
const cart = {
  traceId: 'trace-2',
  start: '2026-11-28T10:20:00.000000Z',
  duration: 12,
  rootName: 'GET /cart',
  rootService: 'cart',
  hasRoot: false,
  spans: 1,
  errors: 0,
  services: ['cart'],
};
const matchingSpan = {
  id: 'row-b',
  fields: {
    timestamp: '2026-11-28T10:30:00.100000Z',
    'service.name': 'checkout',
    'span.name': 'charge',
    kind: 'internal',
    status: 'error',
    duration: 30,
    trace_id: 'trace-1',
    span_id: 'span-b',
  },
};
const traceSpans = [
  {
    id: 'span-a',
    parent: '',
    start: '2026-11-28T10:30:00.000000Z',
    name: 'POST /checkout',
    service: 'edge',
    duration: 240.5,
    status: 'ok',
  },
  {
    id: 'span-b',
    parent: 'span-a',
    start: '2026-11-28T10:30:00.100000Z',
    name: 'charge',
    service: 'checkout',
    duration: 30,
    status: 'error',
  },
  {
    id: 'span-c',
    parent: 'span-a',
    start: '2026-11-28T10:30:00.010000Z',
    name: 'auth',
    service: 'edge',
    duration: 5,
    status: 'ok',
  },
];
const storedSpan = {
  Timestamp: '2026-11-28T10:30:00.100000Z',
  SpanId: 'span-b',
  SpanAttributes: { 'payment.provider': 'stripe', 'http.status_code': '502' },
  ResourceAttributes: { 'service.name': 'checkout' },
  'Events.Timestamp': ['2026-11-28T10:30:00.120000Z'],
  'Events.Name': ['retry'],
  'Events.Attributes': [{ attempt: '2' }],
};
const logRow = (n: number) => ({
  id: `log-${n}`,
  fields: {
    timestamp: `2026-11-28T10:30:00.1${String(n).padStart(5, '0')}Z`,
    severity_text: 'WARN',
    body: `charge retry ${n}`,
  },
});

type Answers = Partial<
  Record<string, (document: ExploreDocument) => Record<string, unknown> | Error>
>;

/** A refused read: HTTP 429 with a Retry-After delay in seconds. */
function refused(seconds: number) {
  const config = { headers: new HttpHeaders() };
  return new HttpError('HTTP failure', undefined, config, undefined, {
    status: 429,
    statusText: '',
    headers: { 'retry-after': String(seconds) },
    data: { detail: { code: 'rate_limited', message: 'Query budget used' } },
    config,
  });
}

/** Answers each read by its result type and, for raw reads, by its signal and select. */
function answer(overrides: Answers = {}) {
  sdkQuery.mockImplementation(({ document }) => {
    const query = (document.queries as Array<Record<string, unknown>> | undefined)?.[0];
    const kind =
      document.result === 'raw'
        ? `raw:${String(query?.signal)}:${Array.isArray(query?.select) && query.select[0] === '*' ? 'full' : 'rows'}`
        : String(document.result);
    const override = overrides[kind];
    if (override) {
      const value = override(document);
      return value instanceof Error ? Promise.reject(value) : Promise.resolve(ok(value));
    }
    const defaults: Record<string, Record<string, unknown>> = {
      trace_summary: { traces: [checkout, cart] },
      fields: {
        fields: {},
        matched: 2,
        top: { 'service.name': [{ value: 'checkout', count: 1, share: 0.5 }] },
      },
      distribution: {
        buckets: [
          { lower: 8, upper: 16, count: 1 },
          { lower: 128, upper: 256, count: 1 },
        ],
      },
      'raw:traces:rows': { rows: [matchingSpan] },
      trace: { spans: traceSpans, truncated: false },
      'raw:traces:full': { rows: [{ id: 'span-b', fields: storedSpan }] },
      'raw:logs:rows': { rows: [logRow(1), logRow(2)] },
      time_series: {
        points: [{ bucket: '2026-11-28T10:30:00Z', group: '', value: 2, values: { spans: 2 } }],
      },
    };
    return Promise.resolve(ok(defaults[kind] ?? {}));
  });
}

function documents(result: string, signal?: string): ExploreDocument[] {
  return sdkQuery.mock.calls
    .map(([request]) => request.document)
    .filter(
      (document) =>
        document.result === result &&
        (signal === undefined ||
          (document.queries as Array<{ signal?: string }>)[0]?.signal === signal)
    );
}

/** The `explore.trace_read_started` and `explore.trace_read_outcome` events sent so far. */
const traceReadEvents = () =>
  traceEvents.mock.calls.filter(([name]) => name.startsWith('explore.trace_read_'));

function expectTraceReads(expected: Array<[readType: string, outcome: string]>) {
  const starts = traceEvents.mock.calls.filter(([name]) => name === 'explore.trace_read_started');
  const outcomes = traceEvents.mock.calls.filter(([name]) => name === 'explore.trace_read_outcome');
  expect(starts).toHaveLength(expected.length);
  expect(outcomes).toHaveLength(expected.length);
  expect(
    starts.map(([, start]) => [
      start?.readType,
      outcomes.find(([, end]) => end?.readId === start?.readId)?.[1]?.outcome,
    ])
  ).toEqual(expected);
}

function mount(document: ExploreDocument = starterTraces(), client = new QueryClient()) {
  return render(
    <QueryClientProvider client={client}>
      <WithExplore Plot={Plot}>
        <ExplorePage initial={{ text: printDocument(document) }} />
      </WithExplore>
    </QueryClientProvider>
  );
}

function run() {
  fireEvent.click(screen.getByRole('button', { name: 'Run query' }));
}

/** Turns the open tab's StructQL switch on or off. */
function structql(on = true) {
  const open = screen
    .getAllByRole('button', { name: 'StructQL' })
    .find((button) => button.closest('[hidden]') === null);
  if (open && (open.getAttribute('aria-pressed') === 'true') !== on) {
    fireEvent.click(open);
  }
}

function draft(): ExploreDocument | null {
  structql();
  const text = screen.getByRole<HTMLTextAreaElement>('textbox', {
    name: 'StructQL document (JSON)',
  }).value;
  structql(false);
  return parseExploreDocument(text);
}

beforeEach(() => {
  sdkQuery.mockReset();
  traceEvents.mockClear();
  answer();
});

const filtered = (): ExploreDocument => ({
  ...starterTraces(),
  queries: [{ ...starterTraces().queries[0], filter: "status = 'error'" }],
});

/** Opens a listed row's trace beside the list, and returns the panel. */
async function openRow(name = 'POST /checkout, edge') {
  fireEvent.click(await screen.findByRole('button', { name }));
  return screen.findByRole('complementary', { name: 'Trace' });
}

it('opens the Traces tab in Traces mode and lists one trace_summary read as trace rows', async () => {
  expect(DEFAULT_TRACES_MODE).toBe('traces');
  mount();
  expect(screen.getByRole('button', { name: 'Traces' })).toHaveAttribute('aria-pressed', 'true');
  const table = await screen.findByRole('table', { name: 'Traces' });
  const [, first, second] = within(table).getAllByRole('row');
  expect(first).toHaveTextContent('Nov 28 10:30:00.000Z');
  expect(first).toHaveTextContent('POST /checkout');
  expect(first).toHaveTextContent('edge');
  expect(first).toHaveTextContent('240.5 ms');
  expect(first).toHaveTextContent('checkout, edge');
  expect(second).toHaveTextContent('GET /cart');
  expect(second).toHaveTextContent('root not in range');
  await waitFor(() => expect(sdkQuery).toHaveBeenCalledTimes(4));
  expect(documents('trace_summary')).toEqual([starterTraces()]);
  expect(documents('time_series')).toEqual([traceCountDocument(undefined, countWindow, true)]);
  expectTraceReads([['list', 'success']]);
});

it('pages Traces mode by nextCursor and replaces the rows only once the page answers', async () => {
  let page = 0;
  answer({
    trace_summary: () =>
      ++page === 1 ? { traces: [checkout], truncated: true, nextCursor: 'c1' } : { traces: [cart] },
  });
  mount();
  expect(await screen.findByText('POST /checkout')).toBeVisible();
  fireEvent.click(screen.getByRole('button', { name: 'Next page' }));
  expect(await screen.findByText('GET /cart')).toBeVisible();
  const [, next] = documents('trace_summary');
  expect(next).toEqual({
    ...starterTraces(),
    queries: [{ ...starterTraces().queries[0], cursor: 'c1' }],
  });
  expect(screen.queryByText('POST /checkout')).not.toBeInTheDocument();
  expectTraceReads([
    ['list', 'success'],
    ['next_page', 'success'],
  ]);
});

it('reports an API error on a continued read without replacing the current page', async () => {
  sdkQuery.mockResolvedValueOnce(ok({ traces: [checkout], nextCursor: 'c1' }));
  mount();
  expect(await screen.findByText('POST /checkout')).toBeVisible();
  await waitFor(() => expect(documents('distribution')).toHaveLength(1));
  const rejected = ok({});
  rejected.data.error = 'The page could not run.';
  sdkQuery.mockResolvedValueOnce(rejected);
  fireEvent.click(screen.getByRole('button', { name: 'Next page' }));
  expect(await screen.findByText('The page could not run.')).toBeVisible();
  expect(screen.getByText('POST /checkout')).toBeVisible();
  expectTraceReads([
    ['list', 'success'],
    ['next_page', 'failure'],
  ]);
});

it('reads an opened trace’s matching spans once while the run stands, and again after a new run', async () => {
  mount(filtered());
  const panel = await openRow();
  expect(await within(panel).findByText('1 span matches')).toBeVisible();
  expect(documents('raw', 'traces')).toEqual([
    {
      version: 'struct-condition/1',
      kind: 'query',
      result: 'raw',
      range: runWindow,
      queries: [
        {
          name: 'spans',
          signal: 'traces',
          filter: "trace_id = 'trace-1' AND (status = 'error')",
          select: [
            'timestamp',
            'service.name',
            'span.name',
            'kind',
            'status',
            'duration',
            'trace_id',
            'span_id',
          ],
          order: [{ by: 'timestamp', direction: 'asc' }],
          limit: 100,
        },
      ],
    },
  ]);
  fireEvent.click(within(panel).getByRole('button', { name: 'Close' }));
  expect(screen.queryByRole('complementary', { name: 'Trace' })).not.toBeInTheDocument();
  const again = await openRow();
  expect(await within(again).findByText('1 span matches')).toBeVisible();
  expect(documents('raw', 'traces')).toHaveLength(1);
  expectTraceReads([
    ['list', 'success'],
    ['expansion', 'success'],
  ]);
  run();
  await waitFor(() =>
    expect(screen.queryByRole('complementary', { name: 'Trace' })).not.toBeInTheDocument()
  );
  await openRow();
  await waitFor(() => expect(documents('raw', 'traces')).toHaveLength(2));
});

it('preserves the submitted derived fields and filter when reading an opened trace’s matching spans', async () => {
  const starter = starterTraces();
  const derived = [
    {
      name: '#route',
      signal: 'traces',
      kind: 'extract',
      field: 'span.name',
      pattern: '^[A-Z]+ (/[a-z]+)',
    },
  ];
  mount({
    ...starter,
    derived,
    queries: [{ ...starter.queries[0], filter: "#route = '/pay' AND status = 'error'" }],
  });
  const panel = await openRow();
  expect(await within(panel).findByText('1 span matches')).toBeVisible();
  expect(documents('raw', 'traces')).toEqual([
    expect.objectContaining({
      derived,
      range: runWindow,
      queries: [
        expect.objectContaining({
          filter: "trace_id = 'trace-1' AND (#route = '/pay' AND status = 'error')",
        }),
      ],
    }),
  ]);
});

it('marks a picked matching span in the open trace without another read', async () => {
  mount(filtered());
  const panel = await openRow();
  const matches = await within(panel).findByRole('region', { name: 'Matching spans' });
  await within(panel).findByRole('group', { name: 'Trace waterfall' });
  // Marking a span redraws the trace around it, so each look finds the graph again.
  const charge = () =>
    within(within(panel).getByRole('group', { name: 'Trace waterfall' })).getByRole('button', {
      name: /^charge,/,
    });
  expect(charge()).not.toHaveAttribute('aria-current');
  const reads = sdkQuery.mock.calls.length;
  const match = within(matches).getByRole('button', { name: 'charge, checkout, 30 ms, error' });
  fireEvent.click(match);
  expect(match).toHaveAttribute('aria-pressed', 'true');
  expect(charge()).toHaveAttribute('aria-current', 'true');
  expect(sdkQuery.mock.calls.length).toBe(reads);
});

it('counts distinct traces over time in Traces mode, and spans in Spans mode', async () => {
  mount(filtered());
  await waitFor(() => expect(documents('time_series')).toHaveLength(1));
  const [traces] = documents('time_series');
  expect(traces).toEqual(traceCountDocument("status = 'error'", countWindow, true));
  expect(traces.queries).toEqual([
    {
      name: 'spans',
      signal: 'traces',
      filter: "status = 'error'",
      aggregation: 'count_distinct(trace_id)',
    },
  ]);
  const chart = await screen.findByRole('group', { name: 'Traces over time' });
  expect(
    within(chart).getByRole('img', {
      name: /^Traces per .+\. Drag across it to select a time range\.$/,
    })
  ).toBeVisible();
  fireEvent.click(screen.getByRole('button', { name: 'Spans' }));
  await waitFor(() => expect(documents('time_series')).toHaveLength(2));
  expect(documents('time_series')[1].queries).toEqual([
    { name: 'spans', signal: 'traces', filter: "status = 'error'", aggregation: 'count()' },
  ]);
  expect(await screen.findByRole('group', { name: 'Spans over time' })).toBeVisible();
});

it('shows a refused count with its delay over the list, and reads it again only from its retry', async () => {
  let refuse = true;
  answer({
    time_series: () =>
      refuse
        ? ((refuse = false), refused(1))
        : {
            points: [{ bucket: '2026-11-28T10:30:00Z', group: '', value: 2, values: { spans: 2 } }],
          },
  });
  mount();
  const chart = await screen.findByRole('group', { name: 'Traces over time' });
  expect(await within(chart).findByRole('alert')).toHaveTextContent(
    "The trace count couldn't load."
  );
  expect(within(chart).getByRole('button', { name: /Try again in \d+ s/ })).toBeDisabled();
  expect(await screen.findByRole('table', { name: 'Traces' })).toBeVisible();
  expect(documents('time_series')).toHaveLength(1);
  fireEvent.click(
    await within(chart).findByRole('button', { name: 'Try again' }, { timeout: 3000 })
  );
  expect(
    await within(chart).findByRole('img', { name: /^Traces per .+\. Drag across it/ })
  ).toBeVisible();
  expect(documents('time_series')).toHaveLength(2);
});

it('holds the trace panel’s read while a refused companion’s delay runs, then reads it once', async () => {
  let refuse = true;
  answer({ time_series: () => (refuse ? ((refuse = false), refused(2)) : { points: [] }) });
  mount();
  const chart = await screen.findByRole('group', { name: 'Traces over time' });
  expect(await within(chart).findByRole('alert')).toHaveTextContent(
    "The trace count couldn't load."
  );
  const panel = await openRow();
  expect(await within(panel).findByText(/^Reading the trace in \d+ s…$/)).toBeVisible();
  expect(documents('trace')).toHaveLength(0);
  expect(
    await within(panel).findByRole('group', { name: 'Trace waterfall' }, { timeout: 4000 })
  ).toBeVisible();
  expect(documents('trace')).toHaveLength(1);
  // The refused count waits for its own Try again even once the hold has passed.
  expect(documents('time_series')).toHaveLength(1);
});

it('holds the page on a refused matching-spans read: another trace’s read and Try again wait', async () => {
  let refuse = true;
  answer({
    'raw:traces:rows': () => (refuse ? ((refuse = false), refused(2)) : { rows: [matchingSpan] }),
  });
  mount(filtered());
  const first = await openRow();
  expect(
    await within(first).findByText("This trace's matching spans couldn't load.")
  ).toBeVisible();
  await waitFor(() => expect(documents('trace')).toHaveLength(1));
  const second = await openRow('GET /cart, cart');
  expect(await within(second).findByText(/^Reading the trace in \d+ s…$/)).toBeVisible();
  expect(within(second).getByText(/^Reading the matching spans in \d+ s…$/)).toBeVisible();
  expect(documents('trace')).toHaveLength(1);
  expect(
    await within(second).findByRole('group', { name: 'Trace waterfall' }, { timeout: 4000 })
  ).toBeVisible();
  expect(documents('trace')).toHaveLength(2);
  expect(await within(second).findByText('1 span matches')).toBeVisible();
  expect(documents('raw', 'traces')).toHaveLength(2);
});

it('lists spans in Spans mode and opens a span’s trace beside the list with the span marked', async () => {
  mount(starterTraces(undefined, 'spans'));
  const table = await screen.findByRole('table', { name: 'Spans' });
  const [, row] = within(table).getAllByRole('row');
  for (const text of ['Nov 28 10:30:00.100Z', 'checkout', 'charge', 'internal', 'error', '30 ms']) {
    expect(row).toHaveTextContent(text);
  }
  const panel = await openRow('charge, checkout');
  const waterfall = await within(panel).findByRole('group', { name: 'Trace waterfall' });
  expect(within(waterfall).getByRole('button', { name: /^charge,/ })).toHaveAttribute(
    'aria-current',
    'true'
  );
  expect(documents('trace')).toEqual([
    traceDocument('trace-1', matchingSpan.fields.timestamp, new Date()),
  ]);
  expect(within(table).getByRole('button', { name: 'charge, checkout' })).toHaveAttribute(
    'aria-pressed',
    'true'
  );
  // A span's trace reads no matching spans: the rows read is the only raw read of spans.
  expect(documents('raw', 'traces')).toHaveLength(1);
});

it('switches between Traces and Spans as a direct pick that runs, keeping its window, filter and limit', async () => {
  const edited = {
    ...starterTraces({ last: '4h' }),
    queries: [{ name: 'spans', signal: 'traces', filter: "status = 'error'", limit: 25 }],
  };
  mount(edited);
  await waitFor(() => expect(documents('trace_summary')).toHaveLength(1));
  fireEvent.click(screen.getByRole('button', { name: 'Spans' }));
  expect(screen.getByRole('button', { name: 'Spans' })).toHaveAttribute('aria-pressed', 'true');
  expect(draft()).toEqual({
    ...starterTraces({ last: '4h' }, 'spans'),
    queries: [
      { ...starterTraces(undefined, 'spans').queries[0], filter: "status = 'error'", limit: 25 },
    ],
  });
  await waitFor(() => expect(documents('raw', 'traces')).toHaveLength(1));
  expect(documents('trace_summary')).toHaveLength(1);
  fireEvent.click(screen.getByRole('button', { name: 'Traces' }));
  expect(draft()).toEqual(edited);
  await waitFor(() => expect(documents('trace_summary')).toHaveLength(2));
  expect(documents('raw', 'traces')).toHaveLength(1);
});

it('counts traces in Traces-mode facets and the duration histogram, which only reads', async () => {
  mount();
  await waitFor(() => expect(sdkQuery).toHaveBeenCalledTimes(4));
  const [fields] = documents('fields');
  const [distribution] = documents('distribution');
  expect(fields).toMatchObject({ count: 'traces', range: runWindow });
  expect(distribution).toMatchObject({
    count: 'traces',
    field: 'duration',
    scale: 'log',
    range: runWindow,
  });
  expect(await screen.findByText('traces matched')).toBeVisible();
  const histogram = await screen.findByRole('group', { name: 'Trace duration' });
  const bars = within(histogram).getAllByRole('button');
  expect(bars[0]).toHaveAccessibleName('8 ms to under 16 ms: 1 trace');
  expect(bars[0]).toHaveAttribute('aria-disabled', 'true');
  fireEvent.click(bars[0], { detail: 0 });
  expect(sdkQuery).toHaveBeenCalledTimes(4);
  fireEvent.click(screen.getByRole('button', { name: 'Spans' }));
  await waitFor(() => expect(documents('fields')).toHaveLength(2));
  expect(documents('fields')[1]).not.toHaveProperty('count');
  await waitFor(() => expect(documents('distribution')).toHaveLength(2));
  expect(documents('distribution')[1]).toHaveProperty('scale', 'log');
  expect(documents('distribution')[1]).not.toHaveProperty('count');
});

it('keeps the duration footer in place without a stale caption after blur', async () => {
  mount();
  const histogram = await screen.findByRole('group', { name: 'Trace duration' });
  const bar = await within(histogram).findByRole('button', {
    name: '8 ms to under 16 ms: 1 trace',
  });
  const footer = histogram.lastElementChild;
  expect(footer).toBeEmptyDOMElement();

  fireEvent.focus(bar);
  const caption = within(histogram).getByText('8 ms to under 16 ms · 1');
  expect(footer).toContainElement(caption);
  expect(caption).toHaveAttribute('aria-hidden', 'true');

  fireEvent.blur(bar, { relatedTarget: screen.getByRole('button', { name: 'Spans' }) });
  expect(caption).not.toBeInTheDocument();
  expect(histogram.lastElementChild).toBe(footer);
  expect(footer).toBeEmptyDOMElement();
  expect(sdkQuery).toHaveBeenCalledTimes(4);
});

async function openTrace() {
  mount();
  await waitFor(() => expect(documents('distribution')).toHaveLength(1));
  const panel = await openRow();
  return within(panel).findByRole('group', { name: 'Trace waterfall' });
}

it('opens a listed trace with one trace read over the hour either side of its start', async () => {
  const waterfall = await openTrace();
  expect(within(waterfall).getAllByRole('button')).toHaveLength(3);
  expect(documents('trace')).toEqual([traceDocument('trace-1', checkout.start, new Date())]);
});

it('reads a selected span’s attributes, events and logs once each while its trace stays open', async () => {
  const waterfall = await openTrace();
  const [, charge, auth] = within(waterfall).getAllByRole('button');
  fireEvent.keyDown(charge, { key: 'ArrowDown' });
  expect(documents('raw', 'logs')).toHaveLength(0);
  expectTraceReads([['list', 'success']]);
  fireEvent.click(charge);
  const details = await screen.findByRole('region', { name: 'Span details' });
  expect(await within(details).findByText('stripe')).toBeVisible();
  const traceRange = documents('trace')[0].range;
  await waitFor(() => expect(documents('raw', 'logs')).toHaveLength(1));
  const [full] = sdkQuery.mock.calls
    .map(([request]) => request.document)
    .filter(
      (document) => (document.queries as Array<{ name?: string }> | undefined)?.[0]?.name === 'span'
    );
  expect(full).toEqual({
    version: 'struct-condition/1',
    kind: 'query',
    result: 'raw',
    range: { start: '2026-11-28T10:29:59.100Z', end: '2026-11-28T10:30:01.100Z' },
    queries: [
      {
        name: 'span',
        signal: 'traces',
        filter: "trace_id = 'trace-1' AND span_id = 'span-b'",
        select: ['*'],
        limit: 1,
      },
    ],
  });
  expect(documents('raw', 'logs')[0]).toEqual(
    spanLogsDocument('trace-1', 'span-b', traceRange as never)
  );
  expect(documents('raw', 'logs')[0]).toMatchObject({
    queries: [{ order: [{ by: 'timestamp', direction: 'asc' }], limit: 100 }],
  });
  fireEvent.mouseDown(within(details).getByRole('tab', { name: 'Events' }));
  fireEvent.click(within(details).getByRole('tab', { name: 'Events' }));
  expect(await screen.findByText('retry')).toBeVisible();
  fireEvent.mouseDown(within(details).getByRole('tab', { name: 'Logs' }));
  fireEvent.click(within(details).getByRole('tab', { name: 'Logs' }));
  expect(await screen.findByText('charge retry 1')).toBeVisible();
  fireEvent.click(auth);
  await waitFor(() => expect(documents('raw', 'logs')).toHaveLength(2));
  fireEvent.click(charge);
  expect(await screen.findByText('charge retry 1')).toBeVisible();
  expect(documents('raw', 'logs')).toHaveLength(2);
  expect(documents('trace')).toHaveLength(1);
  expectTraceReads([
    ['list', 'success'],
    ['span_detail', 'success'],
    ['span_detail', 'success'],
    ['span_detail', 'success'],
    ['span_detail', 'success'],
  ]);
});

it('prepares a logs draft for a span with more than 100 logs without running it', async () => {
  answer({
    'raw:logs:rows': () => ({ rows: [logRow(1)], truncated: true, nextCursor: 'more' }),
  });
  const waterfall = await openTrace();
  fireEvent.click(within(waterfall).getAllByRole('button')[1]);
  const details = await screen.findByRole('region', { name: 'Span details' });
  fireEvent.mouseDown(within(details).getByRole('tab', { name: 'Logs' }));
  fireEvent.click(within(details).getByRole('tab', { name: 'Logs' }));
  const prepareLogs = await within(details).findByRole('button', { name: 'Logs in this span' });
  const before = sdkQuery.mock.calls.length;
  fireEvent.click(prepareLogs);
  expect(
    within(screen.getByRole('tablist', { name: 'Explore' })).getByRole('tab', { name: 'Logs' })
  ).toHaveAttribute('aria-selected', 'true');
  expect(sdkQuery.mock.calls.length).toBe(before);
  structql();
  expect(
    parseExploreDocument(
      screen.getByRole<HTMLTextAreaElement>('textbox', { name: 'StructQL document (JSON)' }).value
    )
  ).toEqual(spanLogsDocument('trace-1', 'span-b', documents('trace')[0].range as never));
});

it('leaves the draft unchanged when the pressed mode is chosen again', async () => {
  const edited = {
    ...starterTraces(undefined, 'spans'),
    queries: [
      {
        ...starterTraces(undefined, 'spans').queries[0],
        select: ['span.name'],
        order: [{ by: 'timestamp', direction: 'asc' }],
      },
    ],
  };
  mount(edited as ExploreDocument);
  await waitFor(() => expect(documents('distribution')).toHaveLength(1));
  const before = sdkQuery.mock.calls.length;
  fireEvent.click(screen.getByRole('button', { name: 'Spans' }));
  expect(draft()).toEqual(edited);
  expect(sdkQuery.mock.calls.length).toBe(before);
});

const spanReads = (kind: 'full' | 'logs', spanId: string) =>
  sdkQuery.mock.calls
    .map(([request]) => request.document)
    .filter((document) => {
      const query = (
        document.queries as Array<{ name?: string; signal?: string; filter?: string }> | undefined
      )?.[0];
      return (
        (kind === 'full' ? query?.name === 'span' : query?.signal === 'logs') &&
        String(query?.filter).includes(`'${spanId}'`)
      );
    });

it('keeps a refused span read refused on reselection and reads it again only from its retry; another span waits out the delay', async () => {
  const refusedOnce = { full: true, logs: true };
  answer({
    'raw:traces:full': () =>
      refusedOnce.full
        ? ((refusedOnce.full = false), refused(1))
        : { rows: [{ id: 'span-b', fields: storedSpan }] },
    'raw:logs:rows': () =>
      refusedOnce.logs ? ((refusedOnce.logs = false), refused(1)) : { rows: [logRow(1)] },
  });
  const waterfall = await openTrace();
  const [, charge, auth] = within(waterfall).getAllByRole('button');
  fireEvent.click(charge);
  const details = await screen.findByRole('region', { name: 'Span details' });
  expect(await within(details).findByRole('button', { name: /Try Again/ })).toBeVisible();
  await waitFor(() => expect(spanReads('logs', 'span-b')).toHaveLength(1));
  // Another span's reads wait out the refusal's delay, then start once.
  fireEvent.click(auth);
  await waitFor(() => expect(spanReads('logs', 'span-c')).toHaveLength(1), { timeout: 3000 });
  expect(spanReads('full', 'span-c')).toHaveLength(1);
  fireEvent.click(charge);
  const again = await screen.findByRole('region', { name: 'Span details' });
  await within(again).findByRole('button', { name: /Try Again/ });
  expect(spanReads('full', 'span-b')).toHaveLength(1);
  expect(spanReads('logs', 'span-b')).toHaveLength(1);
  const retryFull = await within(again).findByRole(
    'button',
    { name: 'Try Again' },
    { timeout: 3000 }
  );
  fireEvent.click(retryFull);
  expect(await within(again).findByText('stripe')).toBeVisible();
  expect(spanReads('full', 'span-b')).toHaveLength(2);
  fireEvent.mouseDown(within(again).getByRole('tab', { name: 'Logs' }));
  fireEvent.click(within(again).getByRole('tab', { name: 'Logs' }));
  fireEvent.click(await within(again).findByRole('button', { name: 'Try Again' }));
  expect(await within(again).findByText('charge retry 1')).toBeVisible();
  expect(spanReads('logs', 'span-b')).toHaveLength(2);
  expectTraceReads([
    ['list', 'success'],
    ['span_detail', 'failure'],
    ['span_detail', 'failure'],
    ['span_detail', 'success'],
    ['span_detail', 'success'],
    ['span_detail', 'success'],
    ['span_detail', 'success'],
  ]);
});

it('keeps refused matching spans refused on close and reopen until their retry', async () => {
  let refuse = true;
  answer({
    'raw:traces:rows': () => (refuse ? ((refuse = false), refused(1)) : { rows: [matchingSpan] }),
  });
  mount(filtered());
  const panel = await openRow();
  expect(
    await within(panel).findByText("This trace's matching spans couldn't load.")
  ).toBeVisible();
  fireEvent.click(within(panel).getByRole('button', { name: 'Close' }));
  const again = await openRow();
  expect(
    await within(again).findByText("This trace's matching spans couldn't load.")
  ).toBeVisible();
  expect(documents('raw', 'traces')).toHaveLength(1);
  fireEvent.click(
    await within(again).findByRole('button', { name: 'Try again' }, { timeout: 3000 })
  );
  expect(await within(again).findByText('1 span matches')).toBeVisible();
  expect(documents('raw', 'traces')).toHaveLength(1 + 1);
  expectTraceReads([
    ['list', 'success'],
    ['expansion', 'failure'],
    ['expansion', 'success'],
  ]);
});

it('reports a closed trace’s pending matching spans as cancelled without counting a late response', async () => {
  let resolve!: (response: ApiAnswer<TelemetryQueryResponse>) => void;
  const pending = new Promise<ApiAnswer<TelemetryQueryResponse>>((accept) => {
    resolve = accept;
  });
  mount(filtered());
  await waitFor(() => expect(documents('distribution')).toHaveLength(1));
  const base = queryAnswer();
  if (!base) {
    throw new Error('answer() sets the mock');
  }
  sdkQuery.mockImplementation((request, ...rest) =>
    request.document.result === 'raw' &&
    String((request.document.queries as Array<{ filter?: string }>)[0]?.filter).startsWith(
      "trace_id = 'trace-1'"
    )
      ? pending
      : base(request, ...rest)
  );
  const panel = await openRow();
  await waitFor(() => expect(documents('raw', 'traces')).toHaveLength(1));
  expect(traceReadEvents()).toHaveLength(3);
  fireEvent.click(within(panel).getByRole('button', { name: 'Close' }));
  expectTraceReads([
    ['list', 'success'],
    ['expansion', 'cancelled'],
  ]);
  await act(async () => {
    resolve(ok({ rows: [matchingSpan] }));
    await pending;
  });
  expect(traceReadEvents()).toHaveLength(4);
});

it('drops an old page’s cached spans once the next page answers, and every scope on unmount', async () => {
  let release: (() => void) | undefined;
  let page = 0;
  sdkQuery.mockReset();
  answer();
  const base = queryAnswer();
  if (!base) {
    throw new Error('answer() sets the mock');
  }
  sdkQuery.mockImplementation((request, ...rest) => {
    if (request.document.result === 'trace_summary') {
      page += 1;
      if (page === 1) {
        return Promise.resolve(ok({ traces: [checkout], truncated: true, nextCursor: 'c1' }));
      }
      return new Promise((resolve) => {
        release = () => resolve(ok({ traces: [cart] }));
      });
    }
    return base(request, ...rest);
  });
  const client = new QueryClient();
  const cached = () =>
    client
      .getQueryCache()
      .findAll()
      .filter(({ queryKey }) =>
        ['explore-trace-matches', 'explore-span-detail'].includes(String(queryKey[0]))
      );
  const view = mount(filtered(), client);
  const panel = await openRow();
  expect(await within(panel).findByText('1 span matches')).toBeVisible();
  expect(cached()).toHaveLength(1);
  fireEvent.click(screen.getByRole('button', { name: 'Next page' }));
  await waitFor(() => expect(release).toBeDefined());
  expect(screen.getByRole('button', { name: 'POST /checkout, edge' })).toBeVisible();
  expect(cached()).toHaveLength(1);
  release?.();
  expect(await screen.findByRole('button', { name: 'GET /cart, cart' })).toBeVisible();
  await waitFor(() => expect(cached()).toHaveLength(0));
  expect(screen.queryByRole('complementary', { name: 'Trace' })).not.toBeInTheDocument();
  await openRow('GET /cart, cart');
  await waitFor(() => expect(cached()).toHaveLength(1));
  view.unmount();
  expect(cached()).toHaveLength(0);
});

it('opens one trace at a time beside the list, and its row again or Close closes it', async () => {
  mount();
  const first = await openRow();
  await within(first).findByRole('group', { name: 'Trace waterfall' });
  const row = (name: string) => screen.getByRole('button', { name });
  expect(row('POST /checkout, edge')).toHaveAttribute('aria-pressed', 'true');
  await openRow('GET /cart, cart');
  await waitFor(() => expect(documents('trace')).toHaveLength(2));
  expect(documents('trace')[1]).toMatchObject({ traceId: 'trace-2' });
  expect(row('POST /checkout, edge')).toHaveAttribute('aria-pressed', 'false');
  expect(row('GET /cart, cart')).toHaveAttribute('aria-pressed', 'true');
  fireEvent.click(row('GET /cart, cart'));
  expect(screen.queryByRole('complementary', { name: 'Trace' })).not.toBeInTheDocument();
  const again = await openRow();
  fireEvent.click(within(again).getByRole('button', { name: 'Close' }));
  expect(screen.queryByRole('complementary', { name: 'Trace' })).not.toBeInTheDocument();
});

it('says when a span attribute, resource attribute or event attribute was cut, without another read', async () => {
  const cut = (content: string, length: number) => ({
    content,
    truncated: true,
    original_length: length,
  });
  answer({
    'raw:traces:full': () => ({
      rows: [
        {
          id: 'span-b',
          fields: {
            ...storedSpan,
            SpanAttributes: { prompt: cut('Summarize the', 100_000) },
            ResourceAttributes: { 'service.name': 'checkout', note: cut('long', 250_000) },
            'Events.Name': [cut('retry', 110_000)],
            'Events.Attributes': [{ payload: cut('{"a"', 120_000) }],
          },
        },
      ],
    }),
  });
  const waterfall = await openTrace();
  fireEvent.click(within(waterfall).getAllByRole('button')[1]);
  const details = await screen.findByRole('region', { name: 'Span details' });
  const spanAttributes = await within(details).findByRole('region', { name: 'Span attributes' });
  expect(spanAttributes).toHaveTextContent('Summarize the');
  expect(spanAttributes).toHaveTextContent('Showing the first 13 of 100,000 characters.');
  expect(within(details).getByRole('region', { name: 'Resource attributes' })).toHaveTextContent(
    'Showing the first 4 of 250,000 characters.'
  );
  fireEvent.mouseDown(within(details).getByRole('tab', { name: 'Events' }));
  fireEvent.click(within(details).getByRole('tab', { name: 'Events' }));
  expect(
    await within(details).findByText('Showing the first 5 of 110,000 characters.')
  ).toBeVisible();
  expect(
    await within(details).findByRole('region', { name: 'retry attributes' })
  ).toHaveTextContent('Showing the first 4 of 120,000 characters.');
  expect(spanReads('full', 'span-b')).toHaveLength(1);
});

it.each([
  { glyph: 'x', count: 600, visible: 500 },
  { glyph: '🚀', count: 300, visible: 250 },
])(
  'previews a $count-character span log until Show all is chosen, without another read',
  async ({ glyph, count, visible }) => {
    const long = glyph.repeat(count);
    const preview = `${glyph.repeat(visible)}…`;
    answer({
      'raw:logs:rows': () => ({
        rows: [{ ...logRow(1), fields: { ...logRow(1).fields, body: long } }],
      }),
    });
    const waterfall = await openTrace();
    fireEvent.click(within(waterfall).getAllByRole('button')[1]);
    const details = await screen.findByRole('region', { name: 'Span details' });
    fireEvent.mouseDown(within(details).getByRole('tab', { name: 'Logs' }));
    fireEvent.click(within(details).getByRole('tab', { name: 'Logs' }));
    const logs = await within(details).findByRole('list', { name: 'Span logs' });
    expect(logs).toHaveTextContent(preview);
    expect(logs).not.toHaveTextContent(glyph.repeat(visible + 1));
    fireEvent.click(within(logs).getByRole('button', { name: `Show all ${count} characters` }));
    expect(logs).toHaveTextContent(long);
    fireEvent.click(within(logs).getByRole('button', { name: 'Show less' }));
    expect(logs).toHaveTextContent(preview);
    expect(logs).not.toHaveTextContent(glyph.repeat(visible + 1));
    expect(spanReads('logs', 'span-b')).toHaveLength(1);
  }
);

it('shows the missing span and empty logs without offering retry for successful empty reads', async () => {
  answer({ 'raw:traces:full': () => ({ rows: [] }), 'raw:logs:rows': () => ({ rows: [] }) });
  const waterfall = await openTrace();
  fireEvent.click(within(waterfall).getAllByRole('button')[1]);
  const details = await screen.findByRole('region', { name: 'Span details' });
  expect(
    await within(details).findByText('This span wasn’t found within a second of its start.')
  ).toBeVisible();
  expect(within(details).queryByRole('button', { name: /Try Again/ })).not.toBeInTheDocument();
  fireEvent.mouseDown(within(details).getByRole('tab', { name: 'Logs' }));
  fireEvent.click(within(details).getByRole('tab', { name: 'Logs' }));
  expect(
    await within(details).findByText('No logs of this span in the trace’s window.')
  ).toBeVisible();
  expect(within(details).queryByRole('button', { name: /Try Again/ })).not.toBeInTheDocument();
});

const cartSpan = {
  id: 'row-c',
  fields: {
    timestamp: '2026-11-28T10:20:00.000000Z',
    'service.name': 'cart',
    'span.name': 'GET /cart',
    kind: 'server',
    status: 'ok',
    duration: 12,
    trace_id: 'trace-2',
    span_id: 'span-x',
  },
};
const kindFacets = () => ({
  fields: {},
  matched: 2,
  top: { kind: [{ value: 'server', count: 2, share: 1 }] },
});
/** The run's list reads in Spans mode (a full span read is a raw traces read too). */
const listReads = () =>
  documents('raw', 'traces').filter(
    (document) => (document.queries as Array<{ name?: string }>)[0]?.name === 'spans'
  );

/** Waits until the run's rows and its three companions have answered. */
async function settled() {
  await waitFor(() => expect(documents('distribution')).toHaveLength(1));
  await waitFor(() => expect(documents('fields')).toHaveLength(1));
  await waitFor(() => expect(documents('time_series')).toHaveLength(1));
}

/**
 * While the page is held: Run query is off, and Enter, a duration pick and a facet pick change
 * the draft without running it.
 */
async function tryReadsWhileHeld() {
  const runButton = screen.getByRole('button', { name: 'Run query' });
  expect(runButton).toBeDisabled();
  const filterBox = screen.getByRole('textbox', { name: 'Filter' });
  fireEvent.keyDown(filterBox, { key: 'Enter' });
  fireEvent.click(screen.getByRole('button', { name: '8 ms to under 16 ms: 1 span' }));
  expect(filterBox).toHaveValue('duration >= 8 AND duration < 16');
  fireEvent.click(screen.getByRole('button', { name: 'Facets' }));
  const sheet = await screen.findByRole('dialog', { name: 'Facets' });
  fireEvent.click(within(sheet).getByRole('button', { name: 'kind server: 2' }));
  expect(filterBox).toHaveValue("duration >= 8 AND duration < 16 AND kind = 'server'");
  // The pick closes the sheet. happy-dom runs no CSS animation: end its slide out as a browser would.
  fireEvent.animationEnd(sheet, { animationName: getComputedStyle(sheet).animationName });
  await waitFor(() =>
    expect(screen.queryByRole('dialog', { name: 'Facets' })).not.toBeInTheDocument()
  );
}

/** No new run and no companion read since the first: a pick during a hold waits for Run query. */
function expectNoRunSince() {
  expect(listReads()).toHaveLength(1);
  expect(documents('fields')).toHaveLength(1);
  expect(documents('distribution')).toHaveLength(1);
  expect(documents('time_series')).toHaveLength(1);
}

/** A delay long enough that no check below outlasts it; the tests move the clock past it. */
const HOLD = 30;

/**
 * Moves the page's clock past the hold (only `Date` is faked: the countdown's timers stay real),
 * which the countdown sees at its next tick, within a second.
 */
function passHold() {
  vi.setSystemTime(Date.now() + HOLD * 1000);
}

it('holds every read on a refused trace read: picks wait for Run, another span’s trace reads once after the delay, the refused one only from its retry', async () => {
  let refuse = true;
  answer({
    'raw:traces:rows': () => ({ rows: [matchingSpan, cartSpan] }),
    fields: kindFacets,
    trace: () =>
      refuse ? ((refuse = false), refused(HOLD)) : { spans: traceSpans, truncated: false },
  });
  vi.useFakeTimers({ toFake: ['Date'], shouldAdvanceTime: true });
  try {
    mount(starterTraces(undefined, 'spans'));
    await settled();
    const first = await openRow('charge, checkout');
    expect(await within(first).findByRole('alert')).toHaveTextContent('Query budget used');
    const second = await openRow('GET /cart, cart');
    expect(await within(second).findByText(/^Reading the trace in \d+ s…$/)).toBeVisible();
    await tryReadsWhileHeld();
    expect(documents('trace')).toHaveLength(1);
    passHold();
    expect(
      await screen.findByRole('group', { name: 'Trace waterfall' }, { timeout: 3000 })
    ).toBeVisible();
    expect(documents('trace')).toHaveLength(2);
    expect(documents('trace')[1]).toMatchObject({ traceId: 'trace-2' });
    expectNoRunSince();
    // The refused read stays refused until its own Try Again.
    const again = await openRow('charge, checkout');
    expect(within(again).getByRole('alert')).toHaveTextContent('Query budget used');
    await new Promise((resolve) => setTimeout(resolve, 50));
    expect(documents('trace')).toHaveLength(2);
    fireEvent.click(within(again).getByRole('button', { name: 'Try Again' }));
    expect(await within(again).findByRole('group', { name: 'Trace waterfall' })).toBeVisible();
    expect(documents('trace')).toHaveLength(3);
  } finally {
    vi.useRealTimers();
  }
});

it('starts no read in a hidden Traces tab: a trace due after the delay reads once its tab shows again', async () => {
  let refuse = true;
  answer({ time_series: () => (refuse ? ((refuse = false), refused(HOLD)) : { points: [] }) });
  vi.useFakeTimers({ toFake: ['Date'], shouldAdvanceTime: true });
  try {
    mount();
    const chart = await screen.findByRole('group', { name: 'Traces over time' });
    expect(await within(chart).findByRole('alert')).toHaveTextContent(
      "The trace count couldn't load."
    );
    const panel = await openRow();
    expect(await within(panel).findByText(/^Reading the trace in \d+ s…$/)).toBeVisible();
    // The delay passes while another tab is open: its Run query comes back, the hidden trace waits.
    const tabs = screen.getByRole('tablist', { name: 'Explore' });
    fireEvent.click(within(tabs).getByRole('tab', { name: 'Logs' }));
    expect(screen.queryByRole('complementary', { name: 'Trace', hidden: true })).toBeNull();
    expect(screen.getByRole('button', { name: 'Run query' })).toBeDisabled();
    passHold();
    await waitFor(() => expect(screen.getByRole('button', { name: 'Run query' })).toBeEnabled(), {
      timeout: 2000,
    });
    await new Promise((resolve) => setTimeout(resolve, 100));
    expect(documents('trace')).toHaveLength(0);
    fireEvent.click(within(tabs).getByRole('tab', { name: 'Traces' }));
    const back = await screen.findByRole('complementary', { name: 'Trace' });
    expect(
      await within(back).findByRole('group', { name: 'Trace waterfall' }, { timeout: 2000 })
    ).toBeVisible();
    expect(documents('trace')).toHaveLength(1);
    // The refused count still waits for its own Try again.
    expect(documents('time_series')).toHaveLength(1);
  } finally {
    vi.useRealTimers();
  }
});

it.each([
  { read: 'full' as const, refusing: 'raw:traces:full' },
  { read: 'logs' as const, refusing: 'raw:logs:rows' },
])(
  'holds every read on a refused span $read read: another span’s reads wait, start once after the delay, and the refused one waits for its retry',
  async ({ read, refusing }) => {
    let refuse = true;
    const answered: Record<string, () => Record<string, unknown>> = {
      'raw:traces:full': () => ({ rows: [{ id: 'span-b', fields: storedSpan }] }),
      'raw:logs:rows': () => ({ rows: [logRow(1)] }),
    };
    answer({
      fields: kindFacets,
      ...answered,
      [refusing]: () => (refuse ? ((refuse = false), refused(HOLD)) : answered[refusing]()),
    });
    vi.useFakeTimers({ toFake: ['Date'], shouldAdvanceTime: true });
    try {
      mount(starterTraces(undefined, 'spans'));
      await settled();
      const panel = await openRow('charge, checkout');
      const waterfall = await within(panel).findByRole('group', { name: 'Trace waterfall' });
      const [, charge, auth] = within(waterfall).getAllByRole('button');
      fireEvent.click(charge);
      await waitFor(() => expect(screen.getByRole('button', { name: 'Run query' })).toBeDisabled());
      expect(spanReads(read, 'span-b')).toHaveLength(1);
      fireEvent.click(auth);
      expect(await within(panel).findByText(/^Loading the span in \d+ s…$/)).toBeVisible();
      await tryReadsWhileHeld();
      expect(spanReads('full', 'span-c')).toHaveLength(0);
      expect(spanReads('logs', 'span-c')).toHaveLength(0);
      passHold();
      await waitFor(() => expect(spanReads('full', 'span-c')).toHaveLength(1), { timeout: 3000 });
      await waitFor(() => expect(spanReads('logs', 'span-c')).toHaveLength(1));
      expectNoRunSince();
      fireEvent.click(charge);
      const details = await within(panel).findByRole('region', { name: 'Span details' });
      if (read === 'logs') {
        fireEvent.mouseDown(within(details).getByRole('tab', { name: 'Logs' }));
        fireEvent.click(within(details).getByRole('tab', { name: 'Logs' }));
      }
      const retry = await within(details).findByRole('button', { name: 'Try Again' });
      expect(spanReads(read, 'span-b')).toHaveLength(1);
      fireEvent.click(retry);
      await waitFor(() => expect(spanReads(read, 'span-b')).toHaveLength(2));
    } finally {
      vi.useRealTimers();
    }
  }
);

it('gives a raw span row’s trace the selected span’s attributes, events and logs, as the panel does', async () => {
  const stored = {
    id: 'row-1',
    fields: {
      Timestamp: '2026-11-28T10:30:00.100000Z',
      TraceId: 'trace-1',
      SpanId: 'span-b',
      SpanName: 'charge',
    },
  };
  answer({
    'raw:traces:full': (document) =>
      (document.queries as Array<{ name?: string }>)[0]?.name === 'span'
        ? { rows: [{ id: 'span-b', fields: storedSpan }] }
        : { rows: [stored] },
    'raw:logs:rows': () => ({ rows: [logRow(1)], truncated: true, nextCursor: 'more' }),
  });
  const everything = starterTraces(undefined, 'spans');
  mount({ ...everything, queries: [{ ...everything.queries[0], select: ['*'] }] });
  fireEvent.click(await screen.findByRole('button', { name: 'Open row 1' }));
  const row = await screen.findByRole('complementary', { name: 'Row details' });
  const section = within(row).getByRole('region', { name: 'Span trace' });
  const waterfall = await within(section).findByRole('group', { name: 'Trace waterfall' });
  expect(within(waterfall).getByRole('button', { name: /^charge,/ })).toHaveAttribute(
    'aria-current',
    'true'
  );
  fireEvent.click(within(waterfall).getByRole('button', { name: /^charge,/ }));
  const details = await within(section).findByRole('region', { name: 'Span details' });
  expect(await within(details).findByText('stripe')).toBeVisible();
  fireEvent.mouseDown(within(details).getByRole('tab', { name: 'Events' }));
  fireEvent.click(within(details).getByRole('tab', { name: 'Events' }));
  expect(await within(details).findByText('retry')).toBeVisible();
  fireEvent.mouseDown(within(details).getByRole('tab', { name: 'Logs' }));
  fireEvent.click(within(details).getByRole('tab', { name: 'Logs' }));
  expect(await within(details).findByText('charge retry 1')).toBeVisible();
  expect(documents('raw', 'logs')[0]).toEqual(
    spanLogsDocument('trace-1', 'span-b', documents('trace')[0].range as never)
  );
  const before = sdkQuery.mock.calls.length;
  fireEvent.click(within(details).getByRole('button', { name: 'Logs in this span' }));
  expect(
    within(screen.getByRole('tablist', { name: 'Explore' })).getByRole('tab', { name: 'Logs' })
  ).toHaveAttribute('aria-selected', 'true');
  expect(sdkQuery.mock.calls.length).toBe(before);
});

it('says when a matching span started outside the trace’s read window, and reads the hour around it only on request', async () => {
  const late = {
    id: 'row-late',
    fields: {
      ...matchingSpan.fields,
      timestamp: '2026-11-28T12:40:00.000000Z',
      'span.name': 'refund',
      span_id: 'span-late',
    },
  };
  const lateSpan = {
    id: 'span-late',
    parent: '',
    start: '2026-11-28T12:40:00.000000Z',
    name: 'refund',
    service: 'checkout',
    duration: 30,
    status: 'error',
  };
  answer({
    'raw:traces:rows': () => ({ rows: [matchingSpan, late] }),
    trace: (document) =>
      Date.parse(String((document.range as { start: string }).start)) >
      Date.parse('2026-11-28T11:00:00Z')
        ? { spans: [lateSpan], truncated: false }
        : { spans: traceSpans, truncated: false },
  });
  mount(filtered());
  const panel = await openRow();
  await within(panel).findByRole('group', { name: 'Trace waterfall' });
  const matches = await within(panel).findByRole('region', { name: 'Matching spans' });
  const reads = sdkQuery.mock.calls.length;
  fireEvent.click(within(matches).getByRole('button', { name: 'refund, checkout, 30 ms, error' }));
  expect(
    within(panel).getByText(
      "This span started at Nov 28 12:40:00.000Z, outside the window this trace was read over (Nov 28 09:30:00.000Z to Nov 28 11:30:00.000Z), so it isn't drawn."
    )
  ).toBeVisible();
  expect(sdkQuery.mock.calls.length).toBe(reads);
  fireEvent.click(within(panel).getByRole('button', { name: 'Read the trace around this span' }));
  const around = await screen.findByRole('complementary', { name: 'Trace' });
  const waterfall = await within(around).findByRole('group', { name: 'Trace waterfall' });
  expect(within(waterfall).getByRole('button', { name: /^refund,/ })).toHaveAttribute(
    'aria-current',
    'true'
  );
  expect(documents('trace')).toEqual([
    traceDocument('trace-1', checkout.start, new Date()),
    traceDocument('trace-1', late.fields.timestamp, new Date()),
  ]);
  // The trace keeps its own start in the panel, and the matching spans aren't read again.
  expect(within(around).getByText(/^Nov 28 10:30:00\.000Z/)).toBeVisible();
  expect(documents('raw', 'traces')).toHaveLength(1);
  expect(
    within(around).queryByRole('button', { name: 'Read the trace around this span' })
  ).not.toBeInTheDocument();
});

/**
 * A window under 1024 px wide: nothing is laid out here, so the window decides where a trace opens
 * (over the page). Returns the restore.
 */
function narrowWindow() {
  const media = window.matchMedia;
  window.matchMedia = ((query: string) => ({
    matches: false,
    media: query,
    onchange: null,
    addEventListener: () => undefined,
    removeEventListener: () => undefined,
    addListener: () => undefined,
    removeListener: () => undefined,
    dispatchEvent: () => false,
  })) as typeof window.matchMedia;
  return () => {
    window.matchMedia = media;
  };
}

it('opens a trace over the page below 1024 px wide, and Escape gives focus back to its row', async () => {
  const restore = narrowWindow();
  try {
    mount();
    const opener = await screen.findByRole('button', { name: 'POST /checkout, edge' });
    opener.focus();
    fireEvent.click(opener);
    const sheet = await screen.findByRole('dialog', { name: 'Trace' });
    expect(screen.queryByRole('complementary', { name: 'Trace' })).not.toBeInTheDocument();
    expect(await within(sheet).findByRole('group', { name: 'Trace waterfall' })).toBeVisible();
    await waitFor(() => expect(sheet).toContainElement(document.activeElement as HTMLElement));
    fireEvent.keyDown(document.activeElement ?? sheet, { key: 'Escape' });
    await waitFor(() =>
      expect(screen.queryByRole('dialog', { name: 'Trace' })).not.toBeInTheDocument()
    );
    await waitFor(() =>
      expect(screen.getByRole('button', { name: 'POST /checkout, edge' })).toHaveFocus()
    );
  } finally {
    restore();
  }
});

it.each([
  { mode: 'traces' as const, row: 'POST /checkout, edge', cell: 'start', close: 'Escape' },
  { mode: 'traces' as const, row: 'POST /checkout, edge', cell: 'duration', close: 'Close' },
  { mode: 'spans' as const, row: 'charge, checkout', cell: 'start', close: 'Close' },
  { mode: 'spans' as const, row: 'charge, checkout', cell: 'duration', close: 'Escape' },
])(
  'gives focus back to a $mode row’s button when a press on its $cell opened the sheet and $close closes it',
  async ({ mode, row, cell, close }) => {
    const restore = narrowWindow();
    try {
      mount(starterTraces(undefined, mode));
      const button = await screen.findByRole('button', { name: row });
      // Focus is elsewhere when the row is pressed outside its button.
      screen.getByRole('textbox', { name: 'Filter' }).focus();
      // The Start or Duration cell, found by its column's heading.
      const table = button.closest('table');
      const heads = [...(table?.querySelectorAll('thead th') ?? [])].map((th) => th.textContent);
      const column = heads.indexOf(cell === 'start' ? 'Start' : 'Duration');
      expect(column).toBeGreaterThanOrEqual(0);
      const pressed = button.closest('tr')?.querySelectorAll('td')[column];
      expect(pressed).not.toContainElement(button);
      fireEvent.click(pressed as HTMLElement);
      const sheet = await screen.findByRole('dialog', { name: 'Trace' });
      await waitFor(() => expect(sheet).toContainElement(document.activeElement as HTMLElement));
      if (close === 'Escape') {
        fireEvent.keyDown(document.activeElement ?? sheet, { key: 'Escape' });
      } else {
        fireEvent.click(within(sheet).getByRole('button', { name: 'Close' }));
      }
      await waitFor(() =>
        expect(screen.queryByRole('dialog', { name: 'Trace' })).not.toBeInTheDocument()
      );
      await waitFor(() => expect(screen.getByRole('button', { name: row })).toHaveFocus());
    } finally {
      restore();
    }
  }
);

it('closes a trace’s sheet when Logs in this span opens the Logs tab, and Traces shows it again as it was', async () => {
  answer({
    'raw:logs:rows': () => ({ rows: [logRow(1)], truncated: true, nextCursor: 'more' }),
  });
  const restore = narrowWindow();
  try {
    mount();
    fireEvent.click(await screen.findByRole('button', { name: 'POST /checkout, edge' }));
    const sheet = await screen.findByRole('dialog', { name: 'Trace' });
    const waterfall = await within(sheet).findByRole('group', { name: 'Trace waterfall' });
    fireEvent.click(within(waterfall).getByRole('button', { name: /^charge,/ }));
    const details = await within(sheet).findByRole('region', { name: 'Span details' });
    fireEvent.mouseDown(within(details).getByRole('tab', { name: 'Logs' }));
    fireEvent.click(within(details).getByRole('tab', { name: 'Logs' }));
    const prepare = await within(details).findByRole('button', { name: 'Logs in this span' });
    const reads = sdkQuery.mock.calls.length;
    fireEvent.click(prepare);
    const tabs = screen.getByRole('tablist', { name: 'Explore' });
    expect(within(tabs).getByRole('tab', { name: 'Logs' })).toHaveAttribute(
      'aria-selected',
      'true'
    );
    // No sheet, overlay or focus trap is left over Logs: its prepared draft takes focus and keeps it.
    await waitFor(() =>
      expect(screen.queryByRole('dialog', { name: 'Trace', hidden: true })).toBeNull()
    );
    const filter = screen.getByRole('textbox', { name: 'Filter' });
    filter.focus();
    await new Promise((resolve) => setTimeout(resolve, 50));
    expect(filter).toHaveFocus();
    expect(sdkQuery.mock.calls.length).toBe(reads);
    // Traces again: the same trace over the page, its span selected on the same tab, no read.
    fireEvent.click(within(tabs).getByRole('tab', { name: 'Traces' }));
    const again = await screen.findByRole('dialog', { name: 'Trace' });
    expect(
      within(within(again).getByRole('group', { name: 'Trace waterfall' })).getByRole('button', {
        name: /^charge,/,
      })
    ).toHaveAttribute('aria-pressed', 'true');
    const shown = within(again).getByRole('region', { name: 'Span details' });
    expect(within(shown).getByRole('tab', { name: 'Logs' })).toHaveAttribute(
      'aria-selected',
      'true'
    );
    expect(sdkQuery.mock.calls.length).toBe(reads);
  } finally {
    restore();
  }
});

it('gives the Logs tab’s Escape to its open log while a trace stays open on the hidden Traces tab', async () => {
  const declined = {
    id: 'log-t',
    fields: {
      timestamp: '2026-11-28T10:30:00.110000Z',
      severity_text: 'ERROR',
      'service.name': 'checkout',
      body: 'charge declined',
    },
  };
  answer({ 'raw:logs:rows': () => ({ rows: [declined] }) });
  mount();
  const panel = await openRow();
  await within(panel).findByRole('group', { name: 'Trace waterfall' });
  const tabs = screen.getByRole('tablist', { name: 'Explore' });
  fireEvent.click(within(tabs).getByRole('tab', { name: 'Logs' }));
  expect(screen.queryByRole('complementary', { name: 'Trace', hidden: true })).toBeNull();
  run();
  fireEvent.click(await screen.findByRole('button', { name: /charge declined/ }));
  await screen.findByRole('complementary', { name: 'Log detail' });
  fireEvent.keyDown(document.body, { key: 'Escape' });
  expect(screen.queryByRole('complementary', { name: 'Log detail' })).not.toBeInTheDocument();
  fireEvent.click(within(tabs).getByRole('tab', { name: 'Traces' }));
  const again = await screen.findByRole('complementary', { name: 'Trace' });
  expect(await within(again).findByRole('group', { name: 'Trace waterfall' })).toBeVisible();
});

it('keeps an open trace’s picked span, graph, selected span and details tab as it moves over the page and back beside the list, without a read', async () => {
  let width = 900;
  const measured = vi
    .spyOn(HTMLElement.prototype, 'getBoundingClientRect')
    .mockImplementation(function (this: HTMLElement) {
      return this.dataset.slot === 'traces-results' ? new DOMRect(0, 0, width, 800) : new DOMRect();
    });
  // The results' own resize observers, which a narrower window or an opened sidebar calls.
  const observers: Array<(entries: Array<{ contentRect: { width: number } }>) => void> = [];
  vi.stubGlobal(
    'ResizeObserver',
    class {
      constructor(
        private readonly callback: (entries: Array<{ contentRect: { width: number } }>) => void
      ) {}
      observe(node: HTMLElement) {
        if (node.dataset.slot === 'traces-results') {
          observers.push(this.callback);
        }
      }
      unobserve = () => undefined;
      disconnect = () => undefined;
    }
  );
  const resize = (next: number) =>
    act(() => {
      width = next;
      for (const callback of observers) {
        callback([{ contentRect: { width: next } }]);
      }
    });
  /** The open trace, beside the list or over the page, with everything the reader chose in it. */
  const expectChoices = (trace: HTMLElement) => {
    expect(
      within(within(trace).getByRole('region', { name: 'Matching spans' })).getByRole('button', {
        name: 'charge, checkout, 30 ms, error',
      })
    ).toHaveAttribute('aria-pressed', 'true');
    expect(within(trace).getByRole('button', { name: 'Flame graph' })).toHaveAttribute(
      'aria-pressed',
      'true'
    );
    const flame = within(trace).getByRole('group', { name: 'Trace flame graph' });
    expect(within(flame).getByRole('button', { name: /^charge,/ })).toHaveAttribute(
      'aria-current',
      'true'
    );
    expect(within(flame).getByRole('button', { name: /^auth,/ })).toHaveAttribute(
      'aria-pressed',
      'true'
    );
    expect(within(trace).getByRole('button', { name: 'Critical path' })).toHaveAttribute(
      'aria-pressed',
      'false'
    );
    const details = within(trace).getByRole('region', { name: 'Span details' });
    expect(within(details).getByRole('tab', { name: 'Events' })).toHaveAttribute(
      'aria-selected',
      'true'
    );
  };
  try {
    mount(filtered());
    const panel = await openRow();
    const matches = await within(panel).findByRole('region', { name: 'Matching spans' });
    fireEvent.click(
      within(matches).getByRole('button', { name: 'charge, checkout, 30 ms, error' })
    );
    fireEvent.click(within(panel).getByRole('button', { name: 'Flame graph' }));
    fireEvent.click(within(panel).getByRole('button', { name: 'Critical path' }));
    const flame = within(panel).getByRole('group', { name: 'Trace flame graph' });
    fireEvent.click(within(flame).getByRole('button', { name: /^auth,/ }));
    const details = await within(panel).findByRole('region', { name: 'Span details' });
    fireEvent.mouseDown(within(details).getByRole('tab', { name: 'Events' }));
    fireEvent.click(within(details).getByRole('tab', { name: 'Events' }));
    expect(await within(details).findByText('retry')).toBeVisible();
    expectChoices(panel);
    const reads = sdkQuery.mock.calls.length;

    resize(700);
    const sheet = await screen.findByRole('dialog', { name: 'Trace' });
    expect(screen.queryByRole('complementary', { name: 'Trace' })).not.toBeInTheDocument();
    expectChoices(sheet);
    expect(await within(sheet).findByText('retry')).toBeVisible();

    resize(900);
    const beside = await screen.findByRole('complementary', { name: 'Trace' });
    await waitFor(() =>
      expect(screen.queryByRole('dialog', { name: 'Trace' })).not.toBeInTheDocument()
    );
    expectChoices(beside);
    expect(sdkQuery.mock.calls.length).toBe(reads);
  } finally {
    measured.mockRestore();
    vi.unstubAllGlobals();
  }
});

it.each([
  { width: 663, facets: 'sheet', trace: 'over' },
  { width: 664, facets: 'column', trace: 'over' },
  { width: 803, facets: 'column', trace: 'over' },
  { width: 804, facets: 'column', trace: 'beside' },
])(
  'with $width px of results on a wide window, puts the facets in a $facets and the trace $trace the list',
  async ({ width, facets, trace }) => {
    // Nothing is laid out here (every box is empty) but the results, which measure `width`.
    const measured = vi
      .spyOn(HTMLElement.prototype, 'getBoundingClientRect')
      .mockImplementation(function (this: HTMLElement) {
        return this.dataset.slot === 'traces-results'
          ? new DOMRect(0, 0, width, 800)
          : new DOMRect();
      });
    try {
      mount();
      const opener = await screen.findByRole('button', { name: 'POST /checkout, edge' });
      if (facets === 'column') {
        expect(screen.getByRole('complementary', { name: 'Facets' })).toBeVisible();
        expect(screen.queryByRole('button', { name: 'Facets' })).not.toBeInTheDocument();
      } else {
        expect(screen.queryByRole('complementary', { name: 'Facets' })).not.toBeInTheDocument();
        expect(screen.getByRole('button', { name: 'Facets' })).toBeVisible();
      }
      fireEvent.click(opener);
      if (trace === 'beside') {
        const panel = await screen.findByRole('complementary', { name: 'Trace' });
        expect(await within(panel).findByRole('group', { name: 'Trace waterfall' })).toBeVisible();
        expect(screen.queryByRole('dialog', { name: 'Trace' })).not.toBeInTheDocument();
      } else {
        const sheet = await screen.findByRole('dialog', { name: 'Trace' });
        expect(await within(sheet).findByRole('group', { name: 'Trace waterfall' })).toBeVisible();
        expect(screen.queryByRole('complementary', { name: 'Trace' })).not.toBeInTheDocument();
      }
    } finally {
      measured.mockRestore();
    }
  }
);

it('cancels a duration drag with Escape while a trace is open, and the next Escape closes the trace', async () => {
  mount(starterTraces(undefined, 'spans'));
  await settled();
  const panel = await openRow('charge, checkout');
  await within(panel).findByRole('group', { name: 'Trace waterfall' });
  const bars = screen.getByTestId('duration-bars');
  bars.getBoundingClientRect = () =>
    ({ left: 0, width: 400, top: 0, height: 80, right: 400, bottom: 80 }) as DOMRect;
  const before = sdkQuery.mock.calls.length;
  fireEvent.pointerDown(bars, { button: 0, clientX: 50, pointerId: 1 });
  fireEvent.pointerMove(bars, { clientX: 350, pointerId: 1 });
  fireEvent.keyDown(document.body, { key: 'Escape' });
  expect(screen.getByRole('complementary', { name: 'Trace' })).toBeVisible();
  fireEvent.pointerUp(bars, { clientX: 350, pointerId: 1 });
  expect(screen.getByRole('textbox', { name: 'Filter' })).toHaveValue('');
  fireEvent.keyDown(document.body, { key: 'Escape' });
  expect(screen.queryByRole('complementary', { name: 'Trace' })).not.toBeInTheDocument();
  expect(sdkQuery.mock.calls.length).toBe(before);
});

/** The trace list's box: its table and the footer under it. */
async function traceListBox(): Promise<HTMLElement> {
  const box = (await screen.findByRole('table', { name: 'Traces' })).parentElement;
  if (!box) {
    throw new Error('The trace list sits in a box');
  }
  return box;
}

it('keeps the list’s footer with its rows on a lone page, and while a hold takes Next away on page 1', async () => {
  mount();
  const lone = await traceListBox();
  expect(within(lone).getByText('1–2')).toBeVisible();
  expect(within(lone).queryByRole('navigation', { name: 'Pages' })).not.toBeInTheDocument();
  cleanup();

  let refuse = true;
  answer({
    trace_summary: () => ({ traces: [checkout], truncated: true, nextCursor: 'c1' }),
    time_series: () => (refuse ? ((refuse = false), refused(2)) : { points: [] }),
  });
  mount();
  const chart = await screen.findByRole('group', { name: 'Traces over time' });
  await within(chart).findByRole('alert');
  const box = await traceListBox();
  expect(within(box).getByText('1–1')).toBeVisible();
  expect(within(box).queryByRole('button', { name: 'Next page' })).not.toBeInTheDocument();
  expect(
    await within(box).findByRole('button', { name: 'Next page' }, { timeout: 4000 })
  ).toBeEnabled();
  expect(within(box).getByText('1–1')).toBeVisible();
}, 10_000);

it('sends one explore.traces_tab_read per count, facets, duration and trace read, with a refusal’s status and a closed trace’s cancel', async () => {
  let refuse = true;
  answer({ time_series: () => (refuse ? ((refuse = false), refused(1)) : { points: [] }) });
  mount();
  await settled();
  const base = queryAnswer();
  if (!base) {
    throw new Error('answer() sets the mock');
  }
  sdkQuery.mockImplementation((request, options) =>
    request.document.result === 'trace' && request.document.traceId === 'trace-2'
      ? (new Promise((_, reject) => {
          (options as { signal?: AbortSignal } | undefined)?.signal?.addEventListener('abort', () =>
            reject(new DOMException('The read was stopped.', 'AbortError'))
          );
        }) as never)
      : base(request, options)
  );
  const panel = await openRow();
  await within(panel).findByRole('group', { name: 'Trace waterfall' }, { timeout: 4000 });
  const cart = await openRow('GET /cart, cart');
  await waitFor(() => expect(documents('trace')).toHaveLength(2));
  fireEvent.click(within(cart).getByRole('button', { name: 'Close' }));
  const tabReads = () =>
    traceEvents.mock.calls
      .filter(([name]) => name === 'explore.traces_tab_read')
      .map(([, properties]) => ({
        read: properties.read,
        outcome: properties.outcome,
        status: properties.status,
      }));
  await waitFor(() => expect(tabReads()).toHaveLength(5));
  expect(tabReads()).toEqual(
    expect.arrayContaining([
      { read: 'count', outcome: 'failure', status: 429 },
      { read: 'facets', outcome: 'success', status: undefined },
      { read: 'duration', outcome: 'success', status: undefined },
      { read: 'trace', outcome: 'success', status: undefined },
      { read: 'trace', outcome: 'cancelled', status: undefined },
    ])
  );
  for (const [, properties] of traceEvents.mock.calls.filter(
    ([name]) => name === 'explore.traces_tab_read'
  )) {
    expect(typeof properties.durationMs).toBe('number');
    expect(Object.keys(properties).sort()).toEqual(
      properties.outcome === 'failure'
        ? ['durationMs', 'outcome', 'read', 'status']
        : ['durationMs', 'outcome', 'read']
    );
  }
});

it('draws a log’s trace in the Logs tab with the same summary, switch and legend, and its switches read nothing', async () => {
  const declined = {
    id: 'log-t',
    fields: {
      timestamp: '2026-11-28T10:30:00.110000Z',
      severity_text: 'ERROR',
      'service.name': 'checkout',
      body: 'charge declined',
      trace_id: 'trace-1',
      span_id: 'span-b',
    },
  };
  answer({ 'raw:logs:rows': () => ({ rows: [declined] }) });
  mount(starterLogs());
  fireEvent.click(await screen.findByRole('button', { name: /charge declined/ }));
  const panel = await screen.findByRole('complementary', { name: 'Log detail' });
  fireEvent.click(within(panel).getByRole('tab', { name: 'Trace' }));
  const waterfall = await within(panel).findByRole('group', { name: 'Trace waterfall' });
  expect(documents('trace')).toEqual([
    traceDocument('trace-1', declined.fields.timestamp, new Date()),
  ]);
  expect(within(panel).getByText(/^3 spans over /)).toBeVisible();
  expect(within(waterfall).getByRole('button', { name: /^charge,/ })).toHaveAttribute(
    'aria-current',
    'true'
  );
  const view = (name: string) => within(panel).getByRole('button', { name });
  expect(view('Waterfall')).toHaveAttribute('aria-pressed', 'true');
  expect(view('Flame graph')).toHaveAttribute('aria-pressed', 'false');
  expect(view('Critical path')).toHaveAttribute('aria-pressed', 'true');

  const reads = sdkQuery.mock.calls.length;
  fireEvent.click(view('Flame graph'));
  const flame = within(panel).getByRole('group', { name: 'Trace flame graph' });
  expect(within(flame).getByRole('button', { name: /^charge,/ })).toHaveAttribute(
    'aria-current',
    'true'
  );
  fireEvent.click(view('Critical path'));
  expect(view('Critical path')).toHaveAttribute('aria-pressed', 'false');
  fireEvent.click(view('Waterfall'));
  const again = within(panel).getByRole('group', { name: 'Trace waterfall' });
  expect(again).toBeVisible();
  // The switch stays off across the views, and the log's span stays marked.
  expect(view('Waterfall')).toHaveAttribute('aria-pressed', 'true');
  expect(view('Critical path')).toHaveAttribute('aria-pressed', 'false');
  expect(within(again).getByRole('button', { name: /^charge,/ })).toHaveAttribute(
    'aria-current',
    'true'
  );
  expect(sdkQuery.mock.calls.length).toBe(reads);
});
