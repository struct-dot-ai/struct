import { QueryClient, QueryClientProvider } from '@tanstack/react-query';
import { act, fireEvent, render, screen, waitFor, within } from '@testing-library/react';
import { beforeEach, describe, expect, it, vi } from 'vitest';
import {
  type ApiAnswer,
  type ChartPlot,
  HttpError,
  HttpHeaders,
  type TelemetryQueryAnswer as TelemetryQueryResponse,
  WithExplore,
  listTelemetryServices,
  queryTelemetry,
} from './test/source';
import type { PlotOverlay } from './source';
import { conditionMonitor, ERROR_PERCENT_BY_ROUTE } from './test/conditionFixtures';
import {
  parseExploreDocument,
  printDocument,
  readExploreLink,
  starterLogs,
  starterTraces,
  traceDocument,
  writeExploreLink,
  type ExploreDocument,
  type ExploreLink,
} from '../telemetry/explore-document';
import { metricsReady, readMetrics } from '../telemetry/explore-metrics';
import { monitorExploreDocument, monitorExploreHref } from './monitor-link';
import { observationFilter } from '../observations/observationTelemetry';
import { serviceClause } from '../services/documents';
import { exploreHref, observationExploreLink, serviceExploreLink } from './links';
import { ExplorePage } from './ExplorePage';

const starterSpans = (range?: Parameters<typeof starterTraces>[0]) => starterTraces(range, 'spans');
const Plot = (({
  spec,
  plotOverlay,
}: {
  spec: { description: string };
  plotOverlay?: PlotOverlay;
}) => (
  <div>
    <div role="img" aria-label={spec.description} />
    {plotOverlay?.({ left: 40, top: 100, width: 200, height: 80 })}
  </div>
)) as unknown as ChartPlot;

/**
 * Every telemetry request. The read Explore sends when it opens goes to `opening`, run's companion
 * reads (log volume, facets and durations) go to `companions`, and every other read to `query`,
 * so a test of one doesn't count the others. By default the opening read stays pending, so it
 * starts no companions and the next run cancels it.
 */
const sdkQuery = vi.mocked(queryTelemetry);
const opening = vi.fn<typeof queryTelemetry>();
const query = vi.fn<typeof queryTelemetry>();
const companions = vi.fn<typeof queryTelemetry>();
let openingPending = false;

/** A volume series is written by `volumeDocument`, in its key order; facets and durations by their result. */
function isCompanion(document: ExploreDocument): boolean {
  return (
    document.result === 'fields' ||
    (document.result === 'distribution' &&
      (document.queries as Array<{ signal?: string }>)[0]?.signal !== 'metrics') ||
    Object.keys(document).join() === 'version,kind,result,step,range,queries'
  );
}
const windowStart = '2026-11-28T10:00:00.123456Z';
const windowEnd = '2026-11-28T11:00:00.654321Z';
const authored = {
  version: 'struct-condition/1',
  kind: 'query',
  result: 'time_series',
  step: '5m',
  queries: [
    {
      name: 'severity',
      signal: 'logs',
      filter: "severity_number >= 9 AND (service.name = 'checkout' OR service.name = 'payments')",
      aggregation: 'p95(severity_number)',
      groupBy: ['service.name'],
    },
  ],
  output: ['severity'],
};
const point = {
  bucket: '2026-11-28T10:05:00Z',
  group: 'service.name=checkout',
  value: 17,
  values: { severity: 17 },
};

function ok(result: Record<string, unknown>): ApiAnswer<TelemetryQueryResponse> {
  return {
    data: { ok: true, errors: [], result, evalTime: windowEnd },
    status: 200,
    statusText: 'OK',
    headers: {},
  };
}

function mount(initial: ExploreLink = { text: printDocument(starterLogs()) }) {
  const document = parseExploreDocument(initial.text);
  const metrics = readMetrics(document);
  openingPending = !initial.problem && document !== null && (!metrics || metricsReady(metrics));
  const client = new QueryClient();
  return render(
    <QueryClientProvider client={client}>
      <WithExplore Plot={Plot}>
        <ExplorePage initial={initial} />
      </WithExplore>
    </QueryClientProvider>
  );
}

function run() {
  fireEvent.click(screen.getByRole('button', { name: 'Run query' }));
}

function edit(document: ExploreDocument) {
  structql();
  fireEvent.change(screen.getByRole('textbox', { name: 'StructQL document (JSON)' }), {
    target: { value: printDocument(document) },
  });
}

beforeEach(() => {
  openingPending = false;
  opening.mockReset();
  opening.mockReturnValue(new Promise(() => undefined));
  query.mockReset();
  companions.mockReset();
  const empty: Record<string, Record<string, unknown>> = {
    fields: { fields: {}, matched: 0, top: {} },
    distribution: { buckets: [] },
    time_series: { points: [] },
  };
  companions.mockImplementation(({ document }) =>
    Promise.resolve(ok(empty[String(document.result)]))
  );
  sdkQuery.mockReset();
  sdkQuery.mockImplementation((request, options) => {
    // The Logs facets (their own lane's tests) answer with no values, beside these companions.
    const { queries } = request.document;
    const first: unknown = Array.isArray(queries) ? queries[0] : undefined;
    if (
      request.document.result === 'fields' &&
      typeof first === 'object' &&
      first !== null &&
      'signal' in first &&
      first.signal === 'logs'
    ) {
      return Promise.resolve(ok({ matched: 0, top: {} }));
    }
    if (isCompanion(request.document)) {
      return companions(request, options);
    }
    if (openingPending) {
      openingPending = false;
      return opening(request, options);
    }
    return query(request, options);
  });
});

it('aborts the old read and never renders a late response over a newer result', async () => {
  let resolveOld: (response: ApiAnswer<TelemetryQueryResponse>) => void = () => undefined;
  query
    .mockImplementationOnce(
      () =>
        new Promise((resolve) => {
          resolveOld = resolve;
        })
    )
    .mockResolvedValueOnce(ok({ rows: [{ id: 'new', fields: { body: 'new result' } }] }));
  mount();
  run();
  await waitFor(() => expect(query).toHaveBeenCalledTimes(1));
  const old = query.mock.calls[0][1]?.signal;
  expect(old?.aborted).toBe(false);
  const next = {
    ...starterLogs(),
    queries: [{ name: 'custom', signal: 'logs', select: ['http.method'], limit: 5 }],
  };
  edit(next);
  expect(query).toHaveBeenCalledTimes(1);
  run();
  await screen.findByRole('columnheader', { name: 'http.method' });
  expect(old?.aborted).toBe(true);
  expect(query.mock.calls[1][0]).toEqual({ document: next });
  await act(() =>
    Promise.resolve(resolveOld(ok({ rows: [{ id: 'old', fields: { body: 'old result' } }] })))
  );
  expect(screen.queryByText('old result')).not.toBeInTheDocument();
  expect(query).toHaveBeenCalledTimes(2);
});

it('opens a tab the first time on its starter over the last range, and reads only on Run query', async () => {
  query.mockResolvedValue(ok({ rows: [] }));
  mount({ text: printDocument(starterLogs({ last: '4h' })) });
  await waitFor(() => expect(opening).toHaveBeenCalledTimes(1));
  const reads = () => sdkQuery.mock.calls.length;
  const opened = reads();

  chooseTab('Traces');
  expect(screen.getByRole('tab', { name: 'Traces' })).toHaveAttribute('aria-selected', 'true');
  expect(screen.getByText('Choose Run query to read traces.')).toBeVisible();
  expect(reads()).toBe(opened);

  run();
  await waitFor(() => expect(query).toHaveBeenCalledTimes(1));
  expect(query.mock.calls[0][0].document).toMatchObject({
    range: { last: '4h' },
    queries: [{ signal: 'traces' }],
  });
  await waitFor(() => expect(screen.queryByText('Choose Run query to read traces.')).toBeNull());
  await waitFor(() => expect(companions).toHaveBeenCalled());
  // Let the run's companion reads settle before counting.
  await act(() => new Promise((resolve) => setTimeout(resolve, 50)));
  const ran = reads();

  chooseTab('Logs');
  chooseTab('Traces');
  chooseTab('Logs');
  expect(reads()).toBe(ran);
});

describe('Open in Explore links from other pages', () => {
  // Each page writes its link with writeExploreLink; Explore reads it back with readExploreLink.
  async function open(href: string) {
    const link = readExploreLink(new URL(href, 'https://x').searchParams);
    expect(link.problem).toBeUndefined();
    const document = parseExploreDocument(link.text);
    mount(link);
    await waitFor(() => expect(opening).toHaveBeenCalledTimes(1));
    expect(opening.mock.calls[0][0].document).toEqual(document);
    return document;
  }

  it('opens a monitor’s rule as its time series on Traces', async () => {
    const window = { from: Date.parse(windowStart), to: Date.parse(windowEnd) };
    const document = await open(
      monitorExploreHref(conditionMonitor(ERROR_PERCENT_BY_ROUTE), window, 'https://x') ?? ''
    );
    expect(document).toEqual(
      monitorExploreDocument(conditionMonitor(ERROR_PERCENT_BY_ROUTE), window)
    );
    expect(screen.getByRole('tab', { name: 'Traces' })).toHaveAttribute('aria-selected', 'true');
  });

  it('opens a service’s server spans over the last day on Traces, the service picked', async () => {
    // The shape a page links in to pick the service: the service first, the rest in brackets.
    const rest = "kind = 'server' AND (http.route = '/pay')";
    const spans = starterSpans({ last: '24h' });
    const document = await open(
      exploreHref({
        ...spans,
        queries: [{ ...spans.queries[0], filter: `${serviceClause('checkout')} AND (${rest})` }],
      })
    );
    expect(document).toMatchObject({
      range: { last: '24h' },
      queries: [{ filter: `${serviceClause('checkout')} AND (${rest})` }],
    });
    expect(screen.getByRole('tab', { name: 'Traces' })).toHaveAttribute('aria-selected', 'true');
    // The link is in the frame's own shape (`combineFilter`): the service is picked and the
    // filter box holds the rest, kind in it.
    expect(screen.getByRole('button', { name: 'StructQL' })).toHaveAttribute(
      'aria-pressed',
      'false'
    );
    expect(screen.getByRole('combobox', { name: 'Service' })).toHaveTextContent('checkout');
    expect(screen.getByRole('textbox', { name: 'Filter' })).toHaveValue(rest);
  });

  it('opens a service’s logs over the page’s range on Logs, on that service', async () => {
    const window = { from: Date.parse(windowStart), to: Date.parse(windowEnd) };
    const document = await open(serviceExploreLink('checkout', { state: { range: '4h' }, window }));
    expect(document).toMatchObject({
      range: { last: '4h' },
      queries: [{ filter: serviceClause('checkout') }],
    });
    expect(screen.getByRole('tab', { name: 'Logs' })).toHaveAttribute('aria-selected', 'true');
    expect(screen.getByRole('combobox', { name: 'Service' })).toHaveTextContent('checkout');
  });

  it('opens an observation’s records of the last day on Logs, with the filter that found them', async () => {
    const filter = observationFilter(
      { serviceName: 'checkout', environment: 'production' },
      'obs-1'
    );
    const document = await open(observationExploreLink('logs', filter));
    expect(document).toMatchObject({ range: { last: '1d' }, queries: [{ filter }] });
    expect(screen.getByRole('tab', { name: 'Logs' })).toHaveAttribute('aria-selected', 'true');
  });
});

