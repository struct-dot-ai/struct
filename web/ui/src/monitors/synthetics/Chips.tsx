import * as DropdownMenuPrimitive from '@radix-ui/react-dropdown-menu';
import { cn } from '../../cn';
import { focusRing, menuItem, raisedSurface } from '../../redesign/classes';
import { DropdownMenu, DropdownMenuContent } from '../../redesign/dropdown-menu';

const triggerClass = `inline-flex h-8 max-w-full shrink-0 cursor-pointer items-center gap-2 rounded-[6px] border border-edge bg-transparent px-2.5 text-[12px] text-ink transition-colors hover:bg-fill-hover data-[state=open]:bg-fill-selected disabled:cursor-default disabled:opacity-50 ${focusRing}`;

const contentClass = cn(
  raisedSurface,
  'max-h-[320px] min-w-[140px] overflow-y-auto rounded-[8px] p-1'
);

/** "Add status", "Add group": a button whose menu adds one of what is left. */
export function AddMenu({
  label,
  options,
  onAdd,
  disabled,
}: {
  label: string;
  options: ReadonlyArray<{ value: string; label: string }>;
  onAdd: (value: string) => void;
  disabled?: boolean;
}) {
  return (
    <DropdownMenu modal={false}>
      <DropdownMenuPrimitive.Trigger
        disabled={disabled}
        className={cn(triggerClass, 'h-6 text-[11px]')}
      >
        {label}
      </DropdownMenuPrimitive.Trigger>
      <DropdownMenuContent align="start" sideOffset={4} className={contentClass}>
        {options.map((option) => (
          <DropdownMenuPrimitive.Item
            key={option.value}
            onSelect={() => onAdd(option.value)}
            className={menuItem}
          >
            <span className="min-w-0 flex-1 truncate">{option.label}</span>
          </DropdownMenuPrimitive.Item>
        ))}
      </DropdownMenuContent>
    </DropdownMenu>
  );
}

/** A picked value with its remove button: a status, a group. */
export function Chip({
  label,
  removeLabel,
  onRemove,
  disabled,
}: {
  label: string;
  removeLabel: string;
  onRemove: () => void;
  disabled?: boolean;
}) {
  return (
    <span className="bg-fill-selected text-ink inline-flex h-6 min-w-0 max-w-full shrink-0 items-center gap-1 rounded-[6px] pl-2 pr-1 text-[11px]">
      <span className="min-w-0 truncate">{label}</span>
      <button
        type="button"
        aria-label={removeLabel}
        title="Remove"
        disabled={disabled}
        onClick={onRemove}
        className={cn(
          'text-ink-mid hover:text-ink inline-flex size-4 flex-none cursor-pointer items-center justify-center rounded-[4px] border-0 bg-transparent p-0 disabled:cursor-default',
          focusRing
        )}
      >
        <svg viewBox="0 0 12 12" aria-hidden="true" className="block size-2.5">
          <path
            d="M3 3 L9 9 M9 3 L3 9"
            fill="none"
            stroke="currentColor"
            strokeWidth="1.4"
            strokeLinecap="round"
          />
        </svg>
      </button>
    </span>
  );
}
