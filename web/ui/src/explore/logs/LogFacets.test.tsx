import { QueryClient, QueryClientProvider } from '@tanstack/react-query';
import { act, fireEvent, render, screen, waitFor, within } from '@testing-library/react';
import { afterEach, beforeEach, expect, it, vi } from 'vitest';
import {
  type ApiAnswer,
  type ChartPlot,
  describeTelemetry,
  HttpError,
  HttpHeaders,
  queryAnswer,
  queryTelemetry,
  type TelemetryQueryAnswer as TelemetryQueryResponse,
  WithExplore,
} from '../test/source';
import {
  changeResult,
  printDocument,
  starterLogs,
  templateDeclaration,
  type ExploreDocument,
} from '../../telemetry/explore-document';
import { ExplorePage } from '../ExplorePage';

const Plot = (({ spec }: { spec: { description?: string } }) => (
  <div role="img" aria-label={spec.description ?? 'chart'} />
)) as unknown as ChartPlot;

const sdk = vi.mocked(queryTelemetry);
const evalTime = '2026-11-28T11:00:00.000000Z';

function ok(result: Record<string, unknown>): Promise<ApiAnswer<TelemetryQueryResponse>> {
  return Promise.resolve({
    data: { ok: true, errors: [], result, evalTime },
    status: 200,
    statusText: 'OK',
    headers: {},
  });
}

/** A read Struct turns down, with no retry delay. */
function refused(
  problem = 'The read was turned down.'
): Promise<ApiAnswer<TelemetryQueryResponse>> {
  return Promise.resolve({
    data: { ok: false, errors: [problem] },
    status: 200,
    statusText: 'OK',
    headers: {},
  });
}

const query = (document: ExploreDocument) =>
  (document.queries as Array<Record<string, unknown>>)[0];
const sent = (result: string) =>
  sdk.mock.calls.map(([{ document }]) => document).filter((d) => d.result === result);
/** The Logs runs: raw reads of the `logs` query (a full log is read as `log`). */
const runs = () => sent('raw').filter((document) => query(document).name === 'logs');

const top = (values: Array<[string, number]>) =>
  values.map(([value, count]) => ({ value, count, share: count / 40 }));
const facets = {
  matched: 40,
  top: {
    severity_text: top([
      ['INFO', 30],
      ['ERROR', 10],
    ]),
    'service.name': top([['checkout', 40]]),
    'resource.k8s.pod.name': top(
      Array.from({ length: 8 }, (_, i) => [`checkout-${i}`, 5] as [string, number])
    ),
    'http.route': [],
    'deployment.version': top([['v1.4.2', 40]]),
    'user.id': top([['u-7', 4]]),
  },
  truncated: true,
  truncatedFields: ['resource.k8s.pod.name'],
};
const patterns = {
  rows: [
    { group: '#template=charge failed after <*> ms|severity_text=ERROR', values: { logs: 10 } },
    { group: '#template=GET <*> <*>|severity_text=INFO', values: { logs: 30 } },
  ],
  ordered: true,
  truncated: true,
};

type Read = Promise<ApiAnswer<TelemetryQueryResponse>>;

/** Every read answers: volume 40 logs, the rows, the facets and the patterns above. */
function answer({
  facetsRead = () => ok(facets),
  patternsRead = () => ok(patterns),
  rowsRead,
}: {
  facetsRead?: (document: ExploreDocument) => Read;
  patternsRead?: () => Read;
  /** The rows of a run; `undefined` answers the one ERROR log below. */
  rowsRead?: (document: ExploreDocument) => Read | undefined;
} = {}) {
  sdk.mockImplementation(({ document }) => {
    if (document.result === 'time_series') {
      return ok({ points: [{ bucket: '2026-11-28T10:00:00Z', group: '', values: { logs: 40 } }] });
    }
    if (document.result === 'fields') {
      return facetsRead(document);
    }
    if (document.result === 'table') {
      return patternsRead();
    }
    const rows = rowsRead?.(document);
    if (rows) {
      return rows;
    }
    return ok({
      rows: [
        {
          id: 'a',
          fields: {
            timestamp: '2026-11-28T10:30:00.000000Z',
            severity_text: 'ERROR',
            severity_number: 17,
            'service.name': 'checkout',
            body: 'charge failed after 1290 ms',
          },
        },
      ],
    });
  });
}

function mount(document: ExploreDocument = starterLogs()) {
  const client = new QueryClient();
  const { unmount } = render(
    <QueryClientProvider client={client}>
      <WithExplore Plot={Plot}>
        <ExplorePage initial={{ text: printDocument(document) }} />
      </WithExplore>
    </QueryClientProvider>
  );
  return { client, unmount };
}

/** A refused read: HTTP 429 with a Retry-After delay in seconds. */
function rateLimited(seconds: number) {
  const config = { headers: new HttpHeaders() };
  return new HttpError('HTTP failure', undefined, config, undefined, {
    status: 429,
    statusText: '',
    headers: { 'retry-after': String(seconds) },
    data: { detail: { code: 'rate_limited', message: 'Query budget used' } },
    config,
  });
}