const logRow = {
  id: 'log-1',
  fields: {
    timestamp: '2026-11-28T10:30:00.000Z',
    severity_text: 'ERROR',
    'service.name': 'checkout',
    body: { content: 'payment failed', truncated: true, original_length: 500 },
    trace_id: 'trace-1',
    span_id: 'span-b',
  },
};

function httpFailure(status: number, data: unknown, headers: Record<string, string> = {}) {
  const config = { headers: new HttpHeaders() };
  return new HttpError('HTTP failure', undefined, config, undefined, {
    status,
    statusText: '',
    headers,
    data,
    config,
  });
}

const failures = [
  {
    label: 'HTTP 422',
    failure: () =>
      Promise.reject(httpFailure(422, { detail: [{ msg: 'Input should be an object' }] })),
    message: 'Input should be an object',
    seconds: 0,
  },
  {
    label: 'typed HTTP 429',
    failure: () =>
      Promise.reject(
        httpFailure(429, {
          detail: { code: 'rate_limited', message: 'Query budget used', retryAfterSeconds: 3 },
        })
      ),
    message: 'Query budget used',
    seconds: 3,
  },
  {
    label: 'HTTP 503 with Retry-After',
    failure: () =>
      Promise.reject(httpFailure(503, { detail: 'Telemetry is busy' }, { 'retry-after': '5' })),
    message: 'Telemetry is busy',
    seconds: 5,
  },
  {
    label: 'HTTP 200 validation failure',
    failure: () =>
      Promise.resolve({
        ...ok({}),
        data: { ok: false, errors: ['Unsupported log field', 'Choose a supported field'] },
      }),
    message: 'Choose a supported field',
    seconds: 0,
  },
  {
    label: 'HTTP 200 execution failure',
    failure: () =>
      Promise.resolve({ ...ok({}), data: { ok: true, error: 'ClickHouse deadline exceeded' } }),
    message: 'ClickHouse deadline exceeded',
    seconds: 0,
  },
];

it.each(failures)(
  'surfaces $label on Run and continuation and retries only on request',
  async ({ failure, message, seconds }) => {
    const original = starterLogs();
    const firstPage = ok({
      rows: [{ id: '1', fields: { body: 'retained log' } }],
      nextCursor: 'cursor-2',
      truncated: true,
    });
    const nextPage = ok({ rows: [{ id: '2', fields: { body: 'replacement log' } }] });
    nextPage.data.namesUnchecked = {
      names: [{ name: 'logs', signal: 'logs', reason: 'pending' }],
      hint: 'Check the name before trusting this result.',
    };
    query
      .mockImplementationOnce(failure)
      .mockResolvedValueOnce(firstPage)
      .mockImplementationOnce(failure)
      .mockResolvedValueOnce(nextPage);
    function assertCooldown() {
      if (seconds > 0) {
        const retry = screen.getByRole('button', { name: `Try again in ${seconds} s` });
        expect(screen.getByRole('button', { name: 'Run query' })).toBeDisabled();
        expect(retry).toBeDisabled();
        fireEvent.click(retry);
        run();
        vi.setSystemTime(Date.now() + seconds * 1000);
      }
    }
    try {
      mount();
      run();
      expect(await screen.findByRole('alert')).toHaveTextContent(message);
      assertCooldown();
      expect(query).toHaveBeenCalledTimes(1);
      fireEvent.click(
        await screen.findByRole('button', { name: /^Try again$/ }, { timeout: 2000 })
      );
      await screen.findByText('retained log');
      fireEvent.click(screen.getByRole('button', { name: 'Open log 1' }));
      fireEvent.click(screen.getByRole('button', { name: 'Next page' }));
      expect(await screen.findByRole('alert')).toHaveTextContent(message);
      expect(
        within(screen.getByRole('complementary', { name: 'Log details' })).getByText('retained log')
      ).toBeVisible();
      edit({ ...original, range: { last: '6h' } });
      assertCooldown();
      expect(query).toHaveBeenCalledTimes(3);
      fireEvent.click(
        await screen.findByRole('button', { name: /^Try again$/ }, { timeout: 2000 })
      );
      expect(await screen.findByText('replacement log')).toBeVisible();
      expect(screen.queryByText('retained log')).not.toBeInTheDocument();
      expect(screen.getByText(/Some names could not be verified: logs/)).toHaveTextContent(
        'Check the name before trusting this result.'
      );
      const continued = { ...original, queries: [{ ...original.queries[0], cursor: 'cursor-2' }] };
      expect(query.mock.calls.map(([request]) => request.document)).toEqual([
        original,
        original,
        continued,
        continued,
      ]);
    } finally {
      vi.useRealTimers();
    }
  }
);

it('does not pass a valid but unsupported result to a chart or row view', async () => {
  query.mockResolvedValue(ok({ rows: [{ group: '', values: { logs: 1 } }], ordered: true }));
  mount({
    text: printDocument({
      kind: 'query',
      result: 'table',
      range: { last: '1h' },
      queries: [{ name: 'logs', signal: 'logs', aggregation: 'count()' }],
    }),
  });
  run();
  expect(
    await screen.findByText('The query ran, but Explore cannot display table yet.')
  ).toBeVisible();
  expect(screen.queryByRole('table')).not.toBeInTheDocument();
  expect(query).toHaveBeenCalledTimes(1);
});

it('counts the characters in a truncated row the same way as the server', async () => {
  query.mockResolvedValue(
    ok({
      rows: [
        {
          id: '1',
          fields: { body: { content: '😀😀', truncated: true, original_length: 3 } },
        },
      ],
    })
  );
  mount();
  run();
  await screen.findByText('😀😀');
  fireEvent.click(screen.getByRole('button', { name: 'Open log 1' }));
  expect(screen.getByText('The server returned the first 2 of 3 characters.')).toBeVisible();
});

it('shows exact points without rebucketing when the shared chart cannot fit them', async () => {
  query.mockResolvedValue(
    ok({ points: Array.from({ length: 8 }, (_, index) => ({ ...point, group: `g${index}` })) })
  );
  mount({ text: printDocument({ ...authored, range: { last: '1h' } }) });
  run();
  expect(
    await screen.findByText(
      'There are too many series to chart without combining them. Showing points instead.'
    )
  ).toBeVisible();
  expect(screen.getByRole('table')).toHaveTextContent('g7');
  expect(query).toHaveBeenCalledTimes(1);
});

it('does not replace an invalid link window with a live starter window', () => {
  mount(
    readExploreLink(new URLSearchParams({ q: JSON.stringify(starterLogs()), from: windowStart }))
  );
  expect(screen.getByRole('button', { name: 'Run query' })).toBeDisabled();
  expect(screen.getByRole('alert')).toHaveTextContent('incomplete or conflicting time range');
  expect(query).not.toHaveBeenCalled();
});

it('keeps a fixed window exact for log volume and cancels a stale count on a new run', async () => {
  const range = { start: windowStart, end: windowEnd };
  let countSignal: AbortSignal | undefined;
  query.mockResolvedValue(ok({ rows: [logRow] }));
  companions.mockImplementationOnce((_request, options) => {
    countSignal = options?.signal as AbortSignal | undefined;
    return new Promise(() => undefined);
  });
  mount({ text: printDocument(starterLogs(range)) });
  run();
  await waitFor(() => expect(companions).toHaveBeenCalledTimes(1));
  expect(companions.mock.calls[0][0].document).toMatchObject({ range, step: '1m' });
  run();
  await waitFor(() => expect(companions).toHaveBeenCalledTimes(2));
  expect(query).toHaveBeenCalledTimes(2);
  expect(countSignal?.aborted).toBe(true);
});

function chooseTab(name: string, within_: HTMLElement = document.body) {
  if (name === 'StructQL') {
    structql();
    return;
  }
  fireEvent.click(within(within_).getByRole('tab', { name }));
}

/** Turns the open tab's StructQL switch on. */
function structql() {
  const open = screen
    .getAllByRole('button', { name: 'StructQL' })
    .find((button) => button.closest('[hidden]') === null);
  if (open && open.getAttribute('aria-pressed') !== 'true') {
    fireEvent.click(open);
  }
}

it('caps the trace window at now and sends nothing for a log more than an hour ahead', () => {
  const now = new Date('2026-11-28T10:00:00.000Z');
  expect(traceDocument('t', '2026-11-28T10:05:00.000Z', now)?.range).toEqual({
    start: '2026-11-28T09:05:00.000Z',
    end: '2026-11-28T10:00:00.000Z',
  });
  expect(traceDocument('t', '2026-11-28T12:00:00.000Z', now)).toBeNull();
  expect(traceDocument('t', '2026-11-28T08:00:00.000Z', now)?.range).toEqual({
    start: '2026-11-28T07:00:00.000Z',
    end: '2026-11-28T09:00:00.000Z',
  });
});

