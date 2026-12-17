/**
 * Per-group breach table that sits below the chart.
 *
 * The chart shows the aggregate visual story; the table is the
 * workhorse for inspection — every group lives here as a row with:
 *
 *   * Color dot matching the chart line
 *   * Group label (e.g. tool name, provider)
 *   * Inline sparkline (the row's own series at table-cell scale)
 *   * Peak value + breach count + longest run + last breach time
 *
 * Bidirectional state with the chart:
 *   * Click a row → ``onFocus(key)`` (parent flips chart to focus)
 *   * Hover a row → ``onHover(key)`` (chart fades non-hovered)
 *   * Hover/click a chart line → updates ``hoveredGroupKey`` here
 *
 * Sortable: click a column header to flip ascending/descending. Sort
 * defaults to ``breaches DESC`` since "what's actually firing" is
 * what brought the user to this panel.
 *
 * Filterable: a debounced text input narrows visible rows by group
 * name (substring match, case-insensitive).
 *
 * Virtualized: ``@tanstack/react-virtual`` so 1000-row tables don't
 * blow up rendering.
 */

import type { MonitorPreviewGroupResult } from '../backtest/models';
import { useMemo, useRef, useState } from 'react';
import { useVirtualizer } from '@tanstack/react-virtual';
import { ArrowDown, ArrowUp, ChevronsUpDown, Search } from 'lucide-react';
import { Input } from '../../../redesign/input';
import {
  colorForGroupIndex,
  formatDurationSeconds,
  formatIncidentValue,
  formatShortDate,
  groupKey,
  groupLabel,
} from './backtestUtils';

type SortKey = 'breaches' | 'peak' | 'longest' | 'lastFire' | 'group';
type SortDir = 'asc' | 'desc';

type Props = {
  groups: readonly MonitorPreviewGroupResult[];
  /** Number of groups dropped from ``groups`` server-side (cap hit).
   *  Surfaced as a footer row so the user knows the table isn't lying
   *  about the population size. */
  groupsTruncated: number;
  /** Selected group keys. Empty set = all-mode (every row's color
   *  swatch + label render at full opacity; no row reads as "more
   *  selected" than another). Non-empty = subset-mode (selected
   *  rows highlighted, non-selected rows muted). */
  selectedGroupKeys: ReadonlySet<string>;
  /** Hovered group key (from chart or table) — drives transient
   *  row tint. */
  hoveredGroupKey: string | null;
  /** Click a row → toggle that group in/out of the chart selection.
   *  Parent handles the all-mode → isolate semantics. */
  onSelect: (key: string) => void;
  /** Click "show all" → clear the selection in one shot, reverting
   *  to all-mode. Saves the user from clicking each selected row to
   *  drain the set when they have many selected. */
  onClearSelection: () => void;
  /** Hover a row → fade non-hovered chart series. */
  onHover: (key: string | null) => void;
};

const ROW_HEIGHT_PX = 32;
const VISIBLE_ROWS = 5;
const VIRTUAL_OVERSCAN = 8;
const TABLE_MAX_HEIGHT_PX = ROW_HEIGHT_PX * VISIBLE_ROWS;

