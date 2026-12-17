import { useState } from 'react';
import { durationSeconds, epochMicros } from '../../charts/telemetry-chart-time';
import { createInstantStore } from '../../charts/time-overlay/hover-instant';
import type { TimeRange } from '../dashboard-v1';
import { useDashboardMarks } from './useDashboardMarks';
import type { DashboardInteraction, MarkKinds } from './DashboardInteractionContext';
import type { DashboardActionRequest } from '../actions/dashboard-actions';
import type { TableSort } from '../dashboard-table-sort';
import { withoutKey } from '../../telemetry/explore-metrics';

/** Whether two windows are the same: the same relative length, or the same two instants. */
export function sameTime(a: TimeRange, b: TimeRange) {
  if (a.range !== undefined || b.range !== undefined) {
    return (
      a.range !== undefined &&
      b.range !== undefined &&
      durationSeconds(a.range) === durationSeconds(b.range)
    );
  }
  return epochMicros(a.from) === epochMicros(b.from) && epochMicros(a.to) === epochMicros(b.to);
}

/** An instant as the link writes it: UTC, to the second. */
export function utcSecond(at: number) {
  return new Date(at).toISOString().replace('.000Z', 'Z');
}

/**
 * Everything the panels of one open dashboard share for its interactions, as
 * `DashboardInteractionContext` gives it: one hover line, drag to zoom (through `setTime`, so it
 * is the link's window, Back and Copy link included, and reads through the same queue as a picked
 * range) with a way back, each panel's isolated series and sort, and one read of the page's marks.
 */
export function useViewerInteractions({
  time,
  setTime,
  read,
  openId,
  generation,
  tick,
  offered,
}: {
  time: TimeRange;
  setTime: (time: TimeRange) => void;
  read: DashboardActionRequest;
  openId: string;
  generation: number;
  tick: number;
  /** The marks the workspace can read. */
  offered: MarkKinds;
}): DashboardInteraction {
  const [hover] = useState(createInstantStore);
  const [isolated, setIsolated] = useState<Record<string, string>>({});
  const [sorts, setSorts] = useState<Record<string, TableSort>>({});
  // Each zoom: the window it left and the one it showed. The way back is offered while the page
  // shows a window a zoom made, so Back in the browser and the way back agree.
  const [zooms, setZooms] = useState<Array<{ from: TimeRange; to: TimeRange }>>([]);
  const [kinds, setKinds] = useState<MarkKinds>({ deploys: true, firings: true });
  const marks = useDashboardMarks({
    read,
    openId,
    time,
    generation,
    tick,
    kinds: { deploys: kinds.deploys && offered.deploys, firings: kinds.firings && offered.firings },
  });
  const at = zooms.map(({ to }) => sameTime(to, time)).lastIndexOf(true);
  const back = at >= 0 ? zooms[at] : null;
  return {
    time,
    setTime,
    hover,
    zoom: ({ from, to }) => {
      const next = { from: utcSecond(from), to: utcSecond(to) };
      setZooms([...zooms.slice(0, at + 1), { from: time, to: next }]);
      setTime(next);
    },
    zoomBack: back
      ? {
          time: back.from,
          go: () => {
            setZooms(zooms.slice(0, at));
            setTime(back.from);
          },
        }
      : null,
    isolated,
    isolate: (panel, series) =>
      setIsolated((prior) =>
        series === null ? withoutKey(prior, panel) : { ...prior, [panel]: series }
      ),
    sorts,
    sort: (panel, sort) => setSorts((prior) => ({ ...prior, [panel]: sort })),
    marks: { ...marks, offered, kinds, setKinds },
  };
}
