/**
 * Live backtest panel for the monitor form (New monitor and Edit monitor).
 *
 * As the author tunes threshold / cadence / for-duration, the panel
 * calls ``POST /monitors/preview`` (debounced 500ms) and re-renders
 * a time-series chart showing where the rule would have fired against
 * the last N days of telemetry.
 *
 * Layout:
 *
 *   ┌─ headline ──────────────────────────────────────────────────┐
 *   │ "Would fire 3 times across 2 of 30 groups in the last 7d.   │
 *   │  Worst: query_struct_telemetry — 28% peak, 1h longest."     │
 *   ├─ chart (multi-line for grouped, single for non-grouped)     │
 *   ├─ per-group breach table (grouped only)                      │
 *   └─ query error (if the backtest SQL failed)                   │
 *
 * One sticky interaction model: row selection.
 *
 *   * Default state: selection is empty → chart shows ALL groups.
 *   * Click a row in all-mode: selection becomes ``{rowKey}`` →
 *     chart shows only that one group (single-line mode with the
 *     red breach-area overlay).
 *   * Click a row in subset-mode: toggle that row in/out of the
 *     selection. Multiple selected groups render as multi-line.
 *   * Selection drained back to empty → reverts to all-mode.
 *
 * Plus hover (transient): hovering a row highlights the matching
 * chart line and dims peers. No visibility-toggle UI, no separate
 * focus state — selection IS the only sticky state.
 */

import type {
  MonitorPreviewGroupResult,
  MonitorPreviewRequest,
  MonitorPreviewResult,
} from './backtest/models';
import { useEffect, useMemo, useState } from 'react';
import { useDebounce } from '../../redesign/useDebounce';
import { BacktestChart } from './backtest/BacktestChart';
import { BacktestGroupTable } from './backtest/BacktestGroupTable';
import { BacktestHeadline } from './backtest/BacktestHeadline';
import { extractBacktestErrorMessage, groupKey, groupLabel } from './backtest/backtestUtils';

// ---------------------------------------------------------------------------
// Types — props shape mirrors the monitor form's state
// ---------------------------------------------------------------------------

export type BacktestRequestInput = Omit<MonitorPreviewRequest, 'backtestWindowDays'> & {
  backtestWindowDays?: number;
};

export type BacktestProps = {
  /** Current form values translated into a preview request. ``null``
   *  when the form isn't valid enough to backtest yet (e.g. missing
   *  template). */
  request: BacktestRequestInput | null;
  /** What the panel says while ``request`` is ``null``; a template prompt by default. */
  emptyMessage?: string;
  showTuningHint?: boolean;
};

// ---------------------------------------------------------------------------
// Main panel
// ---------------------------------------------------------------------------

