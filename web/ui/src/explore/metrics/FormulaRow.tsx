import { useState } from 'react';
import { X } from 'lucide-react';
import { quietIconButton } from '../../redesign/classes';
import { InfoMark } from '../../redesign/InfoMark';
import {
  Select,
  SelectContent,
  SelectItem,
  SelectTrigger,
  SelectValue,
} from '../../redesign/select';
import type { Formula, FormulaUnit } from '../../dashboards/dashboard-v1';
import {
  dependents,
  FORMULA_UNITS,
  removeFormula,
  updateFormula,
  type MetricsModel,
} from '../../telemetry/explore-metrics';
import { cn } from '../../cn';
import { builderInput } from './metrics-ui';
import { formulaWords, shownExpression, writtenExpression } from './metrics-words';
import { isPlainEnter } from './plain-enter';

/** The hover note on a formula: how it names the queries, with an example from this draft. */
function formulaHelp(model: MetricsModel, words: Map<string, string>): string {
  const named = model.queries.map((query) => words.get(query.name) ?? query.name);
  const lettered = model.queries.filter((query) => words.get(query.name) === query.name);
  const how = lettered.length
    ? `Name a query by its metric, or by its letter (${lettered.map((query) => query.name).join(', ')}) where two read the same metric or one has none yet.`
    : 'Name a query by its metric.';
  const example = named.length > 1 ? `${named[0]} / ${named[1]} * 100` : `${named[0]} * 2`;
  return `${how} Use + - * / and brackets. For example: ${example}`;
}

/**
 * One formula: its expression, written with each query's metric name (Struct's
 * formula, which names queries by letter, read and written through `metrics-words`), and its
 * unit. Typing waits for Run query or Enter; the text stays as typed while the draft follows it.
 */
export function FormulaRow({
  model,
  formula,
  edit,
  run,
}: {
  model: MetricsModel;
  formula: Formula;
  edit: (model: MetricsModel) => void;
  run: () => void;
}) {
  const words = formulaWords(model);
  const shown = shownExpression(words, formula.expression);
  const [typed, setTyped] = useState<string | null>(null);
  // What was typed stays while it still means the draft's expression; a change elsewhere shows anew.
  const text =
    typed !== null && writtenExpression(words, typed) === formula.expression ? typed : shown;
  const several = model.formulas.length > 1;
  const label = several ? `Formula ${formula.name}` : 'Formula';
  const users = dependents(model, formula.name);
  return (
    <div role="group" aria-label={label} className="flex min-w-0 flex-wrap items-center gap-2">
      <span className="text-ink-mid inline-flex shrink-0 items-center gap-1 text-[12px]">
        {several ? `Formula ${formula.name}` : 'Formula'}
        <InfoMark label="How a formula names queries">{formulaHelp(model, words)}</InfoMark>
      </span>
      <input
        type="text"
        aria-label={label}
        value={text}
        spellCheck={false}
        autoComplete="off"
        onChange={(event) => {
          setTyped(event.target.value);
          edit(
            updateFormula(model, formula.name, {
              ...formula,
              expression: writtenExpression(words, event.target.value),
            })
          );
        }}
        onKeyDown={(event) => {
          if (isPlainEnter(event)) {
            event.preventDefault();
            run();
          }
        }}
        className={cn(builderInput, 'flex-[999_1_260px]')}
      />
      <span className="text-ink-mid shrink-0 text-[12px]">Unit</span>
      <Select
        value={formula.unit}
        onValueChange={(unit) =>
          edit(updateFormula(model, formula.name, { ...formula, unit: unit as FormulaUnit }))
        }
      >
        <SelectTrigger
          size="sm"
          aria-label={`Unit of the ${label.toLowerCase()}`}
          className="h-8 w-28 flex-none font-mono text-[12px]"
        >
          <SelectValue />
        </SelectTrigger>
        <SelectContent>
          {FORMULA_UNITS.map((unit) => (
            <SelectItem key={unit} value={unit} className="font-mono">
              {unit}
            </SelectItem>
          ))}
        </SelectContent>
      </Select>
      <button
        type="button"
        aria-label={`Remove the ${label.toLowerCase()}`}
        title={
          users.length
            ? `${users.join(', ')} uses ${formula.name}`
            : `Remove the ${label.toLowerCase()}`
        }
        disabled={users.length > 0}
        className={quietIconButton}
        onClick={() => edit(removeFormula(model, formula.name))}
      >
        <X aria-hidden className="size-3.5" />
      </button>
    </div>
  );
}
