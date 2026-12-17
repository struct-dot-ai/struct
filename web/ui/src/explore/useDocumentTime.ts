import { useState } from 'react';
import { durationSeconds } from '../charts/telemetry-chart-time';
import { DAY } from '../redesign/timeWords';
import {
  earlierWindow,
  laterWindow,
  nowWindow,
  stateForWindow,
  zoomedOutWindow,
  type TimeRangeControl,
  type TimeRangeState,
} from '../redesign/useTimeRange';
import type { ExploreRange } from '../telemetry/explore-document';
import { documentRange, withRange } from './explore-tabs';
import type { ExploreDraft } from './useExploreDraft';

/** A link's relative range in Struct QL's units: weeks are written as days. */
function toExploreRange(state: TimeRangeState): ExploreRange {
  if ('range' in state) {
    const weeks = /^(\d+)w$/.exec(state.range);
    return { last: weeks ? `${Number(weeks[1]) * 7}d` : state.range };
  }
  return { start: state.from, end: state.to };
}

function sameRange(a: unknown, b: ExploreRange) {
  return JSON.stringify(a) === JSON.stringify(b);
}

/**
 * The time bar's control over a tab's draft: it shows the draft's range and a new
 * range is a pick, so it runs at once. A relative range reads at the shown run's evaluation time
 * while the run used that range, so the bar and the rows agree; otherwise it reads at now. A
 * draft whose range doesn't read has no time bar: its field says why (`rangeProblem`).
 */
export function useDocumentTime(draft: ExploreDraft): TimeRangeControl | null {
  const [now, setNow] = useState(() => Date.now());
  const range = documentRange(draft.document);
  if (!range || !draft.document) {
    return null;
  }
  const document = draft.document;
  const ran = draft.current?.window && sameRange(draft.current.document.range, range);
  let window: { from: number; to: number };
  if (ran && draft.current?.window) {
    window = {
      from: Date.parse(draft.current.window.start),
      to: Date.parse(draft.current.window.end),
    };
  } else if ('last' in range) {
    const seconds = durationSeconds(range.last);
    window = { from: now - (Number.isFinite(seconds) ? seconds * 1000 : DAY), to: now };
  } else {
    window = { from: Date.parse(range.start), to: Date.parse(range.end) };
  }
  const state: TimeRangeState =
    'last' in range ? { range: range.last } : { from: range.start, to: range.end };
  const set = (next: TimeRangeState) => {
    setNow(Date.now());
    draft.pick(withRange(document, toExploreRange(next)));
  };
  return {
    state,
    window,
    now: ran && draft.current?.evalTime ? Date.parse(draft.current.evalTime) : now,
    relative: 'last' in range,
    set,
    // A window the bar read at its own `now` (a run's evaluation time) keeps reading as relative.
    setWindow: (next, at) => set(stateForWindow(next, at ?? Date.now())),
    earlier: () => set(earlierWindow(window, Date.now())),
    later: () => set(laterWindow(window, Date.now())),
    zoomOut: () => set(zoomedOutWindow(window, Date.now())),
    toNow: () => set(nowWindow(window)),
    refresh: () => setNow(Date.now()),
  };
}