export function MonitorBacktestPanel({
  request,
  emptyMessage,
  showTuningHint = true,
  preview,
}: BacktestProps & {
  preview: (request: MonitorPreviewRequest, signal: AbortSignal) => Promise<MonitorPreviewResult>;
}) {
  const debouncedRequest = useDebounce(request, 500);
  const [result, setResult] = useState<MonitorPreviewResult | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [loading, setLoading] = useState(false);

  // ``selectedGroupKeys`` is the only sticky cross-component state.
  // Empty set is the all-mode sentinel: every group is rendered on
  // the chart and the table rows aren't visually filtered. A
  // non-empty set means "show ONLY these groups on the chart" — the
  // chart switches to single-line mode (with breach overlay) when
  // the set has exactly one entry, and multi-line mode otherwise.
  // Click handler in the table (see below) implements the
  // "all-mode → click = isolate, subset-mode → click = toggle"
  // semantics.
  //
  // ``hoveredGroupKey`` is the transient companion: hovering a row
  // brightens the matching chart line and dims peers; never sticky.
  const [selectedGroupKeys, setSelectedGroupKeys] = useState<Set<string>>(() => new Set());
  const [hoveredGroupKey, setHoveredGroupKey] = useState<string | null>(null);

  useEffect(() => {
    if (!debouncedRequest) {
      setResult(null);
      setLoading(false);
      setError(null);
      return;
    }
    const controller = new AbortController();
    setLoading(true);
    setError(null);

    // Server now derives the window from cadence (window = cadence ×
    // N capped at retention). The schema still accepts
    // ``backtest_window_days`` for back-compat with older clients, so
    // we keep sending the form's default 7 — the server ignores it.
    const fullRequest: MonitorPreviewRequest = {
      ...debouncedRequest,
      backtestWindowDays: debouncedRequest.backtestWindowDays ?? 7,
    };

    preview(fullRequest, controller.signal)
      .then((response) => {
        if (controller.signal.aborted) {
          return;
        }
        setResult(response);
        setLoading(false);
      })
      .catch((exc: unknown) => {
        if (controller.signal.aborted) {
          return;
        }
        setError(extractBacktestErrorMessage(exc));
        setResult(null);
        setLoading(false);
      });
    return () => {
      controller.abort();
    };
  }, [debouncedRequest, preview]);

  // When the response shape changes (different request → fresh
  // groups list), reset selection + hover. Otherwise selections
  // drift onto a different group's identity and the chart shows
  // the wrong thing.
  useEffect(() => {
    setSelectedGroupKeys(new Set());
    setHoveredGroupKey(null);
  }, [result]);

  const isGrouped = (debouncedRequest?.groupByKeys?.length ?? 0) > 0;
  // Memoise so the ``[]`` fallback identity is stable across renders.
  // Without this, every render produces a fresh array, busting the
  // ``selectedGroups`` useMemo cache and re-running its body on
  // every keystroke in the form.
  const groups = useMemo<readonly MonitorPreviewGroupResult[]>(
    () => result?.groups ?? [],
    [result]
  );
  const groupsTruncated = result?.summary?.groupsTruncated ?? 0;

  // Resolve which groups go onto the chart given the current
  // selection. Empty selection → all groups. Otherwise → only the
  // selected ones, preserving the server's breach-first ordering
  // (so the most-impactful selected group is line index 0 and gets
  // the first palette color).
  const selectedGroups = useMemo<readonly MonitorPreviewGroupResult[]>(() => {
    if (selectedGroupKeys.size === 0) {
      return groups;
    }
    return groups.filter((g) => selectedGroupKeys.has(groupKey(g.groupDimensions)));
  }, [groups, selectedGroupKeys]);

  // Click handler: implements "all-mode → click = isolate,
  // subset-mode → click = toggle". The empty-set state acts as the
  // all-mode sentinel and is also the natural fallback when the
  // user toggles the last selected row off — set drains back to
  // empty, chart reverts to all-groups.
  const handleSelectGroup = (key: string) => {
    setSelectedGroupKeys((prev) => {
      if (prev.size === 0) {
        // All-mode: click isolates this row.
        return new Set([key]);
      }
      const next = new Set(prev);
      if (next.has(key)) {
        next.delete(key);
      } else {
        next.add(key);
      }
      return next;
    });
  };

  // X-axis domain — pin to the full backtest window so a sparse 30d
  // backtest doesn't auto-fit to "the day with data". Same logic as
  // the legacy panel; right edge anchors to ``now``.
  const xDomain = useMemo<[number, number]>(() => {
    const windowMs = (result?.windowSeconds ?? 0) * 1000;
    const end = Date.now();
    if (windowMs <= 0) {
      return [end - 3_600_000, end];
    }
    return [end - windowMs, end];
  }, [result?.windowSeconds]);

  // ── Render ──────────────────────────────────────────────────
  return (
    <div>
      <div className="mb-2 flex items-center justify-between">
        <h3 className="text-sm font-medium">
          Backtest{result?.unitLabel ? ` (${result.unitLabel})` : ''}
        </h3>
      </div>

      {renderBody({
        debouncedRequest,
        emptyMessage,
        showTuningHint,
        result,
        error,
        loading,
        groups,
        selectedGroups,
        selectedGroupKeys,
        groupsTruncated,
        hoveredGroupKey,
        isGrouped,
        xDomain,
        onSelect: handleSelectGroup,
        onClearSelection: () => setSelectedGroupKeys(new Set()),
        onHoverChange: setHoveredGroupKey,
      })}

      {result?.query?.error ? (
        <p className="text-destructive mt-2 text-xs">Query error: {result.query.error}</p>
      ) : null}
    </div>
  );
}

