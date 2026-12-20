import type { ReactNode } from 'react';
import { Link, useMatch } from 'react-router-dom';
import { cn } from '../cn';
import { Tooltip, TooltipContent, TooltipTrigger } from '../redesign/tooltip';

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

/** The gear Settings uses in the foot, on a 16-unit grid. */
const GEAR_PATH =
  'M6.73 3.27 L7.01 1.78 L8.99 1.78 L9.27 3.27 L10.45 3.76 L11.7 2.9 L13.1 4.3 L12.24 5.55 L12.73 6.73 L14.22 7.01 L14.22 8.99 L12.73 9.27 L12.24 10.45 L13.1 11.7 L11.7 13.1 L10.45 12.24 L9.27 12.73 L8.99 14.22 L7.01 14.22 L6.73 12.73 L5.55 12.24 L4.3 13.1 L2.9 11.7 L3.76 10.45 L3.27 9.27 L1.78 8.99 L1.78 7.01 L3.27 6.73 L3.76 5.55 L2.9 4.3 L4.3 2.9 L5.55 3.76z M8 5.9a2.1 2.1 0 1 0 0 4.2a2.1 2.1 0 0 0 0-4.2z';

/**
 * Settings as a gear in the foot's row. Collapsed, it stacks first in the icon column, so no icon
 * moves, and names itself in a tooltip.
 */
export function SettingsMark({
  to,
  label = 'Settings',
  isCollapsed,
  onNavigate,
}: {
  to: string;
  label?: string;
  isCollapsed: boolean;
  onNavigate?: () => void;
}) {
  const isActive = Boolean(useMatch({ path: to, end: false }));
  const link = (
    <Link
      to={to}
      onClick={onNavigate}
      aria-label={label}
      title={isCollapsed ? undefined : label}
      aria-current={isActive ? 'page' : 'false'}
      className={cn(
        footRow,
        'w-[26px] shrink-0 justify-center px-0',
        isCollapsed && 'md:-order-1',
        footMark(isCollapsed),
        isActive ? 'bg-fill-selected text-ink' : 'text-ink-sec'
      )}
    >
      <svg viewBox="0 0 16 16" aria-hidden className="size-4 shrink-0">
        <path
          d={GEAR_PATH}
          fill="none"
          stroke="currentColor"
          strokeWidth="1.3"
          strokeLinecap="round"
          strokeLinejoin="round"
        />
      </svg>
    </Link>
  );
  if (!isCollapsed) {
    return link;
  }
  return (
    <Tooltip>
      <TooltipTrigger asChild>{link}</TooltipTrigger>
      <TooltipContent side="right" className="hidden md:block">
        {label}
      </TooltipContent>
    </Tooltip>
  );
}
