import type { ReactNode } from 'react';
import { QueryClient, QueryClientProvider } from '@tanstack/react-query';
import { act, fireEvent, render, screen, waitFor, within } from '@testing-library/react';
import { MemoryRouter } from 'react-router-dom';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import {
  type ApiAnswer,
  type ChartPlot,
  HttpError,
  HttpHeaders,
  type TelemetryQueryAnswer as TelemetryQueryResponse,
  WithExplore,
  describeTelemetry,
  listTelemetryServices,
  queryTelemetry,
} from './test/source';
import {
  parseExploreDocument,
  printDocument,
  readExploreLink,
  starterLogs,
  starterTraces,
  type ExploreDocument,
  type ExploreLink,
} from '../telemetry/explore-document';
import { resultForTab } from './explore-tabs';
import { ExplorePage } from './ExplorePage';

// The frame's own contracts: which tab runs a document, the range a field can
// read, the run shortcut, and what the page's actions receive.
const Plot = (({ spec }: { spec: { description?: string } }) => (
  <div role="img" aria-label={spec.description ?? 'chart'} />
)) as unknown as ChartPlot;

const sdk = vi.mocked(queryTelemetry);
const evalTime = '2026-11-28T11:00:00.000000Z';

function respond<T>(data: T): ApiAnswer<T> {
  return {
    data,
    status: 200,
    statusText: 'OK',
    headers: {},
  };
}

function ok(result: Record<string, unknown>): Promise<ApiAnswer<TelemetryQueryResponse>> {
  return Promise.resolve(respond({ ok: true, errors: [], result, evalTime }));
}

function refused(retryAfterSeconds: number) {
  const config = { headers: new HttpHeaders() };
  return new HttpError('HTTP failure', undefined, config, undefined, {
    status: 429,
    statusText: '',
    headers: {},
    data: {
      detail: {
        code: 'rate_limited',
        message: 'Telemetry query rate limit reached.',
        retryAfterSeconds,
      },
    },
    config,
  });
}

const requests = {
  name: 'A',
  signal: 'metrics',
  metric: { metric: 'http.server.requests', time: 'rate', space: 'sum' },
};
const metricsDocument = {
  version: 'struct-condition/1',
  kind: 'query',
  range: { last: '1h' },
  result: 'time_series',
  step: '1m',
  queries: [requests],
};
/** A Logs time series naming its output: the builder can't show it, so StructQL stays on. */
const logsSeries = {
  version: 'struct-condition/1',
  kind: 'query',
  range: { last: '1h' },
  result: 'time_series',
  step: '5m',
  queries: [{ name: 'severity', signal: 'logs', aggregation: 'count()' }],
  output: ['severity'],
};

const sent = () => sdk.mock.calls.map(([request]) => request.document);
const signalOf = (document: ExploreDocument) =>
  (document.queries as Array<{ signal?: string }> | undefined)?.[0]?.signal;
/** The reads a run sends: not the volume (`volumeDocument`'s key order), facets or durations. */
const runs = () =>
  sent().filter(
    (document) =>
      document.result !== 'fields' &&
      !(document.result === 'distribution' && signalOf(document) === 'traces') &&
      Object.keys(document).join() !== 'version,kind,result,step,range,queries'
  );

/** Answers every read by its result. */
function answerAll() {
  sdk.mockImplementation(({ document }) => {
    switch (document.result) {
      case 'time_series':
        return ok({ points: [] });
      case 'trace_summary':
        return ok({ traces: [] });
      case 'fields':
        return ok({ fields: {}, matched: 0, top: {} });
      case 'distribution':
        return ok({ buckets: [] });
      default:
        return ok({
          rows: [
            {
              id: 'r1',
              fields: {
                timestamp: '2026-11-28T10:30:00.000000Z',
                severity_text: 'INFO',
                body: 'a log line',
              },
            },
          ],
        });
    }
  });
}