// ---------------------------------------------------------------------------
// Body renderer — flatten the nested-ternary chain into one function
// per render branch. Pure; depends only on its argument shape.
// ---------------------------------------------------------------------------

type BodyArgs = {
  debouncedRequest: BacktestRequestInput | null;
  emptyMessage?: string;
  showTuningHint?: boolean;
  result: MonitorPreviewResult | null;
  error: string | null;
  loading: boolean;
  /** All groups returned by the server (already capped at 100). */
  groups: readonly MonitorPreviewGroupResult[];
  /** Groups currently rendered on the chart — equal to ``groups``
   *  in all-mode, the user's selection in subset-mode. */
  selectedGroups: readonly MonitorPreviewGroupResult[];
  /** Set of selected group keys. Empty = all-mode. */
  selectedGroupKeys: ReadonlySet<string>;
  groupsTruncated: number;
  hoveredGroupKey: string | null;
  isGrouped: boolean;
  xDomain: [number, number];
  onSelect: (key: string) => void;
  onClearSelection: () => void;
  onHoverChange: (key: string | null) => void;
};

function renderBody(args: BodyArgs): React.ReactNode {
  const { debouncedRequest, result, error, loading } = args;

  if (!debouncedRequest) {
    return (
      <p className="text-muted-foreground py-8 text-center text-sm">
        {args.emptyMessage ??
          'Pick a template and threshold to see how the rule would have fired in the last 7 days.'}
      </p>
    );
  }
  if (error) {
    return <p className="text-destructive py-8 text-center text-sm">Backtest error: {error}</p>;
  }
  if (loading && !result) {
    return <div className="text-muted-foreground py-8 text-center text-sm">Running backtest…</div>;
  }

  return (
    <>
      <BacktestHeadline result={result} loading={loading} showTuningHint={args.showTuningHint} />
      {renderChart(args)}
      {!!args.isGrouped && args.groups.length > 0 && (
        <BacktestGroupTable
          groups={args.groups}
          groupsTruncated={args.groupsTruncated}
          selectedGroupKeys={args.selectedGroupKeys}
          hoveredGroupKey={args.hoveredGroupKey}
          onSelect={args.onSelect}
          onClearSelection={args.onClearSelection}
          onHover={args.onHoverChange}
        />
      )}
    </>
  );
}

/**
 * Three chart shapes in one place:
 *   1. Grouped + selection has exactly 1 group → ``single`` mode
 *      with that group's series + breach overlay (red bands).
 *   2. Grouped + selection has 2+ groups (or all-mode with 2+
 *      groups) → ``multi`` mode with N colored lines.
 *   3. Non-grouped (or grouped-with-zero-groups) → ``single`` mode
 *      with the top-level buckets.
 */
function renderChart(args: BodyArgs): React.ReactNode {
  const {
    debouncedRequest,
    isGrouped,
    groups,
    selectedGroups,
    hoveredGroupKey,
    xDomain,
    onSelect,
    onHoverChange,
    result,
  } = args;
  if (!debouncedRequest) {
    return null;
  }

  // Exactly one group on the chart → single-line mode for the
  // breach-overlay treatment. Applies whether the user explicitly
  // isolated that group (subset-mode size 1) OR the monitor only
  // has one group total (all-mode with 1 group).
  if (isGrouped && selectedGroups.length === 1) {
    const only = selectedGroups[0];
    return (
      <BacktestChart
        mode="single"
        buckets={only.buckets}
        threshold={debouncedRequest.threshold}
        xDomain={xDomain}
        focusedGroupName={groupLabel(only.groupDimensions)}
      />
    );
  }

  if (isGrouped && groups.length > 0) {
    return (
      <BacktestChart
        mode="multi"
        groups={selectedGroups}
        hoveredGroupKey={hoveredGroupKey}
        threshold={debouncedRequest.threshold}
        xDomain={xDomain}
        onSeriesClick={onSelect}
        onSeriesHover={onHoverChange}
      />
    );
  }

  return (
    <BacktestChart
      mode="single"
      buckets={result?.buckets ?? []}
      threshold={debouncedRequest.threshold}
      xDomain={xDomain}
      focusedGroupName={null}
    />
  );
}
