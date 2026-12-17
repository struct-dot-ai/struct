import type { ReactNode } from 'react';
import { Tooltip, TooltipContent, TooltipTrigger } from './tooltip';
import { cn } from '../cn';
import { focusRing, raisedSurface } from './classes';

export type InfoMarkProps = {
  /** The note. The design allows no helper sentence standing on a page; it goes here. */
  children: ReactNode;
  /** The mark's accessible name, for example "About the home dashboard". */
  label?: string;
  side?: 'top' | 'right' | 'bottom' | 'left';
  className?: string;
};

/** A small "i" in a ring that shows its note on hover or keyboard focus. */
export function InfoMark({
  children,
  label = 'About this',
  side = 'top',
  className,
}: InfoMarkProps) {
  return (
    <Tooltip>
      <TooltipTrigger asChild>
        <button
          type="button"
          aria-label={label}
          data-slot="info-mark"
          className={cn(
            'border-edge text-ink-mid hover:border-edge-strong hover:text-ink inline-flex size-[18px] flex-none cursor-help items-center justify-center rounded-full border bg-transparent p-0 text-[11px] leading-none transition-colors',
            focusRing,
            className
          )}
        >
          <span aria-hidden="true">i</span>
        </button>
      </TooltipTrigger>
      <TooltipContent
        side={side}
        sideOffset={6}
        className={cn(
          raisedSurface,
          'shadow-(--tooltip-shadow) max-w-[280px] rounded-[6px] px-2.5 py-1.5 text-left text-[11px] leading-[1.45]'
        )}
      >
        {children}
      </TooltipContent>
    </Tooltip>
  );
}