/** A window as wide as `wide` says; the returned function changes it, as a resize would. */
function windowWidth(wide: boolean) {
  let matches = wide;
  const listeners = new Set<() => void>();
  window.matchMedia = ((media: string) => ({
    media,
    get matches() {
      return matches;
    },
    addEventListener: (_: string, listener: () => void) => listeners.add(listener),
    removeEventListener: (_: string, listener: () => void) => listeners.delete(listener),
  })) as unknown as typeof window.matchMedia;
  return (next: boolean) => {
    matches = next;
    act(() => listeners.forEach((listener) => listener()));
  };
}

const ownMatchMedia = window.matchMedia;

const facet = (name: string) =>
  within(screen.getByRole('complementary', { name: 'Facets' })).getByRole('region', {
    name: `Facet ${name}`,
  });
const value = (field: string, text: string) =>
  within(facet(field)).getByRole('button', { name: new RegExp(`^${text}`) });

/** Waits for the facets' values (the fields' names show while they read). */
const loaded = () => waitFor(() => value('severity_text', 'INFO'));

function chooseTab(name: string) {
  fireEvent.click(
    within(screen.getByRole('tablist', { name: 'Explore' })).getByRole('tab', { name })
  );
}

/** A little real time, for a read that would start to reach the server. */
const settle = () => act(() => new Promise((resolve) => setTimeout(resolve, 50)));

beforeEach(() => {
  sdk.mockReset();
  vi.mocked(describeTelemetry).mockReset();
});

afterEach(() => {
  window.matchMedia = ownMatchMedia;
});

it('fills the facets from one fields read, narrows on a click and takes a narrowed value out again', async () => {
  answer();
  mount();
  await loaded();
  expect(sent('fields')).toHaveLength(1);
  expect(sent('fields')[0]).toMatchObject({
    range: { start: '2026-11-28T10:00:00.000001Z', end: '2026-11-28T11:00:00.000001Z' },
  });
  expect(query(sent('fields')[0])).toEqual({
    name: 'logs',
    signal: 'logs',
    select: [
      'severity_text',
      'service.name',
      'resource.k8s.pod.name',
      'http.route',
      'deployment.version',
    ],
    limit: 8,
  });
  expect(value('severity_text', 'ERROR')).toHaveTextContent('ERROR25%');
  expect(value('severity_text', 'ERROR')).toHaveAttribute('aria-pressed', 'false');
  expect(facet('resource.k8s.pod.name')).toHaveTextContent('top 8');
  expect(facet('severity_text')).not.toHaveTextContent('top 8');
  expect(facet('http.route')).toHaveTextContent('No values');

  fireEvent.click(value('severity_text', 'ERROR'));
  await waitFor(() => expect(runs()).toHaveLength(2));
  expect(query(runs()[1]).filter).toBe("severity_text = 'ERROR'");
  await waitFor(() => expect(sent('fields')).toHaveLength(2));
  expect(query(sent('fields')[1]).filter).toBe("severity_text = 'ERROR'");
  await waitFor(() =>
    expect(value('severity_text', 'ERROR')).toHaveAttribute('aria-pressed', 'true')
  );

  fireEvent.click(value('severity_text', 'ERROR'));
  await waitFor(() => expect(runs()).toHaveLength(3));
  expect(query(runs()[2]).filter).toBeUndefined();
});

it('leaves a value out on Alt-click or Leave out, in place of its pick', async () => {
  answer();
  mount({
    ...starterLogs(),
    queries: [{ ...starterLogs().queries[0], filter: "severity_text = 'ERROR'" }],
  });
  await loaded();
  fireEvent.click(value('severity_text', 'ERROR'), { altKey: true });
  await waitFor(() => expect(runs()).toHaveLength(2));
  expect(query(runs()[1]).filter).toBe("severity_text != 'ERROR'");

  await waitFor(() => expect(sent('fields')).toHaveLength(2));
  fireEvent.click(await screen.findByRole('button', { name: 'Leave out v1.4.2' }));
  await waitFor(() => expect(runs()).toHaveLength(3));
  expect(query(runs()[2]).filter).toBe(
    "severity_text != 'ERROR' AND deployment.version != 'v1.4.2'"
  );
});

