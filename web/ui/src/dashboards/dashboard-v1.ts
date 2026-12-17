/** The dashboard document, version 1: its panels, queries and layout. */

export type PanelType =
  | 'stat'
  | 'chart'
  | 'bars'
  | 'table'
  | 'heatmap'
  | 'histogram'
  | 'trace.waterfall'
  | 'trace.flamegraph'
  | 'narrative'
  | 'status'
  | 'slo'
  | 'fields';

export type QueryResultKind =
  | 'scalar'
  | 'time_series'
  | 'table'
  | 'raw'
  | 'trace'
  | 'distribution'
  | 'fields';

export type PanelHeightPreset = 's' | 'm' | 'l';

export type PanelHeight = PanelHeightPreset | number;

export type LayoutCell = string | LayoutStack;

export type LayoutRow = LayoutCell[];

export type SemanticRole =
  | 'primary'
  | 'secondary'
  | 'tertiary'
  | 'other'
  | 'baseline'
  | 'threshold'
  | 'error'
  | 'warning'
  | 'critical'
  | 'ok'
  | 'event';

export type LayerRole =
  | 'primary'
  | 'secondary'
  | 'tertiary'
  | 'other'
  | 'baseline'
  | 'threshold'
  | 'error'
  | 'warning'
  | 'critical'
  | 'ok'
  | 'event'
  | 'series';

export type FormulaUnit =
  | '%'
  | '1'
  | 'ns'
  | 'us'
  | 'ms'
  | 's'
  | 'min'
  | 'h'
  | 'By'
  | 'KiBy'
  | 'MiBy'
  | 'GiBy'
  | '{count}'
  | '{count}/s'
  | '{count}/min'
  | 'USD';

export type AbsoluteTimeRange = {
  from: string;
  to: string;
};

export type Actor = {
  type: 'person' | 'agent';
  name: string;
  via?: string;
};

export type AreaLayer = {
  query: string;
  role?: LayerRole;
  roles?: Record<string, SemanticRole>;
  shift?: string;
  label?: string;
  mark: 'area';
};

export type BarLayer = {
  query: string;
  role?: LayerRole;
  roles?: Record<string, SemanticRole>;
  shift?: string;
  label?: string;
  mark: 'bar';
  stack?: boolean;
};

export type BarsPanel = {
  title?: string;
  height?: PanelHeight;
  time?: TimeRange;
  empty_text?: string;
  type: 'bars';
  query: string;
  unit?: string;
  max_series?: number;
};

export type ChartPanel = {
  title?: string;
  height?: PanelHeight;
  time?: TimeRange;
  empty_text?: string;
  type: 'chart';
  unit?: string;
  max_series?: number;
  layers: ChartLayer[];
};

export type DashboardQueryDoc = {
  version?: 'struct-condition/0' | 'struct-condition/1';
  kind: 'query';
  result: QueryResultKind;
  queries?: DashboardSubQuery[];
  traceOperators?: TraceOperator[];
  formulas?: Formula[];
  output?: string | string[];
  step?: string;
  traceId?: string;
  field?: string;
  buckets?: number;
};

export type DashboardSubQuery = {
  name: string;
  signal: 'traces' | 'logs' | 'metrics';
  filter?: string;
  aggregation?: string;
  metric?: MetricAggregation;
  perEntity?: PerEntity;
  groupBy?: string[];
  having?: string;
  shift?: string;
  select?: string[];
  order?: OrderBy[];
  limit?: number;
};

export type EventLayer = {
  mark: 'event';
  query: string;
  role?: SemanticRole;
  label?: string;
};

export type FieldsPanel = {
  title?: string;
  height?: PanelHeight;
  time?: TimeRange;
  empty_text?: string;
  type: 'fields';
  query: string;
  top?: number;
};

export type Formula = {
  name: string;
  expression: string;
  unit: FormulaUnit;
};

