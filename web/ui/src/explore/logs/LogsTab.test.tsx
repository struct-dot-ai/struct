import { QueryClient, QueryClientProvider } from '@tanstack/react-query';
import { act, fireEvent, render, screen, waitFor, within } from '@testing-library/react';
import { beforeEach, expect, it, vi } from 'vitest';
import {
  type ApiAnswer,
  type ChartPlot,
  HttpError,
  HttpHeaders,
  type TelemetryQueryAnswer as TelemetryQueryResponse,
  WithExplore,
  queryTelemetry,
} from '../test/source';
import { printDocument, starterLogs, type ExploreDocument } from '../../telemetry/explore-document';
import type { RawRow } from '../../telemetry/explore-results';
import { ExplorePage } from '../ExplorePage';

const Plot = (({ spec }: { spec: { description?: string } }) => (
  <div role="img" aria-label={spec.description ?? 'chart'} />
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
  (document.queries as Array<Record<string, unknown>>)[0];
const queryName = (document: ExploreDocument) => firstQuery(document)?.name;
const isTail = (document: ExploreDocument) =>
  typeof (document.range as { last?: string }).last === 'string' &&
  /^\d+s$/.test((document.range as { last: string }).last);

type Answer = (document: ExploreDocument) => Promise<ApiAnswer<TelemetryQueryResponse>>;

/** Answers the volume with 2 logs, a full-log read and the facets with nothing, and every other read with `rows`. */
function answer(rows: Answer) {
  sdk.mockImplementation(({ document }) => {
    if (document.result === 'time_series') {
      return ok({ points: [{ bucket: at(0), group: '', values: { logs: 2 } }] });
    }
    if (queryName(document) === 'log') {
      return ok({ rows: [] });
    }
    if (document.result === 'fields') {
      return ok({ matched: 0, top: {} });
    }
    return rows(document);
  });
}

function mount(document: ExploreDocument = starterLogs()) {
  render(
    <QueryClientProvider client={new QueryClient()}>
      <WithExplore Plot={Plot}>
        <ExplorePage initial={{ text: printDocument(document) }} />
      </WithExplore>
    </QueryClientProvider>
  );
}

function bodies() {
  return within(screen.getByRole('list', { name: 'Logs' }))
    .getAllByRole('button')
    .map((row) => row.lastElementChild?.textContent);
}

beforeEach(() => {
  sdk.mockReset();
});

it('tails a relative Logs list every 5 seconds and holds new logs while a log is open', async () => {
  const tails: ExploreDocument[] = [];
  let arriving: RawRow[] = [];
  answer((document) => {
    if (isTail(document)) {
      tails.push(document);
      const rows = arriving;
      arriving = [];
      return ok({ rows });
    }
    return ok({ rows: [log('b', 2), log('a', 1)] });
  });
  mount();
  const live = await screen.findByRole('button', { name: 'Live' });
  expect(live).toHaveAttribute('aria-pressed', 'false');
  expect(await screen.findByText(/^2 logs, per /)).toBeVisible();

  vi.useFakeTimers();
  try {
    fireEvent.click(live);
    arriving = [log('c', 3)];
    await act(() => vi.advanceTimersByTimeAsync(4_999));
    expect(tails).toHaveLength(0);
    await act(() => vi.advanceTimersByTimeAsync(1));
    expect(tails).toHaveLength(1);
    expect(firstQuery(tails[0])).toMatchObject({
      name: 'logs',
      order: [{ by: 'timestamp', direction: 'desc' }],
      limit: 100,
    });
    expect(bodies()).toEqual(['log c', 'log b', 'log a']);
    expect(screen.getByText(/^3 logs, per /)).toBeVisible();
    expect(screen.queryByText(/Some new logs aren’t shown/)).not.toBeInTheDocument();

    fireEvent.click(screen.getByRole('button', { name: /log b$/ }));
    arriving = [log('e', 5), log('d', 4)];
    await act(() => vi.advanceTimersByTimeAsync(5_000));
    expect(tails).toHaveLength(2);
    expect(bodies()).toEqual(['log c', 'log b', 'log a']);
    fireEvent.click(screen.getByRole('button', { name: '2 new logs' }));
    expect(bodies()).toEqual(['log e', 'log d', 'log c', 'log b', 'log a']);
    expect(screen.queryByRole('button', { name: /new logs?$/ })).not.toBeInTheDocument();

    fireEvent.click(screen.getByRole('button', { name: 'Live' }));
    await act(() => vi.advanceTimersByTimeAsync(10_000));
    expect(tails).toHaveLength(2);
  } finally {
    vi.useRealTimers();
  }
  // Many fake-timer steps: give a loaded machine room.
}, 20_000);

it('pauses Live on a refused read and resumes only from Resume Live after its delay', async () => {
  let tails = 0;
  answer((document) => {
    if (isTail(document)) {
      tails += 1;
      return tails === 1 ? Promise.reject(refused(3)) : ok({ rows: [] });
    }
    return ok({ rows: [log('a', 1)] });
  });
  mount();
  const live = await screen.findByRole('button', { name: 'Live' });
  vi.useFakeTimers();
  try {
    fireEvent.click(live);
    await act(() => vi.advanceTimersByTimeAsync(5_000));
    expect(tails).toBe(1);
    expect(screen.getByText('Live paused')).toBeVisible();
    expect(screen.getByText('Telemetry query rate limit reached.')).toBeVisible();
    expect(screen.getByRole('button', { name: /^Resume Live in \d s$/ })).toBeDisabled();
    expect(bodies()).toEqual(['log a']);

    // The countdown renders once a second; each step lets it schedule the next.
    for (let second = 0; second < 5; second += 1) {
      await act(() => vi.advanceTimersByTimeAsync(1_000));
    }
    expect(tails).toBe(1);
    fireEvent.click(screen.getByRole('button', { name: 'Resume Live' }));
    await act(() => vi.advanceTimersByTimeAsync(5_000));
    expect(tails).toBe(2);
    expect(screen.queryByText('Live paused')).not.toBeInTheDocument();
  } finally {
    vi.useRealTimers();
  }
  // Many fake-timer steps: give a loaded machine room.
}, 20_000);

it('offers Live only for a relative range', async () => {
  answer(() => ok({ rows: [log('a', 1)] }));
  mount(starterLogs({ start: at(0), end: at(30) }));
  await screen.findByText('log a');
  await screen.findByText(/^2 logs, per /);
  expect(screen.queryByRole('button', { name: 'Live' })).not.toBeInTheDocument();
});

it('reads a log’s neighbours by service, five more on Earlier, and opens them in Logs', async () => {
  const nearby: ExploreDocument[] = [];
  const reads: ExploreDocument[] = [];
  answer((document) => {
    reads.push(document);
    const name = queryName(document);
    if (name === 'before' || name === 'after') {
      nearby.push(document);
      // Earlier logs fill each read, so there may be more; the later side has only one.
      return name === 'before'
        ? ok({
            rows: [log('earlier', 3, { severity_text: 'ERROR', severity_number: 17 })],
            truncated: true,
          })
        : ok({ rows: [log('later', 7)] });
    }
    return ok({ rows: [log('b', 5), log('a', 1)] });
  });
  mount();
  fireEvent.click(await screen.findByRole('button', { name: /log b$/ }));
  const panel = await screen.findByRole('complementary', { name: 'Log detail' });
  fireEvent.click(within(panel).getByRole('tab', { name: 'Nearby' }));
  await within(panel).findByText('log earlier');
  expect(nearby.map(firstQuery)).toEqual([
    expect.objectContaining({
      name: 'before',
      filter: "service.name = 'checkout'",
      order: [
        { by: 'timestamp', direction: 'desc' },
        { by: 'id', direction: 'desc' },
      ],
      limit: 4,
    }),
    expect.objectContaining({
      name: 'after',
      filter: "service.name = 'checkout' AND id != 'b'",
      order: [
        { by: 'timestamp', direction: 'asc' },
        { by: 'id', direction: 'asc' },
      ],
      limit: 4,
    }),
  ]);
  // The two reads split at the log's own time, to the microsecond.
  expect(nearby[0].range).toEqual({ start: '2026-11-28T09:05:00.000Z', end: at(5) });
  expect(nearby[1].range).toEqual({ start: at(5), end: '2026-11-28T11:05:00.000Z' });
  const lines = within(within(panel).getByRole('list', { name: 'Nearby logs' })).getAllByText(
    /^log /
  );
  expect(lines.map((line) => line.textContent)).toEqual(['log earlier', 'log b', 'log later']);
  expect(within(panel).getByText('ERROR')).toHaveClass('text-status');
  // The later side answered with fewer than it asked for: nothing more to read there.
  expect(within(panel).getByRole('button', { name: 'Later' })).toBeDisabled();
  expect(within(panel).getByText('No later logs within the hour after.')).toBeVisible();

  fireEvent.click(within(panel).getByRole('button', { name: 'Earlier' }));
  await waitFor(() => expect(nearby).toHaveLength(3));
  expect(firstQuery(nearby[2])).toMatchObject({ name: 'before', limit: 9 });
  await waitFor(() => expect(within(panel).getByRole('button', { name: 'Earlier' })).toBeEnabled());
  expect(within(panel).getByText('log earlier')).toBeVisible();

  const before = reads.length;
  fireEvent.click(within(panel).getByRole('button', { name: 'Open these in Logs' }));
  await waitFor(() => expect(reads.length).toBe(before + 1));
  expect(firstQuery(reads[before])).toMatchObject({ filter: "service.name = 'checkout'" });
  expect(reads[before].range).toEqual({
    start: `${at(3).slice(0, 19)}.000Z`,
    end: '2026-11-28T10:07:00.001Z',
  });
});

it('pages forward by the cursor and back without a read, and says when nothing matches', async () => {
  const pages: ExploreDocument[] = [];
  answer((document) => {
    pages.push(document);
    return pages.length === 1
      ? ok({ rows: [log('b', 2)], nextCursor: 'page-2' })
      : ok({ rows: [log('a', 1)] });
  });
  mount();
  await screen.findByText('log b');
  fireEvent.click(screen.getByRole('button', { name: 'Next page' }));
  await screen.findByText('log a');
  expect(pages).toHaveLength(2);
  expect(firstQuery(pages[1])).toMatchObject({ cursor: 'page-2' });
  fireEvent.click(screen.getByRole('button', { name: 'Previous page' }));
  expect(await screen.findByText('log b')).toBeVisible();
  expect(pages).toHaveLength(2);

  answer(() => ok({ rows: [] }));
  fireEvent.click(screen.getByRole('button', { name: 'Run query' }));
  expect(await screen.findByText('No logs match in this range.')).toBeVisible();
});
