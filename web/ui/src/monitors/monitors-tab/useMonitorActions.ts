import { useMonitors, type MonitorTarget } from '../source';
import type { Monitor, MonitorFiringListItem } from '../models';
import { useRef, useState } from 'react';
import { monitorLink } from '../shared/monitor-facts';

/** A change that waits for the person to confirm it in a dialog. */
export type MonitorAsk = {
  kind: 'delete' | 'turn-off';
  monitors: Monitor[];
  /**
   * The open firings it would close, as read when it asked (`known` is false when they were not
   * all read): the dialog keeps saying this while the change runs and the list is read again.
   */
  firings: { count: number; known: boolean };
};

type Changed = MonitorTarget;

export function useMonitorActions(
  openByMonitor: ReadonlyMap<string, MonitorFiringListItem[]>,
  /** Whether every open firing was read; when not, Turn off asks first. */
  firingsKnown: boolean
) {
  const { useSilence, useChanges, toast } = useMonitors();
  const silencing = useSilence();
  const changes = useChanges();
  const [ask, setAsk] = useState<MonitorAsk | null>(null);
  const [askError, setAskError] = useState<string>();
  // The open ask's promise: it resolves, when the dialog closes, with the monitors it changed.
  const settleAsk = useRef<((done: Changed[]) => void) | null>(null);
  const changedByAsk = useRef<Changed[]>([]);

  const openFirings = (monitors: readonly Monitor[]) =>
    monitors.flatMap((monitor) => openByMonitor.get(monitor.id) ?? []);

  const finishAsk = () => {
    setAsk(null);
    settleAsk.current?.(changedByAsk.current);
    settleAsk.current = null;
    changedByAsk.current = [];
  };

  const asking = (kind: MonitorAsk['kind'], monitors: Monitor[]): MonitorAsk => ({
    kind,
    monitors,
    firings: { count: openFirings(monitors).length, known: firingsKnown },
  });

  const askFor = (kind: MonitorAsk['kind'], monitors: Monitor[]) => {
    settleAsk.current?.(changedByAsk.current);
    changedByAsk.current = [];
    setAskError(undefined);
    setAsk(asking(kind, monitors));
    return new Promise<Changed[]>((resolve) => {
      settleAsk.current = resolve;
    });
  };

  return {
    pending: Boolean(silencing?.pending || changes?.pending),
    silencing,
    changes: changes && {
      turnOn: changes.turnOn,
      turnOff: (monitors: Monitor[]): Promise<Changed[]> =>
        !firingsKnown || openFirings(monitors).length > 0
          ? askFor('turn-off', monitors)
          : changes.turnOff(monitors),
      remove: changes.remove ? (monitors: Monitor[]) => askFor('delete', monitors) : undefined,
    },
    copyLink: async (monitor: Monitor) => {
      try {
        await navigator.clipboard.writeText(monitorLink(monitor.id));
        toast.success('Link copied.');
      } catch {
        toast.error('Could not copy the link.');
      }
    },
    openFirings,
    firingsKnown,
    ask,
    askError,
    closeAsk: finishAsk,
    /** Runs the change asked about; keeps the dialog open on the monitors that failed. */
    confirm: async () => {
      if (!ask || !changes) {
        return;
      }
      const change = ask.kind === 'delete' ? changes.remove : changes.turnOff;
      if (!change) return;
      const done = await change(ask.monitors);
      changedByAsk.current.push(...done);
      const left = ask.monitors.filter((monitor) => !done.some(({ id }) => id === monitor.id));
      if (left.length === 0) {
        finishAsk();
        return;
      }
      setAsk(asking(ask.kind, left));
      setAskError(
        `Could not ${ask.kind === 'delete' ? 'delete' : 'turn off'} ${left.length === 1 ? left[0].name : `${left.length} monitors`}. Try again, or cancel.`
      );
    },
  };
}

export type MonitorActions = ReturnType<typeof useMonitorActions>;
