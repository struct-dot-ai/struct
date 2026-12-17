import { useMemo, useRef, useState } from 'react';
import { focusRing, outlinedButton } from '../../redesign/classes';
import { ConfirmDialog, type ConfirmFact } from '../../redesign/ConfirmDialog';
import { cn } from '../../cn';
import { isFiringNow } from '../firings/firings-view';
import { openFiringsByMonitor } from '../shared/open-firings';
import { usedByText } from './group-view';
import type { MonitorSource, MonitorTarget } from '../source';
import type { NotificationGroup, GroupRead } from './models';

function firingWords(count: number, complete: boolean): string {
  if (!complete) {
    return count ? `At least ${count} of them` : 'Not known';
  }
  return count ? `${count} of them` : 'None of them';
}

/**
 * How many of the group's monitors are firing now: alerts only, not the pending rows and
 * diagnostic rows the shared open read also holds. Its own component, so the open firings are read
 * only while the dialog is open on a group in use.
 */
function FiringNow({
  monitorIds,
  useOpenFirings,
}: {
  monitorIds: readonly string[];
  useOpenFirings: MonitorSource['useOpenFirings'];
}) {
  const openFirings = useOpenFirings();
  if (openFirings.isPending) {
    return <span className="text-ink-mid">Counting</span>;
  }
  if (openFirings.isError || !openFirings.data) {
    return <span className="text-ink-mid">Not known</span>;
  }
  const byMonitor = openFiringsByMonitor(openFirings.data.firings.filter(isFiringNow));
  const count = monitorIds.filter((id) => byMonitor.has(id)).length;
  // Past 2,000 open firings a monitor missing from the list may still be firing.
  return <>{firingWords(count, openFirings.data.complete)}</>;
}

export type DeleteGroupDialogProps = {
  group: NotificationGroup;
  groups: readonly NotificationGroup[];
  open: boolean;
  onOpenChange: (open: boolean) => void;
  onDeleted: () => void;
  /** Refresh the lists the write touched, and the named monitors' own reads, whether it worked or not. */
  onChanged: (monitorIds: readonly string[]) => Promise<unknown>;
};

type DialogProps = DeleteGroupDialogProps & {
  usage: GroupRead<MonitorTarget[]>;
  pending: boolean;
  remove: (id: string) => Promise<unknown>;
  move: (
    id: string,
    data: { toGroupIds: string[] }
  ) => Promise<{ movedMonitors?: MonitorTarget[] }>;
  useOpenFirings: MonitorSource['useOpenFirings'];
  success: (message: string) => void;
  status: (error: unknown) => number | undefined;
  extractErrorMessage: (error: unknown, fallback: string) => string;
};

export function DeleteGroupDialog({
  group,
  groups,
  open,
  onOpenChange,
  onDeleted,
  onChanged,
  usage,
  pending,
  remove,
  move,
  useOpenFirings,
  success,
  status,
  extractErrorMessage,
}: DialogProps) {
  const [error, setError] = useState<string | null>(null);
  const sending = useRef(false);
  const others = useMemo(() => groups.filter((other) => other.id !== group.id), [groups, group.id]);
  const [picked, setPicked] = useState<string | null>(null);
  const target = others.find((other) => other.id === picked) ?? others[0] ?? null;

  const users = usage.data;
  const inUse = (users?.length ?? 0) > 0;
  const known = users !== undefined;
  const blocked = !known || (inUse && !target);

  const facts: ConfirmFact[] = [];
  if (known) {
    facts.push({ label: 'Used by', value: usedByText(users.length) });
    if (inUse) {
      facts.push({
        label: 'Firing now',
        value: (
          <FiringNow
            useOpenFirings={useOpenFirings}
            monitorIds={users.map((monitor) => monitor.id)}
          />
        ),
      });
    }
  }

  const confirm = async () => {
    if (blocked || sending.current) {
      return;
    }
    sending.current = true;
    setError(null);
    // The monitors whose own reads are refreshed: those read as users, and once moved, every one
    // the server says it moved (a monitor given the group since the read is moved too).
    let touched = users?.map((monitor) => monitor.id) ?? [];
    try {
      if (inUse && target) {
        const data = await move(group.id, { toGroupIds: [target.id] });
        touched = [...new Set([...touched, ...(data.movedMonitors ?? []).map(({ id }) => id)])];
        success(
          `Moved ${usedByText(data.movedMonitors?.length ?? users.length)} to ${target.name} and deleted ${group.name}`
        );
      } else {
        await remove(group.id);
        success(`Deleted ${group.name}`);
      }
      onOpenChange(false);
      onDeleted();
    } catch (err) {
      if (status(err) === 404) {
        // Someone deleted it first: it is gone either way.
        onOpenChange(false);
        onDeleted();
      } else {
        setError(extractErrorMessage(err, 'Could not delete the group'));
        void usage.refetch();
      }
    } finally {
      sending.current = false;
      await onChanged(touched);
    }
  };

  let body = null;
  if (usage.isError) {
    body = (
      <p role="alert" className="text-ink m-0 flex items-center gap-3 text-[12px]">
        Could not load what uses it
        <button
          type="button"
          onClick={() => void usage.refetch()}
          className={cn(outlinedButton, 'h-6 px-2.5')}
        >
          Try again
        </button>
      </p>
    );
  } else if (!known) {
    body = <p className="text-ink-mid m-0 text-[12px]">Loading what uses it</p>;
  } else if (inUse) {
    body = others.length ? (
      <div className="flex flex-col gap-1.5">
        <span className="text-ink-mid text-[11px]">Move them to</span>
        <div role="radiogroup" aria-label="Move them to" className="flex flex-col">
          {others.map((other) => (
            <button
              key={other.id}
              type="button"
              role="radio"
              aria-checked={other.id === target?.id}
              onClick={() => setPicked(other.id)}
              className={cn(
                'text-ink hover:bg-fill-hover flex h-[30px] min-w-0 cursor-pointer items-center rounded-[6px] border-0 bg-transparent px-2 text-left text-[12px]',
                other.id === target?.id && 'bg-fill-selected font-medium',
                focusRing
              )}
            >
              <span className="min-w-0 truncate">{other.name}</span>
            </button>
          ))}
        </div>
      </div>
    ) : (
      <p className="text-ink-mid m-0 text-[12px]">There is no other group to move them to</p>
    );
  }

  return (
    <ConfirmDialog
      open={open}
      onOpenChange={(next) => {
        if (!next) {
          setError(null);
        }
        onOpenChange(next);
      }}
      title={inUse ? `${group.name} is still in use` : `Delete ${group.name}?`}
      facts={facts}
      confirmLabel={inUse ? 'Move and delete' : 'Delete group'}
      destructive
      onConfirm={() => void confirm()}
      pending={pending || blocked}
      error={error}
    >
      {body}
    </ConfirmDialog>
  );
}
