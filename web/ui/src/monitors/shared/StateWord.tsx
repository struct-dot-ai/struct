import { cn } from '../../cn';
import { STATE_LOOK_WORDS, type StateLookKey } from './monitor-state';

const LOOK: Record<StateLookKey, { dot: string; word: string }> = {
  firing: { dot: 'bg-status border-status', word: 'text-ink font-medium' },
  recovering: { dot: 'border-status', word: 'text-ink font-medium' },
  pending: { dot: 'border-status', word: 'text-ink font-medium' },
  cantrun: { dot: 'border-ink', word: 'text-ink font-medium' },
  nodata: { dot: 'border-ink-muted', word: 'text-ink-sec' },
  evalerror: { dot: 'border-ink-muted', word: 'text-ink' },
  stale: { dot: 'border-bar', word: 'text-ink-mid' },
  ok: { dot: 'bg-dot border-dot', word: 'text-ink-mid' },
  silenced: { dot: 'border-bar', word: 'text-ink-mid' },
  off: { dot: 'border-transparent', word: 'text-ink-mid' },
  resolved: { dot: 'bg-dot border-dot', word: 'text-ink-mid' },
  expired: { dot: 'border-ink-muted', word: 'text-ink-mid' },
};

/** The state's dot alone. */
export function StateDot({ state, className }: { state: StateLookKey; className?: string }) {
  return (
    <span
      aria-hidden="true"
      className={cn(
        'size-[7px] flex-none self-center rounded-full border-[1.5px]',
        LOOK[state].dot,
        className
      )}
    />
  );
}

/**
 * A state as the design writes it: a dot, the word, and a short note after it ("2 groups, 38 min",
 * "until 14:30"). Red marks only firing, recovering and pending; every other state is grey.
 */
export function StateWord({
  state,
  word,
  note,
  className,
}: {
  state: StateLookKey;
  /** Defaults to the monitor state's word. */
  word?: string;
  note?: string | null;
  className?: string;
}) {
  const text = word ?? STATE_LOOK_WORDS[state];
  return (
    <span
      data-slot="state-word"
      data-state={state}
      className={cn('flex min-w-0 items-baseline gap-[7px]', className)}
    >
      <StateDot state={state} />
      <span className={cn('whitespace-nowrap', LOOK[state].word)}>{text}</span>
      {note ? <span className="text-ink-mid truncate text-[11px]">{note}</span> : null}
    </span>
  );
}