export type HeatmapPanel = {
  title?: string;
  height?: PanelHeight;
  time?: TimeRange;
  empty_text?: string;
  type: 'heatmap';
  query: string;
  unit?: string;
  role?: 'ok' | 'error';
};

export type HistogramMarker = {
  role?: SemanticRole;
  label?: string;
} & (
  | {
      query: string;
      value?: never;
    }
  | {
      query?: never;
      value: number;
    }
);

export type HistogramPanel = {
  title?: string;
  height?: PanelHeight;
  time?: TimeRange;
  empty_text?: string;
  type: 'histogram';
  query: string;
  unit?: string;
  markers?: HistogramMarker[];
};

export type LayoutStack = {
  stack: string[];
  share?: number;
};

export type LineLayer = {
  query: string;
  role?: LayerRole;
  roles?: Record<string, SemanticRole>;
  shift?: string;
  label?: string;
  mark: 'line';
};

export type MetricAggregation = {
  metric: string;
  time?: 'latest' | 'avg' | 'min' | 'max' | 'sum' | 'count' | 'increase' | 'rate';
  space: string;
};

export type NarrativePanel = {
  title?: string;
  height?: PanelHeight;
  time?: TimeRange;
  empty_text?: string;
  type: 'narrative';
  markdown: string;
  fallback?: string;
};

export type OrderBy = {
  by: string;
  direction?: 'asc' | 'desc';
};

export type PerEntity = {
  by: string[];
  aggregation: string;
};

export type RelativeTimeRange = {
  range: string;
};

export type RuleLayer = {
  mark: 'rule';
  y: number;
  role?: SemanticRole;
  label?: string;
};

export type Section = {
  title: string;
  collapsed?: boolean;
  layout: LayoutRow[];
  repeat?: SectionRepeat;
};

export type SectionRepeat = {
  variable: string;
  max: number;
};

export type SloPanel = {
  title?: string;
  height?: PanelHeight;
  empty_text?: string;
  type: 'slo';
} & (
  | {
      time?: never;
      slo: string;
      service?: never;
    }
  | {
      time?: never;
      slo?: never;
      service: string;
    }
);

export type StatCompare = {
  shift: string;
};

export type StatPanel = {
  title?: string;
  height?: PanelHeight;
  time?: TimeRange;
  empty_text?: string;
  type: 'stat';
  query: string;
  unit?: string;
  compare?: StatCompare;
  threshold?: StatThreshold;
  trend?: string;
};

export type StatThreshold = {
  value: number;
  role?: SemanticRole;
};

export type StatusPanel = {
  title?: string;
  height?: PanelHeight;
  time?: TimeRange;
  empty_text?: string;
  type: 'status';
  from: 'monitors';
  services?: string[];
};

export type Tab = {
  title: string;
} & (
  | {
      layout: LayoutRow[];
      sections?: never;
    }
  | {
      layout?: never;
      sections: Section[];
    }
);

export type TablePanel = {
  title?: string;
  height?: PanelHeight;
  time?: TimeRange;
  empty_text?: string;
  type: 'table';
  query: string;
  wrap?: string | string[];
  max_rows?: number;
};

export type TraceFlamegraphPanel = {
  title?: string;
  height?: PanelHeight;
  time?: TimeRange;
  empty_text?: string;
  type: 'trace.flamegraph';
  query: string;
  pick?: 'slowest' | 'latest' | 'first';
  scope?: 'single';
};

export type TraceOperator = {
  name: string;
  expression: string;
  aggregation?: 'count()';
  groupBy?: string[];
};

export type TraceWaterfallPanel = {
  title?: string;
  height?: PanelHeight;
  time?: TimeRange;
  empty_text?: string;
  type: 'trace.waterfall';
  query: string;
  pick?: 'slowest' | 'latest' | 'first';
};

export type Variable = {
  name: string;
  field: string;
  label?: string;
  multi?: boolean;
  default?: string | boolean | number | Array<string | boolean | number>;
};

export type TimeRange =
  | (RelativeTimeRange & { from?: never; to?: never })
  | (AbsoluteTimeRange & { range?: never });

