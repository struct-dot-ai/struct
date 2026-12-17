import * as DropdownMenuPrimitive from '@radix-ui/react-dropdown-menu';
import { DropdownMenu, DropdownMenuContent } from './dropdown-menu';
import { cn } from '../cn';
import { focusRing, menuItem, raisedSurface } from './classes';

export type FilterMenuOption<Value extends string = string> = {
  value: Value;
  label: string;
  /** How many there are with this choice; shown inside the menu only, never on the button. */
  count?: number;
};

function Chevron() {
  return (
    <svg viewBox="0 0 12 12" aria-hidden="true" className="text-ink-muted block size-2.5 flex-none">
      <path
        d="M2.5 4.5 L6 8 L9.5 4.5"
        fill="none"
        stroke="currentColor"
        strokeWidth="1.4"
        strokeLinecap="round"
        strokeLinejoin="round"
      />
    </svg>
  );
}

function Check() {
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

const counted = new Intl.NumberFormat('en-US');

/**
 * A filter on a list's controls line: the button says what it filters and the choice
 * ("State All"); its menu offers one choice at a time, each with an optional count. Put the "all"
 * choice first.
 */
export function FilterMenu<Value extends string>({
  label,
  value,
  options,
  onChange,
  align = 'end',
  disabled,
  className,
}: {
  /** What it filters, in a word: "State", "Kind". */
  label: string;
  value: Value;
  options: ReadonlyArray<FilterMenuOption<Value>>;
  onChange: (value: Value) => void;
  align?: 'start' | 'center' | 'end';
  disabled?: boolean;
  className?: string;
}) {
  const picked = options.find((option) => option.value === value) ?? options[0];
  return (
    <DropdownMenu modal={false}>
      <DropdownMenuPrimitive.Trigger
        disabled={disabled}
        aria-label={`${label}: ${picked?.label ?? ''}`}
        className={cn(
          'border-edge text-ink hover:bg-fill-hover data-[state=open]:bg-fill-selected inline-flex h-8 max-w-[240px] cursor-pointer items-center gap-2 rounded-[6px] border bg-transparent px-2.5 text-[11px] transition-colors disabled:cursor-default disabled:opacity-50',
          focusRing,
          className
        )}
      >
        <span className="text-ink-mid">{label}</span>
        <span className="truncate">{picked?.label}</span>
        <Chevron />
      </DropdownMenuPrimitive.Trigger>
      <DropdownMenuContent
        align={align}
        sideOffset={4}
        className={cn(
          raisedSurface,
          'max-h-[320px] min-w-[180px] overflow-y-auto rounded-[8px] p-1'
        )}
      >
        <DropdownMenuPrimitive.RadioGroup
          value={value}
          onValueChange={(next) => {
            const option = options.find((item) => item.value === next);
            if (option) {
              onChange(option.value);
            }
          }}
        >
          {options.map((option) => (
            <DropdownMenuPrimitive.RadioItem
              key={option.value}
              value={option.value}
              className={cn(menuItem, 'gap-3')}
            >
              <span className="min-w-0 flex-1 truncate">{option.label}</span>
              {option.count !== undefined ? (
                <span className="text-ink-mid text-[11px] tabular-nums">
                  {counted.format(option.count)}
                </span>
              ) : null}
              <span className="flex size-3 flex-none items-center justify-center">
                <DropdownMenuPrimitive.ItemIndicator>
                  <Check />
                </DropdownMenuPrimitive.ItemIndicator>
              </span>
            </DropdownMenuPrimitive.RadioItem>
          ))}
        </DropdownMenuPrimitive.RadioGroup>
      </DropdownMenuContent>
    </DropdownMenu>
  );
}
