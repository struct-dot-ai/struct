/**
 * Plain-English summary of what the rule would have done in the
 * backtest window. Sits above the chart; the user reads it first
 * and decides in <2 seconds whether their rule is doing anything
 * meaningful.
 *
 * Three shapes:
 *
 *   * Non-grouped: "Would fire 3 times in the last 7d. Longest 1h."
 *   * Grouped, breaches present: "Would fire 5 times across 2 of 30
 *     groups. Worst: query_struct_telemetry — 1h at 28% peak."
 *   * Grouped, no breaches: "Would not fire across any of 30 groups
 *     in the last 7d."
 */

import type { MonitorPreviewResult } from '../backtest/models';
import {
  formatDurationSeconds,
  formatIncidentValue,
  formatShortDate,
  groupLabel,
} from './backtestUtils';

type Props = {
  result: MonitorPreviewResult | null;
  loading: boolean;
  showTuningHint?: boolean;
};

export function BacktestHeadline({ result, loading, showTuningHint = true }: Props) {
  if (loading || !result) {
    // Reserve the height (~32px / two text lines) so the headline
    // doesn't pop the layout when the response lands. ``invisible``
    // keeps the same vertical rhythm as the rendered version.
    return <p className="invisible text-xs">.</p>;
  }

  if (result.query?.error) {
    return <p className="text-destructive text-xs">Backtest could not run — see error below.</p>;
  }

  const summary = result.summary;
  const windowLabel = formatDurationSeconds(result.windowSeconds ?? 7 * 86_400);
  const totalGroups = summary?.totalGroups ?? 0;
  const groupsThatFired = summary?.groupsThatFired ?? 0;
  const totalFires = summary?.wouldHaveFiredCount ?? 0;
  const longest = summary?.longestFiringSeconds ?? 0;
  const mostRecent = summary?.mostRecentFiringAt ? new Date(summary.mostRecentFiringAt) : null;
  const isGrouped = totalGroups > 0;

  // ── No breaches anywhere ───────────────────────────────────────
  if (totalFires === 0) {
    if (isGrouped) {
      return (
        <p className="text-muted-foreground text-xs">
          Would not fire across any of {totalGroups} {totalGroups === 1 ? 'group' : 'groups'} in the
          last {windowLabel}.
          {showTuningHint ? ' Lower the threshold or extend the window to see what changes.' : ''}
        </p>
      );
    }
    return (
      <p className="text-muted-foreground text-xs">
        Would not fire in the last {windowLabel}.
        {showTuningHint ? ' Lower the threshold or extend the window to see what changes.' : ''}
      </p>
    );
  }

  // ── Grouped + at least one breach ───────────────────────────────
  if (isGrouped) {
    // Worst group = first in the result (sorted by breach activity).
    // ``result.groups`` is optional in the OpenAPI-generated type
    // even though the server always emits an array; guard so the
    // headline degrades to "no worst" rather than crashing.
    const worst = result.groups?.[0];
    const worstName = worst ? groupLabel(worst.groupDimensions) : '';
    const worstPeak = worst ? findPeakValue(worst.buckets) : null;
    const worstLongest = worst?.summary?.longestFiringSeconds ?? 0;
    return (
      <p className="text-foreground text-xs">
        <span className="font-medium">
          Would fire {totalFires} {totalFires === 1 ? 'time' : 'times'}
        </span>{' '}
        across {groupsThatFired} of {totalGroups} {totalGroups === 1 ? 'group' : 'groups'} in the
        last {windowLabel}.
        {!!worstName && (
          <>
            {' '}
            Worst: <span className="font-medium">{worstName}</span>
            {worstPeak !== null ? ` at ${formatIncidentValue(worstPeak)} peak` : ''}
            {worstLongest > 0 ? `, ${formatDurationSeconds(worstLongest)} longest` : ''}.
          </>
        )}
      </p>
    );
  }

  // ── Non-grouped + at least one breach ───────────────────────────
  return (
    <p className="text-foreground text-xs">
      <span className="font-medium">
        Would fire {totalFires} {totalFires === 1 ? 'time' : 'times'}
      </span>{' '}
      in the last {windowLabel}.{longest > 0 && ` Longest ${formatDurationSeconds(longest)}.`}
      {!!mostRecent && ` Last ${formatShortDate(mostRecent)}.`}
    </p>
  );
}

/**
 * Highest ``value`` from the buckets that crossed the threshold —
 * used in the "worst peak" annotation. Returns ``null`` when the
 * group has no breaches (shouldn't happen for the worst group of a
 * grouped-with-breaches headline, but defensive).
 */
function findPeakValue(
  buckets: ReadonlyArray<{ value?: number | null; breached?: boolean }>
): number | null {
  let peak: number | null = null;
  for (const b of buckets) {
    if (b.breached && b.value !== null && b.value !== undefined) {
      if (peak === null || b.value > peak) {
        peak = b.value;
      }
    }
  }
  return peak;
}
