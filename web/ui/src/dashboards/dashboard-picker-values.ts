import type { TimeRange, Variable } from './dashboard-v1';
import {
  type DashboardReads,
  rollupsHold,
  useDashboardMetricLabels,
  useDashboardRead,
} from './dashboard-read';
import {
  type Choice,
  metricLabelValues,
  PICKER_ROLLUP_SECONDS,
  PICKER_ROLLUP_WINDOW,
  type PickerSource,
  pickerRequest,
  pickerValues,
  pickerWindow,
} from './dashboard-view-state';

type Scalar = Exclude<Choice, unknown[]>;

export function formatValue(value: Scalar, peers: readonly Scalar[]) {
  let label = String(value);
  if (value === '') {
    label = 'Empty string';
  } else if (typeof value === 'string' && value.toLowerCase() === 'all') {
    label = `“${value}”`;
  }
  return peers.some((item) => item !== value && String(item) === String(value))
    ? `${label} (${typeof value === 'string' ? 'text' : typeof value})`
    : label;
}

/** The window a picker read values over when no rollup served them (`read`, from {@link pickerWindow}), as it says it
 * found none there: the dashboard's window `shown`, or its last 24 hours. */
function windowText(read: TimeRange, shown: TimeRange) {
  if (read.range !== undefined) {
    return `the last ${read.range}`;
  }
  return read === shown ? 'this time range' : 'the last 24h of this time range';
}

/**
 * Where a picker's options come from, each read as it opens:
 *
 * - A metric field: the metric label read, which lists the label's most common values over 7 days from the hourly
 *   metric rollup. When its answer lists none (no rolled-up hour holds them, or the values read hit a limit), the
 *   field is read over the window below instead. A label read that fails shows its failure and **Retry**, as any
 *   picker read does, and reads no points.
 * - A traces or logs field: first a count of rows by the field over the window the dashboard shows, at most its last
 *   24 hours, under the dashboard read budget. When its plan says rollups served it and hold the field's data for the
 *   last 7 days (`rollupsFrom`), the options come from the same count over 7 days, which rollups serve too, apart from
 *   the partial buckets at its edges; otherwise, a dimension added since included, they come from that first read. A
 *   7-day read that fails leaves the first read's options listed, with its own failure and **Retry**.
 *
 * The server's planner alone knows which fields a workspace's rollups keep, and since when, so the picker never
 * decides it.
 */
export function usePickerValues(
  dashboard: DashboardReads,
  variable: Variable,
  source: PickerSource,
  time: TimeRange
) {
  // A picker's reads are the dashboard's, marked with no panel; they follow no Refresh and no auto refresh tick.
  const scope = { ...dashboard, generation: 0 };
  const metric = source.signal === 'metrics' ? source.metric?.metric : undefined;
  const labels = useDashboardMetricLabels(scope, metric, variable.field);
  const labelValues = metricLabelValues(labels.data);
  const span = pickerWindow(time);
  const byWindow = metric === undefined || (labels.data !== undefined && labelValues === undefined);
  const windowRead = useDashboardRead(
    scope,
    byWindow ? pickerRequest(variable, source, span) : null
  );
  const byWeek = source.signal !== 'metrics' && rollupsHold(windowRead.data, PICKER_ROLLUP_SECONDS);
  const weekRead = useDashboardRead(
    scope,
    byWeek ? pickerRequest(variable, source, PICKER_ROLLUP_WINDOW) : null
  );
  if (!byWindow) {
    return {
      read: labels,
      values: labelValues,
      empty: 'No values found in the last 7 days.',
      // A part of the label read that hit one of its limits is left out of its answer.
      incomplete: !!labels.data?.discoveryNotice?.partial,
    };
  }
  const read = byWeek ? weekRead : windowRead;
  // The read whose values are listed: a failed 7-day read leaves the window read's.
  const listed = byWeek && weekRead.isError ? windowRead : read;
  return {
    read,
    values: listed.data
      ? pickerValues(variable.field, source.signal, listed.data.result)
      : undefined,
    empty: `No values found in ${listed === weekRead ? 'the last 7 days' : windowText(span, time)}.`,
    incomplete: !!listed.data?.namesUnchecked,
  };
}
