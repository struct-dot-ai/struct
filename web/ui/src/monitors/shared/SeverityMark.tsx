import type { MonitorSeverity } from '../models';
import { cn } from '../../cn';
import { SEVERITY_SQUARES, SEVERITY_WORDS } from './severity';

const FILL: Record<MonitorSeverity, string> = {
  critical: 'bg-status-strong',
  warning: 'bg-status-soft',
  info: 'bg-status-faint',
};

export function SeverityMark({
  severity,
  className,
}: {
  severity: MonitorSeverity;
  className?: string;
}) {
  const word = SEVERITY_WORDS[severity];
  return (
    <span
      role="img"
      aria-label={`Severity ${word}`}
      title={word}
      className={cn('grid flex-none grid-cols-[repeat(2,5px)] gap-0.5 self-center', className)}
    >
      {[0, 1, 2, 3].map((index) => (
        <span
          key={index}
          className={cn(
            'size-[5px] rounded-[1px]',
            index < SEVERITY_SQUARES[severity] ? FILL[severity] : 'bg-track'
          )}
        />
      ))}
    </span>
  );
}

/** The mark and the word, as the Severity column shows it. */
export function SeverityWord({
  severity,
  className,
}: {
  severity: MonitorSeverity;
  className?: string;
}) {
  return (
    <span className={cn('text-ink-sec inline-flex items-baseline gap-2', className)}>
      <SeverityMark severity={severity} />
      {SEVERITY_WORDS[severity]}
    </span>
  );
}
