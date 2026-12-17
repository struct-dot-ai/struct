import type { ComponentProps, ReactNode } from 'react';
import {
  DropdownMenu,
  DropdownMenuContent,
  DropdownMenuItem,
  DropdownMenuSeparator,
  DropdownMenuTrigger,
} from '../redesign/dropdown-menu';
import { cn } from '../cn';
import { focusRing, menuItem, raisedSurface } from './classes';

export type MoreMenuProps = {
  /** MoreMenuItem, MoreMenuFact and MoreMenuSeparator. */
  children: ReactNode;
  /** The button's accessible name. */
  label?: string;
  /**
   * `control`: a 32px outlined square, beside a page's other controls.
   * `row`: a 24px borderless square, at the end of a table row or a panel's title.
   */
  variant?: 'control' | 'row';
  align?: 'start' | 'center' | 'end';
  open?: boolean;
  onOpenChange?: (open: boolean) => void;
  disabled?: boolean;
  className?: string;
  contentClassName?: string;
};

function Dots() {
  return (
    <svg viewBox="0 0 16 16" aria-hidden="true" className="block size-4">
      <path
        d="M3.5 8h.01 M8 8h.01 M12.5 8h.01"
        fill="none"
        stroke="currentColor"
        strokeWidth="1.8"
        strokeLinecap="round"
      />
    </svg>
  );
}

const triggerClass = {
  control:
    'size-8 rounded-[6px] border border-edge bg-transparent text-ink hover:bg-fill-hover data-[state=open]:bg-fill-selected',
  row: 'size-6 rounded-[6px] border-0 bg-transparent text-ink-muted hover:bg-fill-hover hover:text-ink data-[state=open]:bg-fill-selected data-[state=open]:text-ink',
};

/**
 * The three-dots button and its menu, for secondary actions: the design moves them out of
 * visible columns and buttons.
 */
export function MoreMenu({
  children,
  label = 'More',
  variant = 'control',
  align = 'end',
  open,
  onOpenChange,
  disabled,
  className,
  contentClassName,
}: MoreMenuProps) {
  return (
    <DropdownMenu open={open} onOpenChange={onOpenChange} modal={false}>
      <DropdownMenuTrigger
        aria-label={label}
        title={label}
        disabled={disabled}
        data-slot="more-menu-trigger"
        className={cn(
          'inline-flex flex-none cursor-pointer items-center justify-center p-0 transition-colors disabled:pointer-events-none disabled:opacity-50',
          triggerClass[variant],
          focusRing,
          className
        )}
      >
        <Dots />
      </DropdownMenuTrigger>
      <DropdownMenuContent
        align={align}
        sideOffset={4}
        className={cn(raisedSurface, 'min-w-[200px] rounded-[8px] p-1', contentClassName)}
      >
        {children}
      </DropdownMenuContent>
    </DropdownMenu>
  );
}

export type MoreMenuItemProps = Omit<ComponentProps<typeof DropdownMenuItem>, 'variant'> & {
  /** Delete and the like: in the status red. */
  destructive?: boolean;
};

/** One action in a MoreMenu. */
export function MoreMenuItem({ destructive = false, className, ...props }: MoreMenuItemProps) {
  return (
    <DropdownMenuItem
      variant={destructive ? 'destructive' : 'default'}
      className={cn(
        menuItem,
        destructive &&
          'text-status focus:bg-status-tint focus:text-status data-[variant=destructive]:text-status data-[variant=destructive]:focus:bg-status-tint data-[variant=destructive]:focus:text-status',
        className
      )}
      {...props}
    />
  );
}

/** A fact at the top of a MoreMenu, such as who made a dashboard: a label and its value. */
export function MoreMenuFact({ label, value }: { label: ReactNode; value: ReactNode }) {
  return (
    <div className="flex h-[26px] items-center justify-between gap-5 whitespace-nowrap px-2 text-[11px]">
      <span className="text-ink-mid">{label}</span>
      <span className="text-ink">{value}</span>
    </div>
  );
}

/** A hairline between groups of a MoreMenu. */
export function MoreMenuSeparator({ className }: { className?: string }) {
  return <DropdownMenuSeparator className={cn('bg-hair -mx-1 my-1 h-px', className)} />;
}