it('adds a field from the workspace’s log fields and reads the facets again with it', async () => {
  answer();
  vi.mocked(describeTelemetry).mockResolvedValue({
    data: {
      signal: 'logs',
      standard_fields: [{ name: 'severity_text' }, { name: 'body' }],
      fields: [
        { name: 'resource.k8s.namespace.name', share: 1 },
        { name: 'struct.capture.refs', share: 0.01 },
        { name: 'http.route', share: 0.9 },
        { name: 'user.id', share: 0.8 },
      ],
    },
  } as never);
  mount();
  await loaded();
  fireEvent.click(screen.getByRole('button', { name: 'Add a field' }));
  const fields = await screen.findByRole('list', { name: 'Log fields' });
  expect(vi.mocked(describeTelemetry).mock.calls[0][0]).toEqual({ signal: 'logs', pageSize: 100 });
  // Log attributes on the most logs first, then resource attributes and standard fields; a shown
  // field isn't offered.
  expect(
    within(fields)
      .getAllByRole('button')
      .map((item) => item.textContent)
  ).toEqual(['user.id', 'struct.capture.refs', 'resource.k8s.namespace.name', 'body']);
  fireEvent.click(within(fields).getByRole('button', { name: 'user.id' }));
  await waitFor(() => expect(sent('fields')).toHaveLength(2));
  expect(query(sent('fields')[1]).select).toContain('user.id');
  expect(runs()).toHaveLength(1);
  await screen.findByRole('region', { name: 'Facet user.id' });
  fireEvent.click(within(facet('user.id')).getByRole('button', { name: 'Remove user.id' }));
  expect(screen.queryByRole('region', { name: 'Facet user.id' })).not.toBeInTheDocument();
});

it('shows an added field the logs don’t have with no values, and keeps its remove button', async () => {
  answer({
    facetsRead: (document) =>
      (query(document).select as string[]).includes('no.such')
        ? refused("unknown field 'no.such'")
        : ok(facets),
  });
  vi.mocked(describeTelemetry).mockResolvedValue({ data: { signal: 'logs', fields: [] } } as never);
  mount();
  await loaded();
  fireEvent.click(screen.getByRole('button', { name: 'Add a field' }));
  const field = await screen.findByRole('textbox', { name: 'Field' });
  fireEvent.change(field, { target: { value: 'no.such' } });
  fireEvent.keyDown(field, { key: 'Enter' });
  await waitFor(() => expect(sent('fields')).toHaveLength(3));
  expect(query(sent('fields')[2]).select).not.toContain('no.such');
  await waitFor(() => expect(facet('no.such')).toHaveTextContent('No values'));
  expect(screen.queryByText("Facets couldn't load.")).not.toBeInTheDocument();
  fireEvent.click(within(facet('no.such')).getByRole('button', { name: 'Remove no.such' }));
  expect(screen.queryByRole('region', { name: 'Facet no.such' })).not.toBeInTheDocument();
});

it('groups the run’s logs into patterns, keeps one on a pick, and clears it', async () => {
  answer();
  mount();
  await screen.findByText(/^40 logs, per /);
  expect(sent('table')).toHaveLength(0);
  fireEvent.click(screen.getByRole('button', { name: 'Patterns' }));
  await screen.findByRole('list', { name: 'Patterns' });
  expect(sent('table')).toHaveLength(1);
  expect(sent('table')[0]).toMatchObject({ derived: [templateDeclaration] });
  expect(query(sent('table')[0])).toMatchObject({
    groupBy: ['severity_text', '#template'],
    order: [{ by: 'logs', direction: 'desc' }],
    limit: 50,
  });
  expect(screen.getByText('The 50 patterns with the most logs.')).toBeVisible();
  expect(
    screen.getByRole('img', { name: /^A pattern is a log’s severity and message/ })
  ).toBeVisible();
  // Showing the logs and the patterns again reads nothing more.
  const views = screen.getByRole('group', { name: 'Show logs or their patterns' });
  fireEvent.click(within(views).getByRole('button', { name: 'Logs' }));
  fireEvent.click(within(views).getByRole('button', { name: 'Patterns' }));
  await screen.findByRole('list', { name: 'Patterns' });
  expect(sent('table')).toHaveLength(1);
  const rows = within(screen.getByRole('list', { name: 'Patterns' })).getAllByRole('button');
  expect(rows.map((row) => row.textContent)).toEqual([
    '1025%ERROR charge failed after <*> ms',
    '3075%INFO GET <*> <*>',
  ]);

  fireEvent.click(rows[0]);
  await waitFor(() => expect(runs()).toHaveLength(2));
  const kept = runs()[1];
  expect(kept.derived).toEqual([templateDeclaration]);
  expect(query(kept).filter).toBe(
    "(severity_text = 'ERROR' AND #template = 'charge failed after <*> ms')"
  );
  // The list shows again, under the pattern it keeps.
  const line = await screen.findByText('Only this pattern');
  expect(line.parentElement).toHaveTextContent('ERROR charge failed after <*> ms');
  expect(screen.queryByRole('list', { name: 'Patterns' })).not.toBeInTheDocument();
  // The volume and the facets read the kept pattern's field too.
  await waitFor(() => expect(sent('fields')).toHaveLength(2));
  expect(sent('fields')[1].derived).toEqual([templateDeclaration]);
  expect(sent('time_series').slice(-1)[0]?.derived).toEqual([templateDeclaration]);

  fireEvent.click(screen.getByRole('button', { name: 'Clear' }));
  await waitFor(() => expect(runs()).toHaveLength(3));
  expect(query(runs()[2]).filter).toBeUndefined();
  expect('derived' in runs()[2]).toBe(false);
});