export function BacktestGroupTable({
  groups,
  groupsTruncated,
  selectedGroupKeys,
  hoveredGroupKey,
  onSelect,
  onClearSelection,
  onHover,
}: Props) {
  // All-mode = empty set. We surface this in row styling: in
  // all-mode no row reads as "more selected" than another (everyone
  // is implicitly selected). In subset-mode, selected rows get the
  // primary tint and non-selected rows fade slightly.
  const isAllMode = selectedGroupKeys.size === 0;
  const [sortKey, setSortKey] = useState<SortKey>('breaches');
  const [sortDir, setSortDir] = useState<SortDir>('desc');
  const [filterText, setFilterText] = useState('');

  const filtered = useMemo(() => {
    const q = filterText.trim().toLowerCase();
    if (!q) {
      return groups;
    }
    return groups.filter((g) => groupLabel(g.groupDimensions).toLowerCase().includes(q));
  }, [groups, filterText]);

  // Compute a derived row shape so sorting + rendering both consume
  // the same precomputed numbers. ``originalIndex`` carries the
  // group's position in the breach-first server sort, which we use
  // for the chart color so re-sorting the table doesn't re-color the
  // chart.
  const rows = useMemo(() => {
    return filtered.map((g) => {
      const originalIndex = groups.indexOf(g);
      const peak = findPeakValue(g.buckets);
      const lastFireMs = g.summary?.mostRecentFiringAt
        ? new Date(g.summary.mostRecentFiringAt).getTime()
        : null;
      return {
        key: groupKey(g.groupDimensions),
        label: groupLabel(g.groupDimensions),
        color: colorForGroupIndex(originalIndex),
        buckets: g.buckets,
        breaches: g.summary?.wouldHaveFiredCount ?? 0,
        longest: g.summary?.longestFiringSeconds ?? 0,
        lastFireMs,
        peak,
      };
    });
  }, [filtered, groups]);

  const sortedRows = useMemo(() => {
    const sorted = [...rows];
    sorted.sort((a, b) => {
      let cmp = 0;
      switch (sortKey) {
        case 'breaches':
          cmp = (a.breaches ?? 0) - (b.breaches ?? 0);
          // Tiebreak with longest run so two groups with one firing
          // each still sort meaningfully (one ran longer).
          if (cmp === 0) {
            cmp = (a.longest ?? 0) - (b.longest ?? 0);
          }
          break;
        case 'peak':
          // ``-Infinity - -Infinity`` is ``NaN`` in JS, which compares
          // as 0 in ``sort`` but poisons the tiebreak chain. Coerce
          // the NaN-when-both-null case to 0 explicitly so the final
          // ``label.localeCompare`` tiebreak below kicks in.
          cmp = (a.peak ?? -Infinity) - (b.peak ?? -Infinity) || 0;
          break;
        case 'longest':
          cmp = (a.longest ?? 0) - (b.longest ?? 0);
          break;
        case 'lastFire':
          // Same NaN guard as ``peak`` above.
          cmp = (a.lastFireMs ?? -Infinity) - (b.lastFireMs ?? -Infinity) || 0;
          break;
        case 'group':
          cmp = a.label.localeCompare(b.label);
          break;
      }
      if (cmp === 0) {
        // Final stable tiebreak so reordering doesn't flicker on
        // ties — group label is human-readable and stable.
        cmp = a.label.localeCompare(b.label);
      }
      return sortDir === 'asc' ? cmp : -cmp;
    });
    return sorted;
  }, [rows, sortKey, sortDir]);

  const scrollRef = useRef<HTMLDivElement>(null);
  const virtualizer = useVirtualizer({
    count: sortedRows.length,
    getScrollElement: () => scrollRef.current,
    estimateSize: () => ROW_HEIGHT_PX,
    overscan: VIRTUAL_OVERSCAN,
  });

  const handleSort = (key: SortKey) => {
    if (sortKey === key) {
      // Same column → flip direction.
      setSortDir((d) => (d === 'asc' ? 'desc' : 'asc'));
    } else {
      // New column → use the most-useful default direction:
      //   - ``group`` sorts alphabetically ascending.
      //   - everything else sorts descending (more breaches first,
      //     higher peak first, longest run first, most-recent first).
      setSortKey(key);
      setSortDir(key === 'group' ? 'asc' : 'desc');
    }
  };

  if (groups.length === 0) {
    return null;
  }

  return (
    <div className="mt-4">
      <div className="mb-2 flex items-center justify-between gap-2">
        <p className="text-muted-foreground text-xs font-medium">
          {isAllMode
            ? `Groups (${groups.length})`
            : `Groups (${selectedGroupKeys.size} of ${groups.length} selected)`}
          {groupsTruncated > 0 && (
            <span className="ml-1">
              · +{groupsTruncated} quiet {groupsTruncated === 1 ? 'group' : 'groups'} not shown
            </span>
          )}
          {!isAllMode && (
            <>
              {' · '}
              {/* One-click reset back to all-mode. Without this, the
                  user has to click every selected row individually
                  to drain the selection set back to empty. */}
              <button
                type="button"
                onClick={onClearSelection}
                className="text-primary hover:underline"
              >
                show all
              </button>
            </>
          )}
        </p>
        <div className="relative">
          <Search
            className="text-muted-foreground absolute left-2 top-1/2 size-3 -translate-y-1/2"
            aria-hidden
          />
          <Input
            value={filterText}
            onChange={(e) => setFilterText(e.target.value)}
            placeholder="Filter…"
            className="h-7 w-40 pl-7 text-xs"
          />
        </div>
      </div>

      <div className="overflow-hidden rounded border">
        <div className="bg-muted/30 grid grid-cols-[20px_minmax(0,2.5fr)_minmax(0,1fr)_minmax(0,1fr)_minmax(0,1fr)_minmax(0,1.4fr)] items-center gap-x-3 px-2 py-1.5 text-xs">
          <div />
          <SortHeader
            label="Group"
            active={sortKey === 'group'}
            dir={sortDir}
            onClick={() => handleSort('group')}
          />
          <SortHeader
            label="Peak"
            active={sortKey === 'peak'}
            dir={sortDir}
            onClick={() => handleSort('peak')}
            align="right"
          />
          <SortHeader
            label="Breaches"
            active={sortKey === 'breaches'}
            dir={sortDir}
            onClick={() => handleSort('breaches')}
            align="right"
          />
          <SortHeader
            label="Longest"
            active={sortKey === 'longest'}
            dir={sortDir}
            onClick={() => handleSort('longest')}
            align="right"
          />
          <SortHeader
            label="Last fire"
            active={sortKey === 'lastFire'}
            dir={sortDir}
            onClick={() => handleSort('lastFire')}
            align="right"
          />
        </div>

        <div ref={scrollRef} className="overflow-y-auto" style={{ maxHeight: TABLE_MAX_HEIGHT_PX }}>
          {sortedRows.length === 0 ? (
            <div className="text-muted-foreground px-2 py-3 text-center text-xs">
              No groups match your filter.
            </div>
          ) : (
            <div
              style={{
                height: virtualizer.getTotalSize(),
                position: 'relative',
              }}
            >
              {virtualizer.getVirtualItems().map((vi) => {
                const row = sortedRows[vi.index];
                const isSelected = selectedGroupKeys.has(row.key);
                const isHovered = hoveredGroupKey === row.key;
                // In subset-mode, non-selected rows fade slightly so
                // the eye reads "these few are what's on the chart."
                // In all-mode, every row is implicitly selected so
                // nothing fades.
                const isMutedBySelection = !isAllMode && !isSelected;
                return (
                  <div
                    key={row.key}
                    role="button"
                    tabIndex={0}
                    onClick={() => onSelect(row.key)}
                    onMouseEnter={() => onHover(row.key)}
                    onMouseLeave={() => onHover(null)}
                    onFocus={() => onHover(row.key)}
                    onBlur={() => onHover(null)}
                    onKeyDown={(e) => {
                      if (e.key === 'Enter' || e.key === ' ') {
                        e.preventDefault();
                        onSelect(row.key);
                      }
                    }}
                    style={{
                      position: 'absolute',
                      top: 0,
                      left: 0,
                      right: 0,
                      transform: `translateY(${vi.start}px)`,
                      height: ROW_HEIGHT_PX,
                    }}
                    className={[
                      'grid cursor-pointer grid-cols-[20px_minmax(0,2.5fr)_minmax(0,1fr)_minmax(0,1fr)_minmax(0,1fr)_minmax(0,1.4fr)] items-center gap-x-3 px-2 text-xs',
                      rowBgClass(isSelected && !isAllMode, isHovered),
                      isMutedBySelection ? 'opacity-50' : '',
                      'focus:bg-muted/50 focus:outline-none',
                    ].join(' ')}
                  >
                    {/* Color swatch matches the group's chart line
                        color (palette is index-based after the server's
                        breach-first sort). Static — clicking the dot
                        bubbles to the row's onClick which toggles
                        selection. */}
                    <span
                      aria-hidden
                      className="size-2.5 rounded-sm"
                      style={{ backgroundColor: row.color }}
                    />
                    <span className="text-foreground truncate" title={row.label}>
                      {row.label}
                    </span>
                    <span className="text-muted-foreground text-right tabular-nums">
                      {row.peak !== null ? formatIncidentValue(row.peak) : '—'}
                    </span>
                    <span className="text-foreground text-right tabular-nums">{row.breaches}</span>
                    <span className="text-muted-foreground text-right tabular-nums">
                      {row.longest > 0 ? formatDurationSeconds(row.longest) : '—'}
                    </span>
                    <span className="text-muted-foreground truncate text-right">
                      {row.lastFireMs ? formatShortDate(new Date(row.lastFireMs)) : '—'}
                    </span>
                  </div>
                );
              })}
            </div>
          )}
        </div>
      </div>
    </div>
  );
}

