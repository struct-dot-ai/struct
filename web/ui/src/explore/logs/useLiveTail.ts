import { trackExplore } from '../source';
import { useEffect, useRef, useState } from 'react';
import type { Refusal } from '../components/useExploreTraceDetail';
import type { ExploreRead } from '../source';
import {
  builderSignal,
  canUseBuilder,
  withRawCursor,
  type BuilderDocument,
  type ExploreDocument,
} from '../../telemetry/explore-document';
import {
  describeExploreFailure,
  runExploreDocument,
  type RawRow,
} from '../../telemetry/explore-results';
import { LIVE_INTERVAL_MS, LIVE_KEEP, LIVE_PAGES, logMs, tailDocument } from './logs-documents';
import type { ExploreDraft } from '../useExploreDraft';

/** The run's document when live tail can follow it: a Logs list over a relative range. */
export function tailable(document: ExploreDocument | undefined): BuilderDocument | null {
  return document &&
    canUseBuilder(document) &&
    document.result === 'raw' &&
    builderSignal(document) === 'logs' &&
    'last' in document.range
    ? document
    : null;
}

export type LiveTail = {
  /** Whether the Live switch shows: page 1 of a tailable run that read cleanly. */
  available: boolean;
  on: boolean;
  toggle: () => void;
  /** A refused live read: Live waits for Resume Live. */
  paused: Refusal | null;
  /** Seconds before Resume Live may read: the page's longest refusal delay. */
  resumeIn: number;
  resume: () => void;
  /** New logs let into the list, newest first: at most `LIVE_KEEP`. */
  rows: RawRow[];
  /** New logs waiting behind "N new logs". */
  waiting: number;
  showWaiting: () => void;
  /** Some new logs are not in the list: more came than one read follows, or than Live keeps. */
  incomplete: boolean;
};

type TailState = {
  run: number | null;
  on: boolean;
  /** New logs read, newest first: the shown ones (the oldest `shown`), and above them those waiting. */
  rows: RawRow[];
  /** How many of `rows`, counted from the oldest, are in the list. */
  shown: number;
  incomplete: boolean;
  paused: Refusal | null;
};

/** Everything in the list: the newest `LIVE_KEEP` new logs; dropping any makes the tail incomplete. */
function release(state: TailState): TailState {
  const rows = state.rows.slice(0, LIVE_KEEP);
  return {
    ...state,
    rows,
    shown: rows.length,
    incomplete: state.incomplete || rows.length < state.rows.length,
  };
}

/**
 * New logs join: in the list, or above it while held, where the oldest waiting go past
 * `LIVE_KEEP`. `skipped`: the read stopped before it reached the known logs.
 */
function arrive(state: TailState, fresh: RawRow[], hold: boolean, skipped: boolean): TailState {
  const next = {
    ...state,
    rows: [...fresh, ...state.rows],
    incomplete: state.incomplete || skipped,
  };
  if (!hold) {
    return release(next);
  }
  if (next.rows.length - next.shown <= LIVE_KEEP) {
    return next;
  }
  const shownRows = next.rows.slice(next.rows.length - next.shown);
  return { ...next, rows: [...next.rows.slice(0, LIVE_KEEP), ...shownRows], incomplete: true };
}

/** One `explore.live_tail_read` event for a live read that left logs out or failed. */
function report(outcome: 'capped' | 'refused' | 'failed') {
  try {
    trackExplore('explore.live_tail_read', { outcome });
  } catch {
    // Telemetry never breaks the page.
  }
}

/**
 * One live read: the logs at or after `newest` (ms) that `known` doesn't hold, newest first. Rows
 * come newest first, then by id, so a page that ends at `newest` or later may have more of them
 * after it, logs sharing that millisecond included: the read follows the cursor until a page
 * ends before `newest` or has no next page. After `LIVE_PAGES` pages it stops, `skipped`.
 */
async function readTail(
  document: ExploreDocument,
  newest: number,
  known: ReadonlySet<string>,
  signal: AbortSignal,
  read: ExploreRead
): Promise<{ fresh: RawRow[]; skipped: boolean }> {
  const fresh: RawRow[] = [];
  const seen = new Set(known);
  let request = document;
  for (let page = 1; ; page += 1) {
    const { result } = await runExploreDocument(request, signal, read, page > 1);
    const rows = result.kind === 'raw' ? result.rows : [];
    for (const row of rows) {
      if (!seen.has(row.id) && (logMs(row) ?? 0) >= newest) {
        seen.add(row.id);
        fresh.push(row);
      }
    }
    const last = rows[rows.length - 1];
    if (result.kind !== 'raw' || !result.truncated || !last || (logMs(last) ?? 0) < newest) {
      return { fresh, skipped: false };
    }
    const next = page < LIVE_PAGES && result.cursor ? withRawCursor(document, result.cursor) : null;
    if (!next) {
      return { fresh, skipped: true };
    }
    request = next;
  }
}