it('shows a refused facets or patterns read with Try again and keeps the logs', async () => {
  let failing = true;
  answer({
    facetsRead: () => (failing ? refused() : ok(facets)),
    patternsRead: () => (failing ? refused() : ok(patterns)),
  });
  mount();
  expect(await screen.findByText("Facets couldn't load.")).toBeVisible();
  // The fields keep their names, and none claims to have no values.
  expect(facet('severity_text')).not.toHaveTextContent('No values');
  expect(screen.getByText('charge failed after 1290 ms')).toBeVisible();
  fireEvent.click(screen.getByRole('button', { name: 'Patterns' }));
  expect(await screen.findByText("Patterns couldn't load.")).toBeVisible();

  failing = false;
  for (const retry of screen.getAllByRole('button', { name: 'Try again' })) {
    fireEvent.click(retry);
  }
  await screen.findByRole('list', { name: 'Patterns' });
  await loaded();
  expect(runs()).toHaveLength(1);
});

it('keeps a refused field list refused through closing, reopening and a narrow window, and reads it again only from Try again', async () => {
  answer();
  const resize = windowWidth(true);
  const describe = vi.mocked(describeTelemetry);
  describe.mockRejectedValueOnce(rateLimited(42));
  describe.mockResolvedValue({
    data: { signal: 'logs', fields: [{ name: 'user.id', share: 0.8 }] },
  } as never);
  mount();
  await loaded();
  fireEvent.click(screen.getByRole('button', { name: 'Add a field' }));
  expect(await screen.findByText("Field names couldn't load.")).toBeVisible();
  expect(screen.getByRole('button', { name: /^Try again in 4\d s$/ })).toBeDisabled();
  expect(describe).toHaveBeenCalledTimes(1);

  // Closing and opening the menu again shows the same refusal and its delay, and reads nothing.
  fireEvent.keyDown(screen.getByRole('textbox', { name: 'Field' }), { key: 'Escape' });
  await waitFor(() => expect(screen.queryByText("Field names couldn't load.")).toBeNull());
  fireEvent.click(screen.getByRole('button', { name: 'Add a field' }));
  expect(await screen.findByText("Field names couldn't load.")).toBeVisible();
  expect(screen.getByRole('button', { name: /^Try again in 4\d s$/ })).toBeDisabled();
  fireEvent.keyDown(screen.getByRole('textbox', { name: 'Field' }), { key: 'Escape' });
  await waitFor(() => expect(screen.queryByText("Field names couldn't load.")).toBeNull());

  // So does the menu in the narrow window's Facets drawer.
  resize(false);
  fireEvent.click(await screen.findByRole('button', { name: 'Facets' }));
  const drawer = await screen.findByRole('dialog', { name: 'Facets' });
  fireEvent.click(within(drawer).getByRole('button', { name: 'Add a field' }));
  expect(await screen.findByText("Field names couldn't load.")).toBeVisible();
  expect(screen.getByRole('button', { name: /^Try again in 4\d s$/ })).toBeDisabled();
  expect(describe).toHaveBeenCalledTimes(1);

  // Once the delay has passed, Try again reads the list once.
  const now = Date.now();
  const clock = vi.spyOn(Date, 'now').mockReturnValue(now + 43_000);
  try {
    fireEvent.click(await screen.findByRole('button', { name: 'Try again' }, { timeout: 3_000 }));
    expect(await screen.findByRole('button', { name: 'user.id' })).toBeVisible();
    expect(describe).toHaveBeenCalledTimes(2);
  } finally {
    clock.mockRestore();
  }
});

it('puts the facets in a column only beside a whole log line, and in a drawer when the list narrows', async () => {
  answer();
  windowWidth(true);
  // The browser measures each laid-out box; here every box starts 900 px wide.
  const observers: Array<{ node?: Element; resize: (width: number) => void }> = [];
  vi.stubGlobal(
    'ResizeObserver',
    class {
      private entry: { node?: Element; resize: (width: number) => void };
      constructor(callback: (entries: Array<{ contentRect: { width: number } }>) => void) {
        this.entry = { resize: (width) => callback([{ contentRect: { width } }]) };
        observers.push(this.entry);
      }
      observe(node: Element) {
        this.entry.node = node;
      }
      disconnect() {
        this.entry.node = undefined;
      }
    }
  );
  const box = vi.spyOn(Element.prototype, 'getBoundingClientRect').mockReturnValue({
    width: 900,
    height: 600,
    x: 0,
    y: 0,
    top: 0,
    left: 0,
    right: 900,
    bottom: 600,
    toJSON: () => ({}),
  });
  try {
    mount();
    await loaded();
    // A log opens beside the list: the facets' layout narrows to 835 px, a pixel short of the
    // column and a whole log line, so the facets move to a drawer. When the log closes, the layout
    // widens to 836 px and the drawer gives way to the column.
    const layout = () => {
      // An open drawer hides the page from the accessibility tree, so look among hidden elements.
      let element = screen.getByRole('region', {
        name: 'Query results',
        hidden: true,
      }).parentElement;
      while (element) {
        const observer = observers.find(({ node }) => node === element);
        if (observer) {
          return observer;
        }
        element = element.parentElement;
      }
      throw new Error('Nothing measures the facets layout');
    };
    act(() => layout().resize(835));
    expect(screen.queryByRole('complementary', { name: 'Facets' })).not.toBeInTheDocument();
    fireEvent.click(screen.getByRole('button', { name: 'Facets' }));
    const drawer = await screen.findByRole('dialog', { name: 'Facets' });
    expect(within(drawer).getByRole('region', { name: 'Facet severity_text' })).toBeVisible();
    act(() => layout().resize(836));
    expect(await screen.findByRole('complementary', { name: 'Facets' })).toBeVisible();
    expect(screen.queryByRole('dialog', { name: 'Facets' })).not.toBeInTheDocument();
    expect(screen.queryByRole('button', { name: 'Facets' })).not.toBeInTheDocument();
    expect(sent('fields')).toHaveLength(1);
  } finally {
    box.mockRestore();
    vi.unstubAllGlobals();
  }
});

