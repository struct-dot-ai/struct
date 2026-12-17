import { QueryClient, QueryClientProvider } from '@tanstack/react-query';
import { act, fireEvent, render, screen, waitFor, within } from '@testing-library/react';
import { afterEach, beforeEach, expect, it, vi } from 'vitest';
import {
  api,
  type ApiAnswer,
  type ChartPlot,
  createSavedQuery,
  describeTelemetry,
  type ExploreRead,
  HttpError,
  HttpHeaders,
  listSavedQueries,
  listTelemetryServices,
  queryTelemetry,
  savedQueries,
  type SavedQuery,
  type TelemetryQueryAnswer as TelemetryQueryResponse,
  WithExplore,
} from '../test/source';
import {
  combineFilter,
  printDocument,
  starterLogs,
  type ExploreDocument,
} from '../../telemetry/explore-document';
import { ExplorePage } from '../ExplorePage';
import { withoutRange } from './saved-documents';

// The Saved menu on Explore's page: the list read and opening a saved query keep the
// page's one refusal hold, as every read and pick on the page does; its writes don't.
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

/** A 429 naming its delay, as the server sends it. */
function refused(retryAfterSeconds: number) {
  const config = { headers: new HttpHeaders() };
  return new HttpError('HTTP failure', undefined, config, undefined, {
    status: 429,
    statusText: '',
    headers: {},
    data: { detail: { code: 'rate_limited', message: 'Rate limit reached.', retryAfterSeconds } },
    config,
  });
}

/** A busy 503 as the server sends it: its delay only in `Retry-After`, which the browser can read
 * because the API exposes that header (`expose_headers` in the server's `main.py`). */
function busy(seconds: number) {
  const config = { headers: new HttpHeaders() };
  return new HttpError('HTTP failure', undefined, config, undefined, {
    status: 503,
    statusText: '',
    headers: { 'retry-after': String(seconds) },
    data: {
      detail: {
        code: 'telemetry_query_busy',
        message: `Struct's telemetry reads are busy right now. Try again in ${seconds} seconds.`,
      },
    },
    config,
  });
}

const CHECKOUT_ERRORS = combineFilter('checkout-api', 'severity_number >= 17');
const starter = starterLogs();
const SAVED: SavedQuery = {
  id: 'sq-checkout',
  name: 'Checkout errors',
  signal: 'logs',
  visibility: 'private',
  document: withoutRange({
    ...starter,
    queries: [{ ...starter.queries[0], filter: CHECKOUT_ERRORS }],
  }),
  ownerName: 'Sam Rivera',
  mine: true,
  canDelete: true,
  createdAt: '2026-12-08T12:00:00Z',
  updatedAt: '2026-12-08T12:00:00Z',
};

/** The Logs rows reads sent, oldest first (not the volume or facets beside them). */
const rows = () =>
  sdk.mock.calls
    .map(([request]) => request.document as ExploreDocument)
    .filter((document) => document.result === 'raw');
const filterOf = (document: ExploreDocument | undefined) =>
  (document?.queries as Array<{ filter?: string }> | undefined)?.[0]?.filter;

/** Answers every read; the next rows read is refused for `refuseNext` seconds when set, or fails
 * with `failNext`. */
let refuseNext = 0;
let failNext: HttpError | null = null;
function answerAll() {
  sdk.mockImplementation(({ document }) => {
    if (document.result === 'raw') {
      if (failNext) {
        const failure = failNext;
        failNext = null;
        return Promise.reject(failure);
      }
      if (refuseNext > 0) {
        const seconds = refuseNext;
        refuseNext = 0;
        return Promise.reject(refused(seconds));
      }
      return ok({ rows: [] });
    }
    return document.result === 'fields'
      ? ok({ fields: {}, matched: 0, top: {} })
      : ok({ points: [] });
  });
}

/** The workspace's call, as the route gives it to the page and to the Saved menu's writes. */
const read: ExploreRead = async (signal, load) => (await load({ signal }, api)).data;

function mount() {
  render(
    <QueryClientProvider client={new QueryClient()}>
      <WithExplore Plot={Plot} read={read} savedQueries={savedQueries}>
        <ExplorePage initial={{ text: printDocument(starterLogs()) }} />
      </WithExplore>
    </QueryClientProvider>
  );
}