function mount(
  initial: ExploreLink = { text: printDocument(starterLogs()) },
  actions?: (ran: ExploreDocument | null) => ReactNode
) {
  // In a router, as on the app: a drawn Metrics chart's menu can open the new monitor form.
  return render(
    <QueryClientProvider client={new QueryClient()}>
      <MemoryRouter>
        <WithExplore Plot={Plot}>
          <ExplorePage initial={initial} actions={actions} />
        </WithExplore>
      </MemoryRouter>
    </QueryClientProvider>
  );
}

/** The open tab's section. */
function openTab() {
  const tab = screen
    .getAllByRole('region')
    .find((section) => section.tagName === 'SECTION' && !section.hidden);
  if (!tab) {
    throw new Error('No tab is open');
  }
  return tab;
}

function chooseTab(name: string) {
  fireEvent.click(
    within(screen.getByRole('tablist', { name: 'Explore' })).getByRole('tab', { name })
  );
}

function structqlField() {
  const field = within(openTab());
  const toggle = field.getByRole('button', { name: 'StructQL' });
  if (toggle.getAttribute('aria-pressed') !== 'true') {
    fireEvent.click(toggle);
  }
  return field.getByRole<HTMLTextAreaElement>('textbox', { name: 'StructQL document (JSON)' });
}

function write(document: unknown) {
  fireEvent.change(structqlField(), { target: { value: JSON.stringify(document, null, 2) } });
}

function runQuery() {
  fireEvent.click(within(openTab()).getByRole('button', { name: 'Run query' }));
}

beforeEach(() => {
  // Pin Date shortly after evalTime so time-bar clamping (30-day lookback) stays deterministic
  // while evalTime remains strictly before Date.now().
  vi.useFakeTimers({ toFake: ['Date'] });
  vi.setSystemTime(new Date('2026-11-28T11:05:00Z'));
  sdk.mockReset();
  vi.mocked(listTelemetryServices).mockResolvedValue(respond({ services: [] }) as never);
  vi.mocked(describeTelemetry).mockResolvedValue(
    respond({ signal: 'metrics', metrics: [], total: 0 }) as never
  );
});

afterEach(() => {
  vi.useRealTimers();
  vi.restoreAllMocks();
});

describe('a document written for another tab', () => {
  it('runs on its own tab, and this tab goes back to what it last ran', async () => {
    answerAll();
    mount();
    await screen.findByText('a log line');
    chooseTab('Metrics');
    const metricsStarter = structqlField().value;

    const spans = starterTraces({ last: '2h' }, 'spans');
    write(spans);
    runQuery();
    await waitFor(() =>
      expect(screen.getByRole('tab', { name: 'Traces' })).toHaveAttribute('aria-selected', 'true')
    );
    await waitFor(() => expect(runs().slice(-1)[0]).toEqual(spans));
    chooseTab('Metrics');
    expect(structqlField().value).toBe(metricsStarter);

    // A metrics document written on Logs runs on Metrics.
    chooseTab('Logs');
    write(metricsDocument);
    runQuery();
    await waitFor(() =>
      expect(screen.getByRole('tab', { name: 'Metrics' })).toHaveAttribute('aria-selected', 'true')
    );
    await waitFor(() => expect(runs().slice(-1)[0]).toEqual(metricsDocument));
    chooseTab('Logs');
    expect(parseExploreDocument(structqlField().value)).toEqual(starterLogs());
  });

  it('says a tab can’t show a result instead of showing nothing', () => {
    expect(resultForTab('metrics', { kind: 'raw', rows: [], truncated: false })).toEqual({
      kind: 'unsupported',
      message: 'The Metrics tab can’t show rows. Change the query’s result in StructQL.',
    });
    expect(resultForTab('logs', { kind: 'distribution', buckets: [] } as never)).toMatchObject({
      kind: 'unsupported',
    });
    const points = { kind: 'time_series' as const, points: [] };
    expect(resultForTab('logs', points)).toBe(points);
  });
});