it('keeps a refused field list for as long as Explore is open, and drops it when Explore closes', async () => {
  answer();
  const resize = windowWidth(true);
  const describe = vi.mocked(describeTelemetry);
  describe.mockRejectedValueOnce(rateLimited(0));
  describe.mockResolvedValue({
    data: { signal: 'logs', fields: [{ name: 'user.id', share: 0.8 }] },
  } as never);
  const { client, unmount } = mount();
  await loaded();
  fireEvent.click(screen.getByRole('button', { name: 'Add a field' }));
  expect(await screen.findByText("Field names couldn't load.")).toBeVisible();
  fireEvent.keyDown(screen.getByRole('textbox', { name: 'Field' }), { key: 'Escape' });
  await waitFor(() => expect(screen.queryByText("Field names couldn't load.")).toBeNull());

  // A narrow window takes the pane, and Add a field with it, away for six minutes: longer than
  // React Query keeps a read nothing shows.
  vi.useFakeTimers({ shouldAdvanceTime: true });
  try {
    resize(false);
    await act(() => vi.advanceTimersByTimeAsync(6 * 60_000));
  } finally {
    vi.useRealTimers();
  }
  fireEvent.click(screen.getByRole('button', { name: 'Facets' }));
  const drawer = await screen.findByRole('dialog', { name: 'Facets' });
  fireEvent.click(within(drawer).getByRole('button', { name: 'Add a field' }));
  expect(await screen.findByText("Field names couldn't load.")).toBeVisible();
  await settle();
  expect(describe).toHaveBeenCalledTimes(1);
  fireEvent.click(screen.getByRole('button', { name: 'Try again' }));
  expect(await screen.findByRole('button', { name: 'user.id' })).toBeVisible();
  expect(describe).toHaveBeenCalledTimes(2);

  unmount();
  expect(client.getQueryCache().findAll({ queryKey: ['explore-log-fields'] })).toHaveLength(0);
});

it('reads no patterns that come due while another tab is open, and reads them once on return', async () => {
  let facetReads = 0;
  answer({
    facetsRead: () => {
      facetReads += 1;
      return facetReads === 1 ? Promise.reject(rateLimited(3)) : ok(facets);
    },
  });
  mount();
  expect(await screen.findByText("Facets couldn't load.")).toBeVisible();
  fireEvent.click(screen.getByRole('button', { name: 'Patterns' }));
  expect(await screen.findByText(/^Grouping logs in \d s…$/)).toBeVisible();

  // The delay ends while Traces is open: the Logs tab reads nothing.
  chooseTab('Traces');
  const clock = movedClock();
  try {
    clock.to(4);
    const traces = screen.getByRole('region', { name: 'Traces' });
    await waitFor(
      () => expect(within(traces).getByRole('button', { name: 'Run query' })).toBeEnabled(),
      { timeout: 3_000 }
    );
    await settle();
    expect(sent('table')).toHaveLength(0);

    chooseTab('Logs');
    await screen.findByRole('list', { name: 'Patterns' });
    expect(sent('table')).toHaveLength(1);
    // Kept for the run: Traces and Logs again read nothing more.
    chooseTab('Traces');
    chooseTab('Logs');
    await settle();
    expect(screen.getByRole('list', { name: 'Patterns' })).toBeVisible();
    expect(sent('table')).toHaveLength(1);
    expect(sent('fields')).toHaveLength(1);
  } finally {
    clock.restore();
  }
});

