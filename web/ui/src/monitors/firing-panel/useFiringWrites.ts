import { useRef, useState } from 'react';
import type { MonitorFiring } from '../models';
import type { WriteErrors } from '../shared/monitor-writes';

type Target = Pick<MonitorFiring, 'monitorId' | 'id'>;
export type FiringRequest = { monitorId: string; firingId: string; data: { reason?: string } };
type FiringTransport = WriteErrors & {
  resolve: (request: FiringRequest) => Promise<unknown>;
  resend: (request: FiringRequest) => Promise<unknown>;
  refresh: (monitorId: string) => Promise<void>;
  queued?: boolean;
  signal?: AbortSignal;
};

type WriteResult = { ok: true; note?: string; warning?: string } | { ok: false; message: string };

export function undeliveredResolve(error: unknown, errors: WriteErrors): string | null {
  if (errors.errorStatus(error) !== 502) return null;
  const message = errors.errorMessage(error, '');
  return /^Firing \S+ was resolved, but /.test(message) ? message : null;
}

export type FiringWrites = ReturnType<typeof useFiringWrites>;

function useFiringAction(transport: FiringTransport, action: 'resolve' | 'resend') {
  const [pending, setPending] = useState(false);
  const busy = useRef(false);

  async function run({ monitorId, id }: Target, reason?: string): Promise<WriteResult | undefined> {
    const { signal } = transport;
    if (busy.current || signal?.aborted) return;
    busy.current = true;
    setPending(true);
    try {
      await transport[action]({
        monitorId,
        firingId: id,
        data: reason?.trim() ? { reason: reason.trim() } : {},
      });
      if (!signal?.aborted) return { ok: true };
    } catch (error) {
      if (signal?.aborted) return;
      if (action === 'resolve') {
        if (transport.errorStatus(error) === 409) {
          return { ok: true, note: 'It had already closed.' };
        }
        const warning = undeliveredResolve(error, transport);
        if (warning) return { ok: true, warning };
      }
      const fallback = action === 'resolve' ? 'Could not resolve it.' : 'Could not send it again.';
      return { ok: false, message: transport.errorMessage(error, fallback) };
    } finally {
      busy.current = false;
      setPending(false);
      if (!signal?.aborted) void transport.refresh(monitorId);
    }
  }

  return { run, pending };
}

export function useFiringWrites(transport: FiringTransport) {
  const resolve = useFiringAction(transport, 'resolve');
  const resend = useFiringAction(transport, 'resend');
  return {
    resolve: resolve.run,
    resend: (target: Target) => resend.run(target),
    resolving: resolve.pending,
    resending: resend.pending,
    queued: transport.queued,
  };
}