describe('a range the field can’t read', () => {
  it('says why instead of failing the page, and sends nothing', async () => {
    answerAll();
    mount({
      text: printDocument({
        ...starterLogs(),
        range: { start: 'yesterday-ish', end: '2026-11-28T11:00:00Z' },
      }),
    });
    expect(
      await within(openTab()).findByText(
        'The range’s start and end must be times, such as 2026-12-09T10:00:00Z.'
      )
    ).toBeVisible();
    expect(within(openTab()).getByRole('button', { name: 'Run query' })).toBeDisabled();
    expect(screen.queryByRole('combobox', { name: 'From' })).not.toBeInTheDocument();
    expect(sent()).toHaveLength(0);

    write(starterLogs({ last: 'soon' }));
    expect(
      within(openTab()).getByText('The range’s last must be a duration, such as 1h, not “soon”.')
    ).toBeVisible();
    write({ ...starterLogs(), range: { start: evalTime, end: '2026-11-28T10:00:00Z' } });
    expect(within(openTab()).getByText('The range must end after it starts.')).toBeVisible();
    write(starterLogs({ last: '2h' }));
    expect(within(openTab()).queryByRole('alert')).not.toBeInTheDocument();
    runQuery();
    await waitFor(() => expect(runs()).toEqual([starterLogs({ last: '2h' })]));
  });
});

describe('the run shortcut', () => {
  function filterBox() {
    return within(openTab()).getByRole('textbox', { name: 'Filter' });
  }

  it('runs on Ctrl+Enter or plain Enter, and not on another modified Enter', async () => {
    answerAll();
    mount();
    await screen.findByText('a log line');
    const before = runs().length;
    fireEvent.change(filterBox(), { target: { value: 'severity_number >= 17' } });
    fireEvent.keyDown(filterBox(), { key: 'Enter', metaKey: true });
    fireEvent.keyDown(filterBox(), { key: 'Enter', ctrlKey: true, shiftKey: true });
    fireEvent.keyDown(filterBox(), { key: 'Enter', altKey: true });
    fireEvent.keyDown(filterBox(), { key: 'Enter', shiftKey: true });
    expect(runs()).toHaveLength(before);
    fireEvent.keyDown(filterBox(), { key: 'Enter', ctrlKey: true });
    expect(runs()).toHaveLength(before + 1);
    expect(runs().slice(-1)[0]).toMatchObject({ queries: [{ filter: 'severity_number >= 17' }] });
    fireEvent.keyDown(filterBox(), { key: 'Enter' });
    expect(runs()).toHaveLength(before + 2);
  });

  it('runs on ⌘↵ on a Mac, and not on Ctrl+Enter', async () => {
    vi.spyOn(navigator, 'userAgent', 'get').mockReturnValue('Mozilla/5.0 (Macintosh)');
    answerAll();
    mount();
    await screen.findByText('a log line');
    const before = runs().length;
    fireEvent.keyDown(filterBox(), { key: 'Enter', ctrlKey: true });
    expect(runs()).toHaveLength(before);
    fireEvent.keyDown(filterBox(), { key: 'Enter', metaKey: true });
    expect(runs()).toHaveLength(before + 1);
  });
});

it('keeps Replace draft waiting while a refusal holds the reads', async () => {
  let refuse: (error: unknown) => void = () => undefined;
  sdk.mockImplementation(
    () =>
      new Promise((_, reject) => {
        refuse = reject;
      })
  );
  mount({ text: printDocument(logsSeries) });
  await waitFor(() => expect(sent()).toHaveLength(1));
  write({ ...logsSeries, step: '10m' });
  fireEvent.click(within(openTab()).getByRole('button', { name: 'Start a new logs query' }));
  const replace = within(openTab()).getByRole('button', { name: 'Replace draft' });
  expect(replace).toBeEnabled();
  await act(() => {
    refuse(refused(30));
    return Promise.resolve();
  });
  await waitFor(() => expect(replace).toBeDisabled());
  fireEvent.click(replace);
  expect(sent()).toHaveLength(1);
});