it('lets a count over time become a list while Traces is open, and counts and groups its logs once Logs shows', async () => {
  let release: (() => void) | undefined;
  answer({
    rowsRead: () =>
      new Promise<void>((resolve) => {
        release = resolve;
      }).then(() =>
        ok({
          rows: [
            {
              id: 'a',
              fields: {
                timestamp: '2026-11-28T10:30:00.000000Z',
                severity_text: 'ERROR',
                'service.name': 'checkout',
                body: 'charge failed after 1290 ms',
              },
            },
          ],
        })
      ),
  });
  mount(changeResult(starterLogs(), 'time_series'));
  await waitFor(() => expect(sent('time_series')).toHaveLength(1));
  fireEvent.click(screen.getByRole('button', { name: 'Patterns' }));
  await waitFor(() => expect(runs()).toHaveLength(1));

  chooseTab('Traces');
  await act(() => {
    release?.();
    return Promise.resolve();
  });
  // The list's run answered (its Log volume reads), but its facets and patterns wait for the tab.
  await waitFor(() => expect(sent('time_series')).toHaveLength(2));
  await settle();
  expect(sent('table')).toHaveLength(0);
  expect(sent('fields')).toHaveLength(0);

  chooseTab('Logs');
  await screen.findByRole('list', { name: 'Patterns' });
  await waitFor(() => expect(sent('fields')).toHaveLength(1));
  expect(sent('table')).toHaveLength(1);
});

/** `Date.now` moved on from now by whole seconds; the countdowns read it within a second. */
function movedClock() {
  const start = Date.now();
  const clock = vi.spyOn(Date, 'now');
  return {
    to: (seconds: number) => clock.mockReturnValue(start + seconds * 1000),
    restore: () => clock.mockRestore(),
  };
}

it('holds every read on the page for a refused facets read, then reads what came due', async () => {
  let facetReads = 0;
  answer({
    facetsRead: () => {
      facetReads += 1;
      return facetReads === 1 ? Promise.reject(rateLimited(30)) : ok(facets);
    },
  });
  const describe = vi.mocked(describeTelemetry);
  describe.mockResolvedValue({
    data: { signal: 'logs', fields: [{ name: 'user.id', share: 0.8 }] },
  } as never);
  mount();
  expect(await screen.findByText("Facets couldn't load.")).toBeVisible();
  expect(screen.getByRole('button', { name: /^Try again in \d+ s$/ })).toBeDisabled();
  const sentBefore = sdk.mock.calls.length;

  // Run waits, and the patterns and field names due in the delay wait with it.
  expect(screen.getByRole('button', { name: 'Run query' })).toBeDisabled();
  fireEvent.click(screen.getByRole('button', { name: 'Patterns' }));
  expect(await screen.findByText(/^Grouping logs in \d+ s…$/)).toBeVisible();
  fireEvent.click(screen.getByRole('button', { name: 'Add a field' }));
  expect(await screen.findByText(/^Reading field names in \d+ s…$/)).toBeVisible();
  expect(sdk.mock.calls.length).toBe(sentBefore);
  expect(describe).not.toHaveBeenCalled();

  const clock = movedClock();
  try {
    clock.to(31);
    expect(
      await screen.findByRole('button', { name: 'user.id' }, { timeout: 3_000 })
    ).toBeVisible();
    await screen.findByRole('list', { name: 'Patterns' });
    expect(describe).toHaveBeenCalledTimes(1);
    expect(sent('table')).toHaveLength(1);
    // The refused facets read waits for its own Try again.
    expect(sent('fields')).toHaveLength(1);
    fireEvent.keyDown(screen.getByRole('textbox', { name: 'Field' }), { key: 'Escape' });
    fireEvent.click(await screen.findByRole('button', { name: 'Try again' }));
    await loaded();
    expect(sent('fields')).toHaveLength(2);
    expect(runs()).toHaveLength(1);
  } finally {
    clock.restore();
  }
});

