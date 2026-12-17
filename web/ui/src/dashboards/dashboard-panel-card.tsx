import { type ComponentProps, type ReactNode, useEffect, useRef, useState } from 'react';
import { hashKey } from '@tanstack/react-query';
import { useNavigate } from 'react-router-dom';
import type { DashboardV1, Panel, TimeRange } from './dashboard-v1';
import { chartSources, type ChartSources } from './dashboard-chart';
import { type DashboardExploreSource, useDashboardExploreLinks } from './dashboard-explore-link';
import { histogramSources } from './dashboard-histogram';
import { narrativeToken } from './dashboard-narrative';
import {
  type DashboardReads,
  makeCardReads,
  useCardReadsPruned,
  useDashboardPanelScope,
} from './dashboard-read';
import { compareQueryRequest, queryRequest } from './dashboard-view-state';
import { DashboardBarsPanel } from './DashboardBarsPanel';
import { DashboardChartPanel } from './DashboardChartPanel';
import { DashboardFieldsPanel } from './DashboardFieldsPanel';
import { DashboardHeatmapPanel } from './DashboardHeatmapPanel';
import { DashboardHistogramPanel } from './DashboardHistogramPanel';
import { DashboardNarrativePanel } from './DashboardNarrativePanel';
import { DashboardSloPanel } from './DashboardSloPanel';
import { DashboardStatPanel, type StatRequests } from './DashboardStatPanel';
import { DashboardStatusCard } from './DashboardStatusCard';
import { DashboardTablePanel } from './DashboardTablePanel';
import { DashboardTracePanel } from './DashboardTracePanel';
import type { TelemetryQueryRequest } from './models';
import type { TelemetryQueryVariable } from './models';

/**
 * What a card reads with. On screen it follows the dashboard; off screen it keeps what it last
 * showed, so a card that has left view neither loses its result nor reads again until it returns.
 */
function useHeldWhileHidden<T>(live: T, visible: boolean): T {
  const key = hashKey([live]);
  const [held, setHeld] = useState({ key, value: live });
  if (visible && held.key !== key) {
    setHeld({ key, value: live });
    return live;
  }
  return held.value;
}

function statRequests(
  panel: Panel,
  queries: DashboardV1['queries'],
  time: TimeRange,
  choices: TelemetryQueryVariable[]
): StatRequests | undefined {
  const query = panel.type === 'stat' ? queries?.[panel.query] : undefined;
  if (panel.type !== 'stat' || !query) {
    return undefined;
  }
  const trend = panel.trend ? queries?.[panel.trend] : undefined;
  const requests: StatRequests = {
    primary: queryRequest(query, time, choices),
    comparison: panel.compare
      ? compareQueryRequest(query, time, choices, panel.compare.shift)
      : undefined,
    trend: trend ? queryRequest(trend, time, choices) : undefined,
  };
  if (panel.trend && !trend) {
    requests.trend = null;
  }
  return requests;
}

export type PanelCardProps = {
  title: string;
  panel: Panel;
  panelKey: string;
  time: TimeRange;
  scope: DashboardReads;
  queries: DashboardV1['queries'];
  choices: TelemetryQueryVariable[];
  monitorRefresh: number | undefined;
  tick: number;
  auto: boolean;
};

/**
 * What a card reads and shows: its reads, its visibility, its Explore links, its read mark's
 * labels and its content. The panel card (`redesign/ViewerPanelCard.tsx`) draws it, and may draw
 * a chart through its own wrapper (`renderChart`); what is read, and when, is decided here.
 */