/**
 * Live tail: with Live on, a clean first page of a relative Logs list reads the logs
 * newer than its newest every 5 seconds while the Logs tab is open, following the result's next
 * pages until it reaches the logs already known (`readTail`). New logs join the top of the list;
 * while a log is open or a later page shows (`holding`), they wait behind "N new logs". The list
 * keeps the newest `LIVE_KEEP` new logs, and says so when any were left out: a read that stopped
 * at `LIVE_PAGES` pages, or new logs past `LIVE_KEEP`. Each such read sends one `capped` event.
 * A refused read pauses Live, and the page's read holds every read for its delay; Live never
 * retries on its own. A new run keeps Live as it was and starts from its own newest log.
 */
export function useLiveTail({
  draft,
  firstRows,
  holding,
}: {
  draft: ExploreDraft;
  /** Page 1's rows of the shown run. */
  firstRows: readonly RawRow[] | null;
  holding: boolean;
}): LiveTail {
  const { current, readWorkspace } = draft;
  const runId = current?.id ?? null;
  const [state, setState] = useState<TailState>({
    run: runId,
    on: false,
    rows: [],
    shown: 0,
    incomplete: false,
    paused: null,
  });
  if (state.run !== runId) {
    setState({ run: runId, on: state.on, rows: [], shown: 0, incomplete: false, paused: null });
  }
  if (!holding && state.shown !== state.rows.length) {
    setState(release(state));
  }

  const ran = tailable(current?.document);
  const clean = Boolean(ran && firstRows && !draft.refusal && current?.pages.length);
  const polling = clean && state.on && !state.paused && draft.active && draft.retryIn === 0;

  // What the last render holds: the newest log's time, every id, and how many new logs are kept.
  const known = useRef({ newest: 0, ids: new Set<string>(), kept: 0, holding });
  useEffect(() => {
    const all = [...state.rows, ...(firstRows ?? [])];
    known.current = {
      newest: all.reduce((most, row) => Math.max(most, logMs(row) ?? 0), 0),
      ids: new Set(all.map((row) => row.id)),
      kept: state.rows.length,
      holding,
    };
  });

  useEffect(() => {
    if (!polling || !ran) {
      return;
    }
    const controller = new AbortController();
    let timer = 0;
    const tick = async () => {
      const { newest, ids } = known.current;
      try {
        const { fresh, skipped } = await readTail(
          tailDocument(ran, newest || Date.now(), Date.now()),
          newest,
          ids,
          controller.signal,
          readWorkspace
        );
        if (controller.signal.aborted) {
          return;
        }
        const { kept, holding: held } = known.current;
        // A read that stopped before the known logs, or whose new logs pass what Live keeps, has
        // left logs out: one event for it, here rather than in the state update.
        if (skipped || (fresh.length > 0 && kept + fresh.length > LIVE_KEEP)) {
          report('capped');
        }
        if (fresh.length || skipped) {
          setState((prior) => arrive(prior, fresh, held, skipped));
        }
        timer = window.setTimeout(() => void tick(), LIVE_INTERVAL_MS);
      } catch (error) {
        if (!controller.signal.aborted) {
          const refusal = { failure: describeExploreFailure(error), failedAt: Date.now() };
          report(refusal.failure.retryIn > 0 ? 'refused' : 'failed');
          setState((prior) => ({ ...prior, paused: refusal }));
        }
      }
    };
    timer = window.setTimeout(() => void tick(), LIVE_INTERVAL_MS);
    return () => {
      controller.abort();
      window.clearTimeout(timer);
    };
  }, [polling, ran, readWorkspace]);

  return {
    available: clean && draft.paging.page === 1,
    on: state.on,
    toggle: () => setState((prior) => ({ ...prior, on: !prior.on, paused: null })),
    paused: state.on ? state.paused : null,
    resumeIn: draft.retryIn,
    resume: () => {
      if (draft.retryIn === 0) {
        setState((prior) => ({ ...prior, paused: null }));
      }
    },
    rows: state.rows.slice(state.rows.length - state.shown),
    waiting: state.rows.length - state.shown,
    showWaiting: () => {
      setState((prior) => release(prior));
      draft.paging.first();
    },
    incomplete: state.incomplete,
  };
}
