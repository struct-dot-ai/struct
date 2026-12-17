import { useRef, useState } from 'react';
import type { ListMonitorFiringsParams, MonitorFiringPage } from '../models';
import type { MonitorChanges, MonitorSilence, MonitorSource, MonitorTarget } from '../source';
import { silenceNote, silenceUntil } from './silence';

export type WriteErrors = {
  errorStatus: MonitorSource['errorStatus'];
  errorMessage: (error: unknown, fallback: string) => string;
};

type MonitorTransport = WriteErrors & {
  toast: MonitorSource['toast'];
  refresh: (ids: readonly string[]) => Promise<void>;
  signal?: AbortSignal;
};

type BulkOutcome<T extends MonitorTarget> = {
  done: T[];
  failed: Array<{ item: T; message: string }>;
  /** Changed (and so also in `done`), but the all-clear the change sends did not go out. */
  undelivered: Array<{ item: T; message: string }>;
};

type OutcomeWords = { done: (what: string) => string; failed: string };

/**
 * The server's 502 for a turn-off or delete that went through when only its all-clear failed to
 * send: "Monitor deleted: 1 resolution notification(s) failed to send (…)".
 * Its message, or null for any other error, which means the change did not happen.
 */
export function undeliveredAllClear(error: unknown, errors: WriteErrors): string | null {
  if (errors.errorStatus(error) !== 502) {
    return null;
  }
  const message = errors.errorMessage(error, '');
  return /^Monitor (deleted|disabled): .*failed to send/s.test(message) ? message : null;
}

/** Sends one request per monitor, all at once, and sorts out which worked. */
export async function sendForEach<T extends MonitorTarget>(
  items: readonly T[],
  send: (item: T) => Promise<unknown>,
  errors: WriteErrors
): Promise<BulkOutcome<T>> {
  const results = await Promise.allSettled(items.map(async (item) => send(item)));
  const outcome: BulkOutcome<T> = { done: [], failed: [], undelivered: [] };
  results.forEach((result, index) => {
    const item = items[index];
    const undelivered =
      result.status === 'rejected' ? undeliveredAllClear(result.reason, errors) : null;
    if (result.status === 'fulfilled') {
      outcome.done.push(item);
    } else if (undelivered) {
      outcome.done.push(item);
      outcome.undelivered.push({ item, message: undelivered });
    } else {
      outcome.failed.push({ item, message: errors.errorMessage(result.reason, 'Request failed') });
    }
  });
  return outcome;
}

/** "Checkout p95", or "3 monitors". */
function monitorsWord(items: readonly MonitorTarget[]): string {
  return items.length === 1 ? items[0].name : `${items.length} monitors`;
}

/**
 * One toast for what worked ("Turned off 3 monitors"), one for an all-clear that did not send, with
 * the server's words on how to send it again, and one for what did not work, with the first reason
 * the server gave ("Could not turn off Checkout p95: …").
 */
function reportOutcome<T extends MonitorTarget>(
  outcome: BulkOutcome<T>,
  words: OutcomeWords,
  toast: MonitorSource['toast']
) {
  if (outcome.done.length > 0) {
    toast.success(words.done(monitorsWord(outcome.done)));
  }
  if (outcome.undelivered.length > 0) {
    const what = monitorsWord(outcome.undelivered.map(({ item }) => item));
    toast.error(`The all-clear for ${what} did not send. ${outcome.undelivered[0].message}`);
  }
  if (outcome.failed.length > 0) {
    const what = monitorsWord(outcome.failed.map(({ item }) => item));
    toast.error(`${words.failed} ${what}: ${outcome.failed[0].message}`);
  }
}

function useBulkMonitorChange(transport: MonitorTransport) {
  const [pending, setPending] = useState(false);
  const busy = useRef(false);

  async function run(
    monitors: readonly MonitorTarget[],
    send: (item: MonitorTarget) => Promise<unknown>,
    words: OutcomeWords
  ) {
    const { signal } = transport;
    if (busy.current || signal?.aborted) return [];
    busy.current = true;
    setPending(true);
    try {
      const outcome = await sendForEach(monitors, send, transport);
      if (signal?.aborted) return [];
      reportOutcome(outcome, words, transport.toast);
      await transport.refresh(monitors.map((monitor) => monitor.id));
      return signal?.aborted ? [] : outcome.done;
    } finally {
      busy.current = false;
      setPending(false);
    }
  }
  return { run, pending };
}

export function useMonitorChanges(
  transport: MonitorTransport & {
    update: (id: string, data: { enabled: boolean }) => Promise<unknown>;
    remove: (id: string) => Promise<unknown>;
    listFirings: (params: ListMonitorFiringsParams) => Promise<MonitorFiringPage>;
  }
): MonitorChanges {
  const { run, pending } = useBulkMonitorChange(transport);
  return {
    pending,
    async turnOff(monitors) {
      const done = await run(monitors, ({ id }) => transport.update(id, { enabled: false }), {
        done: (what) => `Turned off ${what}`,
        failed: 'Could not turn off',
      });
      if (transport.signal?.aborted) return [];
      const reads = await Promise.allSettled(
        done.map(({ id }) => transport.listFirings({ monitor_id: id, open_only: true, limit: 1 }))
      );
      if (transport.signal?.aborted) return [];
      const left = done.filter((_, index) => {
        const read = reads[index];
        return read.status === 'fulfilled' && read.value.firings.length > 0;
      });
      if (left.length > 0) {
        const one = left.length === 1;
        transport.toast.error(
          `${monitorsWord(left)} ${one ? 'is' : 'are'} off, but ${one ? 'its' : 'their'} open firings did not close. Resolve them on ${one ? 'its' : 'each one’s'} page.`
        );
      }
      return done;
    },
    turnOn: (monitors) =>
      run(monitors, ({ id }) => transport.update(id, { enabled: true }), {
        done: (what) => `Turned on ${what}`,
        failed: 'Could not turn on',
      }),
    remove: (monitors) =>
      run(
        monitors,
        async ({ id }) => {
          try {
            await transport.remove(id);
          } catch (error) {
            if (transport.errorStatus(error) !== 404) throw error;
          }
        },
        { done: (what) => `Deleted ${what}`, failed: 'Could not delete' }
      ),
  };
}

export function useMonitorSilence(
  transport: MonitorTransport & {
    silence: (
      id: string,
      data: { silencedUntil: string; reason: string | null }
    ) => Promise<unknown>;
    endSilence: (id: string) => Promise<unknown>;
  }
): MonitorSilence {
  const { run, pending } = useBulkMonitorChange(transport);
  return {
    pending,
    silence(monitors, choice, reason) {
      const until = silenceUntil(choice);
      return run(
        monitors,
        ({ id }) =>
          transport.silence(id, {
            silencedUntil: until.toISOString(),
            reason: reason?.trim() || null,
          }),
        { done: (what) => `Silenced ${what} ${silenceNote(until)}`, failed: 'Could not silence' }
      );
    },
    endSilence: (monitors) =>
      run(monitors, ({ id }) => transport.endSilence(id), {
        done: (what) => `Ended the silence on ${what}`,
        failed: 'Could not end the silence on',
      }),
  };
}