it('explains a future log trace window instead of sending an invalid read', async () => {
  const ahead = { ...logRow, fields: { ...logRow.fields, timestamp: '2099-01-01T00:00:00.000Z' } };
  query
    .mockResolvedValueOnce(ok({ rows: [ahead] }))
    .mockResolvedValueOnce(ok({ rows: [{ id: 'log-1', fields: { Body: 'payment failed' } }] }));
  mount();
  run();
  fireEvent.click(await screen.findByRole('button', { name: /payment failed/ }));
  const panel = await screen.findByRole('complementary', { name: 'Log detail' });
  fireEvent.click(within(panel).getByRole('button', { name: 'Open trace' }));
  expect(within(panel).getByText(/at least an hour after now/)).toBeVisible();
  await waitFor(() => expect(query).toHaveBeenCalledTimes(2));
  expect(query.mock.calls.map(([request]) => request.document.result)).toEqual(['raw', 'raw']);
});

const refusals = [
  {
    label: 'typed HTTP 429',
    refuse: () =>
      Promise.reject(
        httpFailure(429, {
          detail: { code: 'rate_limited', message: 'Query budget used', retryAfterSeconds: 3 },
        })
      ),
    message: 'Query budget used',
    seconds: 3,
  },
  {
    label: 'HTTP 503 with Retry-After',
    refuse: () =>
      Promise.reject(httpFailure(503, { detail: 'Telemetry is busy' }, { 'retry-after': '5' })),
    message: 'Telemetry is busy',
    seconds: 5,
  },
];

it.each(refusals)(
  'keeps one captured trace read through tab changes and edits after $label',
  async ({ refuse, message, seconds }) => {
    const recent = new Date(Date.now() - 60_000).toISOString();
    const row = { ...logRow, fields: { ...logRow.fields, timestamp: recent } };
    const spans = [
      {
        id: 'span-b',
        parent: '',
        start: '2026-11-28T10:30:00.000000Z',
        name: 'charge',
        service: 'x',
        duration: 1,
      },
    ];
    query
      .mockResolvedValueOnce(ok({ rows: [row] }))
      .mockResolvedValueOnce(ok({ rows: [{ id: 'log-1', fields: { Body: 'payment failed' } }] }))
      .mockImplementationOnce(refuse)
      .mockResolvedValueOnce(ok({ spans }));
    try {
      mount();
      run();
      fireEvent.click(await screen.findByRole('button', { name: /payment failed/ }));
      const panel = await screen.findByRole('complementary', { name: 'Log detail' });
      await waitFor(() => expect(query).toHaveBeenCalledTimes(2));
      fireEvent.click(within(panel).getByRole('button', { name: 'Open trace' }));
      expect(await within(panel).findByRole('alert')).toHaveTextContent(message);
      const first = query.mock.calls[2][0];
      expect(first.document).toMatchObject({ result: 'trace', traceId: 'trace-1' });
      for (let turn = 0; turn < 3; turn++) {
        chooseTab('Log', panel);
        chooseTab('Trace', panel);
      }
      fireEvent.change(screen.getByRole('textbox', { name: 'Filter' }), {
        target: { value: 'severity_number >= 9' },
      });
      expect(within(panel).getByRole('button', { name: /Try Again in \ds/ })).toBeDisabled();
      await new Promise((resolve) => setTimeout(resolve, 50));
      expect(query).toHaveBeenCalledTimes(3);
      vi.setSystemTime(Date.now() + seconds * 1000);
      fireEvent.click(
        await within(panel).findByRole('button', { name: 'Try Again' }, { timeout: 2000 })
      );
      await within(panel).findByRole('group', { name: 'Trace waterfall' });
      expect(query).toHaveBeenCalledTimes(4);
      expect(query.mock.calls[3][0]).toEqual(first);
    } finally {
      vi.useRealTimers();
    }
  }
);

it.each(refusals)(
  'keeps the rows when log volume or the service list is refused with $label, then retries the same read',
  async ({ refuse, message, seconds }) => {
    const services = vi.mocked(listTelemetryServices);
    services.mockReset();
    query.mockResolvedValueOnce(ok({ rows: [logRow] }));
    // The volume answers after the service list was refused: both were sent before any refusal.
    let refuseVolume: () => void = () => undefined;
    companions
      .mockImplementationOnce(
        () =>
          new Promise((resolve) => {
            refuseVolume = () => resolve(refuse());
          }) as never
      )
      .mockResolvedValueOnce(
        ok({ points: [{ bucket: windowEnd, group: '', values: { logs: 2 } }] })
      );
    services.mockImplementationOnce(refuse).mockResolvedValueOnce({
      ...ok({}),
      data: { services: [{ serviceName: 'checkout', logs: 2 }], truncated: false },
    } as never);
    try {
      mount(readExploreLink(new URLSearchParams()));
      run();
      const volume = await screen.findByRole('group', { name: 'Log volume' });
      await waitFor(() => expect(companions).toHaveBeenCalledTimes(1));
      fireEvent.keyDown(screen.getByRole('combobox', { name: 'Service' }), { key: 'ArrowDown' });
      const notice = await screen.findByText("The service list couldn't load.");
      expect(notice.closest('[role="alert"]')).toHaveTextContent(message);
      fireEvent.keyDown(screen.getByRole('listbox'), { key: 'Escape' });
      await act(() => {
        refuseVolume();
        return Promise.resolve();
      });
      expect(await within(volume).findByRole('alert')).toHaveTextContent(message);
      expect(within(volume).getByRole('button', { name: /Try again in \d+ s/ })).toBeDisabled();
      expect(screen.getByRole('list', { name: 'Logs' })).toHaveTextContent('payment failed');
      await new Promise((resolve) => setTimeout(resolve, 50));
      expect(query).toHaveBeenCalledTimes(1);
      expect(companions).toHaveBeenCalledTimes(1);
      expect(services).toHaveBeenCalledTimes(1);
      vi.setSystemTime(Date.now() + seconds * 1000);
      fireEvent.click(
        await within(volume).findByRole('button', { name: 'Try again' }, { timeout: 2000 })
      );
      expect(await within(volume).findByText(/^2 logs, per /)).toBeVisible();
      expect(companions).toHaveBeenCalledTimes(2);
      expect(companions.mock.calls[1][0]).toEqual(companions.mock.calls[0][0]);
      expect(query).toHaveBeenCalledTimes(1);
      const serviceAlert = screen
        .getByText("The service list couldn't load.")
        .closest('[role="alert"]');
      fireEvent.click(
        await within(serviceAlert as HTMLElement).findByRole(
          'button',
          { name: 'Try again' },
          { timeout: 2000 }
        )
      );
      await waitFor(() => expect(services).toHaveBeenCalledTimes(2));
      expect(services.mock.calls[1][0]).toEqual(services.mock.calls[0][0]);
      await waitFor(() =>
        expect(screen.queryByText("The service list couldn't load.")).not.toBeInTheDocument()
      );
      expect(screen.getByRole('list', { name: 'Logs' })).toHaveTextContent('payment failed');
    } finally {
      vi.useRealTimers();
    }
  }
);

it('aborts obsolete detail and trace reads on a new run and never shows their late results', async () => {
  const pending: Array<{ signal?: AbortSignal; resolve: (value: unknown) => void }> = [];
  const hold = (_request: unknown, options?: { signal?: AbortSignal }) =>
    new Promise<ApiAnswer<TelemetryQueryResponse>>((resolve) => {
      pending.push({ signal: options?.signal, resolve: resolve as (value: unknown) => void });
    });
  query
    .mockResolvedValueOnce(ok({ rows: [logRow] }))
    .mockImplementationOnce(hold as never)
    .mockImplementationOnce(hold as never);
  companions.mockImplementationOnce(hold as never);
  mount({ text: printDocument(starterLogs()) });
  run();
  fireEvent.click(await screen.findByRole('button', { name: /payment failed/ }));
  const panel = await screen.findByRole('complementary', { name: 'Log detail' });
  fireEvent.click(within(panel).getByRole('button', { name: 'Open trace' }));
  await waitFor(() => expect(pending).toHaveLength(3));
  expect(pending.map(({ signal }) => signal?.aborted)).toEqual([false, false, false]);
  query.mockResolvedValueOnce(ok({ rows: [] }));
  run();
  await screen.findByText('No logs match in this range.');
  expect(pending.map(({ signal }) => signal?.aborted)).toEqual([true, true, true]);
  await act(() => {
    pending[0].resolve(ok({ points: [{ bucket: windowEnd, group: '', values: { logs: 99 } }] }));
    pending[1].resolve(ok({ rows: [{ id: 'log-1', fields: { Body: 'late full log' } }] }));
    pending[2].resolve(
      ok({
        spans: [
          {
            id: 'x',
            parent: '',
            start: '2026-11-28T10:30:00.000000Z',
            name: 'late span',
            duration: 1,
          },
        ],
      })
    );
    return Promise.resolve();
  });
  expect(screen.queryByText('99 logs')).not.toBeInTheDocument();
  expect(screen.queryByText('late full log')).not.toBeInTheDocument();
  expect(screen.queryByText('late span')).not.toBeInTheDocument();
});

