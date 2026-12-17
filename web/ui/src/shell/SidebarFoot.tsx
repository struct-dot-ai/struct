import type { ReactNode } from 'react';
import { cn } from '../cn';

export const footRow =
  'text-ink flex h-[26px] items-center gap-2.5 rounded-control px-2.5 text-left outline-none transition-colors hover:bg-fill-hover focus-visible:ring-ring focus-visible:ring-2 data-[state=open]:bg-fill-selected';

export function Mark({ children, round }: { children: ReactNode; round?: boolean }) {
  return (
    <span
      aria-hidden
      className={cn(
        'border-edge-strong text-tiny inline-flex size-4 shrink-0 items-center justify-center border font-medium leading-none',
        round ? 'rounded-full' : 'rounded-[4px]'
      )}
    >
      {children}
    </span>
  );
}

export function initial(text: string | null | undefined, fallback: string) {
  return (text?.trim() || fallback).slice(0, 1).toUpperCase();
}

export function footMark(isCollapsed: boolean) {
  return isCollapsed ? 'md:w-full md:justify-start md:px-2.5' : '';
}

export function FootRow({
  isCollapsed,
  className,
  children,
}: {
  isCollapsed: boolean;
  className?: string;
  children: ReactNode;
}) {
  return (
    <div
      className={cn(
        'border-hair flex gap-0.5 border-t pt-1.5',
        isCollapsed ? 'flex-row md:flex-col' : 'flex-row',
        className
      )}
    >
      {children}
    </div>
  );
}
