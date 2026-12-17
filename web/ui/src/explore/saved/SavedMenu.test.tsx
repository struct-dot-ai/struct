import { useEffect, useState } from 'react';
import { QueryClient, QueryClientProvider } from '@tanstack/react-query';
import { act, fireEvent, render, screen, waitFor, within } from '@testing-library/react';
import { toast } from 'sonner';
import { beforeEach, describe, expect, it, vi } from 'vitest';
import {
  api,
  type ApiAnswer,
  createSavedQuery,
  deleteSavedQuery,
  type ExploreRead,
  HttpError,
  HttpHeaders,
  listSavedQueries,
  savedQueries,
  type SavedQuery,
  updateSavedQuery,
  WithExplore,
} from '../test/source';
import {
  combineFilter,
  printDocument,
  starterLogs,
  type ExploreDocument,
} from '../../telemetry/explore-document';
import { ExploreIdentityContext, parseRecentRuns, recentRunsKey } from './recent-runs';
import { withoutRange } from './saved-documents';
import { SavedMenu } from './SavedMenu';
import type { ExploreDraft, ExploreRun } from '../useExploreDraft';

vi.mock('sonner', () => ({ toast: { success: vi.fn(), error: vi.fn() } }));

const IDENTITY = { workspace: 'org-a', user: 'user-a' };

function ok<T>(data: T): ApiAnswer<T> {
  return {
    data,
    status: 200,
    statusText: 'OK',
    headers: {},
  };
}

function failed(status: number, detail?: unknown): HttpError {
  const config = { headers: new HttpHeaders() };
  return new HttpError('failed', 'ERR_BAD_RESPONSE', config, undefined, {
    data: { detail },
    status,
    statusText: 'failed',
    headers: {},
    config,
  });
}

function logs(filter: string, range = { last: '4h' }): ExploreDocument {
  const starter = starterLogs(range);
  return { ...starter, queries: [{ ...starter.queries[0], filter: filter || undefined }] };
}

function saved(name: string, filter: string, extra: Partial<SavedQuery> = {}): SavedQuery {
  return {
    id: `sq-${name}`,
    name,
    signal: 'logs',
    visibility: 'private',
    document: withoutRange(logs(filter)),
    ownerName: 'Sam Rivera',
    mine: true,
    canDelete: true,
    createdAt: '2026-12-08T12:00:00Z',
    updatedAt: '2026-12-08T12:00:00Z',
    ...extra,
  };
}

const MINE = saved('Checkout errors', combineFilter('checkout-api', 'severity_number >= 17'));
const OTHER = saved('Payments latency', combineFilter('payments-worker', ''));
const THEIRS = saved('Ledger failures', "body CONTAINS 'write failed'", {
  mine: false,
  canDelete: false,
  visibility: 'team',
  ownerName: 'Avery Lee',
});
const RENAMED = { ...MINE, name: 'Checkout 5xx', updatedAt: '2026-12-08T13:00:00Z' };

type DraftState = {
  document: ExploreDocument;
  edited?: boolean;
  current?: ExploreRun;
  /** Seconds a refusal holds every read on the page. */
  retryIn?: number;
  /** Whether the draft's tab shows (`ExploreDraft.active`); it does unless set. */
  active?: boolean;
};

function run(id: number, document: ExploreDocument): ExploreRun {
  return { id, text: printDocument(document), document, pages: [], shown: 0, pending: null };
}

/** The workspace's call, as the route gives it: the stand-in page's reads and the menu's writes. */
const read: ExploreRead = (_signal, load) => load({}, api).then((response) => response.data);

/**
 * The menu in a stand-in for the frame: `place` puts the document in the draft as Explore does
 * (not an edit), and `change` sets the draft as typing, a pick, a run, a refusal's hold or another
 * tab would.
 */
