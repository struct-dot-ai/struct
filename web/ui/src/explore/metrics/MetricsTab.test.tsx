import { onlineManager, QueryClient, QueryClientProvider } from '@tanstack/react-query';
import { act, cleanup, fireEvent, render, screen, waitFor, within } from '@testing-library/react';
import { MemoryRouter, Route, Routes, useLocation } from 'react-router-dom';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import {
  type ApiAnswer,
  type ChartPlot,
  describeTelemetry,
  HttpError,
  HttpHeaders,
  logger,
  permission,
  queryTelemetry,
  readMetricLabels,
  type TelemetryQueryAnswer as TelemetryQueryResponse,
  testDashboards,
  WithExplore,
} from '../test/source';
import type { PlotOverlay } from '../source';
import {
  parseExploreDocument,
  printDocument,
  readExploreLink,
  type ExploreDocument,
  type ExploreLink,
} from '../../telemetry/explore-document';
import { metricsReady, readMetrics, starterMetrics } from '../../telemetry/explore-metrics';
import { ExplorePage } from '../ExplorePage';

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
const windowEnd = '2026-11-28T11:00:00.654321Z';

function ok(result: Record<string, unknown>): ApiAnswer<TelemetryQueryResponse> {
  return {
    data: { ok: true, errors: [], result, evalTime: windowEnd },
    status: 200,
    statusText: 'OK',
    headers: {},
  };
}

/** Where Create monitor lands: the new monitor form's address, with what it carries. */
function NewMonitor() {
  return <output aria-label="New monitor">{useLocation().search}</output>;
}

/** `Date.now` moved on from now by whole seconds; the countdowns read it within a second. */
function movedClock() {
  const start = Date.now();
  const clock = vi.spyOn(Date, 'now');
  return {
    to: (seconds: number) => clock.mockReturnValue(start + seconds * 1000),
    restore: () => clock.mockRestore(),
  };
}

function tooMany(seconds: number) {
  return httpFailure(429, { detail: 'Too many queries' }, { 'retry-after': String(seconds) });
}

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

function mount(
  initial: ExploreLink = { text: printDocument(starterMetrics()) },
  { dashboards = false, update = false }: { dashboards?: boolean; update?: boolean } = {}
) {
  const document = parseExploreDocument(initial.text);
  const metrics = readMetrics(document);
  openingPending = !initial.problem && document !== null && (!metrics || metricsReady(metrics));
  const client = new QueryClient();
  return render(
    <QueryClientProvider client={client}>
      <MemoryRouter initialEntries={['/explore']}>
        <Routes>
          <Route
            path="/explore"
            element={
              <WithExplore Plot={Plot}>
                <ExplorePage
                  initial={initial}
                  dashboards={dashboards ? testDashboards({ update }) : undefined}
                />
              </WithExplore>
            }
          />
          <Route path="/monitors/new" element={<NewMonitor />} />
        </Routes>
      </MemoryRouter>
    </QueryClientProvider>
  );
}

function run() {
  fireEvent.click(screen.getByRole('button', { name: 'Run query' }));
}

