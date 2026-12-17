import { useCallback, useId, useRef, useState } from 'react';
import { skipToken, useQuery } from '@tanstack/react-query';
import { toast } from 'sonner';
import { oneShot } from './components/useExploreTraceDetail';
import { useRetryCountdown } from './useRetryCountdown';
import type { ExploreApi, ExploreRead, ExploreTransport } from './source';
import {
  effectiveWindow,
  exploreUrl,
  parseExploreDocument,
  printDocument,
  withRawCursor,
  type ExploreDocument,
  type ExploreLink,
  type ExploreWindow,
} from '../telemetry/explore-document';
import {
  metricsProblem,
  metricsReady,
  readMetrics,
  type CatalogMetric,
} from '../telemetry/explore-metrics';
import {
  describeExploreFailure,
  ExploreHeld,
  runExploreDocument,
  type ExploreFailure,
  type ExploreResult,
} from '../telemetry/explore-results';
import {
  builderShows,
  documentRange,
  documentTab,
  EXPLORE_TAB_IDS,
  rangeProblem,
  resultForTab,
  starterForTab,
  tabFor,
  type ExploreTabId,
} from './explore-tabs';

export type RunAnswer = Awaited<ReturnType<typeof runExploreDocument>>;
export type PageResult = Extract<ExploreResult, { kind: 'raw' | 'trace_summary' }>;
export type RunPage = { result: PageResult; namesUnchecked?: string };
export type RunRead = { id: number; page: number; request: ExploreDocument };
export type Refusal = { failure: ExploreFailure; failedAt: number };

/** One run of a tab's draft: what ran, and its answers. */
export type ExploreRun = {
  /** A new run has a new id; its pages and retries keep it. */
  id: number;
  text: string;
  document: ExploreDocument;
  /** Page 1's evaluation time and the window it covered, which later pages and companions read. */
  evalTime?: string | null;
  window?: ExploreWindow | null;
  /** A paged result's pages read so far. Previous and Next move among them without a read. */
  pages: RunPage[];
  /** The shown page's index in `pages`. */
  shown: number;
  /** A result that does not page: a time series, a distribution, one Explore can't show. */
  other?: RunAnswer;
  /** The read in flight: page 1 of the run, the next page, or a retry. */
  pending: RunRead | null;
  /** The last read's refusal; Try again sends that same read. */
  refused?: Refusal & { read: RunRead };
};

type TabState = {
  text: string;
  /** What Explore last put in the draft (a link, a starter); a typed edit differs from it. */
  baseline: string;
  /** The StructQL switch. */
  structql: boolean;
  /** Why a link's draft can't run until it is edited. */
  problem?: string;
  run?: ExploreRun;
};

type Tabs = Partial<Record<ExploreTabId, TabState>>;