function renderMenu(initial: DraftState) {
  const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
  const placed = vi.fn();
  const control: { set: ((next: DraftState) => void) | null } = { set: null };
  function Frame() {
    const [state, setState] = useState(initial);
    useEffect(() => {
      control.set = setState;
    }, []);
    const draft = {
      instanceId: 'explore-1',
      readWorkspace: read,
      tab: 'logs',
      active: state.active ?? true,
      text: printDocument(state.document),
      document: state.document,
      edited: state.edited ?? false,
      current: state.current,
      retryIn: state.retryIn ?? 0,
      place: (tab, next, andRun) => {
        placed(tab, next, andRun);
        setState({ ...state, document: next, edited: false });
      },
    } as Partial<ExploreDraft> as ExploreDraft;
    return <SavedMenu draft={draft} />;
  }
  render(
    <QueryClientProvider client={client}>
      <ExploreIdentityContext.Provider value={IDENTITY}>
        <WithExplore read={read} savedQueries={savedQueries}>
          <Frame />
        </WithExplore>
      </ExploreIdentityContext.Provider>
    </QueryClientProvider>
  );
  return { placed, change: (next: DraftState) => act(() => control.set?.(next)) };
}

async function openMenu(chip: string | RegExp = /^Saved/) {
  fireEvent.click(screen.getByRole('button', { name: chip }));
  return screen.findByRole('dialog', { name: 'Saved queries' });
}

async function closeMenu(dialog: HTMLElement) {
  fireEvent.keyDown(dialog, { key: 'Escape' });
  await waitFor(() =>
    expect(screen.queryByRole('dialog', { name: 'Saved queries' })).not.toBeInTheDocument()
  );
}

/** Lets anything that would read go: what hasn't read by then is not reading. */
const pause = () => act(() => new Promise((resolve) => setTimeout(resolve, 50)));

beforeEach(() => {
  localStorage.clear();
  vi.mocked(listSavedQueries)
    .mockReset()
    .mockResolvedValue(ok({ queries: [MINE, THEIRS] }));
  vi.mocked(createSavedQuery).mockReset();
  vi.mocked(updateSavedQuery).mockReset();
  vi.mocked(deleteSavedQuery).mockReset();
  vi.mocked(toast.success).mockReset();
  vi.mocked(toast.error).mockReset();
});

