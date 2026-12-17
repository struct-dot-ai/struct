import { QueryClient, QueryClientProvider } from '@tanstack/react-query';
import { act, fireEvent, render, screen, waitFor, within } from '@testing-library/react';
import { afterEach, beforeEach, expect, it, vi } from 'vitest';
import {
  type ApiAnswer,
  type ChartPlot,
  HttpError,
  HttpHeaders,
  logger,
  queryTelemetry,
  type TelemetryQueryAnswer as TelemetryQueryResponse,
  WithExplore,
} from '../test/source';
import type { PlotOverlay } from '../source';
import { SPAN_DETAIL_QUERY } from '../components/ExploreSpanDetail';
import { printDocument, starterLogs, type ExploreDocument } from '../../telemetry/explore-document';
import type { RawRow } from '../../telemetry/explore-results';
import { ExplorePage } from '../ExplorePage';

// The reads beside a Logs run: a log's trace, Live, Nearby and the volume.
const Plot = (({
  spec,
  plotOverlay,
}: {
  spec: { description?: string };
  plotOverlay?: PlotOverlay;
}) => (
  <div data-testid="chart" style={{ position: 'relative' }}>
    <div role="img" aria-label={spec.description ?? 'chart'} />
    {plotOverlay?.({ left: 0, top: 0, width: 600, height: 120 })}
  </div>
)) as unknown as ChartPlot;

const sdk = vi.mocked(queryTelemetry);
const evalTime = '2026-11-28T11:00:00.000000Z';
const at = (minute: number) => `2026-11-28T10:${String(minute).padStart(2, '0')}:00.000000Z`;
const log = (id: string, minute: number, fields: Record<string, unknown> = {}): RawRow => ({
  id,
  fields: {
    timestamp: at(minute),
    severity_text: 'INFO',
    severity_number: 9,
    'service.name': 'checkout',
    body: `log ${id}`,
    ...fields,
  },
});