const runButton = () => screen.getByRole('button', { name: 'Run query' });
const savedChip = () => screen.getByRole('button', { name: /^Saved/ });

/** Steps the fake clock a second at a time, so each countdown renders and schedules the next. */
async function seconds(count: number) {
  for (let second = 0; second < count; second += 1) {
    await act(() => vi.advanceTimersByTimeAsync(1_000));
  }
}

beforeEach(() => {
  refuseNext = 0;
  failNext = null;
  sdk.mockReset();
  answerAll();
  vi.mocked(listTelemetryServices)
    .mockReset()
    .mockResolvedValue(respond({ services: [] }) as never);
  vi.mocked(describeTelemetry)
    .mockReset()
    .mockResolvedValue(respond({ signal: 'logs', fields: [], total: 0 }) as never);
  vi.mocked(listSavedQueries)
    .mockReset()
    .mockResolvedValue(respond({ queries: [SAVED] }));
  vi.mocked(createSavedQuery).mockReset();
});

afterEach(() => {
  vi.useRealTimers();
});

/** Lets promises settle and zero-delay timers run, on the fake clock. */
const settle = () => act(() => vi.advanceTimersByTimeAsync(0));

it('opens a saved query during a refusal’s delay into the draft only, and Run query sends it after', async () => {
  mount();
  await waitFor(() => expect(rows()).toHaveLength(1));
  fireEvent.click(savedChip());
  let menu = await screen.findByRole('dialog', { name: 'Saved queries' });
  await within(menu).findByText('Checkout errors');
  fireEvent.keyDown(menu, { key: 'Escape' });
  await waitFor(() =>
    expect(screen.queryByRole('dialog', { name: 'Saved queries' })).not.toBeInTheDocument()
  );

  // The next run is refused for 3 s, on the fake clock, so its delay counts there: the page is held.
  vi.useFakeTimers();
  refuseNext = 3;
  fireEvent.click(runButton());
  await settle();
  expect(runButton()).toBeDisabled();
  const sent = rows().length;

  // Opening the menu now waits to read the list, and says how long; the last list stays.
  fireEvent.click(savedChip());
  await settle();
  menu = screen.getByRole('dialog', { name: 'Saved queries' });
  expect(within(menu).getByText('Reading saved queries in 3 s…')).toBeInTheDocument();
  expect(listSavedQueries).toHaveBeenCalledTimes(1);

  // Opening the saved query puts it in the draft, named, and sends nothing.
  fireEvent.click(within(menu).getByRole('button', { name: /^Checkout errors/ }));
  await settle();
  expect(screen.getByRole('textbox', { name: 'Filter' })).toHaveValue('severity_number >= 17');
  expect(screen.getByRole('button', { name: /^Checkout errors/ })).toBeInTheDocument();
  expect(rows()).toHaveLength(sent);
  expect(runButton()).toBeDisabled();

  // The delay passes: the list reads by itself, and Run query sends the saved query, once.
  await seconds(4);
  expect(listSavedQueries).toHaveBeenCalledTimes(2);
  expect(rows()).toHaveLength(sent);
  expect(runButton()).toBeEnabled();
  fireEvent.click(runButton());
  await settle();
  expect(rows()).toHaveLength(sent + 1);
  expect(filterOf(rows()[sent])).toBe(CHECKOUT_ERRORS);
}, 30_000);

it('holds every read on the page for a refused list read, and its Try again waits too', async () => {
  vi.mocked(listSavedQueries).mockReset().mockRejectedValueOnce(refused(3));
  vi.mocked(listSavedQueries).mockResolvedValue(respond({ queries: [SAVED] }));
  mount();
  await waitFor(() => expect(rows()).toHaveLength(1));

  // The list read is refused for 3 s, on the fake clock: Run query and Try again wait for it.
  vi.useFakeTimers();
  fireEvent.click(savedChip());
  await settle();
  await settle();
  const menu = screen.getByRole('dialog', { name: 'Saved queries' });
  expect(within(menu).getByText('Saved queries could not load.')).toBeInTheDocument();
  expect(runButton()).toBeDisabled();
  expect(within(menu).getByRole('button', { name: 'Try again in 3 s' })).toBeDisabled();

  await seconds(4);
  expect(runButton()).toBeEnabled();
  expect(listSavedQueries).toHaveBeenCalledTimes(1);
  fireEvent.click(within(menu).getByRole('button', { name: 'Try again' }));
  await settle();
  expect(within(menu).getByText('Checkout errors')).toBeInTheDocument();
  expect(listSavedQueries).toHaveBeenCalledTimes(2);
}, 30_000);