describe('SavedMenu', () => {
  it('saves the draft without its range once, private unless Team is picked, and shows it as open', async () => {
    const document = logs(combineFilter('checkout-api', ''));
    const made = saved('checkout-api logs', combineFilter('checkout-api', ''), {
      id: 'sq-new',
      visibility: 'team',
    });
    let finish: ((value: ApiAnswer<SavedQuery>) => void) | undefined;
    vi.mocked(createSavedQuery).mockReturnValue(new Promise((resolve) => (finish = resolve)));
    const { placed } = renderMenu({ document });

    const dialog = await openMenu();
    expect(within(dialog).getByRole('textbox', { name: 'Name for this query' })).toHaveValue(
      'checkout-api logs'
    );
    const priv = within(dialog).getByRole('radio', { name: 'Private' });
    expect(priv).toHaveAttribute('aria-checked', 'true');
    fireEvent.keyDown(priv, { key: 'ArrowRight' });
    expect(within(dialog).getByRole('radio', { name: 'Team' })).toHaveAttribute(
      'aria-checked',
      'true'
    );
    fireEvent.click(within(dialog).getByRole('button', { name: 'Save' }));
    fireEvent.click(within(dialog).getByRole('button', { name: 'Save' }));

    await waitFor(() => expect(createSavedQuery).toHaveBeenCalledTimes(1));
    expect(vi.mocked(createSavedQuery).mock.calls[0][0]).toEqual({
      name: 'checkout-api logs',
      signal: 'logs',
      visibility: 'team',
      document: withoutRange(document),
    });
    const lists = vi.mocked(listSavedQueries).mock.calls.length;
    vi.mocked(listSavedQueries).mockResolvedValue(ok({ queries: [MINE, made, THEIRS] }));
    await act(() => Promise.resolve(finish?.(ok(made))));

    expect(await screen.findByRole('button', { name: 'checkout-api logs' })).toBeInTheDocument();
    expect(screen.queryByRole('dialog')).not.toBeInTheDocument();
    await waitFor(() => expect(vi.mocked(listSavedQueries).mock.calls.length).toBe(lists + 1));
    expect(createSavedQuery).toHaveBeenCalledTimes(1);
    expect(placed).not.toHaveBeenCalled();
  });

  it('saves on plain Enter, not while an input method is composing or on a modified Enter, and numbers a taken name', async () => {
    vi.mocked(createSavedQuery).mockResolvedValue(ok(MINE));
    renderMenu({ document: logs('') });
    const dialog = await openMenu();
    await within(dialog).findByText('Checkout errors');
    const name = within(dialog).getByRole('textbox', { name: 'Name for this query' });
    fireEvent.change(name, { target: { value: 'Checkout errors' } });
    fireEvent.keyDown(name, { key: 'Enter', isComposing: true });
    fireEvent.keyDown(name, { key: 'Enter', shiftKey: true });
    fireEvent.keyDown(name, { key: 'Enter', altKey: true });
    fireEvent.keyDown(name, { key: 'Enter', ctrlKey: true });
    fireEvent.keyDown(name, { key: 'Enter', metaKey: true });
    expect(createSavedQuery).not.toHaveBeenCalled();
    fireEvent.keyDown(name, { key: 'Enter' });
    await waitFor(() => expect(createSavedQuery).toHaveBeenCalledTimes(1));
    expect(vi.mocked(createSavedQuery).mock.calls[0][0]).toMatchObject({
      name: 'Checkout errors 2',
    });
  });

  it('says a failed save, keeps the menu open, rereads the list, and saves on the next try', async () => {
    vi.mocked(createSavedQuery)
      .mockRejectedValueOnce(
        failed(422, { code: 'invalid_saved_query', message: "The query can't run: kind" })
      )
      .mockResolvedValueOnce(ok(MINE));
    renderMenu({ document: logs('') });
    const dialog = await openMenu();
    await within(dialog).findByText('Checkout errors');
    const lists = vi.mocked(listSavedQueries).mock.calls.length;
    fireEvent.click(within(dialog).getByRole('button', { name: 'Save' }));

    expect(await within(dialog).findByRole('alert')).toHaveTextContent("The query can't run: kind");
    await waitFor(() => expect(vi.mocked(listSavedQueries).mock.calls.length).toBe(lists + 1));
    fireEvent.click(within(dialog).getByRole('button', { name: 'Save' }));
    await waitFor(() => expect(screen.queryByRole('dialog')).not.toBeInTheDocument());
    expect(createSavedQuery).toHaveBeenCalledTimes(2);
  });

  it('opens a saved query over the range in view and runs it; an edit marks it, a new range does not', async () => {
    const { placed, change } = renderMenu({ document: logs('', { last: '30d' }) });
    const dialog = await openMenu();
    fireEvent.click(await within(dialog).findByRole('button', { name: /^Checkout errors/ }));

    const opened = { ...MINE.document, range: { last: '30d' } };
    expect(placed).toHaveBeenCalledWith('logs', opened, true);
    expect(screen.getByRole('button', { name: 'Checkout errors' })).toBeInTheDocument();

    change({ document: { ...opened, range: { last: '1h' } }, edited: true });
    expect(screen.getByRole('button', { name: 'Checkout errors' })).toBeInTheDocument();

    change({
      document: logs(combineFilter('checkout-api', 'severity_number >= 13'), { last: '1h' }),
      edited: true,
    });
    expect(screen.getByRole('button', { name: 'Checkout errors edited' })).toBeInTheDocument();
  });

  it('saves changes to your own open query, and offers only Save as new for a team query of someone else', async () => {
    const renamed = { ...MINE, name: 'Checkout 5xx', updatedAt: '2026-12-08T13:00:00Z' };
    vi.mocked(updateSavedQuery).mockResolvedValue(ok(renamed));
    const { change } = renderMenu({ document: logs('') });
    let dialog = await openMenu();
    fireEvent.click(await within(dialog).findByRole('button', { name: /^Ledger failures/ }));
    change({ document: logs("body CONTAINS 'write failed' AND x"), edited: true });
    dialog = await openMenu('Ledger failures edited');
    expect(within(dialog).queryByRole('button', { name: 'Save changes' })).not.toBeInTheDocument();
    expect(within(dialog).getByRole('button', { name: 'Save as new' })).toBeInTheDocument();
    expect(within(dialog).getByRole('textbox', { name: 'Name for this query' })).toHaveValue(
      'Ledger failures'
    );

    fireEvent.click(within(dialog).getByRole('button', { name: /^Checkout errors/ }));
    dialog = await openMenu('Checkout errors');
    expect(within(dialog).queryByRole('button', { name: 'Save changes' })).not.toBeInTheDocument();
    fireEvent.change(within(dialog).getByRole('textbox', { name: 'Name for this query' }), {
      target: { value: 'Checkout 5xx' },
    });
    vi.mocked(listSavedQueries).mockResolvedValue(ok({ queries: [renamed, THEIRS] }));
    fireEvent.click(within(dialog).getByRole('button', { name: 'Save changes' }));
    await waitFor(() =>
      expect(updateSavedQuery).toHaveBeenCalledWith(
        'sq-Checkout errors',
        { name: 'Checkout 5xx' },
        {}
      )
    );
    expect(await screen.findByRole('button', { name: 'Checkout 5xx' })).toBeInTheDocument();
  });

  it('forgets the open query when Explore puts another query in the draft', async () => {
    const { change } = renderMenu({ document: logs('') });
    const dialog = await openMenu();
    fireEvent.click(await within(dialog).findByRole('button', { name: /^Checkout errors/ }));
    expect(screen.getByRole('button', { name: 'Checkout errors' })).toBeInTheDocument();
    change({ document: starterLogs({ last: '4h' }) });
    expect(screen.getByRole('button', { name: 'Saved' })).toBeInTheDocument();
  });

  it('shows a failed list read with Try again, and the rows once it reads', async () => {
    vi.mocked(listSavedQueries)
      .mockRejectedValueOnce(failed(500))
      .mockResolvedValueOnce(ok({ queries: [MINE] }));
    renderMenu({ document: logs('') });
    const dialog = await openMenu();
    expect(await within(dialog).findByText('Saved queries could not load.')).toBeInTheDocument();
    expect(within(dialog).queryByText('No saved queries.')).not.toBeInTheDocument();
    fireEvent.click(within(dialog).getByRole('button', { name: 'Try again' }));
    expect(await within(dialog).findByText('Checkout errors')).toBeInTheDocument();
  });

  it('waits for the page’s hold to read the list, says how long, then reads it by itself', async () => {
    const { change } = renderMenu({ document: logs(''), retryIn: 12 });
    const dialog = await openMenu();
    expect(within(dialog).getByText('Reading saved queries in 12 s…')).toBeInTheDocument();
    expect(listSavedQueries).not.toHaveBeenCalled();
    change({ document: logs(''), retryIn: 0 });
    expect(await within(dialog).findByText('Checkout errors')).toBeInTheDocument();
    expect(listSavedQueries).toHaveBeenCalledTimes(1);
  });

  it('keeps the last list on a later opening while the page is held, and reads it after', async () => {
    const { change } = renderMenu({ document: logs('') });
    let dialog = await openMenu();
    await within(dialog).findByText('Checkout errors');
    fireEvent.keyDown(dialog, { key: 'Escape' });
    await waitFor(() =>
      expect(screen.queryByRole('dialog', { name: 'Saved queries' })).not.toBeInTheDocument()
    );
    change({ document: logs(''), retryIn: 8 });
    dialog = await openMenu();
    expect(within(dialog).getByText('Reading saved queries in 8 s…')).toBeInTheDocument();
    expect(within(dialog).getByText('Checkout errors')).toBeInTheDocument();
    expect(listSavedQueries).toHaveBeenCalledTimes(1);
    change({ document: logs(''), retryIn: 0 });
    await waitFor(() => expect(listSavedQueries).toHaveBeenCalledTimes(2));
    expect(within(dialog).queryByText(/^Reading saved queries/)).not.toBeInTheDocument();
  });

  it('keeps a list read that comes due while its tab is hidden until the tab shows', async () => {
    const { change } = renderMenu({ document: logs('') });
    let dialog = await openMenu();
    await within(dialog).findByText('Checkout errors');
    fireEvent.keyDown(dialog, { key: 'Escape' });
    await waitFor(() =>
      expect(screen.queryByRole('dialog', { name: 'Saved queries' })).not.toBeInTheDocument()
    );
    change({ document: logs(''), retryIn: 8 });
    dialog = await openMenu();
    expect(within(dialog).getByText('Reading saved queries in 8 s…')).toBeInTheDocument();
    // The delay passes while another tab shows: nothing reads until this one shows again.
    change({ document: logs(''), retryIn: 0, active: false });
    await act(() => new Promise((resolve) => setTimeout(resolve, 50)));
    expect(listSavedQueries).toHaveBeenCalledTimes(1);
    change({ document: logs(''), retryIn: 0, active: true });
    await waitFor(() => expect(listSavedQueries).toHaveBeenCalledTimes(2));
  });

  it('waits on a refused list read’s Try again for its delay, or the page’s hold when longer', async () => {
    vi.mocked(listSavedQueries).mockRejectedValueOnce(
      failed(429, { code: 'rate_limited', message: 'Rate limit reached.', retryAfterSeconds: 30 })
    );
    const { change } = renderMenu({ document: logs('') });
    const dialog = await openMenu();
    expect(await within(dialog).findByText('Saved queries could not load.')).toBeInTheDocument();
    expect(within(dialog).getByRole('button', { name: /^Try again in (30|29) s$/ })).toBeDisabled();
    change({ document: logs(''), retryIn: 45 });
    expect(within(dialog).getByRole('button', { name: 'Try again in 45 s' })).toBeDisabled();
  });

  it('keeps a query saved while the page is held open after the list had loaded, with Save changes for an edit', async () => {
    const document = logs(combineFilter('checkout-api', ''));
    const made = saved('checkout-api logs', combineFilter('checkout-api', ''), { id: 'sq-new' });
    vi.mocked(createSavedQuery).mockResolvedValue(ok(made));
    const { change } = renderMenu({ document });
    let dialog = await openMenu();
    await within(dialog).findByText('Checkout errors');
    await closeMenu(dialog);
    change({ document, retryIn: 8 });
    dialog = await openMenu();
    vi.mocked(listSavedQueries).mockResolvedValue(ok({ queries: [MINE, made, THEIRS] }));
    fireEvent.click(within(dialog).getByRole('button', { name: 'Save' }));

    // The save's answer is the open query: the list read before the save doesn't hold it yet.
    expect(await screen.findByRole('button', { name: 'checkout-api logs' })).toBeInTheDocument();
    const narrower = logs(combineFilter('checkout-api', 'severity_number >= 17'));
    change({ document: narrower, edited: true, retryIn: 8 });
    dialog = await openMenu('checkout-api logs edited');
    expect(within(dialog).getByRole('button', { name: 'Save changes' })).toBeInTheDocument();
    expect(createSavedQuery).toHaveBeenCalledTimes(1);
    expect(listSavedQueries).toHaveBeenCalledTimes(1);

    // The hold ends: the list reads once, holds it, and it stays open.
    change({ document: narrower, edited: true, retryIn: 0 });
    expect(await within(dialog).findByText('checkout-api logs')).toBeInTheDocument();
    await pause();
    expect(listSavedQueries).toHaveBeenCalledTimes(2);
    expect(within(dialog).getByRole('button', { name: 'Save changes' })).toBeInTheDocument();
    await closeMenu(dialog);
    expect(screen.getByRole('button', { name: 'checkout-api logs edited' })).toBeInTheDocument();
  });

  it('reads a refused list once after the hold when the menu opens during it, and never by itself', async () => {
    vi.mocked(listSavedQueries).mockRejectedValueOnce(
      failed(429, { code: 'rate_limited', message: 'Rate limit reached.', retryAfterSeconds: 8 })
    );
    const { change } = renderMenu({ document: logs('') });
    let dialog = await openMenu();
    expect(await within(dialog).findByText('Saved queries could not load.')).toBeInTheDocument();
    // In Explore the refusal holds the page for its delay; a delay that passes reads nothing.
    change({ document: logs(''), retryIn: 8 });
    change({ document: logs(''), retryIn: 0 });
    await pause();
    expect(listSavedQueries).toHaveBeenCalledTimes(1);

    change({ document: logs(''), retryIn: 8 });
    await closeMenu(dialog);
    dialog = await openMenu();
    await pause();
    expect(listSavedQueries).toHaveBeenCalledTimes(1);
    change({ document: logs(''), retryIn: 0 });
    expect(await within(dialog).findByText('Checkout errors')).toBeInTheDocument();
    await pause();
    expect(listSavedQueries).toHaveBeenCalledTimes(2);
  });

  it.each([
    [
      'saving a new query',
      'Save as new',
      createSavedQuery,
      [MINE, OTHER, THEIRS],
      'Payments latency',
    ],
    ['saving changes', 'Save changes', updateSavedQuery, [RENAMED, THEIRS], 'Checkout 5xx'],
    ['deleting', 'Delete', deleteSavedQuery, [THEIRS], 'Ledger failures'],
  ] as const)(
    'reads a refused list once after the hold when %s ends during it, and shows what it wrote',
    async (_write, button, written, after, shown) => {
      vi.mocked(createSavedQuery).mockResolvedValue(ok(OTHER));
      vi.mocked(updateSavedQuery).mockResolvedValue(ok(RENAMED));
      vi.mocked(deleteSavedQuery).mockResolvedValue(ok(undefined));
      const { change, placed } = renderMenu({ document: logs('') });
      let dialog = await openMenu();
      fireEvent.click(await within(dialog).findByRole('button', { name: /^Checkout errors/ }));
      const opened = placed.mock.calls[0][1] as ExploreDocument;
      vi.mocked(listSavedQueries).mockRejectedValueOnce(
        failed(429, { code: 'rate_limited', message: 'Rate limit reached.', retryAfterSeconds: 8 })
      );
      dialog = await openMenu('Checkout errors');
      expect(
        await within(dialog).findByText('The list could not be refreshed.')
      ).toBeInTheDocument();
      // In Explore the refusal holds the page for its delay.
      change({ document: opened, retryIn: 8 });

      if (button === 'Delete') {
        fireEvent.click(within(dialog).getByRole('button', { name: 'Delete Checkout errors' }));
        const confirm = await screen.findByRole('dialog', { name: 'Delete saved query?' });
        fireEvent.click(within(confirm).getByRole('button', { name: 'Delete' }));
      } else {
        fireEvent.change(within(dialog).getByRole('textbox', { name: 'Name for this query' }), {
          target: { value: shown },
        });
        fireEvent.click(within(dialog).getByRole('button', { name: button }));
      }
      await waitFor(() => expect(written).toHaveBeenCalledTimes(1));
      await pause();
      const menu = screen.queryByRole('dialog', { name: 'Saved queries' });
      if (menu) {
        await closeMenu(menu);
      }
      expect(listSavedQueries).toHaveBeenCalledTimes(2);

      // The hold ends: one read, which holds the write.
      vi.mocked(listSavedQueries).mockResolvedValue(ok({ queries: [...after] }));
      change({ document: opened, retryIn: 0 });
      await waitFor(() => expect(listSavedQueries).toHaveBeenCalledTimes(3));
      await pause();
      expect(listSavedQueries).toHaveBeenCalledTimes(3);
      dialog = await openMenu(/^(Saved|Checkout|Payments)/);
      expect(within(dialog).getByText(shown)).toBeInTheDocument();
      expect(
        within(dialog).queryByText('The list could not be refreshed.')
      ).not.toBeInTheDocument();
    }
  );

  it('reads a failed list once its tab shows when a write ends while another tab shows', async () => {
    vi.mocked(listSavedQueries).mockRejectedValueOnce(failed(500));
    let finish: ((value: ApiAnswer<SavedQuery>) => void) | undefined;
    vi.mocked(createSavedQuery).mockReturnValue(new Promise((resolve) => (finish = resolve)));
    const { change } = renderMenu({ document: logs('') });
    const dialog = await openMenu();
    expect(await within(dialog).findByText('Saved queries could not load.')).toBeInTheDocument();
    fireEvent.click(within(dialog).getByRole('button', { name: 'Save' }));
    await waitFor(() => expect(createSavedQuery).toHaveBeenCalledTimes(1));

    change({ document: logs(''), active: false });
    await act(() => Promise.resolve(finish?.(ok(OTHER))));
    await pause();
    expect(listSavedQueries).toHaveBeenCalledTimes(1);
    change({ document: logs(''), active: true });
    await waitFor(() => expect(listSavedQueries).toHaveBeenCalledTimes(2));
    await pause();
    expect(listSavedQueries).toHaveBeenCalledTimes(2);
  });

  it('deletes after confirming, counts a 404 as deleted, and rereads the list', async () => {
    vi.mocked(deleteSavedQuery).mockRejectedValueOnce(failed(404));
    const { placed } = renderMenu({ document: logs('') });
    const dialog = await openMenu();
    await within(dialog).findByText('Checkout errors');
    expect(
      within(dialog).queryByRole('button', { name: 'Delete Ledger failures' })
    ).not.toBeInTheDocument();
    fireEvent.click(within(dialog).getByRole('button', { name: 'Delete Checkout errors' }));
    const confirm = await screen.findByRole('dialog', { name: 'Delete saved query?' });
    const lists = vi.mocked(listSavedQueries).mock.calls.length;
    vi.mocked(listSavedQueries).mockResolvedValue(ok({ queries: [THEIRS] }));
    fireEvent.click(within(confirm).getByRole('button', { name: 'Delete' }));
    await waitFor(() =>
      expect(screen.queryByRole('dialog', { name: 'Delete saved query?' })).not.toBeInTheDocument()
    );
    expect(deleteSavedQuery).toHaveBeenCalledWith('sq-Checkout errors', {});
    expect(placed).not.toHaveBeenCalled();
    await waitFor(() => expect(vi.mocked(listSavedQueries).mock.calls.length).toBe(lists + 1));
  });

  it('keeps each run as a recent run for this person and workspace, and opens one at once', async () => {
    const first = logs(combineFilter('web-frontend', ''));
    const second = logs(combineFilter('payments-worker', ''));
    const { placed, change } = renderMenu({ document: first, current: run(1, first) });
    change({ document: second, current: run(2, second) });

    const stored = JSON.parse(localStorage.getItem(recentRunsKey(IDENTITY)) ?? '[]') as Array<{
      document: ExploreDocument;
    }>;
    expect(stored.map((entry) => entry.document)).toEqual([
      withoutRange(second),
      withoutRange(first),
    ]);
    const dialog = await openMenu();
    fireEvent.click(within(dialog).getByRole('button', { name: /^web-frontend/ }));
    expect(placed).toHaveBeenCalledWith('logs', first, true);
  });

  it('keeps the runs the browser would not store until the page reloads, with what it holds', async () => {
    const older = logs(combineFilter('ledger-worker', ''));
    localStorage.setItem(
      recentRunsKey(IDENTITY),
      JSON.stringify([{ tab: 'logs', document: withoutRange(older), at: 1 }])
    );
    const refuse = vi.spyOn(localStorage, 'setItem').mockImplementation(() => {
      throw new DOMException('The quota has been exceeded.', 'QuotaExceededError');
    });
    try {
      const first = logs(combineFilter('web-frontend', ''));
      const second = logs(combineFilter('payments-worker', ''));
      const { change } = renderMenu({ document: first, current: run(1, first) });
      let dialog = await openMenu();
      for (const service of ['web-frontend', 'ledger-worker']) {
        expect(
          within(dialog).getByRole('button', { name: new RegExp(`^${service}`) })
        ).toBeVisible();
      }
      fireEvent.click(screen.getByRole('button', { name: /^Saved/ }));
      await waitFor(() => expect(screen.queryByRole('dialog')).not.toBeInTheDocument());

      change({ document: second, current: run(2, second) });
      dialog = await openMenu();
      for (const service of ['payments-worker', 'web-frontend', 'ledger-worker']) {
        expect(
          within(dialog).getByRole('button', { name: new RegExp(`^${service}`) })
        ).toBeVisible();
      }
      // The browser still holds only what it held.
      expect(refuse).toHaveBeenCalledTimes(2);
      expect(parseRecentRuns(localStorage.getItem(recentRunsKey(IDENTITY)))).toHaveLength(1);
    } finally {
      refuse.mockRestore();
    }
  });
});

