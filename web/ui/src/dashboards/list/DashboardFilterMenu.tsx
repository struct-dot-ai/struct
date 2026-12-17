import type { ReactNode } from 'react';
import * as DropdownMenuPrimitive from '@radix-ui/react-dropdown-menu';
import { focusRing, menuItem, raisedSurface } from '../../redesign/classes';
import { DropdownMenu, DropdownMenuContent } from '../../redesign/dropdown-menu';
import { cn } from '../../cn';

export function CheckMark() {
  return (
    <svg viewBox="0 0 12 12" aria-hidden="true" className="block size-3 flex-none">
      <path
        d="M2.5 6.5 L5 9 L9.5 3.5"
        fill="none"
        stroke="currentColor"
        strokeWidth="1.5"
        strokeLinecap="round"
        strokeLinejoin="round"
      />
    </svg>
  );
}

/** One choice in a menu of choices: the picked one carries a check at the right. */
export function MenuChoice({
  value,
  children,
  detail,
  disabled,
}: {
  value: string;
  children: ReactNode;
  /** A second, smaller line under the choice. */
  detail?: ReactNode;
  disabled?: boolean;
}) {
  return (
    <DropdownMenuPrimitive.RadioItem
      value={value}
      disabled={disabled}
      className={cn(menuItem, 'justify-between gap-4', detail ? 'h-auto py-[5px]' : undefined)}
    >
      <span className="flex min-w-0 flex-col gap-px">
        <span className="truncate">{children}</span>
        {detail ? <span className="text-ink-mid text-[11px]">{detail}</span> : null}
      </span>
      <DropdownMenuPrimitive.ItemIndicator>
        <CheckMark />
      </DropdownMenuPrimitive.ItemIndicator>
    </DropdownMenuPrimitive.RadioItem>
  );
}

export type FilterOption = { value: string; label: string };

/** A filter on the list's controls line: "Folder All", opening a menu of its choices. */
export function DashboardFilterMenu({
  label,
  value,
  options,
  onChange,
}: {
  label: string;
  value: string;
  options: FilterOption[];
  onChange: (value: string) => void;
}) {
  const picked = options.find((option) => option.value === value) ?? options[0];
  return (
    <DropdownMenu modal={false}>
      <DropdownMenuPrimitive.Trigger
        aria-label={`${label}: ${picked?.label ?? ''}`}
        className={cn(
          'border-edge text-ink hover:bg-fill-hover data-[state=open]:bg-fill-selected inline-flex h-8 max-w-[240px] cursor-pointer items-center gap-2 rounded-[6px] border bg-transparent px-2.5 text-[11px] transition-colors',
          focusRing
        )}
      >
        <span className="text-ink-mid">{label}</span>
        <span className="truncate">{picked?.label}</span>
        <svg
          viewBox="0 0 12 12"
          aria-hidden="true"
          className="text-ink-muted block size-2.5 flex-none"
        >
          <path
            d="M2.5 4.5 L6 8 L9.5 4.5"
            fill="none"
            stroke="currentColor"
            strokeWidth="1.4"
            strokeLinecap="round"
            strokeLinejoin="round"
          />
        </svg>
      </DropdownMenuPrimitive.Trigger>
      <DropdownMenuContent
        align="end"
        sideOffset={4}
        className={cn(
          raisedSurface,
          'max-h-[320px] min-w-[160px] overflow-y-auto rounded-[8px] p-1'
        )}
      >
        <DropdownMenuPrimitive.RadioGroup value={value} onValueChange={onChange}>
          {options.map((option) => (
            <MenuChoice key={option.value} value={option.value}>
              {option.label}
            </MenuChoice>
          ))}
        </DropdownMenuPrimitive.RadioGroup>
      </DropdownMenuContent>
    </DropdownMenu>
  );
}
