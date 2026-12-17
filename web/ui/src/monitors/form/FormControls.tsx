import type { ReactNode } from 'react';
import * as DropdownMenuPrimitive from '@radix-ui/react-dropdown-menu';
import { focusRing, menuItem, raisedSurface } from '../../redesign/classes';
import { DropdownMenu, DropdownMenuContent } from '../../redesign/dropdown-menu';
import { Input } from '../../redesign/input';
import { cn } from '../../cn';
import type { Choice } from './form-fields';

/** One line of the form: its name at the left (above it on a phone), its controls beside it. */
export function FieldRow({
  label,
  children,
  className,
}: {
  label: ReactNode;
  children: ReactNode;
  className?: string;
}) {
  return (
    <div
      className={cn(
        'border-hair grid grid-cols-1 gap-x-4 gap-y-1.5 border-b py-3 sm:grid-cols-[112px_minmax(0,1fr)] sm:items-baseline',
        className
      )}
    >
      <div className="text-ink-mid text-[12px]">{label}</div>
      <div className="text-ink flex min-w-0 flex-wrap items-center gap-x-2 gap-y-1.5 text-[12px]">
        {children}
      </div>
    </div>
  );
}

/** "was 5 min", beside a field changed since the form opened. Nothing when it has not changed. */
export function WasNote({ was }: { was: string | null | undefined }) {
  if (!was) {
    return null;
  }
  return <span className="text-ink-mid min-w-0 break-words text-[11px]">was {was}</span>;
}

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

const choiceTrigger = cn(
  'border-edge text-ink hover:bg-fill-hover data-[state=open]:bg-fill-selected inline-flex h-7 min-w-0 max-w-full cursor-pointer items-center gap-1.5 rounded-[6px] border bg-transparent px-2 text-[12px] transition-colors disabled:cursor-default disabled:opacity-60 disabled:hover:bg-transparent',
  focusRing
);

/** A menu of choices for one field. Its button shows the choice; its name is for screen readers. */
export function ChoiceMenu<Value extends string>({
  label,
  value,
  choices,
  onChange,
  disabled,
  mono,
  leading,
  placeholder,
}: {
  /** The field, for the accessible name: "Checking every: 1 min". */
  label: string;
  value: Value;
  choices: ReadonlyArray<Choice<Value>>;
  onChange: (value: Value) => void;
  disabled?: boolean;
  /** Write the choice in the code face (a measure, a field name). */
  mono?: boolean;
  /** Something before the choice inside the button, such as a severity mark. */
  leading?: ReactNode;
  /** What the button says while nothing is picked. */
  placeholder?: string;
}) {
  const picked = choices.find((choice) => choice.value === value);
  return (
    <DropdownMenu modal={false}>
      <DropdownMenuPrimitive.Trigger
        disabled={disabled}
        aria-label={`${label}: ${picked?.label ?? placeholder ?? ''}`}
        className={choiceTrigger}
      >
        {leading}
        <span className={cn('truncate', mono && 'font-mono text-[11.5px]')}>
          {picked?.label ?? placeholder}
        </span>
        {disabled ? null : <Chevron />}
      </DropdownMenuPrimitive.Trigger>
      <DropdownMenuContent
        align="start"
        sideOffset={4}
        className={cn(
          raisedSurface,
          'max-h-[320px] min-w-[180px] overflow-y-auto rounded-[8px] p-1'
        )}
      >
        <DropdownMenuPrimitive.RadioGroup
          value={value}
          onValueChange={(next) => {
            const choice = choices.find((item) => item.value === next);
            if (choice) {
              onChange(choice.value);
            }
          }}
        >
          {choices.map((choice) => (
            <DropdownMenuPrimitive.RadioItem
              key={choice.value}
              value={choice.value}
              className={cn(menuItem, 'gap-3')}
            >
              <span className={cn('min-w-0 flex-1 truncate', mono && 'font-mono text-[11.5px]')}>
                {choice.label}
              </span>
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

/** A text field on the form's line: 16 px below `md` (the shared Input), 12 px above. */
export function FieldInput({
  className,
  ...props
}: React.ComponentProps<typeof Input> & { className?: string }) {
  return (
    <Input
      {...props}
      className={cn(
        'border-edge text-ink h-8 min-w-0 rounded-[6px] bg-transparent px-2 shadow-none md:text-[12px]',
        className
      )}
    />
  );
}