beforeEach(() => {
  // Pin Date shortly after the fixtures' timestamps so brush zoom stays inside the 30-day
  // lookback while real-time retry countdowns can still advance.
  vi.useFakeTimers({ toFake: ['Date'], shouldAdvanceTime: true });
  vi.setSystemTime(new Date('2026-11-30T10:00:00Z'));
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

afterEach(() => {
  vi.useRealTimers();
});

/** Turns the open tab's StructQL switch on. */
function structql() {
  const open = screen
    .getAllByRole('button', { name: 'StructQL' })
    .find((button) => button.closest('[hidden]') === null);
  if (open && open.getAttribute('aria-pressed') !== 'true') {
    fireEvent.click(open);
  }
}

describe('Metrics tab', () => {
  const catalogRead = vi.mocked(describeTelemetry);
  const catalog = [
    {
      name: 'http.server.requests',
      type: 'counter',
      unit: '{request}',
      description: 'Requests served',
      labels: ['http.route', 'service.name'],
      last_seen: '2026-11-30T09:00:00Z',
      last_seen_precision: 'hour',
    },
    {
      name: 'process.memory',
      type: 'gauge',
      unit: 'By',
      description: 'Resident memory',
      labels: ['host'],
      last_seen: '2026-11-30T09:59:00Z',
      last_seen_precision: 'point',
    },
    {
      name: 'http.server.duration',
      type: 'histogram',
      unit: 'ms',
      description: 'Request latency',
      labels: ['http.route'],
    },
  ];
  const requests = {
    name: 'A',
    signal: 'metrics',
    metric: { metric: 'http.server.requests', time: 'rate', space: 'sum' },
  };
  const topDocument = {
    version: 'struct-condition/1',
    kind: 'query',
    range: { last: '1h' },
    result: 'time_series',
    step: '1m',
    queries: [{ ...requests, groupBy: ['http.route'], top: { limit: 10, by: 'avg', other: true } }],
  };

  function respond<T>(data: T): ApiAnswer<T> {
    return {
      data,
      status: 200,
      statusText: 'OK',
      headers: {},
    };
  }

  beforeEach(() => {
    permission.allowed = true;
    permission.asked = 0;
    query.mockReturnValue(new Promise(() => undefined));
    catalogRead.mockReset();
    catalogRead.mockImplementation((params) => {
      if (params.field) {
        return Promise.resolve(
          respond({
            signal: 'metrics',
            metric: catalog.find(({ name }) => name === params.field),
            series: 12,
            labels: [{ name: 'http.route', distinct_values: 2, values: ['/checkout', '/cart'] }],
          })
        );
      }
      const metrics = catalog.filter(({ name }) => !params.search || name.includes(params.search));
      return Promise.resolve(respond({ signal: 'metrics', metrics, total: metrics.length }));
    });
  });

  function draft(): ExploreDocument | null {
    structql();
    const value = screen.getByRole<HTMLTextAreaElement>('textbox', {
      name: 'StructQL document (JSON)',
    }).value;
    fireEvent.click(screen.getByRole('button', { name: 'StructQL', pressed: true }));
    return parseExploreDocument(value);
  }

  function openMetrics() {
    mount({ text: printDocument(starterMetrics()) });
  }

  async function pick(label: string, metric: string) {
    fireEvent.click(screen.getByRole('button', { name: label }));
    const list = await screen.findByRole('list', { name: 'Metrics' });
    fireEvent.click(
      within(list).getByRole('button', { name: new RegExp(`^${metric.replace(/\./g, '\\.')}`) })
    );
    await waitFor(() => expect(screen.queryByRole('list', { name: 'Metrics' })).toBeNull());
  }

  async function openChartMenu() {
    fireEvent.keyDown(await screen.findByRole('button', { name: 'Chart actions' }), {
      key: 'Enter',
    });
    return screen.findByRole('menu');
  }

  it('opens on the catalog, fails a refused read with Try again, and runs a picked metric at once', async () => {
    catalogRead.mockImplementationOnce(() =>
      Promise.resolve(respond({ error: 'Code: 159. Timeout exceeded' }))
    );
    openMetrics();
    const catalogSection = screen.getByRole('region', { name: 'Metrics catalog' });
    expect(await within(catalogSection).findByRole('alert')).toHaveTextContent('Timeout exceeded');
    expect(screen.queryByText('No metrics yet.')).toBeNull();
    fireEvent.click(within(catalogSection).getByRole('button', { name: 'Try again' }));
    const memory = await within(catalogSection).findByRole('button', { name: 'process.memory' });
    expect(catalogRead).toHaveBeenCalledTimes(2);
    expect(within(catalogSection).getByText('3 metrics')).toBeVisible();
    expect(query).not.toHaveBeenCalled();
    catalogRead.mockImplementationOnce(() =>
      Promise.resolve(respond({ error: 'Code: 241. Memory limit exceeded' }))
    );
    fireEvent.click(memory);
    await waitFor(() => expect(query).toHaveBeenCalledTimes(1));
    expect(query.mock.calls[0][0].document).toMatchObject({
      queries: [
        { name: 'A', signal: 'metrics', metric: { metric: 'process.memory', time: 'avg' } },
      ],
    });
    expect(screen.queryByRole('region', { name: 'Metrics catalog' })).toBeNull();
    const row = screen.getByRole('group', { name: 'Query' });
    expect(await within(row).findByRole('alert')).toHaveTextContent('Memory limit exceeded');
    fireEvent.click(within(row).getByRole('button', { name: 'Try again' }));
    expect(await within(row).findByText('12 series')).toBeVisible();
    expect(catalogRead).toHaveBeenCalledTimes(4);
    // main's Add filter, as suggestions on the filter field: each label value the detail returned.
    const filter = within(row).getByRole('combobox', { name: 'Filter series' });
    expect(filter).toHaveAttribute('placeholder', "http.route = '…'");
    expect(
      Array.from(document.querySelectorAll(`#${filter.getAttribute('list')} option`)).map(
        (option) => option.getAttribute('value')
      )
    ).toEqual(["http.route = '/checkout'", "http.route = '/cart'"]);
    // The picker's menu shares the catalog's first read.
    await pick('Metric', 'http.server.requests');
    expect(catalogRead).toHaveBeenCalledTimes(5);
  });

  it('starts no catalog read while the Metrics tab is hidden: a search typed before leaving reads on return', async () => {
    openMetrics();
    const catalogSection = screen.getByRole('region', { name: 'Metrics catalog' });
    expect(await within(catalogSection).findByText('3 metrics')).toBeVisible();
    expect(catalogRead).toHaveBeenCalledTimes(1);
    const search = within(catalogSection).getByRole('textbox', { name: 'Search metrics' });
    fireEvent.change(search, { target: { value: 'process' } });
    // Logs opens before the search settles: the listing it comes due for waits for the tab.
    const tabs = screen.getByRole('tablist', { name: 'Explore' });
    fireEvent.click(within(tabs).getByRole('tab', { name: 'Logs' }));
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 500));
    });
    expect(catalogRead).toHaveBeenCalledTimes(1);
    fireEvent.click(within(tabs).getByRole('tab', { name: 'Metrics' }));
    await waitFor(() => expect(catalogRead).toHaveBeenCalledTimes(2));
    expect(catalogRead.mock.calls[1][0]).toEqual({ signal: 'metrics', search: 'process' });
  });

  it('picks with Enter only from the results of the text as typed, in the catalog and the picker', async () => {
    openMetrics();
    const catalogSection = screen.getByRole('region', { name: 'Metrics catalog' });
    await within(catalogSection).findByRole('button', { name: 'http.server.requests' });
    const search = within(catalogSection).getByRole('textbox', { name: 'Search metrics' });
    fireEvent.change(search, { target: { value: 'memory' } });
    // The list still holds the empty search's results: Enter waits for the typed text's own.
    fireEvent.keyDown(search, { key: 'Enter' });
    expect(query).not.toHaveBeenCalled();
    await waitFor(() => {
      expect(
        within(catalogSection).queryByRole('button', { name: 'http.server.requests' })
      ).toBeNull();
      expect(within(catalogSection).getByRole('button', { name: 'process.memory' })).toBeVisible();
    });
    // Only plain Enter picks: Enter with Shift, Alt or ⌘ (off a Mac) does nothing.
    for (const modifier of ['shiftKey', 'altKey', 'metaKey']) {
      fireEvent.keyDown(search, { key: 'Enter', [modifier]: true });
    }
    expect(query).not.toHaveBeenCalled();
    fireEvent.keyDown(search, { key: 'Enter' });
    await waitFor(() => expect(query).toHaveBeenCalledTimes(1));
    expect(query.mock.calls[0][0].document).toMatchObject({
      queries: [{ metric: { metric: 'process.memory' } }],
    });

    fireEvent.click(screen.getByRole('button', { name: 'Metric' }));
    const list = await screen.findByRole('list', { name: 'Metrics' });
    await within(list).findByRole('button', { name: /^http\.server\.requests/ });
    const find = screen.getByRole('textbox', { name: 'Find a metric' });
    fireEvent.change(find, { target: { value: 'duration' } });
    fireEvent.keyDown(find, { key: 'Enter' });
    expect(screen.getByRole('list', { name: 'Metrics' })).toBeVisible();
    expect(query).toHaveBeenCalledTimes(1);
    await waitFor(() => {
      // The list is drawn again for the new search's results.
      const shown = screen.getByRole('list', { name: 'Metrics' });
      expect(within(shown).queryByRole('button', { name: /^http\.server\.requests/ })).toBeNull();
      expect(within(shown).getByRole('button', { name: /^http\.server\.duration/ })).toBeVisible();
    });
    fireEvent.keyDown(find, { key: 'Enter', altKey: true });
    expect(screen.getByRole('list', { name: 'Metrics' })).toBeVisible();
    expect(query).toHaveBeenCalledTimes(1);
    fireEvent.keyDown(find, { key: 'Enter' });
    await waitFor(() => expect(query).toHaveBeenCalledTimes(2));
    expect(query.mock.calls[1][0].document).toMatchObject({
      queries: [{ metric: { metric: 'http.server.duration' } }],
    });
  });

  it('reads page 2 of a search apart from a search spelled like that page, and words the totals', async () => {
    const many = Array.from({ length: 30 }, (_, index) => ({
      name: `cpu.m${index}`,
      type: 'gauge',
      unit: '1',
      description: '',
      labels: [],
    }));
    catalogRead.mockImplementation((params) => {
      if (params.search === 'cpu#2') {
        const odd = [{ ...many[0], name: 'cpu#2.odd' }];
        return Promise.resolve(respond({ signal: 'metrics', metrics: odd, total: 1 }));
      }
      const page = Number(params.page ?? 1);
      const matching = many.filter(({ name }) => !params.search || name.includes(params.search));
      return Promise.resolve(
        respond({
          signal: 'metrics',
          metrics: matching.slice((page - 1) * 25, page * 25),
          total: matching.length,
        })
      );
    });
    openMetrics();
    const catalogSection = screen.getByRole('region', { name: 'Metrics catalog' });
    const search = within(catalogSection).getByRole('textbox', { name: 'Search metrics' });
    fireEvent.change(search, { target: { value: 'cpu' } });
    expect(await within(catalogSection).findByText('30 matches')).toBeVisible();
    fireEvent.click(within(catalogSection).getByRole('button', { name: 'Next page' }));
    expect(await within(catalogSection).findByRole('button', { name: 'cpu.m29' })).toBeVisible();
    fireEvent.change(search, { target: { value: 'cpu#2' } });
    expect(await within(catalogSection).findByRole('button', { name: 'cpu#2.odd' })).toBeVisible();
    expect(within(catalogSection).getByText('1 match')).toBeVisible();
    expect(catalogRead).toHaveBeenCalledWith(
      expect.objectContaining({ search: 'cpu#2' }),
      expect.anything()
    );
  });

  it('shows the parts of a partial catalog answer and leaves an unknown series count unknown', async () => {
    catalogRead.mockImplementation((params) =>
      Promise.resolve(
        respond(
          params.field
            ? {
                metric: catalog[1],
                series: 0,
                labels: [],
                discovery_notice: {
                  partial: true,
                  failed_parts: [{ signal: 'metrics', part: 'series', reason: 'timeout' }],
                },
              }
            : {
                metrics: catalog,
                total: catalog.length,
                discovery_notice: {
                  partial: true,
                  failed_parts: [{ signal: 'metrics', part: 'rollup.coverage', reason: 'memory' }],
                },
              }
        )
      )
    );
    openMetrics();
    const catalogSection = screen.getByRole('region', { name: 'Metrics catalog' });
    expect(await within(catalogSection).findByText(/rollup\.coverage \(memory\)/)).toBeVisible();
    fireEvent.click(within(catalogSection).getByRole('button', { name: 'process.memory' }));
    expect(await screen.findByText('Series count unavailable')).toBeVisible();
    expect(screen.getByText(/series \(timeout\)/)).toBeVisible();
    expect(screen.queryByText('0 series')).toBeNull();
  });

  it('lets the aggregation menu clear the time when the detail confirms a histogram the listing called a gauge', async () => {
    catalogRead.mockImplementation((params) =>
      Promise.resolve(
        respond(
          params.field
            ? {
                signal: 'metrics',
                metric: { ...catalog[1], type: 'histogram' },
                series: 3,
                labels: [],
              }
            : { signal: 'metrics', metrics: catalog, total: catalog.length }
        )
      )
    );
    openMetrics();
    await pick('Metric', 'process.memory');
    expect(await screen.findByText(/accept time avg for it/)).toBeVisible();
    fireEvent.keyDown(screen.getByRole('button', { name: 'Aggregation' }), { key: 'Enter' });
    const [overTime] = within(await screen.findByRole('menu')).getAllByRole('group');
    expect(
      within(overTime)
        .getAllByRole('menuitemradio')
        .map((item) => item.textContent)
    ).toEqual(['None', 'avg']);
    fireEvent.click(within(overTime).getByRole('menuitemradio', { name: 'None' }));
    await waitFor(() => expect(query).toHaveBeenCalledTimes(2));
    expect(draft()?.queries).toEqual([
      { name: 'A', signal: 'metrics', metric: { metric: 'process.memory', space: 'avg' } },
    ]);
    expect(screen.queryByText(/accept time avg for it/)).toBeNull();
  });

  it('names a second query and a formula by their metrics and writes the letters into the document', async () => {
    query.mockResolvedValue(
      ok({
        points: [
          { bucket: '2026-11-28T10:59:00Z', group: '', values: { A: 4, B: 2_000, F1: 500 } },
        ],
      })
    );
    mount({
      text: printDocument({
        version: 'struct-condition/1',
        kind: 'query',
        range: { last: '1h' },
        result: 'time_series',
        step: '1m',
        queries: [requests],
      }),
    });
    fireEvent.click(screen.getByRole('button', { name: 'Add query' }));
    expect(screen.getByRole('group', { name: 'First query' })).toBeVisible();
    await pick('Metric of the second query', 'process.memory');
    await waitFor(() => expect(query).toHaveBeenCalledTimes(1));
    fireEvent.click(screen.getByRole('button', { name: 'Add formula' }));
    const formula = screen.getByRole('textbox', { name: 'Formula' });
    fireEvent.change(formula, { target: { value: 'process.memory / http.server.requests' } });
    expect(formula).toHaveValue('process.memory / http.server.requests');
    fireEvent.keyDown(formula, { key: 'Enter', shiftKey: true });
    fireEvent.keyDown(formula, { key: 'Enter', metaKey: true });
    expect(query).toHaveBeenCalledTimes(1);
    fireEvent.keyDown(formula, { key: 'Enter' });
    await waitFor(() => expect(query).toHaveBeenCalledTimes(2));
    const ran = query.mock.calls[1][0].document as ExploreDocument;
    expect(ran.queries).toEqual([
      requests,
      {
        name: 'B',
        signal: 'metrics',
        metric: { metric: 'process.memory', time: 'avg', space: 'avg' },
      },
    ]);
    expect(ran.formulas).toEqual([{ name: 'F1', expression: 'B / A', unit: '1' }]);
    expect(ran.output).toEqual(['A', 'B', 'F1']);
    const drawn = screen.getByRole('group', { name: 'Outputs drawn' });
    expect(
      within(drawn)
        .getAllByRole('button')
        .map((button) => [button.textContent, button.getAttribute('aria-pressed')])
    ).toEqual([
      ['http.server.requests', 'true'],
      ['process.memory', 'true'],
      ['Formula', 'true'],
    ]);
    expect(
      await screen.findByText('Formula = process.memory / http.server.requests · 500')
    ).toBeVisible();
    // Removing a query the formula reads is refused, with the reason.
    fireEvent.click(screen.getByRole('button', { name: 'Remove the second query' }));
    expect(
      screen.getByText('The formula uses this query. Edit it before removing the query.')
    ).toBeVisible();
    expect(screen.getByRole('group', { name: 'Second query' })).toBeVisible();
  });

  it('names the formulas to edit before removing a query they use', () => {
    const memory = {
      name: 'B',
      signal: 'metrics',
      metric: { metric: 'process.memory', time: 'avg', space: 'avg' },
    };
    mount({
      text: printDocument({
        ...topDocument,
        queries: [requests, memory],
        formulas: [
          { name: 'F1', expression: 'B / A', unit: '1' },
          { name: 'F2', expression: 'A * 2', unit: '1' },
          { name: 'F3', expression: 'B - 1', unit: '1' },
        ],
      }),
    });
    fireEvent.click(screen.getByRole('button', { name: 'Remove the second query' }));
    expect(
      screen.getByText(
        'Formula F1 and Formula F3 use this query. Edit them before removing the query.'
      )
    ).toBeVisible();
    fireEvent.click(screen.getByRole('button', { name: 'Remove the first query' }));
    expect(
      screen.getByText(
        'Formula F1 and Formula F2 use this query. Edit them before removing the query.'
      )
    ).toBeVisible();
    expect(screen.getByRole('group', { name: 'First query' })).toBeVisible();
    expect(screen.getByRole('group', { name: 'Second query' })).toBeVisible();
  });

  it('keeps a typed group label exactly as typed, and leaves a blank one out', async () => {
    query.mockResolvedValue(ok({ points: [] }));
    mount({ text: printDocument({ ...topDocument, queries: [requests] }) });
    fireEvent.click(screen.getByRole('button', { name: 'Group by' }));
    const typed = await screen.findByRole('textbox', { name: 'Group by another label' });
    // A submit from the field reaches its form, as Enter does.
    const submit = () => fireEvent.submit(typed);
    fireEvent.change(typed, { target: { value: '   ' } });
    submit();
    expect(query).not.toHaveBeenCalled();
    // `route ` is its own label, not `route`.
    fireEvent.change(typed, { target: { value: 'route ' } });
    submit();
    await waitFor(() => expect(query).toHaveBeenCalledTimes(1));
    const [grouped] = (query.mock.calls[0][0].document as ExploreDocument).queries as Array<{
      groupBy?: string[];
    }>;
    expect(grouped.groupBy).toEqual(['route ']);
  });

  it('gives the next query a fresh first row when the first is removed', async () => {
    const memory = {
      name: 'B',
      signal: 'metrics',
      metric: { metric: 'process.memory', time: 'avg', space: 'avg' },
    };
    mount({ text: printDocument({ ...topDocument, queries: [requests, memory] }) });
    // The first query's Group by reads its metric's labels; its typed label stays unsent.
    fireEvent.click(screen.getByRole('button', { name: 'Group by of the first query' }));
    await waitFor(() => expect(catalogRead).toHaveBeenCalledTimes(1));
    expect(catalogRead.mock.calls[0][0]).toEqual({
      signal: 'metrics',
      field: 'http.server.requests',
    });
    fireEvent.change(await screen.findByRole('textbox', { name: 'Group by another label' }), {
      target: { value: 'pod' },
    });
    fireEvent.keyDown(document.activeElement ?? document.body, { key: 'Escape' });
    fireEvent.click(screen.getByRole('button', { name: 'Remove the first query' }));
    // The second query moves up with nothing of the first: no labels read for it, no typed label.
    expect(await screen.findByRole('button', { name: 'Group by' })).toBeVisible();
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 50));
    });
    expect(catalogRead).toHaveBeenCalledTimes(1);
    fireEvent.click(screen.getByRole('button', { name: 'Group by' }));
    expect(await screen.findByRole('textbox', { name: 'Group by another label' })).toHaveValue('');
    await waitFor(() => expect(catalogRead).toHaveBeenCalledTimes(2));
    expect(catalogRead.mock.calls[1][0]).toEqual({ signal: 'metrics', field: 'process.memory' });
  });

  it('switches views without reading and shows stats, last values and the Other series', async () => {
    opening.mockResolvedValue(
      ok({
        points: [
          { bucket: '2026-11-28T10:58:00Z', group: 'http.route=/a', values: { A: 2 } },
          { bucket: '2026-11-28T10:58:00Z', group: 'other', values: { A: 9 } },
          { bucket: '2026-11-28T10:59:00Z', group: 'http.route=/a', values: { A: 4 } },
          { bucket: '2026-11-28T10:59:00Z', group: 'other', values: { A: 1 } },
        ],
        otherGroups: 7,
      })
    );
    mount({ text: printDocument(topDocument) });
    expect(await screen.findByText('http.server.requests · Other (7 series) · 1/s')).toBeVisible();
    fireEvent.click(screen.getByRole('button', { name: 'Table' }));
    const table = screen.getByRole('table', { name: 'Series statistics' });
    const route = within(table).getByRole('row', { name: /http\.route=\/a/ });
    expect(
      within(route)
        .getAllByRole('cell')
        .map((cell) => cell.textContent)
    ).toEqual(['2/s', '4/s', '3/s', '4/s']);
    expect(within(table).getByRole('rowheader', { name: /Other \(7 series\)/ })).toBeVisible();
    fireEvent.click(screen.getByRole('button', { name: 'Single value' }));
    const values = screen.getByRole('list', { name: 'Last values' });
    expect(within(values).getAllByText('at 2026-11-28T10:59:00Z')).toHaveLength(2);
    for (const name of ['Area', 'Stacked bar', 'Line']) {
      fireEvent.click(screen.getByRole('button', { name }));
      expect(screen.getByRole('button', { name })).toHaveAttribute('aria-pressed', 'true');
    }
    expect(opening).toHaveBeenCalledTimes(1);
    expect(query).not.toHaveBeenCalled();
    expect(opening.mock.calls[0][0].document).toEqual(topDocument);
  });

  it('shows one series alone from its legend entry and zooms the range by a drag across the chart', async () => {
    opening.mockResolvedValue(
      ok({
        points: [
          { bucket: '2026-11-28T10:58:00Z', group: 'http.route=/a', values: { A: 2 } },
          { bucket: '2026-11-28T10:58:00Z', group: 'http.route=/b', values: { A: 3 } },
        ],
      })
    );
    query.mockResolvedValue(ok({ points: [] }));
    mount({ text: printDocument(topDocument) });
    const alone = await screen.findByRole('button', { name: /http\.route=\/b · 3\/s/ });
    expect(alone).toHaveAttribute('aria-pressed', 'false');
    // The label wraps at its spaces, not inside a value, on a phone.
    const label = within(alone).getByText(/http\.route=\/b · 3\/s/);
    expect(label).toHaveClass('[overflow-wrap:anywhere]');
    expect(label).not.toHaveClass('break-all');
    fireEvent.click(alone);
    expect(alone).toHaveAttribute('aria-pressed', 'true');
    expect(alone).toHaveAttribute('title', 'Show every series');
    fireEvent.click(alone);
    expect(alone).toHaveAttribute('aria-pressed', 'false');

    const brush = screen.getByTestId('range-brush');
    brush.getBoundingClientRect = () => ({
      left: 0,
      right: 600,
      top: 0,
      bottom: 120,
      width: 600,
      height: 120,
      x: 0,
      y: 0,
      toJSON: () => ({}),
    });
    const host = brush.parentElement;
    if (!host) {
      throw new Error('The brush has no plot to drag across.');
    }
    fireEvent.pointerDown(host, {
      clientX: 150,
      clientY: 50,
      button: 0,
      isPrimary: true,
      pointerId: 1,
    });
    fireEvent.pointerMove(host, { clientX: 300, clientY: 50, pointerId: 1 });
    fireEvent.pointerUp(host, { clientX: 300, clientY: 50, pointerId: 1 });
    await waitFor(() => expect(query).toHaveBeenCalledTimes(1));
    const range = (query.mock.calls[0][0].document as ExploreDocument).range as {
      start: string;
      end: string;
    };
    const from = Date.parse('2026-11-28T10:00:00.654Z');
    expect([Date.parse(range.start), Date.parse(range.end)]).toEqual([
      from + 15 * 60_000,
      from + 30 * 60_000,
    ]);
  });

  it('names eight series in the legend, runs a Top pick, and holds a typed filter until plain Enter', async () => {
    opening.mockResolvedValue(
      ok({
        points: Array.from({ length: 10 }, (_, index) => ({
          bucket: '2026-11-28T10:58:00Z',
          group: `http.route=/r${index}`,
          values: { A: index + 1 },
        })),
      })
    );
    query.mockResolvedValue(ok({ points: [] }));
    mount({ text: printDocument(topDocument) });
    expect(await screen.findByText('and 2 more, lighter')).toBeVisible();
    expect(screen.getAllByRole('button', { name: /http\.route=\/r\d · / })).toHaveLength(8);
    expect(query).not.toHaveBeenCalled();

    fireEvent.keyDown(screen.getByRole('button', { name: 'Top' }), { key: 'Enter' });
    fireEvent.click(await screen.findByRole('menuitemradio', { name: 'Top 5' }));
    await waitFor(() => expect(query).toHaveBeenCalledTimes(1));
    expect((query.mock.calls[0][0].document as ExploreDocument).queries).toMatchObject([
      { top: { limit: 5, by: 'avg', other: true } },
    ]);

    // A textbox until the metric's detail suggests label values (then a combobox).
    const filter = screen.getByLabelText('Filter series');
    fireEvent.change(filter, { target: { value: "http.route = '/r1'" } });
    fireEvent.blur(filter);
    expect(query).toHaveBeenCalledTimes(1);
    // ⌘ off a Mac, Alt and Shift: a modified Enter does nothing.
    for (const modifier of ['metaKey', 'altKey', 'shiftKey']) {
      fireEvent.keyDown(filter, { key: 'Enter', [modifier]: true });
    }
    expect(query).toHaveBeenCalledTimes(1);
    fireEvent.keyDown(filter, { key: 'Enter' });
    await waitFor(() => expect(query).toHaveBeenCalledTimes(2));
    expect((query.mock.calls[1][0].document as ExploreDocument).queries).toMatchObject([
      { filter: "http.route = '/r1'", top: { limit: 5 } },
    ]);
  });

  it('keeps a refused listing’s delay through StructQL and back, and reads again only on Try again', async () => {
    catalogRead.mockImplementationOnce(() =>
      Promise.reject(httpFailure(503, { detail: 'Telemetry is busy' }, { 'retry-after': '2' }))
    );
    openMetrics();
    const first = screen.getByRole('region', { name: 'Metrics catalog' });
    expect(await within(first).findByRole('button', { name: /Try again in \d s/ })).toBeDisabled();
    structql();
    fireEvent.click(screen.getByRole('button', { name: 'StructQL', pressed: true }));
    const again = screen.getByRole('region', { name: 'Metrics catalog' });
    expect(within(again).getByRole('button', { name: /Try again in \d s/ })).toBeDisabled();
    fireEvent.click(
      await within(again).findByRole('button', { name: 'Try again' }, { timeout: 3000 })
    );
    expect(await within(again).findByRole('button', { name: 'process.memory' })).toBeVisible();
    expect(catalogRead).toHaveBeenCalledTimes(2);
    expect(query).not.toHaveBeenCalled();
  });

  it('carries the last run to Add to dashboard, Create monitor and Copy link from the chart menu', async () => {
    const writeText = vi.fn<(text: string) => Promise<void>>(() => Promise.resolve());
    Object.defineProperty(navigator, 'clipboard', { value: { writeText }, configurable: true });
    opening.mockResolvedValue(
      ok({
        points: [
          { bucket: '2026-11-28T10:58:00Z', group: 'http.route=/a', values: { A: 2 } },
          { bucket: '2026-11-28T10:59:00Z', group: 'http.route=/a', values: { A: 4 } },
        ],
      })
    );
    mount({ text: printDocument(topDocument) }, { dashboards: true });
    const menu = await openChartMenu();
    expect(
      within(menu)
        .getAllByRole('menuitem')
        .map((item) => item.textContent)
    ).toEqual(['Add to dashboard', 'Create monitor', 'Copy link']);
    fireEvent.click(within(menu).getByRole('menuitem', { name: 'Copy link' }));
    await waitFor(() => expect(writeText).toHaveBeenCalledTimes(1));
    const link = new URL(writeText.mock.calls[0][0]);
    expect(link.pathname).toBe('/explore');
    expect(parseExploreDocument(readExploreLink(link.searchParams).text)).toEqual(topDocument);

    fireEvent.click(
      within(await openChartMenu()).getByRole('menuitem', { name: 'Add to dashboard' })
    );
    const dialog = await screen.findByRole('dialog', { name: 'Add to dashboard' });
    // The app's dialog gets the chart's name and the last run as it ran, Top included: what a
    // dashboard keeps of it is the app's to say.
    const handed = JSON.parse(dialog.textContent ?? '');
    expect(handed.title).toBe('rate sum http.server.requests by http.route');
    expect(handed.ran).toEqual(topDocument);

    fireEvent.click(
      within(await openChartMenu()).getByRole('menuitem', { name: 'Create monitor' })
    );
    const opened = new URLSearchParams(
      (await screen.findByLabelText('New monitor')).textContent ?? ''
    );
    expect(opened.get('name')).toBe('rate sum http.server.requests by http.route');
    expect(JSON.parse(opened.get('condition') ?? '')).toEqual({
      version: 'struct-condition/1',
      kind: 'monitor',
      queries: [{ ...requests, groupBy: ['http.route'] }],
      window: '1m',
      cadence: '1m',
      detect: { kind: 'threshold', on: 'A', op: '>', value: 4.5 },
    });
  });

  it('asks whether the person may change monitors only once a chart shows its menu', async () => {
    openMetrics();
    const catalogSection = screen.getByRole('region', { name: 'Metrics catalog' });
    await within(catalogSection).findByRole('button', { name: 'process.memory' });
    expect(permission.asked).toBe(0);
    cleanup();
    opening.mockResolvedValue(
      ok({ points: [{ bucket: '2026-11-28T10:59:00Z', group: '', values: { A: 4 } }] })
    );
    mount({ text: printDocument(topDocument) });
    await screen.findByRole('button', { name: 'Chart actions' });
    expect(permission.asked).toBeGreaterThan(0);
  });

  it('leaves Create monitor out for a person who may not change monitors', async () => {
    permission.allowed = false;
    opening.mockResolvedValue(
      ok({ points: [{ bucket: '2026-11-28T10:59:00Z', group: '', values: { A: 4 } }] })
    );
    mount({ text: printDocument(topDocument) });
    const menu = await openChartMenu();
    expect(
      within(menu)
        .getAllByRole('menuitem')
        .map((item) => item.textContent)
    ).toEqual(['Copy link']);
  });

  it('keeps every dashboard action for a document the builder can’t show', async () => {
    // A 2-day comparison is valid StructQL that the builder (1 day or 1 week) can't show.
    const shifted = {
      ...topDocument,
      queries: [requests, { ...requests, name: 'A_2d', shift: '2d' }],
      output: ['A', 'A_2d'],
    };
    opening.mockResolvedValue(
      ok({ points: [{ bucket: '2026-11-28T10:59:00Z', group: '', values: { A: 4, A_2d: 3 } }] })
    );
    mount(
      { text: printDocument(shifted) },
      {
        dashboards: true,
        update: true,
      }
    );
    const menu = await openChartMenu();
    expect(
      within(menu)
        .getAllByRole('menuitem')
        .map((item) => item.textContent)
    ).toEqual(['Add to dashboard', 'Copy link']);
    expect(screen.getByRole('button', { name: 'Update panel' })).toBeEnabled();
  });

  it('hands Update panel the last run, Top included', async () => {
    opening.mockResolvedValue(
      ok({ points: [{ bucket: '2026-11-28T10:59:00Z', group: 'http.route=/a', values: { A: 4 } }] })
    );
    mount({ text: printDocument(topDocument) }, { dashboards: true, update: true });
    const update = await screen.findByRole('button', { name: 'Update panel' });
    expect(update).toHaveAccessibleDescription(printDocument(topDocument));
  });

  it('says on the menu why a chart’s step can’t be a monitor’s window', async () => {
    const yearly = {
      ...topDocument,
      range: { start: '2025-11-28T00:00:00Z', end: '2026-11-28T00:00:00Z' },
      step: '7d',
      queries: [requests],
    };
    opening.mockResolvedValue(
      ok({ points: [{ bucket: '2026-11-21T00:00:00Z', group: '', values: { A: 4 } }] })
    );
    mount({ text: printDocument(yearly) });
    const menu = await openChartMenu();
    const create = within(menu).getByRole('menuitem', { name: 'Create monitor' });
    expect(create).toHaveAttribute('aria-disabled', 'true');
    expect(create).toHaveAccessibleDescription(
      'A monitor reads at most 3 days of raw metric points at a time, and this chart’s step is 7 days. Choose a shorter range.'
    );
  });

  it('reports each run’s outcome and each chart action once, for production monitoring', async () => {
    const track = vi.spyOn(logger, 'trackEvent').mockImplementation(() => undefined);
    const writeText = vi.fn<(text: string) => Promise<void>>(() => Promise.resolve());
    Object.defineProperty(navigator, 'clipboard', { value: { writeText }, configurable: true });
    opening.mockResolvedValue(
      ok({
        points: [
          { bucket: '2026-11-28T10:58:00Z', group: 'http.route=/a', values: { A: 2 } },
          { bucket: '2026-11-28T10:59:00Z', group: 'http.route=/b', values: { A: 4 } },
        ],
      })
    );
    query.mockRejectedValue(httpFailure(503, { detail: 'Telemetry is busy' }));
    mount({ text: printDocument(topDocument) });
    fireEvent.click(within(await openChartMenu()).getByRole('menuitem', { name: 'Copy link' }));
    await waitFor(() =>
      expect(track).toHaveBeenCalledWith('explore.metrics_chart_action', {
        action: 'copy_link',
        outcome: 'copied',
      })
    );
    run();
    await waitFor(() =>
      expect(track.mock.calls.filter(([name]) => name === 'explore.metrics_chart_outcome')).toEqual(
        [
          ['explore.metrics_chart_outcome', { outcome: 'drawn', series: 2, points: 2 }],
          [
            'explore.metrics_chart_outcome',
            { outcome: 'failed', series: 0, points: 0, status: 503 },
          ],
        ]
      )
    );
    track.mockRestore();
  });

  it('learns a linked histogram from its detail when Group by opens first, and offers Distribution', async () => {
    const p95 = {
      name: 'A',
      signal: 'metrics',
      metric: { metric: 'http.server.duration', space: 'p95' },
    };
    opening.mockResolvedValue(
      ok({ points: [{ bucket: '2026-11-28T10:59:00Z', group: '', values: { A: 120 } }] })
    );
    mount({ text: printDocument({ ...topDocument, queries: [p95] }) });
    await screen.findByRole('button', { name: 'Chart actions' });
    expect(screen.queryByRole('group', { name: 'Read the histogram as' })).toBeNull();
    fireEvent.click(screen.getByRole('button', { name: 'Group by' }));
    expect(await screen.findByRole('group', { name: 'Read the histogram as' })).toBeVisible();
    expect(screen.getByRole('button', { name: 'Distribution' })).toBeEnabled();
    // The chart reads the confirmed unit too.
    expect(await screen.findByText(/http\.server\.duration · 120 ms/)).toBeVisible();
  });

  it('compares with a day earlier as a pick, and keeps the comparison a formula reads', async () => {
    opening.mockResolvedValue(
      ok({ points: [{ bucket: '2026-11-28T10:59:00Z', group: '', values: { A: 4 } }] })
    );
    query.mockResolvedValue(
      ok({ points: [{ bucket: '2026-11-28T10:59:00Z', group: '', values: { A: 4, A_1d: 3 } }] })
    );
    mount({
      text: printDocument({ ...topDocument, queries: [requests] }),
    });
    await screen.findByText('http.server.requests · 4/s');
    fireEvent.keyDown(screen.getByRole('button', { name: 'Compare with: Nothing' }), {
      key: 'Enter',
    });
    fireEvent.click(await screen.findByRole('menuitemradio', { name: '1 day earlier' }));
    await waitFor(() => expect(query).toHaveBeenCalledTimes(1));
    expect((query.mock.calls[0][0].document as ExploreDocument).queries).toEqual([
      requests,
      { ...requests, name: 'A_1d', shift: '1d' },
    ]);
    expect(await screen.findByText('http.server.requests · 1d earlier · 3/s')).toBeVisible();
    expect(screen.getByRole('button', { name: 'Compare with: 1 day earlier' })).toBeVisible();
  });

  it('disables Distribution for a confirmed exponential histogram and still runs its percentile series', async () => {
    catalogRead.mockImplementation((params) =>
      Promise.resolve(
        respond(
          params.field
            ? { metric: catalog[2], series: 12, labels: [], buckets: 'exponential' }
            : { metrics: catalog, total: catalog.length }
        )
      )
    );
    query.mockResolvedValue(ok({ points: [] }));
    openMetrics();
    await pick('Metric', 'http.server.duration');
    expect(await screen.findByText(/Distribution needs explicit bucket bounds/)).toBeVisible();
    expect(await screen.findByRole('button', { name: 'Distribution' })).toBeDisabled();
    expect(screen.getByRole('button', { name: 'Time series' })).toHaveAttribute(
      'aria-pressed',
      'true'
    );
    expect(query).toHaveBeenCalledTimes(1);
    expect(query.mock.calls[0][0].document).toMatchObject({
      result: 'time_series',
      queries: [{ metric: { metric: 'http.server.duration', space: 'p95' } }],
    });
  });

  it('shows a histogram distribution as a heatmap with the range’s percentiles', async () => {
    const getContext = vi.spyOn(HTMLCanvasElement.prototype, 'getContext').mockReturnValue({
      clearRect: vi.fn(),
      fillRect: vi.fn(),
    } as unknown as CanvasRenderingContext2D);
    const distribution = {
      version: 'struct-condition/1',
      kind: 'query',
      range: { start: '2026-11-28T10:00:00Z', end: '2026-11-28T10:03:00Z' },
      result: 'distribution',
      step: '1m',
      queries: [
        { name: 'A', signal: 'metrics', metric: { metric: 'http.server.duration', space: 'p95' } },
      ],
    };
    opening.mockResolvedValue(
      ok({
        step: '1m',
        buckets: [
          { lower: null, upper: 10, count: 3 },
          { lower: 10, upper: 50, count: 5 },
          { lower: 50, upper: null, count: 1 },
        ],
        steps: [
          { bucket: '2026-11-28T10:00:00Z', counts: [1, 2, 0] },
          { bucket: '2026-11-28T10:01:00Z', counts: [2, 3, 1] },
        ],
        percentiles: { p50: 12, p90: 40, p95: 48, p99: 60 },
        skippedSeries: 2,
      })
    );
    mount({ text: printDocument(distribution) });
    expect(screen.getByRole('tab', { name: 'Metrics' })).toHaveAttribute('aria-selected', 'true');
    expect(await screen.findByRole('grid', { name: 'http.server.duration heatmap' })).toBeVisible();
    expect(screen.getByRole('button', { name: 'Distribution' })).toHaveAttribute(
      'aria-pressed',
      'true'
    );
    expect(screen.getAllByText('10 and below', { exact: false }).length).toBeGreaterThan(0);
    expect(screen.getByText('≤ 10')).toBeVisible();
    expect(screen.getByText('> 50')).toBeVisible();
    const grid = screen.getByRole('grid', { name: 'http.server.duration heatmap' });
    fireEvent.keyDown(grid, { key: 'ArrowUp' });
    expect(within(grid).getByRole('gridcell')).toHaveTextContent('Above 10 up to 50');
    fireEvent.keyDown(grid, { key: 'ArrowUp' });
    expect(within(grid).getByRole('gridcell')).toHaveTextContent('Above 50');
    const percentiles = screen.getByLabelText('Percentiles over the range');
    expect(within(percentiles).getByText('p95').nextSibling).toHaveTextContent('48');
    expect(screen.getByText('2 series have other bucket bounds and are left out.')).toBeVisible();
    expect(opening).toHaveBeenCalledTimes(1);
    expect(query).not.toHaveBeenCalled();
    getContext.mockRestore();
  });

  it('marks an unsafe histogram count instead of showing a rounded integer', async () => {
    opening.mockResolvedValueOnce(
      ok({
        step: '1m',
        buckets: [
          { lower: null, upper: 10, count: 2 ** 53 },
          { lower: 10, upper: null, count: 1 },
        ],
        steps: [{ bucket: '2026-11-28T10:30:00Z', counts: [2 ** 53, 1] }],
        percentiles: { p50: 5 },
      })
    );
    mount({
      text: printDocument({
        ...topDocument,
        result: 'distribution',
        queries: [
          {
            name: 'A',
            signal: 'metrics',
            metric: { metric: 'http.server.duration', space: 'p95' },
          },
        ],
      }),
    });
    const buckets = await screen.findByRole('table', { name: 'http.server.duration buckets' });
    expect(within(buckets).getByText('Count exceeds browser precision')).toBeVisible();
    expect(within(buckets).getByText('1')).toBeVisible();
    expect(within(buckets).queryByText(String(2 ** 53))).toBeNull();
  });

  it.each([
    [63, 63, true],
    [64, 64, true],
    [65, 65, false],
    [4, 19_999, true],
    [4, 20_000, true],
    [4, 20_001, false],
  ])('bounds Vega for %i series and %i points', async (groups, count, chart) => {
    const document = {
      ...topDocument,
      range: { last: '4d' },
      queries: [{ ...requests, groupBy: ['http.route'] }],
    };
    const points = Array.from({ length: count }, (_, index) => ({
      bucket: new Date(
        Date.UTC(2026, 10, 28, 10) - Math.floor(index / groups) * 60_000
      ).toISOString(),
      group: `http.route=/${String(index % groups).padStart(2, '0')}`,
      values: { A: index },
    }));
    opening.mockResolvedValueOnce(ok({ points }));
    mount({ text: printDocument(document) });
    const pressed = () =>
      within(screen.getByRole('group', { name: 'Show as' }))
        .getAllByRole('button')
        .filter((button) => button.getAttribute('aria-pressed') === 'true')
        .map((button) => button.textContent);
    if (chart) {
      expect(
        await screen.findByRole('img', { name: 'rate sum http.server.requests by http.route' })
      ).toBeVisible();
      expect(screen.queryByText(/the table shows them/)).toBeNull();
      expect(pressed()).toEqual(['Line']);
    } else {
      expect(await screen.findByText(/the table shows them/)).toHaveTextContent(
        `${groups} series and ${count.toLocaleString()} points`
      );
      expect(screen.getByText(/use Top/)).toBeVisible();
      for (const name of ['Line', 'Area', 'Stacked bar']) {
        expect(screen.getByRole('button', { name })).toBeDisabled();
      }
      expect(screen.queryByRole('img')).toBeNull();
      expect(screen.getByRole('table', { name: 'Series statistics' })).toBeVisible();
      // Show as says what is drawn: the table, while Line stays the choice for a smaller result.
      expect(pressed()).toEqual(['Table']);
      query.mockResolvedValueOnce(ok({ points: points.slice(0, groups > 64 ? 64 : 1_000) }));
      run();
      expect(
        await screen.findByRole('img', { name: 'rate sum http.server.requests by http.route' })
      ).toBeVisible();
      expect(pressed()).toEqual(['Line']);
    }
    expect(opening).toHaveBeenCalledTimes(1);
    expect(query).toHaveBeenCalledTimes(chart ? 0 : 1);
  });

  it('draws a result past the chart’s limits as the table and still makes its monitor', async () => {
    // 4 hours at 10 s, 1,000 groups with a point a minute each (240,000 points): more windows
    // than a call takes arguments.
    const document = {
      ...topDocument,
      range: { last: '4h' },
      step: '10s',
      queries: [{ ...requests, groupBy: ['host.name'] }],
    };
    const end = Date.UTC(2026, 10, 28, 11);
    const points = Array.from({ length: 240_000 }, (_, index) => ({
      bucket: new Date(end - (240 - Math.floor(index / 1000)) * 60_000 + 5_000).toISOString(),
      group: `host.name=h${index % 1000}`,
      values: { A: 6 },
    }));
    opening.mockResolvedValueOnce(ok({ points }));
    mount({ text: printDocument(document) });
    expect(
      await screen.findByText(/the table shows them/, {}, { timeout: 20_000 })
    ).toHaveTextContent('1,000 series and 240,000 points');
    expect(screen.getByRole('table', { name: 'Series statistics' })).toBeVisible();
    fireEvent.click(
      within(await openChartMenu()).getByRole('menuitem', { name: 'Create monitor' })
    );
    const form = new URLSearchParams(
      (await screen.findByLabelText('New monitor')).textContent ?? ''
    );
    // 6/s in one 10 s bucket of six is 1/s over the monitor's minute: 1.5 times that.
    expect(JSON.parse(form.get('condition') ?? '{}')).toMatchObject({
      window: '1m',
      detect: { on: 'A', value: 1.5 },
    });
  }, 60_000);

  it('counts each returned query, formula and comparison series and pages through them without a read', async () => {
    const source = { ...requests, groupBy: ['http.route'] };
    const document = {
      ...topDocument,
      queries: [source, { ...source, name: 'A_1d', shift: '1d' }],
      formulas: [{ name: 'F1', expression: 'A * 2', unit: '1' }],
      output: ['A', 'A_1d', 'F1'],
    };
    const points = Array.from({ length: 22 }, (_, index) => ({
      bucket: '2026-11-28T10:30:00Z',
      group: `http.route=/${String(index).padStart(2, '0')}`,
      values: { A: index, A_1d: index + 1, F1: index * 2 },
    }));
    opening.mockResolvedValueOnce(ok({ points }));
    mount({ text: printDocument(document) });
    expect(await screen.findByText(/the table shows them/)).toHaveTextContent(
      '66 series and 66 points'
    );
    expect(screen.queryByText(/use Top/)).toBeNull();
    const table = screen.getByRole('table', { name: 'Series statistics' });
    const series = () =>
      within(table)
        .getAllByRole('rowheader')
        .map((row) => row.textContent);
    const first = series();
    expect(first).toHaveLength(50);
    fireEvent.click(screen.getByRole('button', { name: 'Next page' }));
    expect(screen.getByText('51–66 of 66 series')).toBeVisible();
    const second = series();
    expect(second).toHaveLength(16);
    expect(new Set([...first, ...second]).size).toBe(66);
    expect(second[second.length - 1]).toBe('Formula = http.server.requests * 2 · http.route=/21');
    fireEvent.click(screen.getByRole('button', { name: 'Previous page' }));
    expect(series()).toEqual(first);
    fireEvent.click(screen.getByRole('button', { name: 'Single value' }));
    expect(screen.getByRole('list', { name: 'Last values' })).toBeVisible();
    expect(draft()).toEqual(document);
    expect(opening).toHaveBeenCalledTimes(1);
    expect(query).not.toHaveBeenCalled();

    // The form chosen stays for the next run, and its table starts again at the first page.
    fireEvent.click(screen.getByRole('button', { name: 'Table' }));
    fireEvent.click(screen.getByRole('button', { name: 'Next page' }));
    expect(screen.getByText('51–66 of 66 series')).toBeVisible();
    query.mockResolvedValueOnce(ok({ points }));
    run();
    await waitFor(() => expect(query).toHaveBeenCalledTimes(1));
    expect(await screen.findByText('1–50 of 66 series')).toBeVisible();
    expect(screen.getAllByRole('table', { name: 'Series statistics' })).toHaveLength(1);
  });

  it('explains a capped metric read with a shorter range or filter, but not an invalid document', async () => {
    opening.mockResolvedValueOnce({
      ...ok({}),
      data: { ok: true, error: 'The read stopped at the 10 GB limit.' },
    });
    mount({ text: printDocument(topDocument) });
    expect(await screen.findByText('The read stopped at the 10 GB limit.')).toBeVisible();
    expect(screen.getByText(/Try a shorter range or a filter\./)).toBeVisible();
    query.mockResolvedValueOnce({
      ...ok({}),
      data: { ok: false, errors: ['queries[A].metric: unknown metric'] },
    });
    run();
    expect(await screen.findByText('queries[A].metric: unknown metric')).toBeVisible();
    expect(screen.queryByText(/Try a shorter range or a filter\./)).toBeNull();
  });

  it('leaves the range hint out when the server is busy, which a shorter range would not help', async () => {
    opening.mockRejectedValueOnce(
      httpFailure(503, { detail: 'Telemetry is busy' }, { 'retry-after': '2' })
    );
    mount({ text: printDocument(topDocument) });
    expect(await screen.findByText(/Telemetry is busy/)).toBeVisible();
    expect(screen.getByRole('button', { name: /Try again in \d s/ })).toBeDisabled();
    expect(screen.queryByText(/Try a shorter range or a filter\./)).toBeNull();
  });

  it('waits out a refused run’s delay before reading the metric’s labels, then reads them', async () => {
    opening.mockRejectedValueOnce(tooMany(30));
    mount({ text: printDocument(topDocument) });
    expect(await screen.findByRole('button', { name: /^Try again in \d+ s$/ })).toBeDisabled();
    // Group by needs the metric's labels: the read comes due in the delay, so it waits.
    fireEvent.click(screen.getByRole('button', { name: 'Group by' }));
    expect(await screen.findByText(/^Reading the metric’s labels in \d+ s…$/)).toBeVisible();
    expect(catalogRead).not.toHaveBeenCalled();

    const clock = movedClock();
    try {
      clock.to(31);
      await waitFor(() => expect(catalogRead).toHaveBeenCalledTimes(1), { timeout: 3_000 });
      expect(catalogRead.mock.calls[0][0]).toEqual({
        signal: 'metrics',
        field: 'http.server.requests',
      });
      expect(await screen.findByText('12 series')).toBeVisible();
      expect(screen.queryByText(/^Reading the metric’s labels in/)).toBeNull();
      expect(query).not.toHaveBeenCalled();
    } finally {
      clock.restore();
    }
  });

  it('holds the page for a refused label detail: Run, Enter and the metric list wait out its delay', async () => {
    opening.mockResolvedValueOnce(
      ok({
        points: [{ bucket: '2026-11-28T10:59:00Z', group: 'http.route=/r1', values: { A: 5 } }],
      })
    );
    catalogRead.mockImplementationOnce(() => Promise.reject(tooMany(30)));
    mount({ text: printDocument(topDocument) });
    await screen.findByRole('button', { name: 'Chart actions' });
    fireEvent.click(screen.getByRole('button', { name: 'Group by' }));
    expect(await screen.findByText(/The metric's labels couldn't load\./)).toBeVisible();
    expect(screen.getByRole('button', { name: /^Try again in \d+ s$/ })).toBeDisabled();
    expect(screen.getByRole('button', { name: 'Run query' })).toBeDisabled();
    const filter = screen.getByLabelText('Filter series');
    fireEvent.change(filter, { target: { value: "http.route = '/r1'" } });
    fireEvent.keyDown(filter, { key: 'Enter' });
    fireEvent.click(screen.getByRole('button', { name: 'Metric' }));
    expect(await screen.findByText(/^Loading metrics in \d+ s…$/)).toBeVisible();
    expect(catalogRead).toHaveBeenCalledTimes(1);
    expect(query).not.toHaveBeenCalled();

    const clock = movedClock();
    try {
      clock.to(31);
      // The open menu's list came due in the delay: it reads once the delay has passed.
      await waitFor(() => expect(catalogRead).toHaveBeenCalledTimes(2), { timeout: 3_000 });
      expect(catalogRead.mock.calls[1][0]).toEqual({ signal: 'metrics' });
      await waitFor(() => expect(screen.getByRole('button', { name: 'Run query' })).toBeEnabled());
      expect(query).not.toHaveBeenCalled();
      run();
      await waitFor(() => expect(query).toHaveBeenCalledTimes(1));
      expect((query.mock.calls[0][0].document as ExploreDocument).queries).toMatchObject([
        { filter: "http.route = '/r1'" },
      ]);
    } finally {
      clock.restore();
    }
  });

  describe('breakdowns', () => {
    const labels = [
      'method',
      'status',
      'zone',
      'region',
      'pod',
      'host',
      'resource.host.name',
      'route',
    ];
    const at = '2026-11-28T10:59:00Z';
    const runWindow = { start: '2026-11-28T10:00:00.654322Z', end: '2026-11-28T11:00:00.654322Z' };
    let pending: Array<() => void> = [];
    const labelsRead = vi.mocked(readMetricLabels);

    function documentOf(call: unknown[]) {
      return (call[0] as { document: ExploreDocument }).document;
    }
    function breakdownLabel(document: ExploreDocument) {
      const [read] = document.queries as Array<{ groupBy?: string[]; top?: { limit: number } }>;
      return read.top?.limit === 5 ? read.groupBy?.[0] : undefined;
    }
    async function settleBreakdowns() {
      while (pending.length) {
        await act(async () => {
          pending.shift()?.();
          await Promise.resolve();
        });
      }
    }

    beforeEach(() => {
      pending = [];
      labelsRead.mockReset();
      labelsRead.mockImplementation((request) =>
        Promise.resolve(
          respond({
            metric: request.metric,
            labels: [
              ...labels.map((name, index) => ({ name, distinctValues: index + 2 })),
              { name: 'only', distinctValues: 1 },
            ],
          })
        )
      );
      query.mockImplementation((params) => {
        const label = breakdownLabel(params.document as ExploreDocument);
        if (!label) {
          const [read] = (params.document as ExploreDocument).queries as Array<{
            groupBy?: string[];
          }>;
          const group = read.groupBy ? `${read.groupBy[0]}=GET` : '';
          return Promise.resolve(ok({ points: [{ bucket: at, group, values: { A: 5 } }] }));
        }
        return new Promise((resolve) =>
          pending.push(() =>
            resolve(
              ok({
                points: [
                  { bucket: at, group: `${label}=a`, values: { A: 2 } },
                  { bucket: at, group: 'other', values: { A: 1 } },
                ],
                otherGroups: 3,
              })
            )
          )
        );
      });
    });

    it('reads six breakdowns three at a time after the run, more on click, and groups by a clicked label', async () => {
      openMetrics();
      await pick('Metric', 'http.server.requests');
      expect(catalogRead).toHaveBeenCalledTimes(2);
      expect(await screen.findByText('http.server.requests · 5 request/s')).toBeVisible();
      await waitFor(() => expect(query).toHaveBeenCalledTimes(4));
      await act(async () => {
        await Promise.resolve();
      });
      expect(query).toHaveBeenCalledTimes(4);
      expect(documentOf(query.mock.calls[1])).toEqual({
        version: 'struct-condition/1',
        kind: 'query',
        range: runWindow,
        result: 'time_series',
        step: '1m',
        queries: [{ ...requests, groupBy: ['method'], top: { limit: 5, by: 'avg', other: true } }],
      });
      expect(query.mock.calls.slice(1).map((call) => breakdownLabel(documentOf(call)))).toEqual([
        'method',
        'status',
        'zone',
      ]);
      await act(async () => {
        pending.shift()?.();
        await Promise.resolve();
      });
      await waitFor(() => expect(query).toHaveBeenCalledTimes(5));
      await settleBreakdowns();
      await waitFor(() => expect(query).toHaveBeenCalledTimes(7));
      await settleBreakdowns();
      const breakdowns = screen.getByRole('region', { name: 'Breakdowns' });
      expect(within(breakdowns).getAllByRole('heading', { level: 3 })).toHaveLength(6);
      expect(
        await within(breakdowns).findByRole('img', { name: 'Breakdown by method' })
      ).toBeVisible();
      expect(within(breakdowns).getAllByText('Other (3 series) · 1 request/s')).toHaveLength(6);
      expect(within(breakdowns).getAllByText('a · 2 request/s')).toHaveLength(6);
      expect(within(breakdowns).queryByText('only')).toBeNull();
      expect(catalogRead).toHaveBeenCalledTimes(2);
      expect(labelsRead).toHaveBeenCalledTimes(1);
      expect(labelsRead.mock.calls[0][0]).toEqual({ metric: 'http.server.requests', ...runWindow });

      fireEvent.click(screen.getByRole('button', { name: 'More breakdowns' }));
      await waitFor(() => expect(query).toHaveBeenCalledTimes(9));
      expect(query.mock.calls.slice(7).map((call) => breakdownLabel(documentOf(call)))).toEqual([
        'route',
        'resource.host.name',
      ]);
      await settleBreakdowns();
      expect(screen.queryByRole('button', { name: 'More breakdowns' })).toBeNull();
      fireEvent.click(screen.getByRole('button', { name: 'Table' }));
      expect(query).toHaveBeenCalledTimes(9);

      fireEvent.click(screen.getByRole('button', { name: 'Group by method' }));
      await waitFor(() => expect(query).toHaveBeenCalledTimes(10));
      expect(documentOf(query.mock.calls[9]).queries).toEqual([
        { ...requests, groupBy: ['method'], top: { limit: 10, by: 'avg', other: true } },
      ]);
      expect(draft()?.queries).toEqual(documentOf(query.mock.calls[9]).queries);
      expect(await screen.findByText(/method=GET/)).toBeVisible();
      expect(screen.getAllByRole('group', { name: 'Show as' })).toHaveLength(1);
      expect(screen.queryByRole('region', { name: 'Breakdowns' })).toBeNull();
      expect(query).toHaveBeenCalledTimes(10);
    });

    it('sends no breakdowns after a failed run or for a comparison, and reads labels once per run with its filter', async () => {
      const filter = "http.route = '/checkout'";
      const linked = {
        version: 'struct-condition/1',
        kind: 'query',
        range: { last: '1h' },
        result: 'time_series',
        step: '1m',
        queries: [{ ...requests, filter }],
      };
      query.mockResolvedValueOnce({
        ...ok({}),
        data: { ok: true, error: 'The read stopped at the 10 GB limit.' },
      });
      mount({ text: printDocument(linked) });
      expect(catalogRead).not.toHaveBeenCalled();
      run();
      expect(await screen.findByText('The read stopped at the 10 GB limit.')).toBeVisible();
      expect(query).toHaveBeenCalledTimes(1);
      expect(labelsRead).not.toHaveBeenCalled();

      run();
      await waitFor(() => expect(query).toHaveBeenCalledTimes(5));
      expect(labelsRead).toHaveBeenCalledTimes(1);
      expect(labelsRead.mock.calls[0][0]).toEqual({
        metric: 'http.server.requests',
        filter,
        ...runWindow,
      });
      expect(documentOf(query.mock.calls[2]).queries).toEqual([
        { ...requests, filter, groupBy: ['method'], top: { limit: 5, by: 'avg', other: true } },
      ]);
      await settleBreakdowns();
      await waitFor(() => expect(query).toHaveBeenCalledTimes(8));
      await settleBreakdowns();

      fireEvent.keyDown(screen.getByRole('button', { name: 'Compare with: Nothing' }), {
        key: 'Enter',
      });
      fireEvent.click(await screen.findByRole('menuitemradio', { name: '1 day earlier' }));
      expect(
        await screen.findByText(
          'Breakdowns show for a single query without formulas or a comparison.'
        )
      ).toBeVisible();
      expect(query).toHaveBeenCalledTimes(9);
      expect(labelsRead).toHaveBeenCalledTimes(1);
      expect(catalogRead).not.toHaveBeenCalled();
    });

    function holdBreakdowns() {
      const held: Array<{
        label: string;
        signal?: AbortSignal;
        settle: (error?: Error) => void;
      }> = [];
      const counts = { active: 0, peak: 0 };
      query.mockImplementation((params, options) => {
        const label = breakdownLabel(params.document as ExploreDocument);
        if (!label) {
          return Promise.resolve(ok({ points: [{ bucket: at, group: '', values: { A: 5 } }] }));
        }
        counts.active += 1;
        counts.peak = Math.max(counts.peak, counts.active);
        return new Promise((resolve, reject) =>
          held.push({
            label,
            signal: options?.signal as AbortSignal | undefined,
            settle: (error) => {
              counts.active -= 1;
              if (error) {
                reject(error);
              } else {
                resolve(ok({ points: [{ bucket: at, group: `${label}=a`, values: { A: 2 } }] }));
              }
            },
          })
        );
      });
      async function settle(label: string, error?: Error) {
        const index = held.findIndex((read) => read.label === label);
        const [read] = held.splice(index, 1);
        await act(async () => {
          read.settle(error);
          await Promise.resolve();
        });
      }
      return { held, counts, settle };
    }
    function panel(label: string) {
      return within(
        screen.getByRole('heading', { name: `by ${label}` }).closest('li') as HTMLElement
      );
    }

    it('queues a failed panel’s retry behind the three reads in flight, with its submitted document', async () => {
      const { held, counts, settle } = holdBreakdowns();
      openMetrics();
      await pick('Metric', 'http.server.requests');
      await waitFor(() => expect(query).toHaveBeenCalledTimes(4));
      const methodDocument = documentOf(query.mock.calls[1]);
      await settle('method', new Error('network gone'));
      await waitFor(() => expect(query).toHaveBeenCalledTimes(5));
      expect(breakdownLabel(documentOf(query.mock.calls[4]))).toBe('region');
      expect(await panel('method').findByText(/by method couldn't load\./)).toBeVisible();
      // A failed read, not one refused for load: a shorter range may help.
      expect(panel('method').getByText(/Try a shorter range or a filter\./)).toBeVisible();
      expect(screen.getByText('http.server.requests · 5 request/s')).toBeVisible();

      fireEvent.click(panel('method').getByRole('button', { name: /^Try again$/i }));
      await act(async () => {
        await Promise.resolve();
      });
      expect(query).toHaveBeenCalledTimes(5);
      expect(counts.active).toBe(3);

      await settle('status');
      await waitFor(() => expect(query).toHaveBeenCalledTimes(6));
      expect(documentOf(query.mock.calls[5])).toEqual(methodDocument);
      while (held.length) {
        await settle(held[0].label);
      }
      await waitFor(() => expect(query).toHaveBeenCalledTimes(8));
      while (held.length) {
        await settle(held[0].label);
      }
      expect(counts.peak).toBe(3);
      await waitFor(() =>
        expect(
          within(screen.getByRole('region', { name: 'Breakdowns' })).getAllByText('a · 2 request/s')
        ).toHaveLength(6)
      );
      expect(query).toHaveBeenCalledTimes(8);
    });

    it('keeps a read paused offline in its slot and finishes it on reconnect', async () => {
      const { held, counts, settle } = holdBreakdowns();
      openMetrics();
      await pick('Metric', 'http.server.requests');
      await waitFor(() => expect(query).toHaveBeenCalledTimes(4));
      try {
        onlineManager.setOnline(false);
        await settle('method');
        fireEvent.click(await screen.findByRole('button', { name: 'More breakdowns' }));
        await settle('status');
        await act(async () => {
          await Promise.resolve();
        });
        expect(query).toHaveBeenCalledTimes(4);
      } finally {
        onlineManager.setOnline(true);
      }
      await waitFor(() => expect(query).toHaveBeenCalledTimes(6));
      expect(query.mock.calls.slice(4).map((call) => breakdownLabel(documentOf(call)))).toEqual([
        'region',
        'pod',
      ]);
      for (let left = 6; left > 0; left -= 1) {
        await waitFor(() => expect(held.length).toBeGreaterThan(0));
        await settle(held[0].label);
      }
      await waitFor(() =>
        expect(
          within(screen.getByRole('region', { name: 'Breakdowns' })).getAllByText('a · 2 request/s')
        ).toHaveLength(8)
      );
      expect(screen.queryByText(/Missing queryFn/)).toBeNull();
      expect(counts.peak).toBe(3);
      expect(query).toHaveBeenCalledTimes(9);
    });

    it('holds the page for a busy panel: queued panels and Run wait out its delay, and it retries only on a click', async () => {
      const { held, settle } = holdBreakdowns();
      openMetrics();
      await pick('Metric', 'http.server.requests');
      await waitFor(() => expect(query).toHaveBeenCalledTimes(4));
      await settle(
        'method',
        httpFailure(503, { detail: 'Telemetry is busy' }, { 'retry-after': '30' })
      );
      await settle('status');
      expect(
        await panel('method').findByRole('button', { name: /^Try again in \d+s$/i })
      ).toBeDisabled();
      expect(await panel('status').findByText('a · 2 request/s')).toBeVisible();
      expect(screen.getByText('http.server.requests · 5 request/s')).toBeVisible();
      // Two of the three slots are free, but no queued panel starts in the delay, nor does Run.
      expect(panel('region').getByText(/^Loading in \d+ s…$/)).toBeVisible();
      expect(screen.getByRole('button', { name: 'Run query' })).toBeDisabled();
      await act(async () => {
        await Promise.resolve();
      });
      expect(query).toHaveBeenCalledTimes(4);

      const clock = movedClock();
      try {
        clock.to(31);
        await waitFor(() => expect(query).toHaveBeenCalledTimes(6), { timeout: 3_000 });
        await settle('zone');
        await waitFor(() => expect(query).toHaveBeenCalledTimes(7));
        while (held.length) {
          await settle(held[0].label);
        }
        await waitFor(() =>
          expect(
            within(screen.getByRole('region', { name: 'Breakdowns' })).getAllByText(
              'a · 2 request/s'
            )
          ).toHaveLength(5)
        );
        expect(query.mock.calls.slice(1).map((call) => breakdownLabel(documentOf(call)))).toEqual([
          'method',
          'status',
          'zone',
          'region',
          'pod',
          'host',
        ]);
        // The busy panel reads again only on its Try again.
        fireEvent.click(panel('method').getByRole('button', { name: /^Try again$/i }));
        await waitFor(() => expect(query).toHaveBeenCalledTimes(8));
        expect(breakdownLabel(documentOf(query.mock.calls[7]))).toBe('method');
        expect(labelsRead).toHaveBeenCalledTimes(1);
      } finally {
        clock.restore();
      }
    });

    it('starts no read in a hidden Metrics tab: labels due while Logs shows read once it shows again', async () => {
      let answerRun: () => void = () => undefined;
      opening.mockImplementationOnce(
        () =>
          new Promise((resolve) => {
            answerRun = () =>
              resolve(ok({ points: [{ bucket: at, group: '', values: { A: 5 } }] }));
          })
      );
      mount({ text: printDocument({ ...topDocument, queries: [requests] }) });
      const tabs = screen.getByRole('tablist', { name: 'Explore' });
      fireEvent.click(within(tabs).getByRole('tab', { name: 'Logs' }));
      // The run answers while Logs shows: the chart is drawn, its labels wait for the tab.
      await act(async () => {
        answerRun();
        await new Promise((resolve) => setTimeout(resolve, 50));
      });
      expect(labelsRead).not.toHaveBeenCalled();
      expect(query).not.toHaveBeenCalled();
      fireEvent.click(within(tabs).getByRole('tab', { name: 'Metrics' }));
      expect(await screen.findByText('http.server.requests · 5/s')).toBeVisible();
      await waitFor(() => expect(labelsRead).toHaveBeenCalledTimes(1));
      await waitFor(() => expect(query).toHaveBeenCalledTimes(3));
    });

    it('holds the page for a refused label read: Run and the metric’s labels wait out its delay', async () => {
      labelsRead.mockImplementationOnce(() => Promise.reject(tooMany(30)));
      opening.mockResolvedValueOnce(ok({ points: [{ bucket: at, group: '', values: { A: 5 } }] }));
      mount({ text: printDocument({ ...topDocument, queries: [requests] }) });
      expect(
        await screen.findByText(/Breakdowns couldn't load the metric's labels\./)
      ).toBeVisible();
      expect(screen.getByRole('button', { name: /^Try again in \d+s$/i })).toBeDisabled();
      expect(screen.getByRole('button', { name: 'Run query' })).toBeDisabled();
      fireEvent.click(screen.getByRole('button', { name: 'Group by' }));
      expect(await screen.findByText(/^Reading the metric’s labels in \d+ s…$/)).toBeVisible();
      expect(catalogRead).not.toHaveBeenCalled();
      expect(query).not.toHaveBeenCalled();

      const clock = movedClock();
      try {
        clock.to(31);
        await waitFor(() => expect(catalogRead).toHaveBeenCalledTimes(1), { timeout: 3_000 });
        // The refused read itself waits for its Try again, then reads the breakdowns.
        expect(labelsRead).toHaveBeenCalledTimes(1);
        fireEvent.click(await screen.findByRole('button', { name: /^Try again$/i }));
        await waitFor(() => expect(labelsRead).toHaveBeenCalledTimes(2));
        await waitFor(() => expect(query).toHaveBeenCalledTimes(3));
      } finally {
        clock.restore();
      }
    });

    it('aborts an old run’s label read and panels on a rerun and never dispatches its queued panels', async () => {
      const { held } = holdBreakdowns();
      let labelSignal: AbortSignal | undefined;
      let answerLabels: () => void = () => undefined;
      labelsRead.mockImplementationOnce(
        (request, options) =>
          new Promise((resolve) => {
            labelSignal = options?.signal as AbortSignal | undefined;
            answerLabels = () =>
              resolve(
                respond({ metric: request.metric, labels: [{ name: 'old', distinctValues: 4 }] })
              );
          })
      );
      openMetrics();
      await pick('Metric', 'http.server.requests');
      await waitFor(() => expect(labelsRead).toHaveBeenCalledTimes(1));
      run();
      await waitFor(() => expect(labelsRead).toHaveBeenCalledTimes(2));
      expect(labelSignal?.aborted).toBe(true);
      await act(async () => {
        answerLabels();
        await Promise.resolve();
      });
      await waitFor(() => expect(held).toHaveLength(3));
      expect(held.map(({ label }) => label)).toEqual(['method', 'status', 'zone']);
      const oldSignals = held.map(({ signal }) => signal);
      const calls = query.mock.calls.length;

      run();
      await waitFor(() => expect(query).toHaveBeenCalledTimes(calls + 4));
      expect(oldSignals.map((signal) => signal?.aborted)).toEqual([true, true, true]);
      const old = held.splice(0, 3);
      await act(async () => {
        old.forEach((read) => read.settle());
        await Promise.resolve();
      });
      expect(query).toHaveBeenCalledTimes(calls + 4);
      expect(screen.queryByRole('heading', { name: 'by old' })).toBeNull();
    });

    it('never claims every label is constant when discovery stopped at a limit', async () => {
      const notice = {
        partial: true,
        failedParts: [{ signal: 'metrics', part: 'rollup.labels', reason: 'timeout' }],
      };
      labelsRead
        .mockResolvedValueOnce(
          respond({ metric: 'http.server.requests', labels: [], discoveryNotice: notice })
        )
        .mockResolvedValueOnce(
          respond({
            metric: 'http.server.requests',
            labels: [{ name: 'only', distinctValues: 1 }],
            discoveryNotice: notice,
          })
        )
        .mockResolvedValueOnce(
          respond({ metric: 'http.server.requests', labels: [{ name: 'only', distinctValues: 1 }] })
        );
      openMetrics();
      await pick('Metric', 'http.server.requests');
      for (const again of [false, true]) {
        if (again) {
          run();
        }
        expect(
          await screen.findByText(
            'No breakdown labels could be confirmed for http.server.requests in this window.'
          )
        ).toBeVisible();
        expect(screen.getByText(/some labels may be missing/)).toBeVisible();
        expect(screen.queryByText(/has more than one value/)).toBeNull();
      }
      run();
      expect(
        await screen.findByText(
          'No label of http.server.requests has more than one value in this window to break it down by.'
        )
      ).toBeVisible();
      expect(labelsRead).toHaveBeenCalledTimes(3);
      expect(query).toHaveBeenCalledTimes(3);
    });

    it('upgrades a version-0 query to version 1 when Group by adds its top groups', async () => {
      const filter = "http.route = '/checkout'";
      mount({
        text: printDocument({
          version: 'struct-condition/0',
          kind: 'query',
          range: { last: '1h' },
          result: 'time_series',
          step: '1m',
          queries: [{ ...requests, filter }],
        }),
      });
      run();
      await waitFor(() => expect(query).toHaveBeenCalledTimes(4));
      await settleBreakdowns();
      await waitFor(() => expect(query).toHaveBeenCalledTimes(7));
      await settleBreakdowns();
      fireEvent.click(screen.getByRole('button', { name: 'Group by method' }));
      await waitFor(() => expect(query).toHaveBeenCalledTimes(8));
      expect(documentOf(query.mock.calls[7])).toEqual({
        version: 'struct-condition/1',
        kind: 'query',
        range: { last: '1h' },
        result: 'time_series',
        step: '1m',
        queries: [
          { ...requests, filter, groupBy: ['method'], top: { limit: 10, by: 'avg', other: true } },
        ],
      });
    });
  });
});