it.each(refusals)(
  'keeps a refused trace read and its delay through closing and reselecting logs after $label',
  async ({ refuse, message, seconds }) => {
    const recent = new Date(Date.now() - 60_000).toISOString();
    const rowA = { ...logRow, fields: { ...logRow.fields, timestamp: recent } };
    const rowB = {
      id: 'log-2',
      fields: { ...logRow.fields, timestamp: recent, body: 'second log', trace_id: 'trace-2' },
    };
    let refusals = 1;
    query.mockImplementation(({ document: sent }) => {
      if (sent.result === 'trace') {
        if (refusals-- > 0) {
          return refuse();
        }
        return Promise.resolve(
          ok({
            spans: [
              {
                id: 'span-b',
                parent: '',
                start: '2026-11-28T10:30:00.000000Z',
                name: 'charge',
                service: 'x',
                duration: 1,
              },
            ],
          })
        );
      }
      if ((sent.queries as Array<{ name?: string }> | undefined)?.[0]?.name === 'log') {
        return Promise.resolve(ok({ rows: [] }));
      }
      return Promise.resolve(ok({ rows: [rowA, rowB] }));
    });
    const traceCalls = () =>
      query.mock.calls.filter(([request]) => request.document.result === 'trace');
    const panel = () => screen.getByRole('complementary', { name: 'Log detail' });
    const pick = (name: RegExp) =>
      fireEvent.click(
        within(screen.getByRole('list', { name: 'Logs' })).getByRole('button', { name })
      );
    try {
      mount();
      run();
      await screen.findByRole('button', { name: /payment failed/ });
      pick(/payment failed/);
      fireEvent.click(within(panel()).getByRole('button', { name: 'Open trace' }));
      expect(await within(panel()).findByRole('alert')).toHaveTextContent(message);
      const first = traceCalls()[0][0];
      fireEvent.click(within(panel()).getByRole('button', { name: 'Close' }));
      pick(/payment failed/);
      expect(within(panel()).getByRole('tab', { name: 'Log' })).toHaveAttribute(
        'aria-selected',
        'true'
      );
      pick(/second log/);
      pick(/payment failed/);
      await new Promise((resolve) => setTimeout(resolve, 50));
      expect(traceCalls()).toHaveLength(1);
      fireEvent.click(within(panel()).getByRole('button', { name: 'Open trace' }));
      expect(within(panel()).getByRole('alert')).toHaveTextContent(message);
      expect(within(panel()).getByRole('button', { name: /Try Again in \ds/ })).toBeDisabled();
      await new Promise((resolve) => setTimeout(resolve, 50));
      expect(traceCalls()).toHaveLength(1);
      vi.setSystemTime(Date.now() + seconds * 1000);
      fireEvent.click(
        await within(panel()).findByRole('button', { name: 'Try Again' }, { timeout: 2000 })
      );
      await within(panel()).findByRole('group', { name: 'Trace waterfall' });
      expect(traceCalls()).toHaveLength(2);
      expect(traceCalls()[1][0]).toEqual(first);
    } finally {
      vi.useRealTimers();
      query.mockReset();
    }
  }
);

it.each(refusals)(
  'keeps a refused full-log read and its delay through closing and reselecting logs after $label',
  async ({ refuse, message, seconds }) => {
    const rowB = {
      id: 'log-2',
      fields: { ...logRow.fields, body: 'second log', trace_id: 'trace-2' },
    };
    let refusals = 1;
    query.mockImplementation(({ document: sent }) => {
      const name = (sent.queries as Array<{ name?: string; filter?: string }> | undefined)?.[0];
      if (name?.name === 'log' && name.filter === "id = 'log-1'" && refusals-- > 0) {
        return refuse();
      }
      if (name?.name === 'log') {
        return Promise.resolve(ok({ rows: [{ id: 'x', fields: { Body: 'full body' } }] }));
      }
      return Promise.resolve(ok({ rows: [logRow, rowB] }));
    });
    const fullCalls = (id = 'log-1') =>
      query.mock.calls.filter(([request]) => {
        const first = (request.document.queries as Array<{ filter?: string }>)[0];
        return first.filter === `id = '${id}'`;
      });
    const panel = () => screen.getByRole('complementary', { name: 'Log detail' });
    const pick = (name: RegExp) =>
      fireEvent.click(
        within(screen.getByRole('list', { name: 'Logs' })).getByRole('button', { name })
      );
    try {
      mount({ text: printDocument(starterLogs()) });
      run();
      await screen.findByRole('button', { name: /payment failed/ });
      pick(/payment failed/);
      expect(await within(panel()).findByRole('alert')).toHaveTextContent(message);
      const first = fullCalls()[0][0];
      fireEvent.click(within(panel()).getByRole('button', { name: 'Close' }));
      pick(/payment failed/);
      expect(within(panel()).getByRole('alert')).toHaveTextContent(message);
      // Another log during the delay: its read waits for it, and then for its Try Again.
      pick(/second log/);
      expect(await within(panel()).findByRole('alert')).toHaveTextContent(message);
      expect(within(panel()).getByRole('button', { name: /Try Again in \ds/ })).toBeDisabled();
      pick(/payment failed/);
      expect(within(panel()).getByRole('alert')).toHaveTextContent(message);
      expect(within(panel()).getByRole('button', { name: /Try Again in \ds/ })).toBeDisabled();
      await new Promise((resolve) => setTimeout(resolve, 50));
      expect(fullCalls()).toHaveLength(1);
      expect(fullCalls('log-2')).toHaveLength(0);
      vi.setSystemTime(Date.now() + seconds * 1000);
      fireEvent.click(
        await within(panel()).findByRole('button', { name: 'Try Again' }, { timeout: 2000 })
      );
      await within(panel()).findByText('full body');
      expect(fullCalls()).toHaveLength(2);
      expect(fullCalls()[1][0]).toEqual(first);
      pick(/second log/);
      fireEvent.click(await within(panel()).findByRole('button', { name: 'Try Again' }));
      await within(panel()).findByText('full body');
      expect(fullCalls('log-2')).toHaveLength(1);
    } finally {
      vi.useRealTimers();
      query.mockReset();
    }
  }
);

it('keeps detail refusals for the shown page only: a failed continuation keeps them, a new run clears them', async () => {
  let refuseTrace = true;
  query.mockImplementation(({ document: sent }) => {
    const first = (sent.queries as Array<{ name?: string; cursor?: string }> | undefined)?.[0];
    if (sent.result === 'trace') {
      if (refuseTrace) {
        return Promise.reject(
          httpFailure(503, { detail: 'Telemetry is busy' }, { 'retry-after': '30' })
        );
      }
      return Promise.resolve(
        ok({
          spans: [
            {
              id: 'span-b',
              parent: '',
              start: '2026-11-28T10:30:00.000000Z',
              name: 'charge',
              service: 'x',
              duration: 1,
            },
          ],
        })
      );
    }
    if (first?.name === 'log') {
      return Promise.resolve(ok({ rows: [] }));
    }
    if (first?.cursor) {
      return Promise.reject(new Error('network gone'));
    }
    return Promise.resolve(ok({ rows: [logRow], nextCursor: 'next', truncated: true }));
  });
  const traceCalls = () =>
    query.mock.calls.filter(([request]) => request.document.result === 'trace');
  const panel = () => screen.getByRole('complementary', { name: 'Log detail' });
  try {
    mount();
    run();
    fireEvent.click(await screen.findByRole('button', { name: /payment failed/ }));
    fireEvent.click(within(panel()).getByRole('button', { name: 'Open trace' }));
    expect(await within(panel()).findByRole('alert')).toHaveTextContent('Telemetry is busy');
    // The refusal holds the page: Next page comes back once its 30 s have passed.
    expect(screen.queryByRole('button', { name: 'Next page' })).toBeNull();
    vi.setSystemTime(Date.now() + 30_000);
    fireEvent.click(await screen.findByRole('button', { name: 'Next page' }, { timeout: 2000 }));
    expect(await screen.findByText(/could not run the query/)).toBeVisible();
    fireEvent.click(within(panel()).getByRole('button', { name: 'Close' }));
    fireEvent.click(screen.getByRole('button', { name: /payment failed/ }));
    fireEvent.click(within(panel()).getByRole('button', { name: 'Open trace' }));
    expect(within(panel()).getByRole('alert')).toHaveTextContent('Telemetry is busy');
    await new Promise((resolve) => setTimeout(resolve, 50));
    expect(traceCalls()).toHaveLength(1);
    refuseTrace = false;
    run();
    fireEvent.click(await screen.findByRole('button', { name: /payment failed/ }));
    fireEvent.click(within(panel()).getByRole('button', { name: 'Open trace' }));
    await within(panel()).findByRole('group', { name: 'Trace waterfall' });
    expect(traceCalls()).toHaveLength(2);
  } finally {
    vi.useRealTimers();
    query.mockReset();
  }
});

const spanRow = {
  id: 'span-b',
  fields: {
    timestamp: '2026-11-28T10:30:00.000Z',
    'service.name': 'checkout',
    'span.name': 'charge',
    kind: 'internal',
    status: 'error',
    duration: 30,
    trace_id: 'trace-1',
    span_id: 'span-b',
  },
};

it('reads a span row’s trace only when the row is opened, over the hour either side of the span', async () => {
  query.mockResolvedValueOnce(ok({ rows: [spanRow] })).mockResolvedValueOnce(
    ok({
      spans: [
        {
          id: 'span-a',
          parent: '',
          start: '2026-11-28T10:30:00.000000Z',
          name: 'POST /pay',
          service: 'edge',
          duration: 40,
          status: 'ok',
        },
        {
          id: 'span-b',
          parent: 'span-a',
          start: '2026-11-28T10:30:00.000000Z',
          name: 'charge',
          service: 'checkout',
          duration: 30,
          status: 'error',
        },
      ],
      truncated: false,
    })
  );
  mount({ text: printDocument(starterSpans()) });
  run();
  fireEvent.click(await screen.findByRole('button', { name: 'charge, checkout' }));
  const panel = await screen.findByRole('complementary', { name: 'Trace' });
  const spans = await within(panel).findByRole('group', { name: 'Trace waterfall' });
  expect(within(spans).getByText('POST /pay')).toBeVisible();
  expect(within(spans).getAllByText('charge')[0].closest('button')).toHaveAttribute(
    'aria-current',
    'true'
  );
  expect(query).toHaveBeenCalledTimes(2);
  expect(query.mock.calls[1][0].document).toEqual(
    traceDocument('trace-1', spanRow.fields.timestamp, new Date())
  );
});

const twoSpans = ok({
  spans: [
    {
      id: 'span-a',
      parent: '',
      start: '2026-11-28T10:30:00.000000Z',
      name: 'POST /pay',
      service: 'edge',
      duration: 40,
      status: 'ok',
    },
    {
      id: 'span-b',
      parent: 'span-a',
      start: '2026-11-28T10:30:00.000000Z',
      name: 'charge',
      service: 'checkout',
      duration: 30,
      status: 'error',
    },
  ],
  truncated: false,
});

