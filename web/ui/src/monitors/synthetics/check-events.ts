import { useEffect, useRef } from 'react';
import { useSynthetics } from './source';

/**
 * Events about synthetic checks, for an app that counts them (the source's `track`). Each says
 * how a read, a change or a run ended, so the ones that did not end as asked can be counted.
 */
/** How a read of the Synthetics tab ended: `no_runs` is a runs read with no run of any check. */
export type TabLoadOutcome = 'complete' | 'no_runs' | 'unavailable';

export type CheckEvent =
  | {
      name: 'synthetics.tab_load_outcome';
      properties: { section: 'checks' | 'runs'; outcome: TabLoadOutcome };
    }
  | {
      name: 'synthetics.check_change_outcome';
      properties: {
        action: 'create' | 'update' | 'turn_on' | 'turn_off' | 'delete';
        outcome: 'done' | 'gone' | 'refused' | 'failed';
        /** The HTTP status of a change that did not end as asked. */
        status?: string;
      };
    }
  | {
      name: 'synthetics.check_run_outcome';
      properties: { kind: 'test' | 'stored' | 'run_now'; outcome: 'passed' | 'failed' | 'error' };
    };

/** Hands an event to the app's `track`, when it has one. Counting never breaks the page. */
export function trackCheckEvent(
  track: ((event: CheckEvent) => void) | undefined,
  event: CheckEvent
): void {
  try {
    track?.(event);
  } catch {
    // Counting never breaks the page.
  }
}

/** How a change that threw ended: refused (4xx), or failed (anything else). */
export function failedOutcome(status: number | undefined): {
  outcome: 'refused' | 'failed';
  status: string;
} {
  return {
    outcome: status !== undefined && status >= 400 && status < 500 ? 'refused' : 'failed',
    status: status === undefined ? 'none' : String(status),
  };
}

/** One `synthetics.tab_load_outcome` a visit for a read, once it first ends (`undefined` until). */
export function useReportTabLoad(section: 'checks' | 'runs', outcome: TabLoadOutcome | undefined) {
  const { track } = useSynthetics();
  const reported = useRef(false);
  useEffect(() => {
    if (reported.current || outcome === undefined) {
      return;
    }
    reported.current = true;
    trackCheckEvent(track, {
      name: 'synthetics.tab_load_outcome',
      properties: { section, outcome },
    });
  }, [track, section, outcome]);
}