it('lets a pick only change the draft, and waits to count a run’s logs, while a field-names refusal holds the page', async () => {
  let release: (() => void) | undefined;
  answer({
    rowsRead: (document) =>
      query(document).filter === "severity_text = 'ERROR'"
        ? new Promise<void>((resolve) => {
            release = resolve;
          }).then(() =>
            ok({
              rows: [
                {
                  id: 'b',
                  fields: {
                    timestamp: '2026-11-28T10:40:00.000000Z',
                    severity_text: 'ERROR',
                    'service.name': 'checkout',
                    body: 'charge failed after 2210 ms',
                  },
                },
              ],
            })
          )
        : undefined,
  });
  const describe = vi.mocked(describeTelemetry);
  describe.mockRejectedValue(rateLimited(30));
  mount();
  await loaded();
  fireEvent.click(screen.getByRole('button', { name: 'Add a field' }));
  expect(await screen.findByText("Field names couldn't load.")).toBeVisible();
  fireEvent.keyDown(screen.getByRole('textbox', { name: 'Field' }), { key: 'Escape' });

  // A pick in the delay changes the draft and waits for Run query.
  fireEvent.click(value('severity_text', 'ERROR'));
  expect(screen.getByRole('textbox', { name: 'Filter' })).toHaveValue("severity_text = 'ERROR'");
  expect(runs()).toHaveLength(1);
  expect(sent('fields')).toHaveLength(1);

  const clock = movedClock();
  try {
    clock.to(31);
    const run = await screen.findByRole('button', { name: 'Run query' });
    await waitFor(() => expect(run).toBeEnabled(), { timeout: 3_000 });
    fireEvent.click(run);
    await waitFor(() => expect(runs()).toHaveLength(2));

    // The field names are refused again while the run reads: its rows answer during that delay.
    fireEvent.click(screen.getByRole('button', { name: 'Add a field' }));
    fireEvent.click(await screen.findByRole('button', { name: 'Try again' }));
    await waitFor(() => expect(describe).toHaveBeenCalledTimes(2));
    expect(await screen.findByRole('button', { name: /^Try again in \d+ s$/ })).toBeDisabled();
    fireEvent.keyDown(screen.getByRole('textbox', { name: 'Field' }), { key: 'Escape' });
    await act(() => {
      release?.();
      return Promise.resolve();
    });
    expect(await screen.findByText(/^Counting logs in \d+ s…$/)).toBeVisible();
    expect(screen.getByText('charge failed after 2210 ms')).toBeVisible();
    expect(sent('fields')).toHaveLength(1);

    clock.to(62);
    await waitFor(() => expect(sent('fields')).toHaveLength(2), { timeout: 3_000 });
    expect(query(sent('fields')[1]).filter).toBe("severity_text = 'ERROR'");
    await waitFor(() => expect(screen.queryByText(/^Counting logs/)).toBeNull());
  } finally {
    clock.restore();
  }
});

it('reads the patterns of the new run when a facet is picked while they show', async () => {
  answer();
  mount();
  await loaded();
  fireEvent.click(screen.getByRole('button', { name: 'Patterns' }));
  await screen.findByRole('list', { name: 'Patterns' });
  expect(sent('table')).toHaveLength(1);

  fireEvent.click(value('severity_text', 'ERROR'));
  await waitFor(() => {
    expect(sent('table')).toHaveLength(2);
    expect(sent('fields')).toHaveLength(2);
    expect(sent('time_series')).toHaveLength(2);
  });
  const run = runs()[1];
  expect(query(run).filter).toBe("severity_text = 'ERROR'");
  // The patterns, the facets and the volume read the new run's filter over its window.
  for (const read of [
    sent('table')[1],
    sent('fields').slice(-1)[0],
    sent('time_series').slice(-1)[0],
  ]) {
    expect(query(read).filter).toBe("severity_text = 'ERROR'");
    expect(read.range).toEqual(sent('table')[1].range);
  }
  expect(await screen.findByRole('list', { name: 'Patterns' })).toBeVisible();
  await waitFor(() =>
    expect(value('severity_text', 'ERROR')).toHaveAttribute('aria-pressed', 'true')
  );
});

it('keeps a pattern beside a facet pick, and takes the pick out again without the pattern', async () => {
  answer();
  mount();
  await loaded();
  fireEvent.click(value('deployment.version', 'v1.4.2'));
  await waitFor(() => expect(runs()).toHaveLength(2));
  fireEvent.click(screen.getByRole('button', { name: 'Patterns' }));
  await waitFor(() => expect(sent('table')).toHaveLength(1));
  expect(query(sent('table')[0]).filter).toBe("deployment.version = 'v1.4.2'");
  const rows = await screen.findAllByRole('button', { name: /charge failed after/ });
  fireEvent.click(rows[0]);
  await waitFor(() => expect(runs()).toHaveLength(3));
  const pattern = "(severity_text = 'ERROR' AND #template = 'charge failed after <*> ms')";
  expect(query(runs()[2]).filter).toBe(`deployment.version = 'v1.4.2' AND ${pattern}`);
  expect(runs()[2].derived).toEqual([templateDeclaration]);

  // The facet still reads as picked; a click takes out its clause and keeps the pattern.
  await screen.findByText('Only this pattern');
  await waitFor(() =>
    expect(value('deployment.version', 'v1.4.2')).toHaveAttribute('aria-pressed', 'true')
  );
  fireEvent.click(value('deployment.version', 'v1.4.2'));
  await waitFor(() => expect(runs()).toHaveLength(4));
  expect(query(runs()[3]).filter).toBe(pattern);
  expect(runs()[3].derived).toEqual([templateDeclaration]);
  expect(await screen.findByText('Only this pattern')).toBeVisible();
});