export type ChartLayer = LineLayer | AreaLayer | BarLayer | RuleLayer | EventLayer;

export type Panel =
  | StatPanel
  | ChartPanel
  | BarsPanel
  | TablePanel
  | HeatmapPanel
  | HistogramPanel
  | TraceWaterfallPanel
  | TraceFlamegraphPanel
  | NarrativePanel
  | StatusPanel
  | FieldsPanel
  | SloPanel;

export type DashboardV1 = {
  format: 'struct.dashboard/v1';
  id?: string;
  title: string;
  folder?: string;
  visibility?: 'private' | 'team';
  owner?: Actor;
  author?: Actor;
  readonly version?: number;
  readonly saved_at?: string;
  readonly link?: string;
  variables?: Variable[];
  time: TimeRange;
  queries?: Record<string, DashboardQueryDoc>;
  panels: Record<string, Panel>;
} & (
  | {
      layout: LayoutRow[];
      sections?: never;
      tabs?: never;
    }
  | {
      layout?: never;
      sections: Section[];
      tabs?: never;
    }
  | {
      layout?: never;
      sections?: never;
      tabs: Tab[];
    }
);

export type NarrativeFormatter =
  | 'number'
  | 'compact'
  | 'pct'
  | 'duration'
  | 'rate'
  | 'bytes'
  | 'time'
  | 'date'
  | 'delta';

export type NarrativeValueName =
  | 'first'
  | 'last'
  | 'min'
  | 'max'
  | 'avg'
  | 'sum'
  | 'count'
  | 'min_at'
  | 'max_at'
  | 'change'
  | 'top.<field>'
  | 'top.share';

export type BuiltInDrilldownAction = 'open_in_explore' | 'copy_link_at' | 'open_trace_from_cell';

export type BuiltInDrilldownV1 = {
  readonly action: BuiltInDrilldownAction;
  readonly scope: string;
  readonly behavior: string;
};

export const BUILT_IN_DRILLDOWNS_V1: readonly BuiltInDrilldownV1[] = [
  {
    action: 'open_in_explore',
    scope: 'every_panel',
    behavior:
      "Opens the panel's StructQL query in Explore narrowed to 5 minutes around the clicked point.",
  },
  {
    action: 'copy_link_at',
    scope: 'every_panel',
    behavior:
      'Copies the dashboard URL with ?at=<ISO-8601 timestamp> pointing at the clicked moment.',
  },
  {
    action: 'open_trace_from_cell',
    scope: 'table_panel',
    behavior: 'Clicking a trace_id cell in a table opens that trace view directly.',
  },
] as const;

export const PANEL_ACCEPTED_RESULTS: Record<PanelType, readonly QueryResultKind[]> = {
  stat: ['scalar'],
  chart: ['time_series', 'raw'],
  bars: ['table', 'scalar'],
  table: ['raw', 'table'],
  heatmap: ['distribution'],
  histogram: ['distribution'],
  'trace.waterfall': ['trace', 'raw'],
  'trace.flamegraph': ['trace', 'raw'],
  narrative: ['scalar', 'table', 'time_series', 'raw'],
  status: [],
  slo: [],
  fields: ['fields'],
} as const;

export const DASHBOARD_V1_LIMITS = {
  max_panels: 30,
  max_queries: 30,
  grouped_stat_max_groups: 6,
  chart_max_series: 5,
  table_max_grow_rows: 20,
  table_snapshot_max_rows: 100,
  trace_snapshot_max_spans: 1000,
} as const;

export const DASHBOARD_V1_LAYOUT = {
  row_max_cells: 12,
  layout_max_rows: 50,
  max_sections: 20,
  max_tabs: 10,
  tab_title_max_chars: 80,
  stack_min_panels: 2,
  stack_max_panels: 4,
  repeat_max_copies: 10,
  height_unit_px: 16,
  height_min_units: 4,
  height_max_units: 30,
  height_presets: { s: 8, m: 12, l: 18 },
} as const;