/** One tab's draft and run, and what its body can do with them: `ExploreTabProps.draft`. */
export type ExploreDraft = {
  instanceId: string;
  /**
   * The one way the page reads telemetry. While a refusal's delay holds the page it sends nothing
   * and throws `ExploreHeld`, which a reader shows as a refusal with what is left of the delay; a
   * refusal with a delay that comes back through it holds the page (`hold`).
   */
  readWorkspace: ExploreRead;
  /** The tab this draft belongs to, and whether it is the open one. */
  tab: ExploreTabId;
  active: boolean;
  /** The open tab's draft, as text and parsed. */
  text: string;
  document: ExploreDocument | null;
  problem: string | undefined;
  /** The open tab's builder shows the draft; otherwise StructQL is locked on. */
  shows: boolean;
  structql: boolean;
  setStructql: (on: boolean) => void;
  /** The draft holds typed edits since Explore last set it. */
  edited: boolean;
  /** A typed edit to the StructQL text: no read. */
  edit: (text: string) => void;
  /** A builder edit (filter, result options): no read. */
  change: (next: ExploreDocument) => void;
  /** A pick (time range, service, facet value, brush): the draft becomes `next` and runs. */
  pick: (next: ExploreDocument) => void;
  /** Puts a document in a tab's draft (this one or another) and opens that tab; `run` runs it there. */
  place: (tab: ExploreTabId, next: ExploreDocument, run?: boolean) => void;
  /**
   * Run query, ⌘↵ and Refresh: runs what is written. Disabled while a refusal's delay runs. A
   * document whose own tab is another (`documentTab`) moves there and runs, and this draft goes
   * back to its last run: only that tab's body can show its result.
   */
  run: () => void;
  /** Replaces the open tab's draft with its new query, which runs (Metrics waits for a metric). */
  startNew: () => void;
  /** The draft differs from what last ran, so Run query is lit. */
  changed: boolean;
  /** Why the draft can't run, when a metrics draft is not ready. */
  blocked: string | null;
  runnable: boolean;
  /** The open tab's last run, and its shown result. */
  current: ExploreRun | undefined;
  result: ExploreResult | undefined;
  namesUnchecked: string | undefined;
  /** A read of the open tab is in flight. */
  fetching: boolean;
  refusal: Refusal | undefined;
  /**
   * Seconds before any read may start: the longest delay of every refused read on the page (each
   * tab's run, and what `hold` records). Run, picks, Try again, paging, Live and Nearby all wait.
   */
  retryIn: number;
  retry: () => void;
  /**
   * Every read on the page waits out this refusal's delay. Reads through `readWorkspace` call it
   * themselves; a read it held (`failure.held`) adds nothing.
   */
  hold: (refusal: Refusal) => void;
  paging: {
    /** The shown page, from 1; 0 when the result does not page. */
    page: number;
    canPrevious: boolean;
    canNext: boolean;
    loadingNext: boolean;
    previous: () => void;
    /** Back to page 1 without a read. */
    first: () => void;
    next: () => void;
  };
  copyLink: () => Promise<void>;
  /** Metrics the Metrics tab's pickers have described, which decide whether a draft can run. */
  metricCatalog: Record<string, CatalogMetric>;
  recordMetric: (metric: CatalogMetric) => void;
};

/** The page's drafts: the open tab, and a view of each tab opened so far. */
export type ExploreDrafts = {
  tab: ExploreTabId;
  /** Opens a tab. Nothing runs; a tab opened for the first time gets its new query, waiting for Run. */
  chooseTab: (tab: ExploreTabId) => void;
  views: Partial<Record<ExploreTabId, ExploreDraft>>;
  /** The open tab's view. */
  open: ExploreDraft;
};

/** When a refusal's delay ends (ms); 0 for none. */
function deadline(refusal: Refusal | null | undefined): number {
  return refusal ? refusal.failedAt + refusal.failure.retryIn * 1000 : 0;
}

/** Of two refusals, the one whose delay ends last. */
function longer(a: Refusal | null, b: Refusal | null | undefined): Refusal | null {
  return b && deadline(b) > deadline(a) ? b : a;
}

function newRun(id: number, text: string, document: ExploreDocument): ExploreRun {
  return { id, text, document, pages: [], shown: 0, pending: { id, page: 1, request: document } };
}

function ready(document: ExploreDocument | null, catalog?: Record<string, CatalogMetric>) {
  if (!document) {
    return false;
  }
  const metrics = readMetrics(document);
  return !metrics || metricsReady(metrics, catalog);
}

function settle(run: ExploreRun, read: RunRead, answer: RunAnswer): ExploreRun {
  const opened =
    read.page === 1
      ? { evalTime: answer.evalTime, window: effectiveWindow(run.document.range, answer.evalTime) }
      : {};
  const { result } = answer;
  if (result.kind === 'raw' || result.kind === 'trace_summary') {
    const pages = [
      ...run.pages.slice(0, read.page - 1),
      { result, namesUnchecked: answer.namesUnchecked },
    ];
    return { ...run, ...opened, pages, shown: pages.length - 1, pending: null, refused: undefined };
  }
  return { ...run, ...opened, other: answer, pending: null, refused: undefined };
}

