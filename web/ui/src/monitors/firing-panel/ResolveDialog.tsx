import { useState } from 'react';
import { ConfirmDialog, type ConfirmFact } from '../../redesign/ConfirmDialog';
import { useMonitors } from '../source';
import { groupWords } from './firing-link';
import { allClearReceivers, sendWhere } from './firing-view';
import type { FiringWrites } from './useFiringWrites';

/** The most open firings the dialog reads to say what stays open. */
const OPEN_LIMIT = 200;

export function ResolveDialog({
  writes,
  onOpenChange,
  monitorId,
  monitorName,
  firing,
}: {
  writes: FiringWrites;
  onOpenChange: (open: boolean) => void;
  monitorId: string;
  monitorName: string;
  firing: { id: string; groupDimensions?: Record<string, unknown> | null };
}) {
  const [reason, setReason] = useState('');
  const [error, setError] = useState<string>();
  const { useFiring, useFiringsForResolve, toast } = useMonitors();
  const detail = useFiring(monitorId, firing.id, false);
  const stillOpen = useFiringsForResolve({
    monitor_id: monitorId,
    open_only: true,
    limit: OPEN_LIMIT,
  });

  const group = groupWords(firing.groupDimensions);
  let allClear = '…';
  if (detail.data) {
    const names = [
      ...new Set(
        allClearReceivers(detail.data.sends ?? []).map((send) => send.groupName ?? sendWhere(send))
      ),
    ];
    // Nobody left to hear it: nothing was sent, or everyone it reached was taken off the monitor.
    allClear = names.length > 0 ? names.join(', ') : 'Nobody';
  } else if (detail.isError) {
    allClear = 'Not known';
  }
  let still = '…';
  if (stillOpen.data) {
    const others = stillOpen.data.firings.filter((item) => item.id !== firing.id).length;
    if (stillOpen.data.hasMore) {
      still = `More than ${others.toLocaleString('en-US')} other open firings`;
    } else {
      still =
        others === 0 ? 'Nothing else' : `${others} other open firing${others === 1 ? '' : 's'}`;
    }
  } else if (stillOpen.isError) {
    still = 'Not known';
  }
  const facts: ConfirmFact[] = [
    { label: 'Closes', value: group ? `This firing (${group})` : 'This firing' },
    { label: 'All-clear to', value: allClear },
    { label: 'Still open', value: still },
  ];

  const close = (next: boolean) => {
    if (!next && writes.resolving) {
      return;
    }
    if (!next) {
      setError(undefined);
    }
    onOpenChange(next);
  };

  return (
    <ConfirmDialog
      open
      onOpenChange={close}
      title="Resolve this firing"
      subject={monitorName}
      facts={facts}
      reason={{ value: reason, onChange: setReason }}
      confirmLabel="Resolve"
      pending={writes.resolving}
      error={error}
      onConfirm={() => {
        if (writes.resolving) {
          return;
        }
        setError(undefined);
        void writes.resolve({ monitorId, id: firing.id }, reason).then((result) => {
          if (!result) return;
          if (result.ok) {
            toast.success(result.note ?? 'Resolved.');
            if (result.warning) {
              toast.error(`The all-clear did not send. ${result.warning}`);
            }
            setReason('');
            onOpenChange(false);
          } else {
            setError(result.message);
          }
        });
      }}
    />
  );
}
