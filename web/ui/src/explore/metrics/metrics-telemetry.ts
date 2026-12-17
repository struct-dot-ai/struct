import { trackExplore } from '../source';
import type { ExploreFailure, ExploreResult } from '../../telemetry/explore-results';

/** A chart action of the Metrics tab's chart menu. */
export type ChartAction = 'add_to_dashboard' | 'update_panel' | 'create_monitor' | 'copy_link';

/**
 * What became of a chart action: a dialog or form `opened`, a link `copied`, a panel `saved` or
 * found `unchanged`, or the action `failed`.
 */
export type ChartActionOutcome = 'opened' | 'copied' | 'saved' | 'unchanged' | 'failed';

/** How a Metrics run ended for the reader: points drawn, an empty answer, or a failed read. */
export type ChartOutcome = 'drawn' | 'empty' | 'failed';

function emit(name: string, properties: Record<string, string | number>) {
  try {
    trackExplore(name, properties);
  } catch {
    return;
  }
}

/** `explore.metrics_chart_action`, once per action, so failures can be counted by action. */
export function trackChartAction(action: ChartAction, outcome: ChartActionOutcome) {
  emit('explore.metrics_chart_action', { action, outcome });
}

/**
 * `explore.metrics_chart_outcome`, once per Metrics run: what it drew (series and points), or the
 * HTTP status of a failed read (0 when there was no answer).
 */
export function trackChartOutcome(
  outcome: ChartOutcome,
  counts: { series: number; points: number; status?: number }
) {
  emit('explore.metrics_chart_outcome', {
    outcome,
    series: counts.series,
    points: counts.points,
    ...(outcome === 'failed' ? { status: counts.status ?? 0 } : {}),
  });
}

/** What a run drew: its series (an output in a group) and their points. */
export function drawnCounts(result: ExploreResult): { series: number; points: number } {
  if (result.kind === 'time_series') {
    const series = new Set<string>();
    let points = 0;
    for (const point of result.points) {
      for (const [output, value] of Object.entries(point.values)) {
        if (value !== null) {
          series.add(JSON.stringify([output, point.group]));
          points += 1;
        }
      }
    }
    return { series: series.size, points };
  }
  if (result.kind === 'distribution') {
    const { buckets } = result.payload;
    const points = Array.isArray(buckets) ? buckets.length : 0;
    return { series: points ? 1 : 0, points };
  }
  return { series: 0, points: 0 };
}

/**
 * What a settled run reports with `trackChartOutcome`: a refused read with its status, an answer
 * the tab can't show (status 200), or what it drew. `held` for a run the page held for another
 * read's delay: it sent nothing, and the refusal that held it was counted where it came back.
 * Null while the run hasn't settled.
 */
export function runOutcome(
  refusal: { failure: ExploreFailure } | null | undefined,
  result: ExploreResult | null | undefined
): ({ outcome: ChartOutcome; series: number; points: number; status?: number } | 'held') | null {
  if (refusal) {
    return refusal.failure.held
      ? 'held'
      : { outcome: 'failed', series: 0, points: 0, status: refusal.failure.status };
  }
  if (result?.kind === 'unsupported') {
    return { outcome: 'failed', series: 0, points: 0, status: 200 };
  }
  if (result?.kind === 'time_series' || result?.kind === 'distribution') {
    const counts = drawnCounts(result);
    return { outcome: counts.points > 0 ? 'drawn' : 'empty', ...counts };
  }
  return null;
}