type Shared = {
  instanceId: string;
  readWorkspace: ExploreRead;
  openTab: ExploreTabId;
  /** The next run's id, unique within this Explore. */
  nextId: () => number;
  metricCatalog: Record<string, CatalogMetric>;
  recordMetric: (metric: CatalogMetric) => void;
  update: (tab: ExploreTabId, change: (state: TabState) => TabState) => void;
  place: (tab: ExploreTabId, next: ExploreDocument, run?: boolean) => void;
  /** The page's refusal whose delay ends last; no read starts before it ends. */
  held: Refusal | null;
  hold: (refusal: Refusal) => void;
};

/**
 * One tab's view: its read in flight (each tab keeps its own, so opening another tab cancels
 * nothing), and its draft and run with what can be done to them.
 */
function useTabView(id: ExploreTabId, state: TabState | undefined, shared: Shared): ExploreDraft {
  const { instanceId, readWorkspace, update, nextId, metricCatalog } = shared;
  const read = state?.run?.pending ?? null;
  const query = useQuery({
    queryKey: ['explore-run', instanceId, id, read?.id],
    queryFn: read
      ? ({ signal }) => runExploreDocument(read.request, signal, readWorkspace, read.page > 1)
      : skipToken,
    ...oneShot,
  });
  if (read && query.data) {
    const answer = query.data;
    update(id, (prior) =>
      prior.run?.pending?.id === read.id
        ? { ...prior, run: settle(prior.run, read, answer) }
        : prior
    );
  } else if (read && query.error) {
    const failure = describeExploreFailure(query.error);
    const failedAt = query.errorUpdatedAt;
    update(id, (prior) =>
      prior.run?.pending?.id === read.id
        ? { ...prior, run: { ...prior.run, pending: null, refused: { read, failure, failedAt } } }
        : prior
    );
  }

  const { text = '', baseline = '', run: current } = state ?? {};
  const parsed = parseExploreDocument(text);
  // A range the time bar can't read keeps the text as written and says why, instead of running.
  const problem = state?.problem ?? rangeProblem(parsed) ?? undefined;
  const document = problem ? null : parsed;
  const shows = builderShows(id, document);
  const metrics = document ? readMetrics(document) : null;
  const metricProblem = metrics ? metricsProblem(metrics, metricCatalog) : null;
  const runnable =
    Boolean(document) && (!metrics || (!metricProblem && metrics.queries.every((q) => q.metric)));
  const refused = current?.refused;
  const { held } = shared;
  const retryIn = useRetryCountdown(held?.failedAt ?? 0, held?.failure.retryIn ?? 0);

  function submit(nextText: string, next: ExploreDocument | null) {
    if (!next || retryIn > 0) {
      return;
    }
    // Only the document's own tab shows its result; one that names no tab runs here.
    const target = documentTab(next) ?? id;
    if (target !== id) {
      update(id, (prior) => ({ ...prior, text: prior.run?.text ?? prior.baseline }));
      shared.place(target, next, true);
      return;
    }
    if (!ready(next, metricCatalog)) {
      return;
    }
    const runId = nextId();
    update(id, (prior) => ({ ...prior, text: nextText, run: newRun(runId, nextText, next) }));
  }
  function edit(nextText: string) {
    update(id, (prior) => ({ ...prior, text: nextText, problem: undefined }));
  }

  const page = current?.pages[current.shown];
  const last = current?.pages[current.pages.length - 1];
  const continuation =
    current && last?.result.cursor ? withRawCursor(current.document, last.result.cursor) : null;
  const canNext =
    Boolean(current) &&
    !current?.pending &&
    retryIn === 0 &&
    ((current?.shown ?? 0) < (current?.pages.length ?? 0) - 1 || continuation !== null);

  return {
    instanceId,
    readWorkspace,
    tab: id,
    active: shared.openTab === id,
    text,
    document,
    problem,
    shows,
    structql: Boolean(state?.structql) || !shows,
    setStructql: (on) => update(id, (prior) => ({ ...prior, structql: on })),
    edited: text !== baseline,
    edit,
    change: (next) => edit(printDocument(next)),
    pick: (next) => {
      const printed = printDocument(next);
      edit(printed);
      submit(printed, next);
    },
    place: shared.place,
    run: () => submit(text, document),
    startNew: () => shared.place(id, starterForTab(id, documentRange(parsed) ?? undefined), true),
    changed: current?.text !== text,
    blocked: metrics
      ? (metricProblem ?? (runnable ? null : 'Pick a metric to run the query.'))
      : null,
    runnable,
    current,
    result: resultForTab(id, page?.result ?? current?.other?.result),
    namesUnchecked: page ? page.namesUnchecked : current?.other?.namesUnchecked,
    fetching: Boolean(current?.pending),
    refusal: refused,
    retryIn,
    hold: shared.hold,
    retry: () =>
      update(id, (prior) =>
        prior.run?.refused && retryIn === 0
          ? {
              ...prior,
              run: {
                ...prior.run,
                pending: { ...prior.run.refused.read, id: nextId() },
                refused: undefined,
              },
            }
          : prior
      ),
    paging: {
      page: page ? (current?.shown ?? 0) + 1 : 0,
      canPrevious: Boolean(current && current.shown > 0 && !current.pending),
      canNext,
      loadingNext: Boolean(current?.pending && current.pending.page > 1),
      previous: () =>
        update(id, (prior) =>
          prior.run && prior.run.shown > 0 && !prior.run.pending
            ? { ...prior, run: { ...prior.run, shown: prior.run.shown - 1 } }
            : prior
        ),
      first: () =>
        update(id, (prior) =>
          prior.run && prior.run.shown > 0 && !prior.run.pending
            ? { ...prior, run: { ...prior.run, shown: 0 } }
            : prior
        ),
      next: () => {
        if (!canNext || !current) {
          return;
        }
        if (current.shown < current.pages.length - 1) {
          update(id, (prior) =>
            prior.run ? { ...prior, run: { ...prior.run, shown: prior.run.shown + 1 } } : prior
          );
          return;
        }
        if (continuation) {
          const next = {
            id: nextId(),
            page: current.pages.length + 1,
            request: continuation,
          };
          update(id, (prior) =>
            prior.run
              ? { ...prior, run: { ...prior.run, pending: next, refused: undefined } }
              : prior
          );
        }
      },
    },
    copyLink: async () => {
      if (!parsed) {
        return;
      }
      try {
        await navigator.clipboard.writeText(exploreUrl(window.location.origin, parsed));
        toast.success('Explore link copied');
      } catch {
        toast.error('Could not copy the Explore link');
      }
    },
    metricCatalog,
    recordMetric: shared.recordMetric,
  };
}

