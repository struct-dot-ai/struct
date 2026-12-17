import { createContext, useContext } from 'react';
import { createInstantStore, type InstantStore } from '../../charts/time-overlay/hover-instant';
import type { TimeMark } from '../../charts/time-overlay/time-marks';
import type { TimeSpan } from '../../charts/time-overlay/useTimeBrush';
import type { TimeRange } from '../dashboard-v1';
import type { TableSort } from '../dashboard-table-sort';

/** Deploys and firings, each on or off: which marks the page offers, or draws. */
export type MarkKinds = { deploys: boolean; firings: boolean };

/**
 * What the panels of one open dashboard share: the window and a way to change it, the
 * hover line every time chart draws, drag to zoom and the way back, each panel's isolated series
 * and table sort, and the deploys and firings marked on every time chart. All of it is view state:
 * nothing here is written to the dashboard's document.
 */
export type DashboardInteraction = {
  /** The window the dashboard shows. */
  time: TimeRange | undefined;
  /** Shows another window on every panel, as picking one does. */
  setTime: (time: TimeRange) => void;
  /** The instant under the pointer on any time chart. */
  hover: InstantStore;
  /** Drag to zoom: shows the dragged window on every panel, through {@link setTime}. */
  zoom: (span: TimeSpan) => void;
  /** After a zoom: the window it left, and the way back to it. */
  zoomBack: { time: TimeRange; go: () => void } | null;
  /** The series each panel shows alone, by the panel's layout key. */
  isolated: Readonly<Record<string, string>>;
  isolate: (panel: string, series: string | null) => void;
  /** Each table panel's sort, by the panel's layout key. */
  sorts: Readonly<Record<string, TableSort>>;
  sort: (panel: string, sort: TableSort) => void;
  marks: {
    /** The deploys and firings to draw, read once for the page and its window. */
    shown: readonly TimeMark[];
    /** The kinds the workspace can read: deploys, and firings with Observability. */
    offered: MarkKinds;
    /** The kinds switched on (only an offered one is read). */
    kinds: MarkKinds;
    setKinds: (kinds: MarkKinds) => void;
    /** Whether the window holds more than were read. */
    more: MarkKinds;
  };
};

const nothing: DashboardInteraction = {
  time: undefined,
  setTime: () => undefined,
  hover: createInstantStore(),
  zoom: () => undefined,
  zoomBack: null,
  isolated: {},
  isolate: () => undefined,
  sorts: {},
  sort: () => undefined,
  marks: {
    shown: [],
    offered: { deploys: false, firings: false },
    kinds: { deploys: false, firings: false },
    setKinds: () => undefined,
    more: { deploys: false, firings: false },
  },
};

export const DashboardInteractionContext = createContext<DashboardInteraction>(nothing);

export function useDashboardInteraction() {
  return useContext(DashboardInteractionContext);
}

/** The layout key of the panel being drawn (a repeat copy's own), for its view state. */
export const PanelViewKeyContext = createContext('');

export function usePanelViewKey() {
  return useContext(PanelViewKeyContext);
}