it('holds the page, the Saved list’s read included, for a busy 503 that names its delay only in Retry-After', async () => {
  mount();
  await waitFor(() => expect(rows()).toHaveLength(1));

  // The next run is answered busy, its 5 s only in the header, on the fake clock: the page is held.
  vi.useFakeTimers();
  failNext = busy(5);
  fireEvent.click(runButton());
  await settle();
  expect(screen.getByRole('alert')).toHaveTextContent(
    "Struct's telemetry reads are busy right now."
  );
  expect(runButton()).toBeDisabled();
  expect(screen.getByRole('button', { name: 'Try again in 5 s' })).toBeDisabled();
  const sent = rows().length;

  // Opening Saved waits for the same delay to read the list.
  fireEvent.click(savedChip());
  await settle();
  const menu = screen.getByRole('dialog', { name: 'Saved queries' });
  expect(within(menu).getByText('Reading saved queries in 5 s…')).toBeInTheDocument();
  expect(listSavedQueries).not.toHaveBeenCalled();

  // The delay passes: the list reads once, and Run query is free; nothing ran meanwhile.
  await seconds(6);
  expect(listSavedQueries).toHaveBeenCalledTimes(1);
  expect(within(menu).getByText('Checkout errors')).toBeInTheDocument();
  expect(runButton()).toBeEnabled();
  expect(rows()).toHaveLength(sent);
}, 30_000);

it('sends a save during a refusal’s delay at once, and reads the list after the delay', async () => {
  vi.mocked(createSavedQuery).mockResolvedValue(
    respond({ ...SAVED, id: 'sq-all', name: 'All logs', document: withoutRange(starter) })
  );
  mount();
  await waitFor(() => expect(rows()).toHaveLength(1));

  // The next run is refused for 3 s, on the fake clock: the page is held.
  vi.useFakeTimers();
  refuseNext = 3;
  fireEvent.click(runButton());
  await settle();
  expect(runButton()).toBeDisabled();

  // Save is a write, not a read: it goes out now, and the list it changed is read after the delay.
  fireEvent.click(savedChip());
  await settle();
  const menu = screen.getByRole('dialog', { name: 'Saved queries' });
  expect(within(menu).getByText('Reading saved queries in 3 s…')).toBeInTheDocument();
  fireEvent.click(within(menu).getByRole('button', { name: 'Save' }));
  await settle();
  expect(createSavedQuery).toHaveBeenCalledTimes(1);
  expect(listSavedQueries).not.toHaveBeenCalled();
  expect(screen.getByRole('button', { name: /^All logs/ })).toBeInTheDocument();

  await seconds(4);
  expect(listSavedQueries).toHaveBeenCalledTimes(1);
  expect(runButton()).toBeEnabled();
}, 30_000);

const ALL_LOGS: SavedQuery = {
  ...SAVED,
  id: 'sq-all',
  name: 'All logs',
  document: withoutRange(starter),
};