function ok(result: Record<string, unknown>): Promise<ApiAnswer<TelemetryQueryResponse>> {
  return Promise.resolve({
    data: { ok: true, errors: [], result, evalTime },
    status: 200,
    statusText: 'OK',
    headers: {},
  });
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

const firstQuery = (document: ExploreDocument) =>
  (document.queries as Array<Record<string, unknown>> | undefined)?.[0];
const queryName = (document: ExploreDocument) => firstQuery(document)?.name;
const filterOf = (document: ExploreDocument) => {
  const filter = firstQuery(document)?.filter;
  return typeof filter === 'string' ? filter : '';
};
const isTail = (document: ExploreDocument) =>
  /^\d+s$/.test(String((document.range as { last?: string }).last));
const isVolume = (document: ExploreDocument) => document.result === 'time_series';
/** The facets and patterns reads beside a run (`fields`, `table`). */
const isCompanion = (document: ExploreDocument) =>
  document.result === 'fields' || document.result === 'table';
/** The list reads a run or a pick sends: not Live, the volume, the facets, Nearby or a log's own. */
const listReads = () =>
  sdk.mock.calls
    .map(([request]) => request.document)
    .filter(
      (document) =>
        queryName(document) === 'logs' &&
        !isTail(document) &&
        !isVolume(document) &&
        !isCompanion(document)
    );

type Answer = (document: ExploreDocument) => Promise<ApiAnswer<TelemetryQueryResponse>>;

/** The volume answers 2 logs and a log's full read nothing; every other read goes to `rows`. */
function answer(rows: Answer) {
  sdk.mockImplementation(({ document }) => {
    if (isVolume(document)) {
      return ok({ points: [{ bucket: at(0), group: '', values: { logs: 2 } }] });
    }
    if (queryName(document) === 'log') {
      return ok({ rows: [] });
    }
    return rows(document);
  });
}

function mount(client = new QueryClient()) {
  render(
    <QueryClientProvider client={client}>
      <WithExplore Plot={Plot}>
        <ExplorePage initial={{ text: printDocument(starterLogs()) }} />
      </WithExplore>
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

/** A log's trace: a root span and its `charge` child. */
const spans = [
  {
    id: 'span-a',
    parent: '',
    start: at(5),
    name: 'POST /checkout',
    service: 'edge',
    duration: 240.5,
    status: 'ok',
  },
  {
    id: 'span-b',
    parent: 'span-a',
    start: '2026-11-28T10:05:00.100000Z',
    name: 'charge',
    service: 'checkout',
    duration: 30,
    status: 'error',
  },
];

/** The Log volume's drag surface, measured 600 by 120 px, and the element it listens on. */
async function volumeSurface() {
  const brush = await screen.findByTestId('range-brush');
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
  return brush.closest<HTMLElement>('[data-testid="chart"]') ?? brush;
}

const volumeReads = () => sdk.mock.calls.filter(([request]) => isVolume(request.document)).length;

function bodies() {
  return within(screen.getByRole('list', { name: 'Logs' }))
    .getAllByRole('button')
    .map((row) => row.lastElementChild?.textContent);
}

/** Steps the fake clock a second at a time, so each countdown renders and schedules the next. */
async function seconds(count: number) {
  for (let second = 0; second < count; second += 1) {
    await act(() => vi.advanceTimersByTimeAsync(1_000));
  }
}

/** Opens a log's Nearby; with `clock`, its reads answer on the fake clock, so delays count there. */
async function openNearby(row: RegExp, clock = false) {
  fireEvent.click(await screen.findByRole('button', { name: row }));
  const panel = await screen.findByRole('complementary', { name: 'Log detail' });
  if (clock) {
    vi.useFakeTimers();
  }
  fireEvent.click(within(panel).getByRole('tab', { name: 'Nearby' }));
  if (clock) {
    await act(() => vi.advanceTimersByTimeAsync(0));
  }
  return panel;
}

beforeEach(() => {
  sdk.mockReset();
});

afterEach(() => {
  vi.useRealTimers();
  vi.restoreAllMocks();
});

it('reads a selected span’s attributes, events and logs in a log’s trace, from the waterfall and the flame graph', async () => {
  const spanReads: ExploreDocument[] = [];
  answer((document) => {
    if (document.result === 'trace') {
      return ok({ spans, truncated: false });
    }
    const filter = filterOf(document);
    if (filter.includes('span_id =')) {
      spanReads.push(document);
      return queryName(document) === 'span'
        ? ok({
            rows: [
              {
                id: 'span-b',
                fields: {
                  Timestamp: '2026-11-28T10:05:00.100000Z',
                  SpanId: 'span-b',
                  SpanAttributes: { 'payment.provider': 'stripe' },
                  ResourceAttributes: { 'service.name': 'checkout' },
                  'Events.Timestamp': ['2026-11-28T10:05:00.120000Z'],
                  'Events.Name': ['retry'],
                  'Events.Attributes': [{ attempt: '2' }],
                },
              },
            ],
          })
        : ok({ rows: [log('in-span', 5, { body: 'charge retry' })] });
    }
    return ok({ rows: [log('b', 5, { trace_id: 'trace-1', span_id: 'span-b' })] });
  });
  mount();
  fireEvent.click(await screen.findByRole('button', { name: /log b$/ }));
  const panel = await screen.findByRole('complementary', { name: 'Log detail' });
  fireEvent.click(within(panel).getByRole('tab', { name: 'Trace' }));
  const waterfall = await within(panel).findByRole('group', { name: 'Trace waterfall' });
  fireEvent.click(within(waterfall).getByRole('button', { name: /^charge,/ }));

  const details = await within(panel).findByRole('region', { name: 'Span details' });
  expect(await within(details).findByText('stripe')).toBeVisible();
  fireEvent.mouseDown(within(details).getByRole('tab', { name: 'Events' }));
  fireEvent.click(within(details).getByRole('tab', { name: 'Events' }));
  expect(await within(details).findByText('retry')).toBeVisible();
  fireEvent.mouseDown(within(details).getByRole('tab', { name: 'Logs' }));
  fireEvent.click(within(details).getByRole('tab', { name: 'Logs' }));
  expect(await within(details).findByText('charge retry')).toBeVisible();
  expect(spanReads.map((document) => firstQuery(document)?.filter)).toEqual([
    "trace_id = 'trace-1' AND span_id = 'span-b'",
    "trace_id = 'trace-1' AND span_id = 'span-b'",
  ]);

  fireEvent.click(within(panel).getByRole('button', { name: 'Flame graph' }));
  const flame = await within(panel).findByRole('group', { name: 'Trace flame graph' });
  fireEvent.click(within(flame).getByRole('button', { name: /^POST \/checkout,/ }));
  expect(await within(panel).findByRole('region', { name: 'Span details' })).toBeVisible();
  await waitFor(() =>
    expect(spanReads.map((document) => firstQuery(document)?.filter)).toContain(
      "trace_id = 'trace-1' AND span_id = 'span-a'"
    )
  );
});

/** Each live request answers its limit of 100 new logs and a next page: more may be missing. */
function answerBursts() {
  const tails: ExploreDocument[] = [];
  answer((document) => {
    if (isTail(document)) {
      tails.push(document);
      const page = tails.length;
      const rows = Array.from({ length: 100 }, (_, n) =>
        log(`t${page}-${String(99 - n).padStart(2, '0')}`, 3)
      );
      return ok({ rows, truncated: true, nextCursor: `after-${page}` });
    }
    return ok({ rows: [log('b', 2), log('a', 1)] });
  });
  return tails;
}

const capped = (track: { mock: { calls: unknown[][] } }) =>
  track.mock.calls.filter(
    ([name, properties]) =>
      name === 'explore.live_tail_read' &&
      (properties as { outcome?: string } | undefined)?.outcome === 'capped'
  ).length;

it('follows a live read’s next pages up to three, keeps the newest 240, and says logs were skipped', async () => {
  const track = vi.spyOn(logger, 'trackEvent').mockImplementation(() => undefined);
  const tails = answerBursts();
  mount();
  const live = await screen.findByRole('button', { name: 'Live' });
  await screen.findByText(/^2 logs, per /);

  vi.useFakeTimers();
  fireEvent.click(live);
  await act(() => vi.advanceTimersByTimeAsync(5_000));
  // One read: its first page, then two more by the cursor, each the same document.
  expect(tails.map((document) => firstQuery(document)?.cursor)).toEqual([
    undefined,
    'after-1',
    'after-2',
  ]);
  expect(new Set(tails.map((document) => JSON.stringify(document.range))).size).toBe(1);
  expect(
    screen.getByText(/^Some new logs aren’t shown: Live keeps the newest 240\./)
  ).toBeVisible();
  expect(capped(track)).toBe(1);
  // 300 new logs read: the list keeps the newest 240, above the first page's 2.
  expect(screen.getByText(/^242 logs, per /)).toBeVisible();
  const shown = bodies();
  expect(shown).toHaveLength(242);
  expect(shown.slice(0, 2)).toEqual(['log t1-99', 'log t1-98']);
  expect(shown.slice(-3)).toEqual(['log t3-60', 'log b', 'log a']);

  await act(() => vi.advanceTimersByTimeAsync(5_000));
  expect(tails).toHaveLength(6);
  expect(capped(track)).toBe(2);
  expect(bodies()).toHaveLength(242);
  expect(bodies()[0]).toBe('log t4-99');
  // Hundreds of rows on fake timers: give a loaded machine room.
}, 90_000);

it('keeps only the newest 240 new logs waiting while a log is open', async () => {
  vi.spyOn(logger, 'trackEvent').mockImplementation(() => undefined);
  const tails = answerBursts();
  mount();
  const live = await screen.findByRole('button', { name: 'Live' });
  await screen.findByText(/^2 logs, per /);
  fireEvent.click(screen.getByRole('button', { name: /log b$/ }));

  vi.useFakeTimers();
  fireEvent.click(live);
  await act(() => vi.advanceTimersByTimeAsync(5_000));
  expect(tails).toHaveLength(3);
  expect(bodies()).toEqual(['log b', 'log a']);
  fireEvent.click(screen.getByRole('button', { name: '240 new logs' }));
  const released = bodies();
  expect(released).toHaveLength(242);
  expect(released[0]).toBe('log t1-99');
}, 90_000);

it('reads every new log that shares the newest shown log’s time, past a page of them', async () => {
  const track = vi.spyOn(logger, 'trackEvent').mockImplementation(() => undefined);
  // 150 logs at 10:02, the time of the newest shown log `b`, whose ids fall either side of it.
  const tied = [
    ...Array.from({ length: 50 }, (_, n) => `a${String(n).padStart(2, '0')}`),
    'b',
    ...Array.from({ length: 99 }, (_, n) => `c${String(n).padStart(2, '0')}`),
  ].map((id) => log(id, 2));
  const tails: ExploreDocument[] = [];
  answer((document) => {
    if (isTail(document)) {
      tails.push(document);
      // Newest first, then by id: the first page ends inside the tie.
      return firstQuery(document)?.cursor === 'tied'
        ? ok({ rows: [...tied.slice(100), log('a', 1)] })
        : ok({ rows: tied.slice(0, 100), truncated: true, nextCursor: 'tied' });
    }
    return ok({ rows: [log('b', 2), log('a', 1)] });
  });
  mount();
  const live = await screen.findByRole('button', { name: 'Live' });
  await screen.findByText(/^2 logs, per /);

  vi.useFakeTimers();
  fireEvent.click(live);
  await act(() => vi.advanceTimersByTimeAsync(5_000));
  expect(tails.map((document) => firstQuery(document)?.cursor)).toEqual([undefined, 'tied']);
  const shown = bodies();
  expect(shown).toHaveLength(151);
  for (const { id } of tied) {
    expect(shown).toContain(`log ${id}`);
  }
  expect(screen.queryByText(/Some new logs aren’t shown/)).not.toBeInTheDocument();

  // The next read finds the same logs, all known now: nothing joins, nothing is said.
  await act(() => vi.advanceTimersByTimeAsync(5_000));
  expect(tails).toHaveLength(4);
  expect(bodies()).toEqual(shown);
  expect(screen.queryByText(/Some new logs aren’t shown/)).not.toBeInTheDocument();
  expect(capped(track)).toBe(0);
}, 90_000);

it('sends one capped event for each read whose new logs pass the 240 Live keeps', async () => {
  const track = vi.spyOn(logger, 'trackEvent').mockImplementation(() => undefined);
  let reads = 0;
  answer((document) => {
    if (isTail(document)) {
      reads += 1;
      // 60 new logs, then the logs already shown: the read reaches what the list holds.
      const fresh = Array.from({ length: 60 }, (_, n) =>
        log(`r${reads}-${String(59 - n).padStart(2, '0')}`, 3)
      );
      return ok({ rows: [...fresh, log('b', 2), log('a', 1)], truncated: true, nextCursor: 'x' });
    }
    return ok({ rows: [log('b', 2), log('a', 1)] });
  });
  mount();
  const live = await screen.findByRole('button', { name: 'Live' });
  await screen.findByText(/^2 logs, per /);

  vi.useFakeTimers();
  fireEvent.click(live);
  const events: number[] = [];
  for (let read = 0; read < 6; read += 1) {
    await act(() => vi.advanceTimersByTimeAsync(5_000));
    events.push(capped(track));
  }
  // One request a read; the fifth and sixth each push 60 logs past 240.
  expect(reads).toBe(6);
  expect(events).toEqual([0, 0, 0, 0, 1, 2]);
  expect(bodies()).toHaveLength(242);
  expect(bodies()[0]).toBe('log r6-59');
  expect(screen.getByText(/^Some new logs aren’t shown/)).toBeVisible();
}, 90_000);

it('holds Run, Refresh, picks and the volume for a refused Live read’s delay', async () => {
  const track = vi.spyOn(logger, 'trackEvent').mockImplementation(() => undefined);
  let tails = 0;
  answer((document) => {
    if (isTail(document)) {
      tails += 1;
      return Promise.reject(refused(3));
    }
    return ok({ rows: [log('a', 1)] });
  });
  mount();
  const live = await screen.findByRole('button', { name: 'Live' });
  await screen.findByText(/^2 logs, per /);
  await waitFor(() => expect(screen.getByTestId('range-brush')).toBeInTheDocument());

  vi.useFakeTimers();
  fireEvent.click(live);
  await act(() => vi.advanceTimersByTimeAsync(5_000));
  expect(tails).toBe(1);
  expect(track).toHaveBeenCalledWith('explore.live_tail_read', { outcome: 'refused' });
  const sent = sdk.mock.calls.length;

  const run = screen.getByRole('button', { name: 'Run query' });
  expect(run).toBeDisabled();
  fireEvent.keyDown(screen.getByRole('textbox', { name: 'Filter' }), { key: 'Enter' });
  fireEvent.keyDown(screen.getByRole('textbox', { name: 'Filter' }), {
    key: 'Enter',
    ctrlKey: true,
  });
  fireEvent.keyDown(screen.getAllByRole('button', { name: 'More' })[0], { key: 'Enter' });
  expect(screen.getByRole('menuitem', { name: 'Refresh' })).toHaveAttribute(
    'aria-disabled',
    'true'
  );
  fireEvent.keyDown(screen.getByRole('menuitem', { name: 'Refresh' }), { key: 'Escape' });
  const from = screen.getByRole('combobox', { name: 'From' });
  fireEvent.change(from, { target: { value: '3 days' } });
  fireEvent.keyDown(from, { key: 'Enter' });
  expect(screen.queryByTestId('range-brush')).not.toBeInTheDocument();
  await seconds(1);
  expect(sdk.mock.calls.length).toBe(sent);

  // The delay passes: Run sends the draft the pick left, once.
  await seconds(3);
  expect(screen.getByRole('button', { name: 'Run query' })).toBeEnabled();
  fireEvent.click(screen.getByRole('button', { name: 'Run query' }));
  await act(() => vi.advanceTimersByTimeAsync(0));
  expect(listReads().slice(-1)[0]?.range).toEqual({ last: '3d' });
}, 30_000);

it('holds Earlier, Later and the scope for a refused Nearby side, and retries only that side', async () => {
  const sides: string[] = [];
  let refuseBefore = true;
  answer((document) => {
    const name = String(queryName(document));
    if (name === 'before' || name === 'after') {
      sides.push(name);
      if (name === 'before' && refuseBefore) {
        refuseBefore = false;
        return Promise.reject(refused(3));
      }
      return ok({
        rows: [log(name === 'before' ? 'earlier' : 'later', name === 'before' ? 3 : 7)],
        truncated: true,
      });
    }
    return ok({ rows: [log('b', 5), log('a', 1)] });
  });
  mount();
  const panel = await openNearby(/log b$/, true);
  expect(within(panel).getByText("Nearby logs couldn't load.")).toBeVisible();
  // The side that answered keeps its logs.
  expect(within(panel).getByText('log later')).toBeVisible();
  expect(sides).toEqual(['before', 'after']);

  const earlier = within(panel).getByRole('button', { name: 'Earlier' });
  expect(earlier).toBeDisabled();
  expect(within(panel).getByRole('button', { name: 'Later' })).toBeDisabled();
  expect(within(panel).getByRole('button', { name: 'From service' })).toBeDisabled();
  expect(within(panel).getByRole('button', { name: /^Try again in \d s$/ })).toBeDisabled();
  // Every read on the page waits for the same delay.
  expect(screen.getByRole('button', { name: 'Run query' })).toBeDisabled();
  fireEvent.click(earlier);
  await seconds(1);
  expect(sides).toHaveLength(2);

  await seconds(3);
  fireEvent.click(within(panel).getByRole('button', { name: 'Try again' }));
  await act(() => vi.advanceTimersByTimeAsync(0));
  expect(sides).toEqual(['before', 'after', 'before']);
  expect(within(panel).getByText('log earlier')).toBeVisible();
  expect(within(panel).getByRole('button', { name: 'Earlier' })).toBeEnabled();
}, 30_000);

it('waits for the longer delay when both Nearby sides are refused', async () => {
  const sides: string[] = [];
  answer((document) => {
    const name = String(queryName(document));
    if (name === 'before' || name === 'after') {
      sides.push(name);
      return sides.length <= 2
        ? Promise.reject(refused(name === 'before' ? 2 : 6))
        : ok({ rows: [log(name === 'before' ? 'earlier' : 'later', name === 'before' ? 3 : 7)] });
    }
    return ok({ rows: [log('b', 5), log('a', 1)] });
  });
  mount();
  const panel = await openNearby(/log b$/, true);
  expect(within(panel).getByText("Nearby logs couldn't load.")).toBeVisible();
  await seconds(3);
  // The 2-second side has passed; the 6-second one holds Try again and every Nearby read.
  expect(within(panel).getByRole('button', { name: /^Try again in \d s$/ })).toBeDisabled();
  expect(within(panel).getByRole('button', { name: 'Earlier' })).toBeDisabled();
  await seconds(4);
  fireEvent.click(within(panel).getByRole('button', { name: 'Try again' }));
  await act(() => vi.advanceTimersByTimeAsync(0));
  expect(sides).toEqual(['before', 'after', 'before', 'after']);
  expect(within(panel).getByText('log earlier')).toBeVisible();
  expect(within(panel).getByText('log later')).toBeVisible();
}, 30_000);

it('shows a new Nearby scope’s own logs only, and opens them only once they have loaded', async () => {
  let release: () => void = () => undefined;
  const traceAnswered = new Promise<void>((resolve) => {
    release = resolve;
  });
  answer(async (document) => {
    const name = String(queryName(document));
    const filter = filterOf(document);
    if (name === 'before' || name === 'after') {
      const scope = filter.startsWith('trace_id') ? 'trace' : 'service';
      if (scope === 'trace') {
        await traceAnswered;
      }
      return ok({ rows: [log(`${scope} ${name}`, name === 'before' ? 3 : 7)] });
    }
    return ok({ rows: [log('b', 5, { trace_id: 'trace-1' }), log('a', 1)] });
  });
  mount();
  const panel = await openNearby(/log b$/);
  expect(await within(panel).findByText('log service before')).toBeVisible();
  const open = within(panel).getByRole('button', { name: 'Open these in Logs' });
  await waitFor(() => expect(open).toBeEnabled());

  fireEvent.keyDown(within(panel).getByRole('button', { name: 'From service' }), { key: 'Enter' });
  fireEvent.click(screen.getByRole('menuitem', { name: 'From trace' }));
  expect(await within(panel).findByRole('button', { name: 'From trace' })).toBeVisible();
  // The service's logs don't stay under the trace's label while its reads are out.
  expect(within(panel).queryByText('log service before')).not.toBeInTheDocument();
  expect(within(panel).getByRole('button', { name: 'Open these in Logs' })).toBeDisabled();

  await act(() => {
    release();
    return traceAnswered;
  });
  expect(await within(panel).findByText('log trace before')).toBeVisible();
  await waitFor(() =>
    expect(within(panel).getByRole('button', { name: 'Open these in Logs' })).toBeEnabled()
  );
});

it('runs a dragged volume range once, with the draft’s edits, and ignores a click', async () => {
  answer(() => ok({ rows: [log('b', 5), log('a', 1)] }));
  mount();
  await screen.findByText(/^2 logs, per /);
  // An edit that has not run yet: the drag keeps it.
  fireEvent.change(screen.getByRole('textbox', { name: 'Filter' }), {
    target: { value: 'severity_number >= 17' },
  });
  const host = await volumeSurface();
  const runs = listReads().length;
  const counted = volumeReads();

  // A click selects nothing and sends nothing.
  fireEvent.pointerDown(host, {
    clientX: 150,
    clientY: 50,
    button: 0,
    isPrimary: true,
    pointerId: 1,
  });
  fireEvent.pointerUp(host, { clientX: 151, clientY: 50, pointerId: 1 });
  // A drag from right to left selects the same range, in order, and sends nothing until release.
  fireEvent.pointerDown(host, {
    clientX: 450,
    clientY: 50,
    button: 0,
    isPrimary: true,
    pointerId: 2,
  });
  fireEvent.pointerMove(host, { clientX: 150, clientY: 50, pointerId: 2 });
  expect(listReads()).toHaveLength(runs);
  fireEvent.pointerUp(host, { clientX: 150, clientY: 50, pointerId: 2 });

  await waitFor(() => expect(listReads()).toHaveLength(runs + 1));
  expect(listReads().slice(-1)[0]).toEqual({
    ...starterLogs(),
    range: { start: '2026-11-28T10:15:00.000Z', end: '2026-11-28T10:45:00.000Z' },
    queries: [{ ...starterLogs().queries[0], filter: 'severity_number >= 17' }],
  });
  await waitFor(() => expect(volumeReads()).toBe(counted + 1));
  const volume = sdk.mock.calls
    .map(([request]) => request.document)
    .filter(isVolume)
    .slice(-1)[0];
  expect(firstQuery(volume ?? {})?.filter).toBe('severity_number >= 17');
  const window = volume?.range as { start: string; end: string } | undefined;
  expect([Date.parse(window?.start ?? ''), Date.parse(window?.end ?? '')]).toEqual([
    Date.parse('2026-11-28T10:15:00Z'),
    Date.parse('2026-11-28T10:45:00Z'),
  ]);
  expect(listReads()).toHaveLength(runs + 1);
});

it('drops a volume drag whose pointer is cancelled or loses capture: no read, no edit', async () => {
  answer(() => ok({ rows: [log('b', 5), log('a', 1)] }));
  mount();
  await screen.findByText(/^2 logs, per /);
  const filter = screen.getByRole('textbox', { name: 'Filter' });
  fireEvent.change(filter, { target: { value: 'severity_number >= 17' } });
  const host = await volumeSurface();
  const sent = sdk.mock.calls.length;

  for (const [pointerId, end] of [
    [1, fireEvent.pointerCancel],
    [2, fireEvent.lostPointerCapture],
  ] as const) {
    fireEvent.pointerDown(host, {
      clientX: 150,
      clientY: 50,
      button: 0,
      isPrimary: true,
      pointerId,
    });
    fireEvent.pointerMove(host, { clientX: 450, clientY: 50, pointerId });
    expect(screen.getByTestId('range-brush-band')).toBeInTheDocument();
    end(host, { pointerId });
    expect(screen.queryByTestId('range-brush-band')).not.toBeInTheDocument();
    // A release after the cancel selects nothing either.
    fireEvent.pointerUp(host, { clientX: 450, clientY: 50, pointerId });
  }
  await act(() => new Promise((resolve) => setTimeout(resolve, 50)));
  expect(sdk.mock.calls).toHaveLength(sent);
  expect(filter).toHaveValue('severity_number >= 17');
  expect(screen.getByRole('combobox', { name: 'From' })).toHaveValue('Nov 28 10:00');
  expect(screen.getByText('Showing the last run. Run again to apply edits.')).toBeVisible();
});

it('drops a volume drag when a newer run starts before release, and sends only that run', async () => {
  answer(() => ok({ rows: [log('b', 5), log('a', 1)] }));
  mount();
  await screen.findByText(/^2 logs, per /);
  const filter = screen.getByRole('textbox', { name: 'Filter' });
  fireEvent.change(filter, { target: { value: 'severity_number >= 17' } });
  const host = await volumeSurface();
  const runs = listReads().length;
  const counted = volumeReads();

  fireEvent.pointerDown(host, {
    clientX: 150,
    clientY: 50,
    button: 0,
    isPrimary: true,
    pointerId: 3,
  });
  fireEvent.pointerMove(host, { clientX: 450, clientY: 50, pointerId: 3 });
  // Ctrl+Enter, the run shortcut off a Mac, while the pointer is still down.
  fireEvent.keyDown(filter, { key: 'Enter', ctrlKey: true });
  fireEvent.pointerUp(host, { clientX: 450, clientY: 50, pointerId: 3 });

  await waitFor(() => expect(volumeReads()).toBe(counted + 1));
  await act(() => new Promise((resolve) => setTimeout(resolve, 50)));
  // The run kept the draft's relative hour: no zoom reached it, before or after the release.
  expect(listReads().slice(runs)).toEqual([
    {
      ...starterLogs(),
      queries: [{ ...starterLogs().queries[0], filter: 'severity_number >= 17' }],
    },
  ]);
  expect(volumeReads()).toBe(counted + 1);
});

it('starts no Nearby, trace or span read while a refusal’s delay holds the page', async () => {
  const sent: string[] = [];
  answer((document) => {
    if (document.result === 'trace') {
      sent.push('trace');
      return ok({ spans, truncated: false });
    }
    const name = String(queryName(document));
    if (name === 'before' || name === 'after') {
      sent.push(name);
      return name === 'before'
        ? Promise.reject(refused(3))
        : ok({ rows: [log('later', 7)], truncated: true });
    }
    if (filterOf(document).includes('span_id =')) {
      sent.push(`span ${name}`);
      return ok({ rows: [] });
    }
    return ok({ rows: [log('b', 5, { trace_id: 'trace-1', span_id: 'span-b' }), log('a', 1)] });
  });
  mount();
  fireEvent.click(await screen.findByRole('button', { name: /log b$/ }));
  const panel = await screen.findByRole('complementary', { name: 'Log detail' });
  fireEvent.click(within(panel).getByRole('tab', { name: 'Trace' }));
  await within(panel).findByRole('group', { name: 'Trace waterfall' });
  expect(sent).toEqual(['trace']);

  vi.useFakeTimers();
  fireEvent.click(within(panel).getByRole('tab', { name: 'Nearby' }));
  await act(() => vi.advanceTimersByTimeAsync(0));
  expect(sent).toEqual(['trace', 'before', 'after']);
  expect(within(panel).getByText("Nearby logs couldn't load.")).toBeVisible();

  // Away from Nearby and back: its reads left the cache, and neither goes again yet.
  fireEvent.click(within(panel).getByRole('tab', { name: 'Log' }));
  await act(() => vi.advanceTimersByTimeAsync(0));
  fireEvent.click(within(panel).getByRole('tab', { name: 'Nearby' }));
  await act(() => vi.advanceTimersByTimeAsync(0));
  expect(sent).toEqual(['trace', 'before', 'after']);
  expect(within(panel).getByRole('button', { name: /^Try again in \d s$/ })).toBeDisabled();

  // A span in the log's trace waits too, and says for how long.
  fireEvent.click(within(panel).getByRole('tab', { name: 'Trace' }));
  await act(() => vi.advanceTimersByTimeAsync(0));
  const waterfall = within(panel).getByRole('group', { name: 'Trace waterfall' });
  fireEvent.click(within(waterfall).getByRole('button', { name: /^charge,/ }));
  await act(() => vi.advanceTimersByTimeAsync(0));
  expect(sent).toEqual(['trace', 'before', 'after']);
  const details = within(panel).getByRole('region', { name: 'Span details' });
  expect(within(details).getByRole('button', { name: /^Try Again in \ds$/ })).toBeDisabled();

  // Once the delay has passed, a read goes only when asked.
  await seconds(4);
  expect(sent).toEqual(['trace', 'before', 'after']);
  fireEvent.click(within(details).getByRole('button', { name: 'Try Again' }));
  await act(() => vi.advanceTimersByTimeAsync(0));
  expect(sent).toEqual(['trace', 'before', 'after', 'span span']);
}, 30_000);

it('holds every tab for a refused volume read, and its Try again for a longer refusal after it', async () => {
  let volumes = 0;
  let refuseVolume: (error: unknown) => void = () => undefined;
  const sides: string[] = [];
  sdk.mockImplementation(({ document }) => {
    if (isVolume(document)) {
      volumes += 1;
      return volumes === 1
        ? new Promise((_, reject) => {
            refuseVolume = reject;
          })
        : ok({ points: [{ bucket: at(0), group: '', values: { logs: 2 } }] });
    }
    const name = String(queryName(document));
    if (name === 'before' || name === 'after') {
      sides.push(name);
      return Promise.reject(refused(6));
    }
    return ok({ rows: [log('b', 5), log('a', 1)] });
  });
  mount();
  await waitFor(() => expect(volumes).toBe(1));
  vi.useFakeTimers();
  await act(() => {
    refuseVolume(refused(2));
    return vi.advanceTimersByTimeAsync(0);
  });
  const volume = screen.getByRole('group', { name: 'Log volume' });
  expect(within(volume).getByText("Log volume couldn't load.")).toBeVisible();

  // The volume's refusal holds Run query on every tab, not only its own.
  expect(within(openTab()).getByRole('button', { name: 'Run query' })).toBeDisabled();
  chooseTab('Traces');
  expect(within(openTab()).getByRole('button', { name: 'Run query' })).toBeDisabled();
  await seconds(3);
  expect(within(openTab()).getByRole('button', { name: 'Run query' })).toBeEnabled();
  chooseTab('Logs');

  // Nearby is refused for 6 s after the volume's 2 s have passed: the volume waits for it too.
  fireEvent.click(screen.getByRole('button', { name: /log b$/ }));
  const panel = screen.getByRole('complementary', { name: 'Log detail' });
  fireEvent.click(within(panel).getByRole('tab', { name: 'Nearby' }));
  await act(() => vi.advanceTimersByTimeAsync(0));
  expect(sides).toEqual(['before', 'after']);
  const retry = within(volume).getByRole('button', { name: /^Try again in \d s$/ });
  expect(retry).toBeDisabled();
  fireEvent.click(retry);
  await seconds(5);
  expect(volumes).toBe(1);
  await seconds(2);
  fireEvent.click(within(volume).getByRole('button', { name: 'Try again' }));
  await act(() => vi.advanceTimersByTimeAsync(0));
  expect(volumes).toBe(2);
}, 30_000);

it('starts a run’s volume only once a refusal that came while the run read has passed', async () => {
  const logs: Array<(rows: RawRow[]) => void> = [];
  let refuseTraces: (error: unknown) => void = () => undefined;
  sdk.mockImplementation(({ document }) => {
    if (isVolume(document)) {
      return ok({ points: [{ bucket: at(0), group: '', values: { logs: 2 } }] });
    }
    if (isCompanion(document)) {
      return ok({ rows: [] });
    }
    if (queryName(document) === 'logs') {
      if (logs.length === 0) {
        logs.push(() => undefined);
        return ok({ rows: [log('b', 5), log('a', 1)] });
      }
      return new Promise((resolve) => {
        logs.push((rows) => {
          resolve(ok({ rows }));
        });
      });
    }
    return new Promise((_, reject) => {
      refuseTraces = reject;
    });
  });
  mount();
  await screen.findByText(/^2 logs, per /);
  expect(volumeReads()).toBe(1);
  chooseTab('Traces');
  fireEvent.click(within(openTab()).getByRole('button', { name: 'Run query' }));
  chooseTab('Logs');
  fireEvent.click(within(openTab()).getByRole('button', { name: 'Run query' }));
  await waitFor(() => expect(logs).toHaveLength(2));

  vi.useFakeTimers();
  // The Traces run is refused for 3 s while the Logs run reads; then the Logs run answers.
  await act(() => {
    refuseTraces(refused(3));
    return vi.advanceTimersByTimeAsync(0);
  });
  await act(() => {
    logs[1]([log('c', 6), log('b', 5)]);
    return vi.advanceTimersByTimeAsync(0);
  });
  expect(screen.getByText('log c')).toBeVisible();
  expect(volumeReads()).toBe(1);
  expect(screen.getByText(/^Reading the log volume in \d s$/)).toBeVisible();
  await seconds(4);
  expect(volumeReads()).toBe(2);
  expect(screen.getByText(/^2 logs, per /)).toBeVisible();
}, 30_000);

it('drops a log’s span details once Live pushes it out of the list, and reads the open log’s', async () => {
  vi.spyOn(logger, 'trackEvent').mockImplementation(() => undefined);
  const client = new QueryClient();
  let tails = 0;
  answer((document) => {
    if (document.result === 'trace') {
      return ok({ spans, truncated: false });
    }
    if (filterOf(document).includes('span_id =')) {
      return ok({ rows: [] });
    }
    if (isTail(document)) {
      tails += 1;
      // The first read brings one log in a trace; each later read 100 newer logs.
      return ok({
        rows:
          tails === 1
            ? [log('traced', 3, { trace_id: 'trace-1', span_id: 'span-b' })]
            : Array.from({ length: 100 }, (_, n) =>
                log(`t${tails}-${String(99 - n).padStart(2, '0')}`, 4)
              ),
      });
    }
    return ok({ rows: [log('b', 2, { trace_id: 'trace-1', span_id: 'span-a' }), log('a', 1)] });
  });
  mount(client);
  const live = await screen.findByRole('button', { name: 'Live' });
  await screen.findByText(/^2 logs, per /);
  const spanDetails = () => client.getQueryCache().findAll({ queryKey: [SPAN_DETAIL_QUERY] });
  async function openSpan(row: RegExp) {
    fireEvent.click(screen.getByRole('button', { name: row }));
    const panel = screen.getByRole('complementary', { name: 'Log detail' });
    fireEvent.click(within(panel).getByRole('tab', { name: 'Trace' }));
    await act(() => vi.advanceTimersByTimeAsync(0));
    const waterfall = within(panel).getByRole('group', { name: 'Trace waterfall' });
    fireEvent.click(within(waterfall).getByRole('button', { name: /^charge,/ }));
    await act(() => vi.advanceTimersByTimeAsync(0));
    return panel;
  }

  vi.useFakeTimers();
  fireEvent.click(live);
  await act(() => vi.advanceTimersByTimeAsync(5_000));
  let panel = await openSpan(/log traced$/);
  expect(within(panel).getByRole('region', { name: 'Span details' })).toBeVisible();
  expect(spanDetails()).toHaveLength(2);
  fireEvent.click(within(panel).getByRole('button', { name: 'Close' }));

  // 300 newer logs: Live keeps 240 of them, and the traced log leaves with its span details.
  for (let read = 0; read < 3; read += 1) {
    await act(() => vi.advanceTimersByTimeAsync(5_000));
  }
  expect(screen.queryByRole('button', { name: /log traced$/ })).not.toBeInTheDocument();
  expect(spanDetails()).toHaveLength(0);

  // A log the list still holds reads its span's details as before.
  panel = await openSpan(/log b$/);
  expect(within(panel).getByRole('region', { name: 'Span details' })).toBeVisible();
  expect(spanDetails()).toHaveLength(2);
}, 90_000);