it('hands the page’s actions what the open tab last ran: nothing before a run, never edits', async () => {
  answerAll();
  const shown = () => screen.getByTestId('ran').textContent;
  mount(undefined, (ran) => <span data-testid="ran">{ran ? printDocument(ran) : 'nothing'}</span>);
  await screen.findByText('a log line');
  expect(shown()).toBe(printDocument(starterLogs()));

  write(starterLogs({ last: '4h' }));
  expect(shown()).toBe(printDocument(starterLogs()));

  chooseTab('Traces');
  expect(shown()).toBe('nothing');
  runQuery();
  await waitFor(() => expect(shown()).not.toBe('nothing'));
  expect(parseExploreDocument(shown() ?? '')).toMatchObject({ queries: [{ signal: 'traces' }] });

  chooseTab('Logs');
  expect(shown()).toBe(printDocument(starterLogs()));
});

it('keeps a picked “last 3 days” relative when the run read the range before now', async () => {
  answerAll();
  mount();
  await screen.findByText('a log line');
  const from = within(openTab()).getByRole('combobox', { name: 'From' });
  fireEvent.change(from, { target: { value: '3 days' } });
  fireEvent.keyDown(from, { key: 'Enter' });
  await waitFor(() => expect(runs().slice(-1)[0]?.range).toEqual({ last: '3d' }));
});

describe('a time range picked on Metrics', () => {
  /** A grouped query ranked by Top, returned by name: everything the Metrics model writes back. */
  const topDocument = {
    version: 'struct-condition/1',
    kind: 'query',
    range: { last: '1h' },
    result: 'time_series',
    step: '1m',
    queries: [{ ...requests, groupBy: ['http.route'], top: { limit: 10, by: 'avg', other: true } }],
    output: ['A'],
  };
  const edited = {
    ...topDocument,
    queries: [{ ...topDocument.queries[0], filter: "http.route = '/cart'" }],
  };

  it('runs the edited draft whole, once a pick, with the range and its step, and copies it as run', async () => {
    answerAll();
    const writeText = vi.fn().mockResolvedValue(undefined);
    Object.defineProperty(navigator, 'clipboard', { value: { writeText }, configurable: true });
    const view = mount({ text: printDocument(topDocument) });
    await waitFor(() => expect(runs()).toEqual([topDocument]));

    // A's filter, edited and not run.
    write(edited);
    expect(runs()).toHaveLength(1);

    fireEvent.click(within(openTab()).getByRole('button', { name: '4h, last 4 hours' }));
    await waitFor(() => expect(runs()).toHaveLength(2));
    expect(runs()[1]).toEqual({ ...edited, range: { last: '4h' }, step: '5m' });

    // Earlier: the 4 hours before the run's window, as fixed bounds.
    await waitFor(() =>
      expect(within(openTab()).getByRole('combobox', { name: 'From' })).toHaveValue('Nov 28 07:00')
    );
    fireEvent.click(within(openTab()).getByRole('button', { name: 'Earlier' }));
    await waitFor(() => expect(runs()).toHaveLength(3));
    const fixed = {
      ...edited,
      range: { start: '2026-11-28T03:00:00.000Z', end: '2026-11-28T07:00:00.000Z' },
      step: '5m',
    };
    expect(runs()[2]).toEqual(fixed);
    expect(within(openTab()).getByRole('combobox', { name: 'From' })).toHaveValue('Nov 28 03:00');
    expect(within(openTab()).getByRole('combobox', { name: 'To' })).toHaveValue('Nov 28 07:00');

    // Copy link carries that document; opening it runs the same, over the same bounds.
    fireEvent.keyDown(screen.getAllByRole('button', { name: 'More' })[0], { key: 'Enter' });
    fireEvent.click(screen.getByRole('menuitem', { name: 'Copy link' }));
    await waitFor(() => expect(writeText).toHaveBeenCalledTimes(1));
    const copied = new URL(String(writeText.mock.calls[0][0]));
    view.unmount();
    sdk.mockClear();
    mount(readExploreLink(copied.searchParams));
    await waitFor(() => expect(runs()).toEqual([fixed]));
    expect(within(openTab()).getByRole('combobox', { name: 'From' })).toHaveValue('Nov 28 03:00');
    expect(within(openTab()).getByRole('combobox', { name: 'To' })).toHaveValue('Nov 28 07:00');
  });
});