it('keeps a query saved during a refusal’s delay open after the list had loaded, with Save changes for an edit', async () => {
  vi.mocked(createSavedQuery).mockResolvedValue(respond(ALL_LOGS));
  mount();
  await waitFor(() => expect(rows()).toHaveLength(1));
  fireEvent.click(savedChip());
  let menu = await screen.findByRole('dialog', { name: 'Saved queries' });
  await within(menu).findByText('Checkout errors');
  fireEvent.keyDown(menu, { key: 'Escape' });
  await waitFor(() =>
    expect(screen.queryByRole('dialog', { name: 'Saved queries' })).not.toBeInTheDocument()
  );

  // The next run is refused for 3 s, on the fake clock: the page is held.
  vi.useFakeTimers();
  refuseNext = 3;
  fireEvent.click(runButton());
  await settle();
  expect(runButton()).toBeDisabled();

  // Saved now, it is the open query, though the list read before doesn't hold it.
  fireEvent.click(savedChip());
  await settle();
  menu = screen.getByRole('dialog', { name: 'Saved queries' });
  vi.mocked(listSavedQueries).mockResolvedValue(respond({ queries: [ALL_LOGS, SAVED] }));
  fireEvent.click(within(menu).getByRole('button', { name: 'Save' }));
  await settle();
  expect(createSavedQuery).toHaveBeenCalledTimes(1);
  expect(screen.getByRole('button', { name: 'All logs' })).toBeInTheDocument();

  // An edit offers Save changes; the list waits for the delay.
  fireEvent.change(screen.getByRole('textbox', { name: 'Filter' }), {
    target: { value: 'severity_number >= 17' },
  });
  await settle();
  fireEvent.click(screen.getByRole('button', { name: 'All logs edited' }));
  await settle();
  menu = screen.getByRole('dialog', { name: 'Saved queries' });
  expect(within(menu).getByRole('button', { name: 'Save changes' })).toBeInTheDocument();
  expect(listSavedQueries).toHaveBeenCalledTimes(1);

  // The delay passes: the list reads once, holds it, and it stays open.
  await seconds(4);
  expect(listSavedQueries).toHaveBeenCalledTimes(2);
  expect(within(menu).getByText('All logs')).toBeInTheDocument();
  expect(within(menu).getByRole('button', { name: 'Save changes' })).toBeInTheDocument();
}, 30_000);

it('reads a refused list once after its delay when the menu opens again during it, and not before', async () => {
  vi.mocked(listSavedQueries).mockReset().mockRejectedValueOnce(refused(3));
  vi.mocked(listSavedQueries).mockResolvedValue(respond({ queries: [SAVED] }));
  mount();
  await waitFor(() => expect(rows()).toHaveLength(1));

  vi.useFakeTimers();
  fireEvent.click(savedChip());
  await settle();
  await settle();
  let menu = screen.getByRole('dialog', { name: 'Saved queries' });
  expect(within(menu).getByText('Saved queries could not load.')).toBeInTheDocument();
  fireEvent.keyDown(menu, { key: 'Escape' });
  await settle();
  fireEvent.click(savedChip());
  await settle();
  menu = screen.getByRole('dialog', { name: 'Saved queries' });
  expect(listSavedQueries).toHaveBeenCalledTimes(1);

  await seconds(4);
  expect(listSavedQueries).toHaveBeenCalledTimes(2);
  expect(within(menu).getByText('Checkout errors')).toBeInTheDocument();
  await seconds(4);
  expect(listSavedQueries).toHaveBeenCalledTimes(2);
}, 30_000);

it('reads a refused list once after its delay when a save ends during it, with what was saved', async () => {
  vi.mocked(listSavedQueries).mockReset().mockRejectedValueOnce(refused(3));
  vi.mocked(createSavedQuery).mockResolvedValue(respond(ALL_LOGS));
  mount();
  await waitFor(() => expect(rows()).toHaveLength(1));

  vi.useFakeTimers();
  fireEvent.click(savedChip());
  await settle();
  await settle();
  const menu = screen.getByRole('dialog', { name: 'Saved queries' });
  expect(within(menu).getByText('Saved queries could not load.')).toBeInTheDocument();
  vi.mocked(listSavedQueries).mockResolvedValue(respond({ queries: [ALL_LOGS, SAVED] }));
  fireEvent.click(within(menu).getByRole('button', { name: 'Save' }));
  await settle();
  expect(createSavedQuery).toHaveBeenCalledTimes(1);
  expect(listSavedQueries).toHaveBeenCalledTimes(1);

  await seconds(4);
  expect(listSavedQueries).toHaveBeenCalledTimes(2);
  await seconds(4);
  expect(listSavedQueries).toHaveBeenCalledTimes(2);
  fireEvent.click(screen.getByRole('button', { name: /^All logs/ }));
  await settle();
  expect(
    within(screen.getByRole('dialog', { name: 'Saved queries' })).getByText('All logs')
  ).toBeInTheDocument();
}, 30_000);
