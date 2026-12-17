import { useCallback, useRef, useState } from 'react';
import { failedOutcome, trackCheckEvent } from './check-events';
import { failureMessage, useSynthetics } from './source';
import type { SyntheticMonitor, SyntheticMonitorRunResult } from './models';

/** What Run now left under a row: still running, its result, or why it could not run. */
export type RanNow =
  | { status: 'running' }
  | { status: 'done'; at: number; result: SyntheticMonitorRunResult }
  | { status: 'error'; at: number; message: string };

/** A change that waits in a dialog: turning a check off, or deleting it. */
export type CheckAsk = { kind: 'turn-off' | 'delete'; check: SyntheticMonitor };

/**
 * Refreshes the checks, each check's own read, the monitor list (a check's alert rule follows it),
 * the firings (turning off or deleting closes its rule's open firing), and the read of each alert
 * rule named: the rule's own page then shows what the change did to it (its severity, off, or
 * gone), even when the change failed after part of it was made.
 */
export function useRefreshChecks() {
  const { refresh } = useSynthetics();
  return useCallback(
    (ruleIds: ReadonlyArray<string | null | undefined> = []) =>
      refresh(ruleIds.filter((id): id is string => Boolean(id))),
    [refresh]
  );
}

/**
 * What the Synthetics tab's menus do. Run now stores nothing and leaves a line
 * under its row. Turn off and Delete ask first; every change refreshes the lists, whether it
 * worked or not, and a delete that finds the check gone counts as done.
 */
export function useCheckActions() {
  const { run, update, remove, failure, track, toast } = useSynthetics();
  const refresh = useRefreshChecks();
  const [ranNow, setRanNow] = useState<Record<string, RanNow>>({});
  const running = useRef(new Set<string>());
  const [ask, setAsk] = useState<CheckAsk | null>(null);
  const [askError, setAskError] = useState<string>();
  const [pending, setPending] = useState(false);
  const busy = useRef(false);

  const runNow = async (check: SyntheticMonitor) => {
    if (running.current.has(check.id)) {
      return;
    }
    running.current.add(check.id);
    setRanNow((current) => ({ ...current, [check.id]: { status: 'running' } }));
    try {
      const data = await run(check.id);
      setRanNow((current) => ({
        ...current,
        [check.id]: { status: 'done', at: Date.now(), result: data },
      }));
      trackCheckEvent(track, {
        name: 'synthetics.check_run_outcome',
        properties: { kind: 'run_now', outcome: data.passed ? 'passed' : 'failed' },
      });
    } catch (error) {
      trackCheckEvent(track, {
        name: 'synthetics.check_run_outcome',
        properties: { kind: 'run_now', outcome: 'error' },
      });
      const failed = failure(error);
      const gone = failed.status === 404;
      setRanNow((current) => ({
        ...current,
        [check.id]: {
          status: 'error',
          at: Date.now(),
          message: gone
            ? 'This check is not there any more.'
            : failureMessage(failed, 'Struct could not run it.'),
        },
      }));
      if (gone) {
        void refresh([check.alertMonitorId]);
      }
    } finally {
      running.current.delete(check.id);
    }
  };

  const turnOn = async (check: SyntheticMonitor) => {
    if (busy.current) {
      return;
    }
    busy.current = true;
    setPending(true);
    try {
      await update(check.id, { enabled: true });
      toast.success(`Turned on ${check.name}.`);
      trackCheckEvent(track, {
        name: 'synthetics.check_change_outcome',
        properties: { action: 'turn_on', outcome: 'done' },
      });
    } catch (error) {
      trackCheckEvent(track, {
        name: 'synthetics.check_change_outcome',
        properties: { action: 'turn_on', ...failedOutcome(failure(error).status) },
      });
      toast.error(
        `Could not turn on ${check.name}: ${failureMessage(failure(error), 'try again')}`
      );
    } finally {
      busy.current = false;
      setPending(false);
      await refresh([check.alertMonitorId]);
    }
  };

  const askFor = (next: CheckAsk) => {
    setAskError(undefined);
    setAsk(next);
  };

  const confirm = async () => {
    if (!ask || busy.current) {
      return;
    }
    busy.current = true;
    setPending(true);
    setAskError(undefined);
    const { kind, check } = ask;
    const action = kind === 'delete' ? 'delete' : 'turn_off';
    try {
      if (kind === 'delete') {
        await remove(check.id);
        toast.success(`Deleted ${check.name}.`);
      } else {
        await update(check.id, { enabled: false });
        toast.success(`Turned off ${check.name}.`);
      }
      trackCheckEvent(track, {
        name: 'synthetics.check_change_outcome',
        properties: { action, outcome: 'done' },
      });
      setAsk(null);
    } catch (error) {
      const failed = failure(error);
      const gone = failed.status === 404;
      trackCheckEvent(track, {
        name: 'synthetics.check_change_outcome',
        properties: gone
          ? { action, outcome: 'gone' }
          : { action, ...failedOutcome(failed.status) },
      });
      if (kind === 'delete' && gone) {
        toast.success(`Deleted ${check.name}.`);
        setAsk(null);
      } else if (gone) {
        setAskError('This check is not there any more.');
      } else {
        const what = kind === 'delete' ? 'delete' : 'turn off';
        const why = failureMessage(failed, 'the request failed').replace(/\.+$/, '');
        setAskError(`Could not ${what} ${check.name}: ${why}. Try again, or cancel.`);
      }
    } finally {
      busy.current = false;
      setPending(false);
      await refresh([check.alertMonitorId]);
    }
  };

  return {
    ranNow,
    runNow,
    turnOn,
    turnOff: (check: SyntheticMonitor) => askFor({ kind: 'turn-off', check }),
    remove: (check: SyntheticMonitor) => askFor({ kind: 'delete', check }),
    ask,
    askError,
    pending,
    closeAsk: () => {
      if (!busy.current) {
        setAsk(null);
      }
    },
    confirm,
  };
}

export type CheckActions = ReturnType<typeof useCheckActions>;