// ---------------------------------------------------------------------------
// Sortable column header
// ---------------------------------------------------------------------------

function SortHeader({
  label,
  active,
  dir,
  onClick,
  align = 'left',
}: {
  label: string;
  active: boolean;
  dir: SortDir;
  onClick: () => void;
  align?: 'left' | 'right';
}) {
  let icon;
  if (active) {
    icon = dir === 'asc' ? <ArrowUp className="size-3" /> : <ArrowDown className="size-3" />;
  } else {
    icon = <ChevronsUpDown className="size-3 opacity-40" />;
  }
  // ``flex w-full`` so the button fills its grid cell — without it
  // the button is content-sized and ``justify-end`` only aligns text
  // INSIDE the button (a no-op when there's no slack), leaving the
  // header label + arrow stuck at the LEFT of a right-aligned cell.
  // The data rows below use ``text-right`` on spans so their numbers
  // hug the right edge; the header has to do the same so the arrow
  // doesn't end up floating in the middle of the row, visually
  // crowding the next column's heading.
  return (
    <button
      type="button"
      onClick={onClick}
      className={[
        'text-muted-foreground hover:text-foreground flex w-full items-center gap-1',
        align === 'right' ? 'justify-end' : 'justify-start',
      ].join(' ')}
    >
      <span className="truncate">{label}</span>
      <span className="shrink-0">{icon}</span>
    </button>
  );
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/**
 * Pick the row background based on focus + hover state — extracted
 * out of the JSX so the className join doesn't carry a nested ternary
 * (lint rule ``no-nested-ternary``). Focus wins over hover; default
 * is a hover-only highlight.
 */
function rowBgClass(isFocused: boolean, isHovered: boolean): string {
  if (isFocused) {
    return 'bg-primary/10';
  }
  if (isHovered) {
    return 'bg-muted/60';
  }
  return 'hover:bg-muted/40';
}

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
  if (peak !== null) {
    return peak;
  }
  // No breached buckets — fall back to the maximum value seen so the
  // column still has something useful for non-breaching groups
  // (an "almost breached" row at 0.09 below a 0.10 threshold is
  // worth seeing).
  for (const b of buckets) {
    if (b.value !== null && b.value !== undefined) {
      if (peak === null || b.value > peak) {
        peak = b.value;
      }
    }
  }
  return peak;
}