it('lists a count over time once when Patterns are chosen, then reads its patterns', async () => {
  answer();
  const starter = starterLogs();
  const counted = changeResult(
    { ...starter, queries: [{ ...starter.queries[0], filter: "http.route = '/pay'" }] },
    'time_series'
  );
  mount(counted);
  await waitFor(() => expect(sent('time_series')).toHaveLength(1));
  expect(screen.queryByRole('complementary', { name: 'Facets' })).not.toBeInTheDocument();
  expect(sent('table')).toHaveLength(0);

  fireEvent.click(screen.getByRole('button', { name: 'Patterns' }));
  await screen.findByRole('list', { name: 'Patterns' });
  // One run, now a list of the same logs; the patterns, facets and volume read its filter and window.
  expect(runs()).toHaveLength(1);
  expect(runs()[0].result).toBe('raw');
  expect(query(runs()[0]).filter).toBe("http.route = '/pay'");
  await waitFor(() => expect(sent('fields')).toHaveLength(1));
  const [table] = sent('table');
  for (const read of [table, sent('fields')[0], sent('time_series').slice(-1)[0]]) {
    expect(query(read).filter).toBe("http.route = '/pay'");
    expect(read.range).toEqual(table.range);
  }
  const reads = sdk.mock.calls.length;
  const views = screen.getByRole('group', { name: 'Show logs or their patterns' });
  fireEvent.click(within(views).getByRole('button', { name: 'Logs' }));
  fireEvent.click(within(views).getByRole('button', { name: 'Patterns' }));
  await screen.findByRole('list', { name: 'Patterns' });
  expect(sdk.mock.calls).toHaveLength(reads);
});

it('keeps only the shown run’s patterns, and none once the Logs tab goes', async () => {
  answer();
  const { client, unmount } = mount();
  await loaded();
  const kept = () => client.getQueryCache().findAll({ queryKey: ['explore-log-patterns'] });
  fireEvent.click(screen.getByRole('button', { name: 'Patterns' }));
  await screen.findByRole('list', { name: 'Patterns' });
  expect(kept()).toHaveLength(1);
  fireEvent.click(value('severity_text', 'ERROR'));
  await waitFor(() => expect(sent('table')).toHaveLength(2));
  // Only the new run's patterns stay.
  await waitFor(() => expect(kept()).toHaveLength(1));
  expect(query(kept()[0].queryKey[3] as ExploreDocument).filter).toBe("severity_text = 'ERROR'");
  unmount();
  expect(kept()).toHaveLength(0);
});

it('tails a kept pattern’s logs with Live, and every log again once it is cleared', async () => {
  const tails: ExploreDocument[] = [];
  const charge = (id: string) => ({
    id,
    fields: {
      timestamp: '2026-11-28T10:59:00.000000Z',
      severity_text: 'ERROR',
      'service.name': 'checkout',
      body: `charge failed after ${id.length} ms`,
    },
  });
  const timeout = (id: string) => ({
    id,
    fields: {
      timestamp: '2026-11-28T10:59:00.000000Z',
      severity_text: 'ERROR',
      'service.name': 'checkout',
      body: `card network timeout ${id}`,
    },
  });
  answer();
  const fallback = queryAnswer();
  if (!fallback) {
    throw new Error('answer() answers every read');
  }
  let fresh = 0;
  sdk.mockImplementation((request) => {
    const { document } = request;
    const last = (document.range as { last?: string }).last;
    if (document.result === 'raw' && typeof last === 'string' && /^\d+s$/.test(last)) {
      tails.push(document);
      fresh += 1;
      // The server keeps what the filter asks for: a kept pattern admits only its own template.
      const { filter } = query(document);
      const keeps = typeof filter === 'string' && filter.includes('#template');
      const rows = keeps ? [charge(`c${fresh}`)] : [charge(`c${fresh}`), timeout(`t${fresh}`)];
      return ok({ rows });
    }
    return fallback(request);
  });
  mount();
  await loaded();
  fireEvent.click(screen.getByRole('button', { name: 'Patterns' }));
  const rows = await screen.findAllByRole('button', { name: /charge failed after/ });
  fireEvent.click(rows[0]);
  await waitFor(() => expect(runs().filter((run) => !tails.includes(run))).toHaveLength(2));
  await screen.findByText('Only this pattern');
  const pattern = "(severity_text = 'ERROR' AND #template = 'charge failed after <*> ms')";

  vi.useFakeTimers({ shouldAdvanceTime: true });
  try {
    fireEvent.click(screen.getByRole('button', { name: 'Live' }));
    await act(() => vi.advanceTimersByTimeAsync(10_000));
    expect(tails.length).toBeGreaterThanOrEqual(2);
    for (const tail of tails) {
      expect(query(tail).filter).toBe(pattern);
      expect(tail.derived).toEqual([templateDeclaration]);
    }
    expect(screen.queryByText(/card network timeout/)).not.toBeInTheDocument();

    const kept = tails.length;
    fireEvent.click(screen.getByRole('button', { name: 'Clear' }));
    await act(() => vi.advanceTimersByTimeAsync(10_000));
    const after = tails.slice(kept);
    expect(after.length).toBeGreaterThanOrEqual(2);
    for (const tail of after) {
      expect(query(tail).filter).toBeUndefined();
      expect('derived' in tail).toBe(false);
    }
    expect(screen.getAllByText(/card network timeout/).length).toBeGreaterThan(0);
  } finally {
    vi.useRealTimers();
  }
}, 20_000);