export function usePanelCard(
  {
    title,
    panel,
    panelKey,
    time: dashboardTime,
    scope: dashboardScope,
    queries,
    choices: dashboardChoices,
    monitorRefresh: dashboardMonitorRefresh,
    tick: dashboardTick,
  }: PanelCardProps,
  renderChart?: (props: ComponentProps<typeof DashboardChartPanel>) => ReactNode,
  renderTable?: (props: ComponentProps<typeof DashboardTablePanel>) => ReactNode
) {
  const ref = useRef<HTMLElement>(null);
  // Where focus goes when the read mark it was on goes while a read runs again.
  const titleRef = useRef<HTMLHeadingElement>(null);
  const [visible, setVisible] = useState(false);
  // A card loads when it first comes into view and then stays loaded: its reads finish and its
  // result stays, whatever the scroll position.
  const [seen, setSeen] = useState(false);
  const { time, choices, generation, tick, monitorRefresh } = useHeldWhileHidden(
    {
      time: dashboardTime,
      choices: dashboardChoices,
      generation: dashboardScope.generation,
      tick: dashboardTick,
      monitorRefresh: dashboardMonitorRefresh,
    },
    visible
  );
  const [card] = useState(makeCardReads);
  useCardReadsPruned(card);
  // The card's reads are sent marked with its panel's key, narrative reads included,
  // and follow auto refresh's tick read by read.
  const scope = { ...dashboardScope, generation, tick, card, panel: panelKey };
  const panelScope = useDashboardPanelScope(scope);
  const traceScope = useDashboardPanelScope(scope);
  const [barsMeasure, selectBarsMeasure] = useState('');
  const requests = statRequests(panel, queries, time, choices);
  const chart: ChartSources | undefined =
    panel.type === 'chart' ? chartSources(panel, queries, time, choices) : undefined;
  const tableQuery = panel.type === 'table' ? queries?.[panel.query] : undefined;
  const table =
    tableQuery?.result === 'raw' || tableQuery?.result === 'table' ? tableQuery : undefined;
  const tableRequest = seen && table ? queryRequest(table, time, choices) : undefined;
  const histogram =
    panel.type === 'histogram' ? histogramSources(panel, queries, time, choices) : undefined;
  const barsQuery = panel.type === 'bars' ? queries?.[panel.query] : undefined;
  const bars =
    barsQuery?.result === 'scalar' || barsQuery?.result === 'table' ? barsQuery : undefined;
  const barsRequest = seen && bars ? queryRequest(bars, time, choices) : undefined;
  const fieldsQuery = panel.type === 'fields' ? queries?.[panel.query] : undefined;
  const fields = fieldsQuery?.result === 'fields' ? fieldsQuery : undefined;
  const fieldsRequest = seen && fields ? queryRequest(fields, time, choices) : undefined;
  const heatmapQuery = panel.type === 'heatmap' ? queries?.[panel.query] : undefined;
  const heatmap =
    heatmapQuery?.result === 'distribution' && heatmapQuery.step ? heatmapQuery : undefined;
  const heatmapRequest = seen && heatmap ? queryRequest(heatmap, time, choices) : undefined;
  const tracePanel =
    panel.type === 'trace.waterfall' || panel.type === 'trace.flamegraph' ? panel : undefined;
  const traceQuery = tracePanel ? queries?.[tracePanel.query] : undefined;
  const trace =
    traceQuery?.result === 'trace' || (traceQuery?.result === 'raw' && tracePanel?.pick)
      ? traceQuery
      : undefined;
  const traceRequest = seen && trace ? queryRequest(trace, time, choices) : undefined;
  const chartDocuments = new Map<string, DashboardExploreSource>();
  for (const { key, layer } of chart?.layers ?? []) {
    if (!chartDocuments.has(key) && 'query' in layer) {
      const shift = 'shift' in layer && layer.shift ? ` · ${layer.shift} earlier` : '';
      chartDocuments.set(key, {
        key,
        label: `${layer.query} · ${layer.mark}${shift}`,
        request: chart?.requests.get(key),
      });
    }
  }
  const singleQuery = table ?? bars ?? fields ?? heatmap ?? trace;
  const singleRequest =
    requests?.primary ?? (singleQuery ? queryRequest(singleQuery, time, choices) : undefined);
  let exploreSources: DashboardExploreSource[] = [];
  if (chart) {
    exploreSources = [...chartDocuments.values()];
  } else if (histogram) {
    exploreSources = histogram.requests.map((request, index) => ({
      key: String(index),
      label: `${histogram.names[index]} · ${index ? 'marker' : 'distribution'}`,
      request,
    }));
  } else if (singleRequest !== undefined) {
    exploreSources = [{ key: 'panel', label: title, request: singleRequest }];
  }
  const explore = useDashboardExploreLinks(scope, exploreSources);
  // What the card's mark calls each read it lists: a layer or a marker as the
  // Explore menu does, a stat's comparison and trend by what they are, a narrative's by query.
  const readLabels = new Map<string, string>();
  const name = (request: TelemetryQueryRequest | null | undefined, label: string) => {
    const key = request ? hashKey([request]) : undefined;
    if (key && !readLabels.has(key)) {
      readLabels.set(key, label);
    }
  };
  if (panel.type === 'stat' && requests) {
    name(requests.primary, panel.query);
    name(requests.comparison, `${panel.query} · ${panel.compare?.shift} earlier`);
    name(requests.trend, `${panel.trend} · trend`);
  } else if (panel.type === 'narrative' && queries) {
    for (const [, raw] of panel.markdown.matchAll(/\{\{([^{}]*)\}\}/g)) {
      const token = narrativeToken(raw, queries);
      if (token) {
        name(queryRequest(queries[token.query], time, choices), token.query);
      }
    }
  } else if (chart || histogram) {
    exploreSources.forEach(({ request, label }) => name(request, label));
  } else if (singleQuery) {
    name(singleRequest, 'query' in panel ? panel.query : title);
  }
  const navigate = useNavigate();
  const supported = !!(
    requests ||
    chart ||
    table ||
    bars ||
    fields ||
    heatmap ||
    trace ||
    histogram ||
    panel.type === 'narrative' ||
    panel.type === 'slo' ||
    (panel.type === 'status' && monitorRefresh !== undefined)
  );
  useEffect(() => {
    if (!ref.current || !supported) {
      return;
    }
    const observer = new IntersectionObserver((entries) => {
      const onScreen = entries[entries.length - 1].isIntersecting;
      setVisible(onScreen);
      if (onScreen) {
        setSeen(true);
      }
    });
    observer.observe(ref.current);
    return () => observer.disconnect();
  }, [supported]);
  const empty =
    seen &&
    (requests
      ? [requests.primary, requests.comparison, requests.trend]
      : (histogram?.requests ?? [
          ...(chart?.requests.values() ?? []),
          tableRequest,
          barsRequest,
          fieldsRequest,
          heatmapRequest,
          traceRequest,
        ])
    )
      .flatMap((request) => request?.variables ?? [])
      .find(({ value }) => Array.isArray(value) && value.length === 0);
  const unavailable =
    panel.type === 'chart'
      ? 'This chart uses a layer that isn’t available in the viewer yet.'
      : 'This panel type isn’t available in the viewer yet.';
  let content: ReactNode = <p>{supported ? 'Loads when visible.' : unavailable}</p>;
  if (panel.type === 'status') {
    if (monitorRefresh === undefined) {
      content = <p>Monitor evaluations are only available on the latest dashboard version.</p>;
    } else if (seen) {
      content = <DashboardStatusCard panel={panel} scope={scope} refresh={monitorRefresh} />;
    }
  } else if (panel.type === 'slo') {
    if (seen) {
      content = <DashboardSloPanel panel={panel} scope={scope} />;
    }
  } else if (empty) {
    content = (
      <p role="alert">
        Variable “{empty.name}” has an empty default. Choose one or more values or explicitly use
        All.
      </p>
    );
  } else if (seen && panel.type === 'stat' && requests) {
    content = <DashboardStatPanel panel={panel} requests={requests} scope={panelScope} />;
  } else if (seen && panel.type === 'chart' && chart) {
    const chartProps: ComponentProps<typeof DashboardChartPanel> = {
      panel,
      title,
      time,
      sources: chart,
      scope: panelScope,
      onPointClick: (datum) => {
        const at = typeof datum.t === 'string' ? Date.parse(datum.t) : NaN;
        const path = Number.isFinite(at)
          ? explore.around(at, chart.layers.find(({ index }) => index === datum.layer)?.key)
          : null;
        if (path) {
          void navigate(path);
        }
      },
    };
    content = renderChart ? renderChart(chartProps) : <DashboardChartPanel {...chartProps} />;
  } else if (seen && panel.type === 'histogram' && histogram) {
    content = (
      <DashboardHistogramPanel panel={panel} title={title} sources={histogram} scope={panelScope} />
    );
  } else if (panel.type === 'bars' && bars && barsRequest) {
    content = (
      <DashboardBarsPanel
        panel={panel}
        query={bars}
        request={barsRequest}
        scope={panelScope}
        selectedMeasure={barsMeasure}
        onMeasureChange={selectBarsMeasure}
      />
    );
  } else if (panel.type === 'table' && table && tableRequest) {
    const tableProps: ComponentProps<typeof DashboardTablePanel> = {
      panel,
      title,
      query: table,
      request: tableRequest,
      scope: panelScope,
    };
    content = renderTable ? renderTable(tableProps) : <DashboardTablePanel {...tableProps} />;
  } else if (panel.type === 'heatmap' && heatmapRequest) {
    content = (
      <DashboardHeatmapPanel
        panel={panel}
        title={title}
        time={time}
        request={heatmapRequest}
        scope={panelScope}
      />
    );
  } else if (tracePanel && trace && traceRequest) {
    content = (
      <DashboardTracePanel
        panel={tracePanel}
        title={title}
        query={trace}
        request={traceRequest}
        scope={panelScope}
        traceScope={traceScope}
      />
    );
  } else if (seen && panel.type === 'narrative') {
    content = (
      <DashboardNarrativePanel
        panel={panel}
        queries={queries}
        choices={choices}
        time={time}
        scope={scope}
      />
    );
  } else if (panel.type === 'fields' && fields && fieldsRequest) {
    content = (
      <DashboardFieldsPanel
        panel={panel}
        query={fields}
        request={fieldsRequest}
        scope={panelScope}
      />
    );
  }
  return {
    ref,
    titleRef,
    card,
    readLabels,
    explore,
    supported,
    seen,
    content,
    /** The monitor refresh the card shows: the dashboard's while on screen, else the last it showed. */
    monitorRefresh,
  };
}
