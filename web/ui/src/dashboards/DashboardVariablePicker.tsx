import {
  DropdownMenuCheckboxItem,
  DropdownMenuItem,
  DropdownMenuLabel,
  DropdownMenuRadioGroup,
  DropdownMenuRadioItem,
} from '../redesign/dropdown-menu';
import type { TimeRange, Variable } from './dashboard-v1';
import { formatValue, usePickerValues } from './dashboard-picker-values';
import { type DashboardReads, overBudget } from './dashboard-read';
import { type Choice, type PickerSource, pickerOptions } from './dashboard-view-state';

export type PickerProps = {
  variable: Variable;
  source: PickerSource;
  /** The window the dashboard shows: a picker reads values no rollup serves over at most its last 24 hours. */
  time: TimeRange;
  value: Choice;
  scope: DashboardReads;
  change: (value: Choice) => void;
};

export function VariableItems({ variable, source, time, value, scope, change }: PickerProps) {
  const { read, values, empty, incomplete } = usePickerValues(scope, variable, source, time);
  const { error, isPending, isError, refetch } = read;
  // The selected and saved values stay offered whatever the read answers, a budget stop included.
  const options = pickerOptions(variable, source.signal, values ?? [], value);
  const selected = Array.isArray(value) ? [...new Set(value)] : [];

  return (
    <>
      {variable.multi ? (
        <>
          <DropdownMenuCheckboxItem checked={value === 'all'} onSelect={() => change('all')}>
            All
          </DropdownMenuCheckboxItem>
          {options.map((option) => (
            <DropdownMenuCheckboxItem
              key={JSON.stringify(option)}
              checked={selected.includes(option)}
              disabled={selected.length === 1 && selected.includes(option)}
              onSelect={(event) => {
                event.preventDefault();
                change(
                  selected.includes(option)
                    ? selected.filter((item) => item !== option)
                    : [...selected, option]
                );
              }}
            >
              <span className="min-w-0 break-words">{formatValue(option, options)}</span>
            </DropdownMenuCheckboxItem>
          ))}
        </>
      ) : (
        <DropdownMenuRadioGroup value={JSON.stringify(value)}>
          <DropdownMenuRadioItem value='"all"' onSelect={() => change('all')}>
            All
          </DropdownMenuRadioItem>
          {options.map((option) => (
            <DropdownMenuRadioItem
              key={JSON.stringify(option)}
              value={JSON.stringify(option)}
              onSelect={() => change(option)}
            >
              <span className="min-w-0 break-words">{formatValue(option, options)}</span>
            </DropdownMenuRadioItem>
          ))}
        </DropdownMenuRadioGroup>
      )}
      {isPending ? <DropdownMenuLabel role="status">Loading values…</DropdownMenuLabel> : null}
      {isError ? (
        <DropdownMenuItem
          onSelect={(event) => {
            event.preventDefault();
            void refetch();
          }}
        >
          {/* A read the dashboard read budget stopped says which limit and what to narrow. */}
          {overBudget(error)?.message ?? 'Could not load values.'} Retry
        </DropdownMenuItem>
      ) : null}
      {values?.length === 0 ? <DropdownMenuLabel>{empty}</DropdownMenuLabel> : null}
      {incomplete ? <DropdownMenuLabel>Some values may be incomplete.</DropdownMenuLabel> : null}
      {variable.multi && selected.length === 1 ? (
        <DropdownMenuLabel className="text-muted-foreground font-normal">
          Keep one value selected or choose All.
        </DropdownMenuLabel>
      ) : null}
    </>
  );
}
