import { useContext } from 'react';
import { MonitorContext } from '../source';
import type { Monitor } from '../models';
import { cn } from '../../cn';
import { sendsToNames } from './monitor-facts';

export function SendsTo({
  monitor,
  groupsById,
  className,
  managed: hint,
}: {
  monitor: Pick<Monitor, 'labels' | 'notificationGroupIds' | 'deliveryConfigs'>;
  groupsById: ReadonlyMap<string, { name: string }>;
  className?: string;
  managed?: boolean;
}) {
  const source = useContext(MonitorContext);
  const managed = hint ?? source?.isManaged?.(monitor);
  const names = managed ? ['Struct Agent'] : sendsToNames(monitor, groupsById);
  const text = names.length > 0 ? names.join(', ') : 'No group';
  return (
    <span className={cn('flex min-w-0 items-baseline gap-1.5', className)}>
      {managed ? (
        <span
          role="img"
          aria-label="Managed by Struct Agent"
          title="Managed by Struct Agent"
          className="bg-agent size-[7px] flex-none self-center rounded-[2px]"
        />
      ) : null}
      <span
        title={text}
        className={cn('truncate', names.length > 0 ? 'text-ink-sec' : 'text-ink-mid')}
      >
        {text}
      </span>
    </span>
  );
}
