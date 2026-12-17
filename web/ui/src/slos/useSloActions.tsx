import { useRef, useState } from 'react';
import { useQueryClient } from '@tanstack/react-query';
import { toast } from 'sonner';
import { alertMonitors, silencedAlertMonitors } from './slo-view';
import { getGetSloQueryKey } from './routes';
import { ConfirmDialog } from '../redesign/ConfirmDialog';
import { useSlos } from './source';
import { isNotFound, refusalText, useRefreshSlos } from './slo-data';
import type { SilenceChoice } from '../monitors/shared/silence';
import type { Slo } from '../dashboards/models';

type Ask = { kind: 'off' | 'delete'; slo: Slo };

function failure(error: unknown, fallback: string) {
  return refusalText(error) ?? fallback;
}

/**
 * What an SLO's menu does: silence or end the silence of both its burn alerts (every
 * member may), turn it off or on, and delete it (Configure). Turning off and deleting ask first.
 * One write at a time: while turning on, off or deleting runs, the others wait. A write that fails
 * says why and can be tried again; the SLO and monitor reads refresh either way. A delete that
 * finds the SLO gone counts as done, and the SLO's own read is dropped, so its page opened again
 * reads it afresh and says it is not there.
 */
export function useSloActions({ onDeleted }: { onDeleted?: (slo: Slo) => void } = {}) {
  const queryClient = useQueryClient();
  const { read, useSilence } = useSlos();
  const silences = useSilence();
  const refresh = useRefreshSlos();
  const [ask, setAsk] = useState<Ask | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [pending, setPending] = useState(false);
  const sending = useRef(false);

  async function silence(slo: Slo, choice: SilenceChoice) {
    if (!silences) return;
    await silences.silence(alertMonitors(slo), choice);
    await refresh(slo.id);
  }

  /** Ends the silence of each alert silenced now, which may be one of the two. */
  async function endSilence(slo: Slo) {
    if (!silences) return;
    await silences.endSilence(silencedAlertMonitors(slo));
    await refresh(slo.id);
  }

  async function setEnabled(slo: Slo, enabled: boolean): Promise<boolean> {
    try {
      await read(undefined, (request, api) => api.updateSlo(slo.id, { enabled }, request));
      toast.success(`${enabled ? 'Turned on' : 'Turned off'} ${slo.name}`);
      return true;
    } catch (cause) {
      const text = failure(cause, `Could not turn ${enabled ? 'on' : 'off'} ${slo.name}.`);
      if (enabled) {
        toast.error(text);
      } else {
        setError(text);
      }
      return false;
    } finally {
      await refresh(
        slo.id,
        alertMonitors(slo).map((monitor) => monitor.id)
      );
    }
  }

  async function remove(slo: Slo): Promise<boolean> {
    try {
      await read(undefined, (request, api) => api.deleteSlo(slo.id, request));
    } catch (cause) {
      if (!isNotFound(cause)) {
        setError(failure(cause, `Could not delete ${slo.name}.`));
        await refresh(slo.id);
        return false;
      }
    }
    toast.success(`Deleted ${slo.name}`);
    await refresh(
      undefined,
      alertMonitors(slo).map((monitor) => monitor.id)
    );
    return true;
  }

  /** The deleted SLO's own read, dropped: kept, it would show the SLO again on Back. */
  function forget(slo: Slo) {
    void queryClient.cancelQueries({ queryKey: getGetSloQueryKey(slo.id) });
    queryClient.removeQueries({ queryKey: getGetSloQueryKey(slo.id) });
  }

  /** Turns the SLO on: no dialog, but one write at a time, as turning off and deleting. */
  async function turnOn(slo: Slo) {
    if (sending.current) {
      return;
    }
    sending.current = true;
    setPending(true);
    try {
      await setEnabled(slo, true);
    } finally {
      sending.current = false;
      setPending(false);
    }
  }

  async function confirm() {
    if (!ask || sending.current) {
      return;
    }
    sending.current = true;
    setPending(true);
    setError(null);
    try {
      const done = ask.kind === 'off' ? await setEnabled(ask.slo, false) : await remove(ask.slo);
      if (done) {
        const { slo, kind } = ask;
        setAsk(null);
        if (kind === 'delete') {
          onDeleted?.(slo);
          forget(slo);
        }
      }
    } finally {
      sending.current = false;
      setPending(false);
    }
  }

  const dialog = (
    <ConfirmDialog
      open={ask !== null}
      onOpenChange={(open) => {
        if (!open && !sending.current) {
          setAsk(null);
          setError(null);
        }
      }}
      title={ask?.kind === 'delete' ? 'Delete SLO?' : 'Turn off SLO?'}
      subject={ask?.slo.name}
      facts={
        ask?.kind === 'delete'
          ? [
              { label: 'Burn alerts', value: 'Both are deleted with it' },
              { label: 'Firings', value: 'Kept 180 days' },
            ]
          : [
              { label: 'Burn alerts', value: 'Both stop checking' },
              { label: 'Open firings', value: 'Close, with an all-clear' },
            ]
      }
      confirmLabel={ask?.kind === 'delete' ? 'Delete' : 'Turn off'}
      destructive={ask?.kind === 'delete'}
      pending={pending}
      error={error}
      onConfirm={() => void confirm()}
    />
  );

  return {
    silence: (slo: Slo, choice: SilenceChoice) => void silence(slo, choice),
    endSilence: (slo: Slo) => void endSilence(slo),
    turnOn: (slo: Slo) => void turnOn(slo),
    askTurnOff: (slo: Slo) => {
      if (!sending.current) {
        setError(null);
        setAsk({ kind: 'off', slo });
      }
    },
    askDelete: (slo: Slo) => {
      if (!sending.current) {
        setError(null);
        setAsk({ kind: 'delete', slo });
      }
    },
    canSilence: silences !== null,
    pending: pending || Boolean(silences?.pending),
    dialog,
  };
}

export type SloActions = ReturnType<typeof useSloActions>;
