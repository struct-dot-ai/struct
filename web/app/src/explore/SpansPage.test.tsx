import { act, fireEvent, screen, waitFor, within } from '@testing-library/react';
import { Link, Route, Routes } from 'react-router-dom';
import { afterEach, describe, expect, it, vi } from 'vitest';
import { json, renderSignedIn, stubServer } from '../test/server';
import { SpansPage } from './SpansPage';

const DOCUMENT = {
  version: 'struct-condition/1',
  kind: 'query',
  range: { last: '1h' },
  result: 'raw',
  queries: [
    {
      name: 'spans',
      signal: 'traces',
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
      limit: 100,
    },
  ],
};

const DIAGNOSTIC = 'Code: 210. DB::NetException: Connection refused (127.0.0.1:9000)';

function span(id: string, timestamp: unknown, fields: Record<string, unknown> = {}) {
  return {
    id,
    fields: {
      timestamp,
      'service.name': 'checkout',
      'span.name': 'GET /cart',
      kind: 'server',
      status: 'ok',
      duration: 205.25,
      trace_id: `trace-${id}`,
      span_id: `span-${id}`,
      ...fields,
    },
  };
}

function spans(rows: unknown[], cut: Record<string, unknown> = {}) {
  return json(200, {
    ok: true,
    result: { rows, ordered: true, ...cut },
    evalTime: '2026-12-13T21:41:44.239036+00:00',
  });
}

/** The page, with a link away from it and one back. */
function open() {
  return renderSignedIn(
    <Routes>
      <Route
        path="/"
        element={
          <>
            <Link to="/away">Away</Link>
            <SpansPage />
          </>
        }
      />
      <Route path="/away" element={<Link to="/">Back</Link>} />
    </Routes>
  );
}

afterEach(() => {
  vi.useRealTimers();
});

