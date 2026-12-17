/**
 * The loop between a dashboard and Explore: "Add panel" opens Explore with the
 * dashboard as its target, "Add to dashboard" turns the query that ran into a panel, and "Edit in
 * Explore" opens a panel's own query and saves it back as the same panel. Pure: links, the query a
 * dashboard keeps (no time range), the panel kinds a result can be shown as, and the document
 * with a panel's query replaced.
 */
import {
  type DashboardQueryDoc,
  type DashboardV1,
  PANEL_ACCEPTED_RESULTS,
  type Panel,
  type PanelType,
  type QueryResultKind,
  type TimeRange,
} from '../dashboard-v1';
import {
  type ExploreDocument,
  type ExploreRange,
  writeExploreLink,
} from '../../telemetry/explore-document';
import { starterMetrics } from '../../telemetry/explore-metrics';
import { RouteBuilder } from '../routes';
import { queryDuration } from '../dashboard-view-state';
import { owns, patch } from './editor-document';
import { freeId, type SectionAt } from './editor-layout';
import { withoutKey } from '../../telemetry/explore-metrics';

/** The panel kinds each result can be shown as, the first being the one a new panel gets. */
export const PANEL_KINDS: Record<QueryResultKind, PanelType[]> = {
  scalar: ['stat'],
  time_series: ['chart'],
  table: ['bars', 'table'],
  raw: ['table'],
  trace: ['trace.waterfall', 'trace.flamegraph'],
  distribution: ['histogram', 'heatmap'],
  fields: ['fields'],
};

export const PANEL_KIND_LABELS: Record<PanelType, string> = {
  stat: 'Number',
  chart: 'Line',
  bars: 'Bars',
  table: 'Table',
  heatmap: 'Heatmap',
  histogram: 'Histogram',
  'trace.waterfall': 'Waterfall',
  'trace.flamegraph': 'Flame graph',
  narrative: 'Narrative',
  status: 'Status',
  fields: 'Fields',
  slo: 'SLO',
};

const isResultKind = (value: unknown): value is QueryResultKind =>
  typeof value === 'string' && owns(PANEL_KINDS, value);

export type DashboardQuery =
  | { ok: true; query: DashboardQueryDoc; result: QueryResultKind; note?: string }
  | { ok: false; reason: string };

const isRecord = (value: unknown): value is Record<string, unknown> =>
  typeof value === 'object' && value !== null && !Array.isArray(value);

/**
 * Said wherever a panel is made from a query with Top (a metrics query, or a grouped Logs or Traces
 * series), the chart's menu and the header's Add to dashboard alike: `struct.dashboard/v1` queries
 * hold no `top`.
 */
export const TOP_LEFT_OUT = 'Dashboards don’t keep Top yet, so the panel shows every group.';

/**
 * The query a dashboard keeps from an Explore document: the same, without its time range, and
 * without Top, which the dashboard's save check refuses (with a note saying so).
 */
export function toDashboardQuery(document: ExploreDocument | null | undefined): DashboardQuery {
  if (!document) {
    return { ok: false, reason: 'Run a query first' };
  }
  const query = withoutKey(document, 'range');
  if (query.kind !== 'query' || !isResultKind(query.result)) {
    return { ok: false, reason: "A dashboard can't show this result" };
  }
  if ('derived' in query) {
    return { ok: false, reason: "A dashboard can't save derived columns yet" };
  }
  const queries: unknown[] = Array.isArray(query.queries) ? query.queries : [];
  const ranked = queries.some((entry) => isRecord(entry) && 'top' in entry);
  const kept = ranked
    ? {
        ...query,
        queries: queries.map((entry) => {
          if (!isRecord(entry)) {
            return entry;
          }
          return withoutKey(entry, 'top');
        }),
      }
    : query;
  return {
    ok: true,
    query: kept as DashboardQueryDoc,
    result: query.result,
    ...(ranked ? { note: TOP_LEFT_OUT } : {}),
  };
}

/** A name for a new panel, from what its query counts. */
export function suggestedTitle(query: DashboardQueryDoc): string {
  const first = query.queries?.[0];
  let what = 'rows';
  if (first?.metric) {
    what = 'metric';
  } else if (typeof first?.aggregation === 'string') {
    what = first.aggregation;
  }
  const signal =
    typeof first?.signal === 'string' && first.signal
      ? `${first.signal[0].toUpperCase()}${first.signal.slice(1)}`
      : '';
  return [signal, what].filter(Boolean).join(': ') || 'New panel';
}

