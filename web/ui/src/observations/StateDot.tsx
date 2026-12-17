import { cn } from '../cn';
import { STATE_DOT } from './observationState';
import type { ObservationState } from './observationState';

/** An observation's state as a 7 px dot; the words go beside it or in its hover note. */
export function StateDot({ state, className }: { state: ObservationState; className?: string }) {
  return (
    <span
      aria-hidden="true"
      className={cn(
        'box-border inline-block size-[7px] flex-none rounded-full border',
        STATE_DOT[state],
        className
      )}
    />
  );
}

/** A small red mark beside a line whose observations include one that needs attention. */
export function AttentionMark() {
  return (
    <>
      <span
        aria-hidden="true"
        className="bg-status inline-block size-[5px] flex-none rounded-full"
      />
      <span className="sr-only">, needs attention</span>
    </>
  );
}