/**
 * Explore's drafts: one per tab, each with its own last run, time range and StructQL
 * switch. Typed edits wait for Run query; picks run at once; opening a tab runs nothing it has
 * already run. A link's document opens in its tab and runs, as Struct's Explore does.
 */
export function useExploreDraft({
  initial,
  readWorkspace,
  api,
}: {
  initial: ExploreLink;
  readWorkspace: ExploreTransport;
  api: ExploreApi;
}): ExploreDrafts {
  const instanceId = useId();
  const sequence = useRef(1);
  const [opening] = useState(() => {
    const parsed = parseExploreDocument(initial.text);
    const tab = tabFor(parsed);
    const document = initial.problem || rangeProblem(parsed) ? null : parsed;
    const state: TabState = {
      text: initial.text,
      baseline: initial.text,
      structql: !builderShows(tab, document),
      problem: initial.problem,
      run: document && ready(document) ? newRun(1, initial.text, document) : undefined,
    };
    return { tab, tabs: { [tab]: state } as Tabs };
  });
  const [tab, setTab] = useState<ExploreTabId>(opening.tab);
  const [tabs, setTabs] = useState<Tabs>(opening.tabs);
  const [metricCatalog, setMetricCatalog] = useState<Record<string, CatalogMetric>>({});
  // The refusals of every read on the page, as `read` sees them come back; each tab's run also
  // keeps its own, for its notice and Try again. `holding` has them at once, so a read that
  // starts before the next render waits too.
  const [beside, setBeside] = useState<Refusal | null>(null);
  const holding = useRef<Refusal | null>(null);
  const hold = useCallback((refusal: Refusal) => {
    if (refusal.failure.held) {
      return;
    }
    holding.current = longer(holding.current, refusal);
    setBeside((prior) => longer(prior, refusal));
  }, []);
  const held = EXPLORE_TAB_IDS.reduce((most, id) => longer(most, tabs[id]?.run?.refused), beside);
  // Every read on the page asks here: none is sent before the longest delay ends.
  const read = useCallback<ExploreRead>(
    async (signal, load) => {
      const refusal = holding.current;
      const left = deadline(refusal) - Date.now();
      if (refusal && left > 0) {
        throw new ExploreHeld({ ...refusal.failure, retryIn: Math.ceil(left / 1000), held: true });
      }
      try {
        return await readWorkspace(signal, (request) => load(request, api));
      } catch (error) {
        const failure = describeExploreFailure(error);
        if (failure.retryIn > 0 && !signal.aborted) {
          hold({ failure, failedAt: Date.now() });
        }
        throw error;
      }
    },
    [readWorkspace, api, hold]
  );

  const update = useCallback((id: ExploreTabId, change: (state: TabState) => TabState) => {
    setTabs((prior) => {
      const state = prior[id];
      if (!state) {
        return prior;
      }
      const next = change(state);
      return next === state ? prior : { ...prior, [id]: next };
    });
  }, []);

  function place(id: ExploreTabId, next: ExploreDocument, andRun = false) {
    const printed = printDocument(next);
    // A refusal's delay holds this run too: the draft is placed, and Run waits.
    const run =
      andRun && Date.now() >= deadline(held) && ready(next, metricCatalog) && !rangeProblem(next)
        ? newRun(++sequence.current, printed, next)
        : undefined;
    setTabs((prior) => ({
      ...prior,
      [id]: {
        ...prior[id],
        text: printed,
        baseline: printed,
        structql: !builderShows(id, next),
        problem: undefined,
        ...(run ? { run } : {}),
      },
    }));
    setTab(id);
  }

  const shared: Shared = {
    instanceId,
    readWorkspace: read,
    openTab: tab,
    nextId: () => ++sequence.current,
    metricCatalog,
    recordMetric: (metric) =>
      setMetricCatalog((prior) => ({
        ...prior,
        [metric.name]: { ...prior[metric.name], ...metric },
      })),
    update,
    place,
    held,
    hold,
  };
  const every: Record<ExploreTabId, ExploreDraft> = {
    logs: useTabView('logs', tabs.logs, shared),
    traces: useTabView('traces', tabs.traces, shared),
    metrics: useTabView('metrics', tabs.metrics, shared),
  };
  const views: Partial<Record<ExploreTabId, ExploreDraft>> = {};
  for (const id of EXPLORE_TAB_IDS) {
    if (tabs[id]) {
      views[id] = every[id];
    }
  }
  // The open tab always has a draft: opening a tab and creating its draft happen together.
  const open = every[tab];

  return {
    tab,
    chooseTab: (next) => {
      if (next === tab) {
        return;
      }
      setTab(next);
      if (!tabs[next]) {
        const starter = starterForTab(next, documentRange(open.document) ?? undefined);
        const printed = printDocument(starter);
        setTabs((prior) => ({
          ...prior,
          [next]: {
            text: printed,
            baseline: printed,
            structql: false,
          },
        }));
      }
    },
    views,
    open,
  };
}