it('keeps a refused span trace read and its delay through closing and reopening, and retries the same read', async () => {
  const refused = () =>
    Promise.reject(
      httpFailure(429, {
        detail: { code: 'rate_limited', message: 'Query budget used', retryAfterSeconds: 2 },
      })
    );
  query
    .mockResolvedValueOnce(ok({ rows: [spanRow] }))
    .mockImplementationOnce(refused)
    .mockResolvedValueOnce(twoSpans);
  mount({ text: printDocument(starterSpans()) });
  run();
  fireEvent.click(await screen.findByRole('button', { name: 'charge, checkout' }));
  const trace = await screen.findByRole('complementary', { name: 'Trace' });
  expect(await within(trace).findByRole('alert')).toHaveTextContent('Query budget used');
  fireEvent.click(within(trace).getByRole('button', { name: 'Close' }));
  fireEvent.click(screen.getByRole('button', { name: 'charge, checkout' }));
  const again = await screen.findByRole('complementary', { name: 'Trace' });
  expect(within(again).getByRole('alert')).toHaveTextContent('Query budget used');
  expect(within(again).getByRole('button', { name: /Try Again in \ds/ })).toBeDisabled();
  await new Promise((resolve) => setTimeout(resolve, 50));
  expect(query).toHaveBeenCalledTimes(2);
  fireEvent.click(
    await within(again).findByRole('button', { name: 'Try Again' }, { timeout: 3000 })
  );
  expect(await within(again).findByRole('group', { name: 'Trace waterfall' })).toBeVisible();
  expect(query).toHaveBeenCalledTimes(3);
  expect(query.mock.calls[2][0]).toEqual(query.mock.calls[1][0]);
});

it('aborts a span trace read when another span is opened and never shows its late answer', async () => {
  const other = {
    ...spanRow,
    id: 'span-a',
    fields: { ...spanRow.fields, 'span.name': 'POST /pay', span_id: 'span-a', trace_id: 'trace-2' },
  };
  let first: { signal?: AbortSignal; resolve: (value: unknown) => void } | undefined;
  query
    .mockResolvedValueOnce(ok({ rows: [spanRow, other] }))
    .mockImplementationOnce(
      (_body, options) =>
        new Promise((resolve) => {
          first = { signal: (options as { signal?: AbortSignal }).signal, resolve };
        }) as never
    )
    .mockResolvedValueOnce(
      ok({
        spans: [
          {
            id: 'span-a',
            parent: '',
            start: '2026-11-28T10:30:00.000000Z',
            name: 'second trace root',
            service: 'edge',
            duration: 5,
            status: 'ok',
          },
        ],
      })
    );
  mount({ text: printDocument(starterSpans()) });
  run();
  fireEvent.click(await screen.findByRole('button', { name: 'charge, checkout' }));
  await waitFor(() => expect(first).toBeDefined());
  fireEvent.click(screen.getByRole('button', { name: 'POST /pay, checkout' }));
  const trace = await screen.findByRole('complementary', { name: 'Trace' });
  expect(await within(trace).findByText('second trace root')).toBeVisible();
  expect(first?.signal?.aborted).toBe(true);
  first?.resolve(twoSpans);
  await new Promise((resolve) => setTimeout(resolve, 50));
  expect(within(trace).queryByText('charge')).not.toBeInTheDocument();
  expect(query.mock.calls[2][0].document).toMatchObject({ result: 'trace', traceId: 'trace-2' });
});

it('aborts a pending span trace read on close, keeps a span refusal across a failed continuation and clears it on a new run', async () => {
  let pending: AbortSignal | undefined;
  let traceAnswer: 'hang' | 'refuse' | 'spans' = 'hang';
  query.mockImplementation(({ document: sent }, options) => {
    const first = (sent.queries as Array<{ cursor?: string }> | undefined)?.[0];
    if (sent.result === 'trace') {
      if (traceAnswer === 'hang') {
        pending = (options as { signal?: AbortSignal }).signal;
        return new Promise(() => undefined) as never;
      }
      if (traceAnswer === 'refuse') {
        return Promise.reject(
          httpFailure(503, { detail: 'Telemetry is busy' }, { 'retry-after': '30' })
        );
      }
      return Promise.resolve(twoSpans);
    }
    if (first?.cursor) {
      return Promise.reject(new Error('network gone'));
    }
    return Promise.resolve(ok({ rows: [spanRow], nextCursor: 'next', truncated: true }));
  });
  const traceCalls = () =>
    query.mock.calls.filter(([request]) => request.document.result === 'trace');
  try {
    mount({ text: printDocument(starterSpans()) });
    run();
    fireEvent.click(await screen.findByRole('button', { name: 'charge, checkout' }));
    await waitFor(() => expect(pending).toBeDefined());
    fireEvent.click(
      within(screen.getByRole('complementary', { name: 'Trace' })).getByRole('button', {
        name: 'Close',
      })
    );
    expect(pending?.aborted).toBe(true);
    traceAnswer = 'refuse';
    fireEvent.click(screen.getByRole('button', { name: 'charge, checkout' }));
    const trace = await screen.findByRole('complementary', { name: 'Trace' });
    expect(await within(trace).findByRole('alert')).toHaveTextContent('Telemetry is busy');
    // The refusal holds the page: Next page comes back once its 30 s have passed.
    expect(screen.queryByRole('button', { name: 'Next page' })).toBeNull();
    vi.setSystemTime(Date.now() + 30_000);
    fireEvent.click(await screen.findByRole('button', { name: 'Next page' }, { timeout: 2000 }));
    expect(await screen.findByText(/could not run the query/)).toBeVisible();
    fireEvent.click(within(trace).getByRole('button', { name: 'Close' }));
    fireEvent.click(screen.getByRole('button', { name: 'charge, checkout' }));
    const kept = await screen.findByRole('complementary', { name: 'Trace' });
    expect(within(kept).getByRole('alert')).toHaveTextContent('Telemetry is busy');
    await new Promise((resolve) => setTimeout(resolve, 50));
    expect(traceCalls()).toHaveLength(2);
    traceAnswer = 'spans';
    run();
    await waitFor(() =>
      expect(screen.queryByRole('complementary', { name: 'Trace' })).not.toBeInTheDocument()
    );
    fireEvent.click(await screen.findByRole('button', { name: 'charge, checkout' }));
    const fresh = await screen.findByRole('complementary', { name: 'Trace' });
    expect(await within(fresh).findByRole('group', { name: 'Trace waterfall' })).toBeVisible();
    expect(traceCalls()).toHaveLength(3);
  } finally {
    vi.useRealTimers();
    query.mockReset();
  }
});

it('keeps a pending span trace through a pending or failed continuation; a new page or run aborts it and never shows its answer', async () => {
  const other = {
    ...spanRow,
    id: 'span-a',
    fields: { ...spanRow.fields, span_id: 'span-a', trace_id: 'trace-2' },
  };
  const traces: Array<{ signal?: AbortSignal; resolve: (value: unknown) => void }> = [];
  const pages: Array<{ resolve: (value: unknown) => void; reject: (error: unknown) => void }> = [];
  query.mockImplementation(({ document: sent }, options) => {
    const first = (sent.queries as Array<{ cursor?: string }> | undefined)?.[0];
    if (sent.result === 'trace') {
      return new Promise((resolve) => {
        traces.push({ signal: (options as { signal?: AbortSignal }).signal, resolve });
      }) as never;
    }
    if (first?.cursor) {
      return new Promise((resolve, reject) => pages.push({ resolve, reject })) as never;
    }
    return Promise.resolve(ok({ rows: [spanRow], nextCursor: 'next', truncated: true }));
  });
  const traceCalls = () =>
    query.mock.calls.filter(([request]) => request.document.result === 'trace');
  try {
    mount({ text: printDocument(starterSpans()) });
    run();
    fireEvent.click(await screen.findByRole('button', { name: 'charge, checkout' }));
    await waitFor(() => expect(traces).toHaveLength(1));

    fireEvent.click(screen.getByRole('button', { name: 'Next page' }));
    await waitFor(() => expect(pages).toHaveLength(1));
    expect(screen.getByRole('complementary', { name: 'Trace' })).toBeVisible();
    expect(traces[0].signal?.aborted).toBe(false);
    pages[0].reject(new Error('network gone'));
    expect(await screen.findByText(/could not run the query/)).toBeVisible();
    expect(screen.getByRole('complementary', { name: 'Trace' })).toBeVisible();
    expect(traces[0].signal?.aborted).toBe(false);
    expect(traceCalls()).toHaveLength(1);

    fireEvent.click(screen.getByRole('button', { name: 'Try again' }));
    await waitFor(() => expect(pages).toHaveLength(2));
    pages[1].resolve(ok({ rows: [other] }));
    await waitFor(() => expect(traces[0].signal?.aborted).toBe(true));
    expect(screen.queryByRole('complementary', { name: 'Trace' })).not.toBeInTheDocument();
    traces[0].resolve(twoSpans);

    fireEvent.click(await screen.findByRole('button', { name: 'charge, checkout' }));
    await waitFor(() => expect(traces).toHaveLength(2));
    expect(traceCalls()[1][0].document).toMatchObject({ traceId: 'trace-2' });
    expect(
      within(screen.getByRole('complementary', { name: 'Trace' })).queryByRole('alert')
    ).toBeNull();
    run();
    await waitFor(() => expect(traces[1].signal?.aborted).toBe(true));
    traces[1].resolve(twoSpans);
    await screen.findByRole('button', { name: 'charge, checkout' });
    await new Promise((resolve) => setTimeout(resolve, 50));
    expect(screen.queryByRole('group', { name: 'Trace waterfall' })).not.toBeInTheDocument();
    expect(traceCalls()).toHaveLength(2);
  } finally {
    query.mockReset();
  }
});