describe('SpansPage', () => {
  it('reads the newest spans of the last hour once, as the Spans starter, and lists them only to read', async () => {
    const sent = stubServer(() =>
      spans([
        span('a', '2026-12-13T21:41:44.239036Z', { status: 'error' }),
        span('b', '2026-12-13T21:40:00.000001Z', { 'span.name': '', duration: 0 }),
      ])
    );
    open();
    expect(screen.getByRole('heading', { name: 'Recent spans' })).toBeInTheDocument();
    expect(
      screen.getByText('Last hour, newest first, at most 100 spans. Times are UTC.')
    ).toBeInTheDocument();
    const table = await screen.findByRole('table', { name: 'Spans' });
    expect(sent.map(({ url, init }) => [url, init.method])).toEqual([
      ['/api/telemetry/query', 'POST'],
    ]);
    expect(sent[0].init.body).toBe(JSON.stringify({ document: DOCUMENT }));
    expect(sent[0].init.signal).toBeInstanceOf(AbortSignal);

    const [, first, second] = within(table).getAllByRole('row');
    expect(within(first).getAllByRole('cell')[0]).toHaveTextContent('Dec 13 21:41:44.239Z');
    expect(within(first).getByText('205.25 ms')).toBeInTheDocument();
    expect(within(first).getByText('error')).toHaveClass('text-status');
    expect(within(second).getByText('Unnamed span')).toHaveClass('sr-only');
    expect(within(second).getByText('0 ms')).toBeInTheDocument();
    expect(within(table).queryByRole('button')).toBeNull();
    expect(within(table).queryByRole('link')).toBeNull();
    expect(screen.queryByText(/More spans matched/)).toBeNull();
  });

  it('says there were no spans when the read has no rows, which is not a failure', async () => {
    stubServer(() => spans([]));
    open();
    expect(await screen.findByText('No spans in the last hour')).toBeInTheDocument();
    expect(screen.queryByText('Could not load recent spans')).toBeNull();
    expect(screen.queryByRole('button', { name: 'Try again' })).toBeNull();
    expect(screen.queryByRole('table')).toBeNull();
  });

  it('says more spans matched than it shows when the read was cut, and never shows the cursor', async () => {
    const newest = Date.parse('2026-12-13T21:41:00Z');
    const rows = Array.from({ length: 100 }, (_, i) =>
      span(`r${i}`, new Date(newest - i * 1000).toISOString())
    );
    stubServer(() => spans(rows, { truncated: true, nextCursor: 'cursor-not-for-the-page' }));
    open();
    expect(
      await screen.findByText('More spans matched in the last hour than the 100 shown here.')
    ).toBeInTheDocument();
    expect(within(screen.getByRole('table')).getAllByRole('row')).toHaveLength(101);
    expect(document.body.innerHTML).not.toContain('cursor-not-for-the-page');
  });

  it('fails without the server’s words, an error beside ok:true first, and Try again reads once more', async () => {
    const answers: Array<[Response, string]> = [
      [
        json(200, {
          ok: true,
          error: DIAGNOSTIC,
          result: { rows: [span('a', '2026-12-13T21:41:44.239036Z')], ordered: true },
        }),
        'Struct could not read the recent spans.',
      ],
      [
        json(200, { ok: false, errors: ['unknown field service.name at 1:1'] }),
        'Struct could not read the recent spans.',
      ],
      [json(500, { detail: `internal: ${DIAGNOSTIC}` }), 'Struct could not read the recent spans.'],
      [
        json(200, {
          ok: true,
          result: { rows: [{ fields: { timestamp: '2026-12-13T21:41:00Z' } }] },
        }),
        'The server’s answer could not be read.',
      ],
      [json(200, { ok: true, result: { points: [] } }), 'The server’s answer could not be read.'],
      [
        json(401, { detail: { code: 'auth_required', message: 'Sign in first.' } }),
        'Your session has ended. Sign in again.',
      ],
    ];
    const replies: Array<(answer: Response) => void> = [];
    const sent = stubServer(() => new Promise<Response>((reply) => replies.push(reply)));
    open();
    for (const [answer, text] of answers) {
      expect(await screen.findByText('Loading recent spans')).toBeInTheDocument();
      replies.shift()?.(answer);
      expect(await screen.findByText(text)).toBeInTheDocument();
      expect(screen.getByText('Could not load recent spans')).toBeInTheDocument();
      expect(screen.queryByRole('table')).toBeNull();
      expect(document.body.textContent).not.toMatch(/Connection refused|unknown field|not valid/);
      fireEvent.click(screen.getByRole('button', { name: 'Try again' }));
    }
    expect(await screen.findByText('Loading recent spans')).toBeInTheDocument();
    replies.shift()?.(spans([span('a', '2026-12-13T21:41:44.239036Z')]));
    expect(await screen.findByRole('table', { name: 'Spans' })).toBeInTheDocument();
    expect(sent).toHaveLength(answers.length + 1);
  });

  it('waits out the hold a refusal asks for before it offers Try again, and reads nothing meanwhile', async () => {
    vi.useFakeTimers({ shouldAdvanceTime: true });
    const busy = new Response(
      JSON.stringify({
        detail: {
          code: 'telemetry_query_busy',
          message: "Struct's telemetry reads are busy right now. Try again in 5 seconds.",
        },
      }),
      { status: 503, headers: { 'Content-Type': 'application/json', 'Retry-After': '5' } }
    );
    const answers = [busy, spans([span('a', '2026-12-13T21:41:44.239036Z')])];
    const sent = stubServer(() => answers.shift() ?? json(500, {}));
    open();
    expect(await screen.findByText('Struct is busy. Try again in 5 s.')).toBeInTheDocument();
    expect(screen.queryByRole('button', { name: 'Try again' })).toBeNull();
    expect(document.body.textContent).not.toContain('telemetry reads are busy');

    act(() => vi.advanceTimersByTime(1000));
    expect(await screen.findByText('Struct is busy. Try again in 4 s.')).toBeInTheDocument();
    act(() => vi.advanceTimersByTime(4000));
    fireEvent.click(await screen.findByRole('button', { name: 'Try again' }));
    expect(await screen.findByRole('table', { name: 'Spans' })).toBeInTheDocument();
    expect(sent).toHaveLength(2);
  });

  it('refuses rows that are not the projection’s, and a cut with no rows, rather than draw blank rows or call it empty', async () => {
    const withoutSpanId = Object.fromEntries(
      Object.entries(span('a', '2026-12-13T21:41:44.239036Z').fields).filter(
        ([field]) => field !== 'span_id'
      )
    );
    const answers = [
      spans([{ id: 'a', fields: withoutSpanId }]),
      spans([{ id: 'x', fields: { timestamp: 'bad' } }]),
      spans([span('a', 'bad')]),
      spans([span('a', '2026-12-13 21:41:44')]),
      spans([span('a', '2026-12-13T21:41:44.239036')]),
      spans([span('a', 1765662104)]),
      spans([], { truncated: true }),
      spans([], { truncated: true, nextCursor: 'cursor-not-for-the-page' }),
      spans([], { nextCursor: 'cursor-not-for-the-page' }),
      spans(Array.from({ length: 101 }, (_, i) => span(`r${i}`, '2026-12-13T21:41:44.239036Z'))),
    ];
    for (const answer of answers) {
      stubServer(() => answer);
      const { unmount } = open();
      expect(await screen.findByText('The server’s answer could not be read.')).toBeInTheDocument();
      expect(screen.queryByRole('table')).toBeNull();
      expect(screen.queryByText('No spans in the last hour')).toBeNull();
      expect(screen.queryByText(/More spans matched/)).toBeNull();
      expect(document.body.innerHTML).not.toContain('cursor-not-for-the-page');
      unmount();
    }
  });

  it('shows the projection’s empty, null and cut-short values as they came, and takes a cursor alone as a cut', async () => {
    stubServer(() =>
      spans(
        [
          span('a', '2026-12-13T21:41:44.239036+00:00', {
            'service.name': null,
            'span.name': '',
            kind: '',
            status: { content: 'error', truncated: true, original_length: 9000 },
            duration: null,
            trace_id: '',
            span_id: null,
          }),
        ],
        { nextCursor: 'cursor-not-for-the-page' }
      )
    );
    open();
    const table = await screen.findByRole('table', { name: 'Spans' });
    const [, row] = within(table).getAllByRole('row');
    expect(within(row).getAllByRole('cell')[0]).toHaveTextContent('Dec 13 21:41:44.239Z');
    expect(within(row).getByText('Unnamed span')).toHaveClass('sr-only');
    expect(within(row).getByText('error')).toHaveClass('text-status');
    expect(within(row).getAllByRole('cell')[5]).toHaveTextContent(/^$/);
    expect(
      screen.getByText('More spans matched in the last hour than the 1 shown here.')
    ).toBeInTheDocument();
    expect(document.body.innerHTML).not.toContain('cursor-not-for-the-page');
  });

  it('keeps no rows once it is left: leaving cancels the read, and coming back reads again', async () => {
    let first: AbortSignal | undefined;
    const answers: Array<(init: RequestInit) => Response | Promise<Response>> = [
      (init) => {
        first = init.signal ?? undefined;
        return new Promise<Response>((_, reject) => {
          init.signal?.addEventListener('abort', () =>
            reject(new DOMException('The operation was aborted.', 'AbortError'))
          );
        });
      },
      () => spans([span('a', '2026-12-13T21:41:44.239036Z', { 'span.name': 'GET /first' })]),
      () => json(200, { ok: true, error: DIAGNOSTIC }),
    ];
    const sent = stubServer(({ init }) => (answers.shift() ?? (() => json(500, {})))(init));
    open();
    await waitFor(() => expect(first).toBeDefined());
    fireEvent.click(screen.getByRole('link', { name: 'Away' }));
    expect(first?.aborted).toBe(true);

    fireEvent.click(screen.getByRole('link', { name: 'Back' }));
    expect(await screen.findByText('GET /first')).toBeInTheDocument();
    fireEvent.click(screen.getByRole('link', { name: 'Away' }));
    fireEvent.click(screen.getByRole('link', { name: 'Back' }));
    expect(screen.queryByText('GET /first')).toBeNull();
    expect(await screen.findByText('Could not load recent spans')).toBeInTheDocument();
    expect(screen.queryByText('GET /first')).toBeNull();
    expect(sent).toHaveLength(3);
  });
});