/** A new panel of `kind` reading a new query, with ids free in `document`. */
export function newPanel(
  document: DashboardV1,
  query: DashboardQueryDoc,
  kind: PanelType,
  title: string
) {
  const name = title.trim() || suggestedTitle(query);
  const panelId = freeId(name, Object.keys(document.panels), 'panel');
  const queryId = freeId(name, Object.keys(document.queries ?? {}), 'query');
  const panel = (
    kind === 'chart'
      ? { type: 'chart', title: name, layers: [{ query: queryId, mark: 'line' }] }
      : { type: kind, title: name, query: queryId }
  ) as Panel;
  return { panelId, queryId, panel, query };
}

/** The query names a panel reads, in order, each once. */
/** A narrative's `{{name.value}}`: the query it cites, by name. */
const NARRATIVE_REFERENCE = /\{\{\s*([A-Za-z0-9_-]+)\./g;

/** The results the reference to `queryId` in `panel` takes: a trend a time series, a marker a scalar. */
function acceptedFor(panel: Panel, queryId: string): readonly string[] {
  const fields = panel as unknown as Record<string, unknown>;
  if (fields.query === queryId) {
    return PANEL_ACCEPTED_RESULTS[panel.type] as readonly string[];
  }
  if (fields.trend === queryId) {
    return ['time_series'];
  }
  const markers = Array.isArray(fields.markers)
    ? (fields.markers as Array<{ query?: unknown }>)
    : [];
  if (markers.some((marker) => marker.query === queryId)) {
    return ['scalar'];
  }
  return PANEL_ACCEPTED_RESULTS[panel.type] as readonly string[];
}

/** `panel` with every reference to `from` pointing at `to`: its query, layers, trend, markers and narrative. */
function repointed(panel: Panel, from: string, to: string): Panel {
  const fields = { ...(panel as unknown as Record<string, unknown>) };
  if (fields.query === from) {
    fields.query = to;
  }
  if (fields.trend === from) {
    fields.trend = to;
  }
  for (const key of ['layers', 'markers']) {
    if (Array.isArray(fields[key])) {
      fields[key] = (fields[key] as Array<{ query?: unknown }>).map((item) =>
        item.query === from ? { ...item, query: to } : item
      );
    }
  }
  if (typeof fields.markdown === 'string') {
    fields.markdown = fields.markdown.replace(NARRATIVE_REFERENCE, (token, name: string) =>
      name === from ? token.replace(name, to) : token
    );
  }
  return fields as unknown as Panel;
}

export function panelQueryNames(panel: Panel | undefined): string[] {
  if (!panel) {
    return [];
  }
  // Every `query` a panel names, at any depth (a layer's, a stat's trend, a histogram's markers),
  // and each query a narrative cites as `{{name.value}}`, the panel's own query first.
  const names = new Set<string>();
  if ('query' in panel && typeof panel.query === 'string') {
    names.add(panel.query);
  }
  const visit = (value: unknown) => {
    if (Array.isArray(value)) {
      value.forEach(visit);
    } else if (value && typeof value === 'object') {
      for (const [key, child] of Object.entries(value)) {
        if ((key === 'query' || key === 'trend') && typeof child === 'string') {
          names.add(child);
        } else if (key === 'markdown' && typeof child === 'string') {
          for (const match of child.matchAll(NARRATIVE_REFERENCE)) {
            names.add(match[1]);
          }
        } else {
          visit(child);
        }
      }
    }
  };
  visit(panel);
  return [...names];
}

/** True when a query reads a dashboard variable (`$name`): Explore can't run it unbound. */
export function usesVariables(query: DashboardQueryDoc | undefined): boolean {
  return /\$[A-Za-z]/.test(JSON.stringify(query ?? {}));
}

/** A dashboard's time as Explore's range. */
export function exploreRange(time: TimeRange): ExploreRange {
  // StructQL takes s, m, h and d: a dashboard's weeks go as days.
  const weeks = 'range' in time && time.range ? /^(\d+)w$/.exec(time.range) : null;
  if (weeks) {
    return { last: `${Number(weeks[1]) * 7}d` };
  }
  return 'range' in time && time.range
    ? { last: time.range }
    : { start: String(time.from), end: String(time.to) };
}

/** Where a dashboard sends Explore: the dashboard, a section for a new panel, or a panel and the
 * query of it being changed. Explore keeps these beside its own `q`. */
export type DashboardTarget = {
  dashboardId: string;
  at?: SectionAt;
  panel?: { id: string; query: string };
};

const PARAMS = { dashboard: 'dashboard', section: 'section', panel: 'panel', query: 'query' };

export function readDashboardTarget(params: URLSearchParams): DashboardTarget | null {
  const dashboardId = params.get(PARAMS.dashboard);
  if (!dashboardId) {
    return null;
  }
  const section = /^(\d+)\/(\d+)$/.exec(params.get(PARAMS.section) ?? '');
  const panel = params.get(PARAMS.panel);
  const query = params.get(PARAMS.query);
  return {
    dashboardId,
    ...(section ? { at: { tab: Number(section[1]), section: Number(section[2]) } } : {}),
    ...(panel && query ? { panel: { id: panel, query } } : {}),
  };
}

function exploreHref(document: ExploreDocument, target: DashboardTarget): string {
  const params = writeExploreLink(document);
  params.set(PARAMS.dashboard, target.dashboardId);
  if (target.at) {
    params.set(PARAMS.section, `${target.at.tab}/${target.at.section}`);
  }
  if (target.panel) {
    params.set(PARAMS.panel, target.panel.id);
    params.set(PARAMS.query, target.panel.query);
  }
  return RouteBuilder.QUERY_EXPLORE(params);
}

/** "Chart from Explore": Explore's Metrics tab at the dashboard's time, with the dashboard (and
 * section) as the target. */
export function addPanelHref(dashboardId: string, time: TimeRange, at?: SectionAt): string {
  return exploreHref(starterMetrics(exploreRange(time)), { dashboardId, at });
}

/** "Edit in Explore": the panel's own query at the panel's time, or null when it reads a
 * dashboard variable or is missing. */
export function editInExploreHref(
  dashboardId: string,
  document: DashboardV1,
  panelId: string,
  queryId: string,
  time: TimeRange
): string | null {
  const query = document.queries?.[queryId];
  if (!query || usesVariables(query)) {
    return null;
  }
  // StructQL takes s, m, h and d: weeks in a step or a shift go as days, as the viewer sends them.
  const days = {
    ...query,
    ...(typeof query.step === 'string' ? { step: queryDuration(query.step) } : {}),
    ...(query.queries
      ? {
          queries: query.queries.map((sub) =>
            typeof sub.shift === 'string' ? { ...sub, shift: queryDuration(sub.shift) } : sub
          ),
        }
      : {}),
  };
  return exploreHref(
    { ...days, range: exploreRange(time) },
    {
      dashboardId,
      panel: { id: panelId, query: queryId },
    }
  );
}

export type ReplacedQuery = { ok: true; document: DashboardV1 } | { ok: false; reason: string };

/**
 * The document with panel `panelId`'s query `queryId` replaced. A query other panels read too is
 * left to them: this panel gets a copy under a new name. Nothing else changes.
 */
export function replacePanelQuery(
  document: DashboardV1,
  panelId: string,
  queryId: string,
  query: DashboardQueryDoc
): ReplacedQuery {
  const panel = document.panels[panelId] as Panel | undefined;
  if (!panel || !panelQueryNames(panel).includes(queryId)) {
    return { ok: false, reason: 'This panel changed. Open it again from the dashboard.' };
  }
  if (!acceptedFor(panel, queryId).includes(query.result)) {
    return {
      ok: false,
      reason: `A ${PANEL_KIND_LABELS[panel.type]} panel can't show this result.`,
    };
  }
  const shared = Object.entries(document.panels).some(
    ([id, other]) => id !== panelId && panelQueryNames(other).includes(queryId)
  );
  if (!shared) {
    return {
      ok: true,
      document: patch(document, { queries: patch(document.queries ?? {}, { [queryId]: query }) }),
    };
  }
  const copy = freeId(`${queryId}-${panelId}`, Object.keys(document.queries ?? {}), 'query');
  const pointed = repointed(panel, queryId, copy);
  return {
    ok: true,
    document: patch(document, {
      queries: patch(document.queries ?? {}, { [copy]: query }),
      panels: patch(document.panels, { [panelId]: pointed }),
    }),
  };
}