it('explains an opened span trace with a missing duration without drawing or reading again', async () => {
  query.mockResolvedValueOnce(ok({ rows: [spanRow] })).mockResolvedValueOnce(
    ok({
      spans: [
        {
          id: 'span-b',
          parent: '',
          start: '2026-11-28T10:30:00.000000Z',
          name: 'charge',
          service: 'checkout',
          status: 'error',
        },
      ],
      truncated: false,
    })
  );
  mount({ text: printDocument(starterSpans()) });
  run();
  fireEvent.click(await screen.findByRole('button', { name: 'charge, checkout' }));
  const trace = await screen.findByRole('complementary', { name: 'Trace' });
  expect(await within(trace).findByRole('alert')).toHaveTextContent(
    'This trace can’t be drawn because a span has no valid start time or duration.'
  );
  expect(within(trace).queryByRole('group', { name: 'Trace waterfall' })).not.toBeInTheDocument();
  expect(within(trace).queryByRole('button', { name: /Try Again/ })).not.toBeInTheDocument();
  await new Promise((resolve) => setTimeout(resolve, 50));
  expect(query).toHaveBeenCalledTimes(2);
});

it('aborts a pending span trace when the trace over a phone closes with Escape, and returns focus to the row', async () => {
  const media = window.matchMedia;
  // A phone: narrower than 1024 px the trace opens over the page, and the facets sit in a sheet.
  window.matchMedia = ((query: string) => ({
    matches: query === '(width < 48rem)',
    media: query,
    onchange: null,
    addEventListener: () => undefined,
    removeEventListener: () => undefined,
    addListener: () => undefined,
    removeListener: () => undefined,
    dispatchEvent: () => false,
  })) as typeof window.matchMedia;
  let signal: AbortSignal | undefined;
  query.mockResolvedValueOnce(ok({ rows: [spanRow] })).mockImplementationOnce(
    (_body, options) =>
      new Promise(() => {
        signal = (options as { signal?: AbortSignal }).signal;
      }) as never
  );
  try {
    mount({ text: printDocument(starterSpans()) });
    run();
    const opener = await screen.findByRole('button', { name: 'charge, checkout' });
    opener.focus();
    fireEvent.click(opener);
    const panel = await screen.findByRole('dialog', { name: 'Trace' });
    expect(screen.queryByRole('complementary', { name: 'Trace' })).not.toBeInTheDocument();
    await waitFor(() => expect(signal).toBeDefined());
    // Focus moves into the sheet, and the page under it takes none.
    await waitFor(() => expect(panel).toContainElement(document.activeElement as HTMLElement));
    expect(screen.queryByRole('button', { name: 'charge, checkout' })).not.toBeInTheDocument();
    fireEvent.keyDown(document.activeElement ?? panel, { key: 'Escape' });
    await waitFor(() =>
      expect(screen.queryByRole('dialog', { name: 'Trace' })).not.toBeInTheDocument()
    );
    expect(signal?.aborted).toBe(true);
    await waitFor(() =>
      expect(screen.getByRole('button', { name: 'charge, checkout' })).toHaveFocus()
    );
  } finally {
    window.matchMedia = media;
  }
});

it('explains a span trace window that has not started yet and sends no read', async () => {
  const ahead = {
    ...spanRow,
    fields: { ...spanRow.fields, timestamp: '2099-01-01T00:00:00.000Z' },
  };
  query.mockResolvedValueOnce(ok({ rows: [ahead] }));
  mount({ text: printDocument(starterSpans()) });
  run();
  fireEvent.click(await screen.findByRole('button', { name: 'charge, checkout' }));
  const trace = await screen.findByRole('complementary', { name: 'Trace' });
  expect(within(trace).getByText(/This span is at least an hour after now/)).toBeVisible();
  await new Promise((resolve) => setTimeout(resolve, 50));
  expect(query).toHaveBeenCalledTimes(1);
});

const facetWindow = { start: '2026-11-28T10:00:00.654322Z', end: '2026-11-28T11:00:00.654322Z' };
const facetsTop = {
  'service.name': [{ value: 'checkout', count: 8, share: 0.6667 }],
  'span.name': [{ value: 'charge', count: 3, share: 0.25 }],
  kind: [{ value: 'server', count: 5, share: 0.4167 }],
  status: [{ value: 'error', count: 12, share: 1 }],
  'http.route': [],
  'http.response.status_code': [{ value: '502', count: 2, share: 0.1667 }],
};
const durationBuckets = [
  { lower: 0, upper: 0, count: 2 },
  { lower: 8, upper: 16, count: 4 },
  { lower: 16, upper: 32, count: 3 },
  { lower: 32, upper: 64, count: 0 },
  { lower: 64, upper: 128, count: 3 },
];

/** Answers each read by its result type, so the parallel facet reads can come in any order. */
function answerTraces(
  overrides: Partial<Record<'raw' | 'fields' | 'distribution', () => Promise<unknown>>> = {}
) {
  sdkQuery.mockImplementation((request) => {
    const result = String(request.document.result) as 'raw' | 'fields' | 'distribution';
    const override = overrides[result];
    if (override) {
      return override() as never;
    }
    if (result === 'fields') {
      return Promise.resolve(
        ok({
          fields: {},
          matched: 12,
          top: facetsTop,
          truncated: true,
          truncatedFields: ['span.name', 'http.route'],
        })
      );
    }
    if (result === 'distribution') {
      return Promise.resolve(ok({ buckets: durationBuckets }));
    }
    return Promise.resolve(ok({ rows: [spanRow] }));
  });
}

function tracesWith(filter?: string): ExploreDocument {
  const starter = starterSpans();
  return { ...starter, queries: [{ ...starter.queries[0], ...(filter ? { filter } : {}) }] };
}

function documentsOfType(result: string) {
  return sdkQuery.mock.calls
    .map(([request]) => request.document)
    .filter((document) => document.result === result) as Array<
    ExploreDocument & { queries: Array<{ filter?: string; select?: string[] }> }
  >;
}

it('reads facets with every run the Traces tab can edit, never for a StructQL-only traces query, and links carry no flag', async () => {
  expect([...writeExploreLink(starterSpans()).keys()]).toEqual(['q']);
  const link = readExploreLink(
    new URLSearchParams({ q: JSON.stringify(starterSpans()), facets: '1', volume: '1' })
  );
  expect(link).toEqual({ text: JSON.stringify(starterSpans()) });
  answerTraces();
  mount(link);
  expect(screen.queryByRole('checkbox', { name: 'Facets' })).not.toBeInTheDocument();
  expect(await screen.findByRole('complementary', { name: 'Facets' })).toBeVisible();
  await waitFor(() => expect(sdkQuery).toHaveBeenCalledTimes(4));
  expect(sdkQuery.mock.calls.map(([request]) => request.document.result)).toEqual(
    expect.arrayContaining(['raw', 'fields', 'distribution', 'time_series'])
  );
  const onlyStructql = {
    ...starterSpans(),
    queries: [{ ...starterSpans().queries[0], select: ['span.name', 'attributes'] }],
  };
  edit(onlyStructql);
  run();
  await waitFor(() => expect(sdkQuery).toHaveBeenCalledTimes(5));
  await new Promise((resolve) => setTimeout(resolve, 50));
  expect(sdkQuery).toHaveBeenCalledTimes(5);
  expect(sdkQuery.mock.calls[4][0].document).toEqual(onlyStructql);
  expect(screen.queryByRole('complementary', { name: 'Facets' })).not.toBeInTheDocument();
  expect(screen.queryByRole('group', { name: 'Span duration' })).not.toBeInTheDocument();
});

it('sends one fields read and one logarithmic duration read with the run filter over its window', async () => {
  answerTraces();
  const filter = "status = 'error'";
  mount({ text: printDocument(tracesWith(filter)) });
  const facets = await screen.findByRole('complementary', { name: 'Facets' });
  expect(await within(facets).findByText('12')).toBeVisible();
  expect(
    within(facets).getByText('span.name, http.route have more than 10 values; showing the top 10.')
  ).toBeVisible();
  expect(within(facets).getByRole('button', { name: 'kind server: 5' })).toBeVisible();
  const histogram = screen.getByRole('group', { name: 'Span duration' });
  expect(await within(histogram).findByText(/12 spans/)).toBeVisible();
  expect(sdkQuery).toHaveBeenCalledTimes(4);
  expect(sdkQuery.mock.calls[0][0].document).toEqual(tracesWith(filter));
  expect(documentsOfType('fields')).toEqual([
    {
      version: 'struct-condition/1',
      kind: 'query',
      result: 'fields',
      range: facetWindow,
      queries: [
        {
          name: 'spans',
          signal: 'traces',
          filter,
          select: [
            'service.name',
            'span.name',
            'kind',
            'status',
            'http.route',
            'http.response.status_code',
          ],
          limit: 10,
        },
      ],
    },
  ]);
  expect(documentsOfType('distribution')).toEqual([
    {
      version: 'struct-condition/1',
      kind: 'query',
      result: 'distribution',
      field: 'duration',
      scale: 'log',
      range: facetWindow,
      queries: [{ name: 'spans', signal: 'traces', filter }],
    },
  ]);
  fireEvent.change(within(facets).getByRole('textbox', { name: 'Add a field' }), {
    target: { value: 'db.system' },
  });
  fireEvent.click(within(facets).getByRole('button', { name: 'Add facet' }));
  expect(within(facets).getByText('Added and removed fields apply on the next run.')).toBeVisible();
  await new Promise((resolve) => setTimeout(resolve, 50));
  expect(sdkQuery).toHaveBeenCalledTimes(4);
  run();
  await waitFor(() => expect(documentsOfType('fields')).toHaveLength(2));
  expect(documentsOfType('fields')[1].queries[0].select).toEqual([
    'service.name',
    'span.name',
    'kind',
    'status',
    'http.route',
    'http.response.status_code',
    'db.system',
  ]);
});

