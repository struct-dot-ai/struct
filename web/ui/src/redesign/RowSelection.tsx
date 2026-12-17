import * as CheckboxPrimitive from '@radix-ui/react-checkbox';
import { cn } from '../cn';
import { focusRing } from './classes';

/**
 * The class a selectable row (and its table's header row) carries, so its RowCheckbox shows while
 * the pointer is over it: `<tr className={selectableRow}>`. `TableRow` already carries it.
 */
export const selectableRow = 'group/row';

/** Gives the box a text baseline, so it lines up with the row's text. */
const ZERO_WIDTH_SPACE = '\u200b';

export type RowCheckboxProps = {
  /** `indeterminate` is for the header when some rows, not all, are picked. */
  checked: boolean | 'indeterminate';
  onCheckedChange: (checked: boolean) => void;
  /** For example "Select checkout-api", or "Select every monitor on this page". */
  label: string;
  /** Keep it showing: pass `anySelected` from `useRowSelection`. */
  shown?: boolean;
  disabled?: boolean;
  className?: string;
};

/**
 * A row's select box. It sits on the line of the row's text and shows only on the row under the
 * pointer, on keyboard focus, or once at least one row is picked.
 */
export function RowCheckbox({
  checked,
  onCheckedChange,
  label,
  shown = false,
  disabled,
  className,
}: RowCheckboxProps) {
  return (
    <span data-slot="row-checkbox" className={cn('inline-flex items-center', className)}>
      <span aria-hidden="true" className="w-0">
        {ZERO_WIDTH_SPACE}
      </span>
      <CheckboxPrimitive.Root
        checked={checked}
        onCheckedChange={(value) => onCheckedChange(value === true)}
        aria-label={label}
        disabled={disabled}
        data-shown={shown || checked !== false ? 'true' : 'false'}
        className={cn(
          'border-edge-strong hover:border-edge-control peer inline-flex size-4 flex-none cursor-pointer items-center justify-center rounded-[4px] border bg-transparent p-0 opacity-0 transition-opacity focus-visible:opacity-100 disabled:cursor-not-allowed disabled:opacity-50 group-hover/row:opacity-100 data-[shown=true]:opacity-100',
          focusRing
        )}
      >
        <CheckboxPrimitive.Indicator className="flex items-center justify-center">
          <span
            aria-hidden="true"
            className={cn(
              'bg-ink block rounded-[2px]',
              checked === 'indeterminate' ? 'h-0.5 w-2' : 'size-2'
            )}
          />
        </CheckboxPrimitive.Indicator>
      </CheckboxPrimitive.Root>
    </span>
  );
}