describe('a save answered after another saved query was opened', () => {
  it.each([
    ['a new query saved', 'create', 'saved'],
    ['changes saved', 'update', 'saved'],
    ['changes to a query deleted meanwhile', 'update', 'gone'],
  ] as const)('keeps the one opened since open: %s', async (_case, write, outcome) => {
    vi.mocked(listSavedQueries).mockResolvedValue(ok({ queries: [MINE, OTHER, THEIRS] }));
    const answer: {
      resolve?: (response: ApiAnswer<SavedQuery>) => void;
      reject?: (error: unknown) => void;
    } = {};
    const pending = new Promise<ApiAnswer<SavedQuery>>((resolve, reject) => {
      answer.resolve = resolve;
      answer.reject = reject;
    });
    vi.mocked(createSavedQuery).mockReturnValue(pending);
    vi.mocked(updateSavedQuery).mockReturnValue(pending);
    const { change } = renderMenu({ document: logs('') });
    let dialog = await openMenu();
    await within(dialog).findByText('Payments latency');
    if (write === 'create') {
      fireEvent.click(within(dialog).getByRole('button', { name: 'Save' }));
    } else {
      fireEvent.click(within(dialog).getByRole('button', { name: /^Checkout errors/ }));
      change({
        document: logs(combineFilter('checkout-api', 'severity_number >= 13')),
        edited: true,
      });
      dialog = await openMenu('Checkout errors edited');
      fireEvent.click(within(dialog).getByRole('button', { name: 'Save changes' }));
    }
    await waitFor(() =>
      expect(write === 'create' ? createSavedQuery : updateSavedQuery).toHaveBeenCalled()
    );
    fireEvent.click(within(dialog).getByRole('button', { name: /^Payments latency/ }));
    expect(screen.getByRole('button', { name: 'Payments latency' })).toBeInTheDocument();

    await act(() =>
      Promise.resolve(
        outcome === 'saved'
          ? answer.resolve?.(ok({ ...MINE, updatedAt: '2026-12-08T13:00:00Z' }))
          : answer.reject?.(failed(404))
      )
    );
    if (outcome === 'saved') {
      await waitFor(() => expect(toast.success).toHaveBeenCalled());
    } else {
      await waitFor(() =>
        expect(toast.error).toHaveBeenCalledWith(
          'Checkout errors: This query is no longer saved. Save it as a new one.'
        )
      );
    }

    // Its draft, name and owner's Save changes stay.
    expect(screen.getByRole('button', { name: 'Payments latency' })).toBeInTheDocument();
    change({
      document: logs(combineFilter('payments-worker', 'severity_number >= 17')),
      edited: true,
    });
    dialog = await openMenu('Payments latency edited');
    expect(within(dialog).getByRole('button', { name: 'Save changes' })).toBeInTheDocument();
    expect(within(dialog).queryByRole('alert')).not.toBeInTheDocument();
  });
});