it('adds a clicked facet value to the filter and runs, Alt-click or the minus excludes it, and the service picker and reader text stay', async () => {
  answerTraces();
  const own = "status = 'error' OR status = 'unset'";
  mount({
    text: printDocument(tracesWith(`service.name = 'checkout' AND (${own})`)),
  });
  const facets = await screen.findByRole('complementary', { name: 'Facets' });
  fireEvent.click(await within(facets).findByRole('button', { name: 'kind server: 5' }));
  const filterBox = screen.getByRole('textbox', { name: 'Filter' });
  expect(filterBox).toHaveValue(`(${own}) AND kind = 'server'`);
  expect(screen.getByRole('combobox', { name: 'Service' })).toHaveTextContent('checkout');
  await waitFor(() => expect(documentsOfType('raw')).toHaveLength(2));
  const clicked = `service.name = 'checkout' AND ((${own}) AND kind = 'server')`;
  expect(documentsOfType('raw')[1].queries[0].filter).toBe(clicked);
  await waitFor(() => expect(documentsOfType('fields')).toHaveLength(2));
  expect(documentsOfType('fields')[1].queries[0].filter).toBe(clicked);
  const status = await within(facets).findByRole('button', {
    name: 'http.response.status_code 502: 2',
  });
  fireEvent.click(status, { altKey: true });
  expect(filterBox).toHaveValue(
    `(${own}) AND kind = 'server' AND http.response.status_code != '502'`
  );
  await waitFor(() => expect(documentsOfType('raw')).toHaveLength(3));
  fireEvent.click(await within(facets).findByRole('button', { name: 'Exclude span.name charge' }));
  expect(filterBox).toHaveValue(
    `(${own}) AND kind = 'server' AND http.response.status_code != '502' AND span.name != 'charge'`
  );
  await waitFor(() => expect(documentsOfType('raw')).toHaveLength(4));
});

it('brushes the exact duration edges, including the tail, and lets the keyboard select one bucket', async () => {
  answerTraces();
  mount({ text: printDocument(tracesWith()) });
  const histogram = await screen.findByRole('group', { name: 'Span duration' });
  await within(histogram).findByText(/12 spans/);
  const bars = screen.getByTestId('duration-bars');
  const rect = () =>
    ({ left: 0, width: 400, top: 0, height: 80, right: 400, bottom: 80 }) as DOMRect;
  bars.getBoundingClientRect = rect;
  fireEvent.pointerDown(bars, { button: 0, clientX: 50, pointerId: 1 });
  fireEvent.pointerMove(bars, { clientX: 250, pointerId: 1 });
  fireEvent.pointerUp(bars, { clientX: 250, pointerId: 1 });
  const filterBox = screen.getByRole('textbox', { name: 'Filter' });
  expect(filterBox).toHaveValue('duration >= 8 AND duration < 64');
  await waitFor(() => expect(documentsOfType('raw')).toHaveLength(2));
  expect(documentsOfType('raw')[1].queries[0].filter).toBe('duration >= 8 AND duration < 64');
  fireEvent.change(filterBox, { target: { value: '' } });
  const after = await screen.findByRole('group', { name: 'Span duration' });
  await within(after).findByText(/12 spans/);
  const again = screen.getByTestId('duration-bars');
  again.getBoundingClientRect = rect;
  fireEvent.pointerDown(again, { button: 0, clientX: 390, pointerId: 2 });
  fireEvent.pointerUp(again, { clientX: 150, pointerId: 2 });
  expect(filterBox).toHaveValue('duration >= 16 AND duration < 128');
  await waitFor(() => expect(documentsOfType('raw')).toHaveLength(3));
  fireEvent.change(filterBox, { target: { value: "status = 'error'" } });
  await within(await screen.findByRole('group', { name: 'Span duration' })).findByText(/12 spans/);
  const first = screen.getByRole('button', { name: '8 ms to under 16 ms: 4 spans' });
  const next = screen.getByRole('button', { name: '16 ms to under 32 ms: 3 spans' });
  expect(first).toHaveAttribute('tabindex', '0');
  expect(next).toHaveAttribute('tabindex', '-1');
  fireEvent.keyDown(first, { key: 'ArrowRight' });
  expect(next).toHaveFocus();
  fireEvent.click(next);
  expect(filterBox).toHaveValue("status = 'error' AND duration >= 16 AND duration < 32");
  await waitFor(() => expect(documentsOfType('raw')).toHaveLength(4));
});

it.each(refusals)(
  'keeps the rows when facets or durations are refused with $label, then retries the same read',
  async ({ refuse, message, seconds }) => {
    let fieldsCalls = 0;
    let distributionCalls = 0;
    answerTraces({
      fields: () =>
        ++fieldsCalls === 1
          ? refuse()
          : Promise.resolve(ok({ fields: {}, matched: 12, top: facetsTop, truncated: true })),
      distribution: () =>
        ++distributionCalls === 1 ? refuse() : Promise.resolve(ok({ buckets: durationBuckets })),
    });
    try {
      mount({ text: printDocument(tracesWith()) });
      const facets = await screen.findByRole('complementary', { name: 'Facets' });
      const histogram = screen.getByRole('group', { name: 'Span duration' });
      expect(await within(facets).findByRole('alert')).toHaveTextContent(message);
      expect(await within(histogram).findByRole('alert')).toHaveTextContent(message);
      expect(within(facets).getByRole('button', { name: /Try Again in \ds/ })).toBeDisabled();
      expect(within(histogram).getByRole('button', { name: /Try Again in \ds/ })).toBeDisabled();
      expect(screen.getByText('charge')).toBeVisible();
      vi.setSystemTime(Date.now() + seconds * 1000);
      fireEvent.click(
        await within(facets).findByRole('button', { name: 'Try Again' }, { timeout: 2000 })
      );
      expect(await within(facets).findByRole('button', { name: 'kind server: 5' })).toBeVisible();
      expect(within(facets).getByText(/Some fields have more than 10 values/)).toBeVisible();
      expect(within(histogram).getByRole('alert')).toBeVisible();
      fireEvent.click(
        await within(histogram).findByRole('button', { name: 'Try Again' }, { timeout: 2000 })
      );
      expect(await within(histogram).findByText(/12 spans/)).toBeVisible();
      const fields = documentsOfType('fields');
      const distributions = documentsOfType('distribution');
      expect(fields).toHaveLength(2);
      expect(fields[1]).toEqual(fields[0]);
      expect(distributions).toHaveLength(2);
      expect(distributions[1]).toEqual(distributions[0]);
      expect(documentsOfType('raw')).toHaveLength(1);
    } finally {
      vi.useRealTimers();
    }
  }
);

it('aborts pending facet and duration reads on a new run and never shows their late answers', async () => {
  const signals: AbortSignal[] = [];
  const late: Array<() => void> = [];
  let round = 0;
  sdkQuery.mockImplementation((request, options) => {
    const result = request.document.result;
    if (result === 'raw') {
      round += 1;
      return Promise.resolve(ok({ rows: [spanRow] })) as never;
    }
    if (result === 'time_series') {
      return Promise.resolve(ok({ points: [] })) as never;
    }
    if (round === 1) {
      signals.push(options?.signal as AbortSignal);
      return new Promise((resolve) => {
        late.push(() =>
          resolve(
            result === 'fields'
              ? ok({
                  fields: {},
                  matched: 99,
                  top: { ...facetsTop, kind: [{ value: 'stale', count: 99, share: 1 }] },
                })
              : ok({ buckets: [{ lower: 0, upper: 999, count: 99 }] })
          )
        );
      }) as never;
    }
    return (
      result === 'fields'
        ? Promise.resolve(ok({ fields: {}, matched: 12, top: facetsTop }))
        : Promise.resolve(ok({ buckets: durationBuckets }))
    ) as never;
  });
  mount({ text: printDocument(tracesWith()) });
  await waitFor(() => expect(signals).toHaveLength(2));
  run();
  const facets = await screen.findByRole('complementary', { name: 'Facets' });
  expect(await within(facets).findByRole('button', { name: 'kind server: 5' })).toBeVisible();
  expect(signals.every((signal) => signal.aborted)).toBe(true);
  act(() => late.forEach((answer) => answer()));
  await new Promise((resolve) => setTimeout(resolve, 50));
  expect(within(facets).queryByText('stale')).not.toBeInTheDocument();
  expect(screen.queryByText(/99 spans/)).not.toBeInTheDocument();
});

function refusedFields(...problems: string[]) {
  return Promise.resolve({ ...ok({}), data: { ok: false, errors: problems } });
}

it('keeps an inclusive exact-zero filter separate from the positive log axis', async () => {
  answerTraces({
    distribution: () => Promise.resolve(ok({ buckets: [{ lower: 0, upper: 0, count: 1 }] })),
  });
  mount({ text: printDocument(tracesWith()) });
  const histogram = await screen.findByRole('group', { name: 'Span duration' });
  await within(histogram).findByText(/1 span$/);
  expect(screen.queryByTestId('duration-bars')).not.toBeInTheDocument();
  fireEvent.click(within(histogram).getByRole('button', { name: '0 ms: 1 span' }));
  const filterBox = screen.getByRole('textbox', { name: 'Filter' });
  expect(filterBox).toHaveValue('duration >= 0 AND duration <= 0');
  await waitFor(() => expect(documentsOfType('raw')).toHaveLength(2));
  expect(documentsOfType('raw')[1].queries[0].filter).toBe('duration >= 0 AND duration <= 0');
});

it('filters a timestamp facet by its Unix seconds with every fraction digit, and keeps attributes.timestamp as text', async () => {
  answerTraces({
    fields: () =>
      Promise.resolve(
        ok({
          fields: {},
          matched: 2,
          top: {
            ...facetsTop,
            timestamp: [{ value: '2026-11-28T10:00:00.654322Z', count: 1, share: 0.5 }],
            'attributes.timestamp': [{ value: '2026-11-28T10:00:00Z', count: 1, share: 0.5 }],
          },
        })
      ),
  });
  mount({ text: printDocument(tracesWith()) });
  await screen.findByRole('complementary', { name: 'Facets' });
  for (const field of ['timestamp', 'attributes.timestamp']) {
    fireEvent.change(screen.getByRole('textbox', { name: 'Add a field' }), {
      target: { value: field },
    });
    fireEvent.click(screen.getByRole('button', { name: 'Add facet' }));
  }
  run();
  const facets = await screen.findByRole('complementary', { name: 'Facets' });
  fireEvent.click(
    await within(facets).findByRole('button', { name: 'timestamp 2026-11-28T10:00:00.654322Z: 1' })
  );
  const filterBox = screen.getByRole('textbox', { name: 'Filter' });
  expect(filterBox).toHaveValue('timestamp = 1795860000.654322');
  await waitFor(() => expect(documentsOfType('raw')).toHaveLength(3));
  fireEvent.click(
    await within(facets).findByRole('button', {
      name: 'Exclude attributes.timestamp 2026-11-28T10:00:00Z',
    })
  );
  expect(filterBox).toHaveValue(
    "timestamp = 1795860000.654322 AND attributes.timestamp != '2026-11-28T10:00:00Z'"
  );
  fireEvent.click(
    await within(facets).findByRole('button', { name: 'timestamp 2026-11-28T10:00:00.654322Z: 1' }),
    { altKey: true }
  );
  expect(filterBox).toHaveValue(
    "timestamp = 1795860000.654322 AND attributes.timestamp != '2026-11-28T10:00:00Z' AND timestamp != 1795860000.654322"
  );
});

it('removes an added field the server refused even though its facets read failed, and the next run reads facets again', async () => {
  const problem = "queries[spans].select: unknown field 'attributes.nope' for traces";
  answerTraces({
    fields: () =>
      documentsOfType('fields').slice(-1)[0]?.queries[0].select?.includes('attributes.nope')
        ? refusedFields(problem)
        : Promise.resolve(ok({ fields: {}, matched: 12, top: facetsTop })),
  });
  mount({ text: printDocument(tracesWith()) });
  run();
  const facets = await screen.findByRole('complementary', { name: 'Facets' });
  await within(facets).findByRole('button', { name: 'kind server: 5' });
  fireEvent.change(within(facets).getByRole('textbox', { name: 'Add a field' }), {
    target: { value: 'attributes.nope' },
  });
  fireEvent.click(within(facets).getByRole('button', { name: 'Add facet' }));
  run();
  expect(await within(facets).findByRole('alert')).toHaveTextContent('unknown field');
  expect(screen.getByText('charge')).toBeVisible();
  expect(documentsOfType('fields')).toHaveLength(2);
  fireEvent.click(within(facets).getByRole('button', { name: 'Remove facet attributes.nope' }));
  await new Promise((resolve) => setTimeout(resolve, 50));
  expect(documentsOfType('fields')).toHaveLength(2);
  run();
  expect(await within(facets).findByRole('button', { name: 'kind server: 5' })).toBeVisible();
  expect(documentsOfType('fields')).toHaveLength(3);
  expect(documentsOfType('fields')[2].queries[0].select).not.toContain('attributes.nope');
});

it('reads an added field the filter language cannot name, but its values stay read-only', async () => {
  answerTraces({
    fields: () =>
      Promise.resolve(
        ok({
          fields: {},
          matched: 12,
          top: {
            ...facetsTop,
            'attributes.feature flag': [{ value: 'enabled', count: 4, share: 0.3333 }],
          },
        })
      ),
  });
  mount({ text: printDocument(tracesWith()) });
  run();
  const facets = await screen.findByRole('complementary', { name: 'Facets' });
  await within(facets).findByRole('button', { name: 'kind server: 5' });
  fireEvent.change(within(facets).getByRole('textbox', { name: 'Add a field' }), {
    target: { value: 'attributes.feature flag' },
  });
  fireEvent.click(within(facets).getByRole('button', { name: 'Add facet' }));
  run();
  const value = await within(facets).findByRole('button', {
    name: 'attributes.feature flag enabled: 4',
  });
  expect(documentsOfType('fields')[1].queries[0].select).toContain('attributes.feature flag');
  expect(value).toBeDisabled();
  expect(
    within(facets).queryByRole('button', { name: 'Exclude attributes.feature flag enabled' })
  ).not.toBeInTheDocument();
  const calls = sdkQuery.mock.calls.length;
  fireEvent.click(value);
  fireEvent.click(value, { altKey: true });
  await new Promise((resolve) => setTimeout(resolve, 50));
  expect(sdkQuery).toHaveBeenCalledTimes(calls);
  expect(screen.getByRole('textbox', { name: 'Filter' })).toHaveValue('');
});

it.each([
  ['with Observation encodings, read only', true],
  ['in an OpenTelemetry-only workspace, pickable', false],
])('shows refs and field states %s', async (_, existsOnly) => {
  const metadata = ['struct.capture.refs', 'attributes.struct.capture.field_states'];
  answerTraces({
    fields: () =>
      Promise.resolve(
        ok({
          fields: {},
          matched: 12,
          top: {
            ...facetsTop,
            'struct.capture.refs': [{ value: '[{"observation_id":"o"}]', count: 2, share: 0.1667 }],
            'attributes.struct.capture.field_states': [
              { value: '{"amount":"truncated"}', count: 1, share: 0.0833 },
            ],
          },
          ...(existsOnly ? { existsOnlyFields: metadata } : {}),
        })
      ),
  });
  mount({ text: printDocument(tracesWith()) });
  run();
  const facets = await screen.findByRole('complementary', { name: 'Facets' });
  await within(facets).findByRole('button', { name: 'kind server: 5' });
  for (const field of metadata) {
    fireEvent.change(within(facets).getByRole('textbox', { name: 'Add a field' }), {
      target: { value: field },
    });
    fireEvent.click(within(facets).getByRole('button', { name: 'Add facet' }));
  }
  run();
  const refs = await within(facets).findByRole('button', {
    name: 'struct.capture.refs [{"observation_id":"o"}]: 2',
  });
  const states = within(facets).getByRole('button', {
    name: 'attributes.struct.capture.field_states {"amount":"truncated"}: 1',
  });
  expect(documentsOfType('fields')[1].queries[0].select).toEqual(expect.arrayContaining(metadata));
  if (!existsOnly) {
    expect(refs).toBeEnabled();
    expect(states).toBeEnabled();
    fireEvent.click(states, { altKey: true });
    expect(screen.getByRole('textbox', { name: 'Filter' })).toHaveValue(
      'attributes.struct.capture.field_states != \'{"amount":"truncated"}\''
    );
    return;
  }
  expect(refs).toBeDisabled();
  expect(states).toBeDisabled();
  expect(within(facets).queryByRole('button', { name: /^Exclude .*struct\.capture/ })).toBeNull();
  const calls = sdkQuery.mock.calls.length;
  for (const value of [refs, states]) {
    fireEvent.click(value);
    fireEvent.click(value, { altKey: true });
  }
  await new Promise((resolve) => setTimeout(resolve, 50));
  expect(sdkQuery).toHaveBeenCalledTimes(calls);
  expect(screen.getByRole('textbox', { name: 'Filter' })).toHaveValue('');
});

it('shows the pending-fields notice whenever the field selection differs from the last run, including after removing the last added field', async () => {
  answerTraces();
  mount({ text: printDocument(tracesWith()) });
  run();
  const facets = await screen.findByRole('complementary', { name: 'Facets' });
  await within(facets).findByRole('button', { name: 'kind server: 5' });
  const notice = 'Added and removed fields apply on the next run.';
  expect(within(facets).queryByText(notice)).not.toBeInTheDocument();
  fireEvent.change(within(facets).getByRole('textbox', { name: 'Add a field' }), {
    target: { value: 'db.system' },
  });
  fireEvent.click(within(facets).getByRole('button', { name: 'Add facet' }));
  expect(within(facets).getByText(notice)).toBeVisible();
  fireEvent.click(within(facets).getByRole('button', { name: 'Remove facet db.system' }));
  expect(within(facets).queryByText(notice)).not.toBeInTheDocument();
  fireEvent.change(within(facets).getByRole('textbox', { name: 'Add a field' }), {
    target: { value: 'db.system' },
  });
  fireEvent.click(within(facets).getByRole('button', { name: 'Add facet' }));
  run();
  await waitFor(() => expect(documentsOfType('fields')).toHaveLength(2));
  await waitFor(() => expect(within(facets).queryByText(notice)).not.toBeInTheDocument());
  fireEvent.click(within(facets).getByRole('button', { name: 'Remove facet db.system' }));
  expect(within(facets).getByText(notice)).toBeVisible();
  expect(
    within(facets).queryByRole('list', { name: 'Added facet fields' })
  ).not.toBeInTheDocument();
});

it('reads the default facets again without HTTP fields the workspace lacks, and shows those with no values', async () => {
  answerTraces({
    fields: () =>
      documentsOfType('fields').slice(-1)[0]?.queries[0].select?.includes('http.route')
        ? refusedFields(
            "queries[spans].select: unknown field 'http.route' for traces",
            "queries[spans].select: unknown field 'http.response.status_code' for traces"
          )
        : Promise.resolve(
            ok({ fields: {}, matched: 12, top: { kind: facetsTop.kind, status: facetsTop.status } })
          ),
  });
  mount({ text: printDocument(tracesWith()) });
  run();
  const facets = await screen.findByRole('complementary', { name: 'Facets' });
  expect(await within(facets).findByRole('button', { name: 'kind server: 5' })).toBeVisible();
  expect(within(facets).queryByRole('alert')).not.toBeInTheDocument();
  expect(
    within(within(facets).getByRole('region', { name: 'Facet http.route' })).getByText('No values')
  ).toBeVisible();
  const reads = documentsOfType('fields');
  expect(reads).toHaveLength(2);
  expect(reads[1]).toEqual({
    ...reads[0],
    queries: [{ ...reads[0].queries[0], select: ['service.name', 'span.name', 'kind', 'status'] }],
  });
});

it('keeps a facets refusal when an added field is unknown beside a missing default', async () => {
  answerTraces({
    fields: () =>
      refusedFields(
        "queries[spans].select: unknown field 'http.route' for traces",
        "queries[spans].select: unknown field 'attributes.nope' for traces"
      ),
  });
  mount({ text: printDocument(tracesWith()) });
  run();
  const facets = await screen.findByRole('complementary', { name: 'Facets' });
  await within(facets).findByRole('alert');
  fireEvent.change(within(facets).getByRole('textbox', { name: 'Add a field' }), {
    target: { value: 'attributes.nope' },
  });
  fireEvent.click(within(facets).getByRole('button', { name: 'Add facet' }));
  run();
  await waitFor(() => expect(documentsOfType('fields')).toHaveLength(2));
  expect(await within(facets).findByRole('alert')).toHaveTextContent('attributes.nope');
  await new Promise((resolve) => setTimeout(resolve, 50));
  expect(documentsOfType('fields')).toHaveLength(2);
});
