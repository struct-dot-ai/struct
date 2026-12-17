import {
  compareNames,
  FORMULA_OPERAND,
  outputGroupKeys,
  outputNames,
  type MetricsModel,
} from '../../telemetry/explore-metrics';
import type { MetricOutput } from '../../telemetry/metric-series';

type Named = Pick<MetricsModel, 'queries' | 'formulas' | 'compare'>;

/** A metric name a formula can use as a word: no operator or space inside it. */
const WORD = /^[A-Za-z_][A-Za-z0-9_.]*$/;

/**
 * The words the Metrics tab uses for each query and comparison copy (query rows carry no
 * letters; a formula names a query by its metric, and by its letter only when another query
 * reads the same metric). A query with no metric yet, or a metric name a formula can't hold,
 * keeps its letter; a copy is its query's word and the copy's suffix (`_1d`), unless the document
 * already uses that name (a formula called `cpu_1d`), when it keeps its own. Formulas keep their
 * own names. Two names that would read the same keep their letters.
 */
export function formulaWords(model: Named): Map<string, string> {
  const counts = new Map<string, number>();
  for (const query of model.queries) {
    if (query.metric) {
      counts.set(query.metric.metric, (counts.get(query.metric.metric) ?? 0) + 1);
    }
  }
  const copies = compareNames(model);
  const taken = new Set([
    ...model.queries.map(({ name }) => name),
    ...Object.values(copies),
    ...model.formulas.map(({ name }) => name),
  ]);
  const words = new Map<string, string>();
  for (const query of model.queries) {
    const metric = query.metric?.metric;
    const word =
      metric && counts.get(metric) === 1 && WORD.test(metric) && !taken.has(metric)
        ? metric
        : query.name;
    words.set(query.name, word);
    const copy = copies[query.name];
    if (copy) {
      const alias = word === query.name ? copy : word + copy.slice(query.name.length);
      words.set(copy, taken.has(alias) ? copy : alias);
    }
  }
  const seen = new Map<string, number>();
  for (const word of words.values()) {
    seen.set(word, (seen.get(word) ?? 0) + 1);
  }
  for (const [name, word] of words) {
    if (word !== name && (seen.get(word) ?? 0) > 1) {
      words.set(name, name);
    }
  }
  return words;
}

/** A formula's expression as the tab shows it: each query and copy by its word. */
export function shownExpression(words: Map<string, string>, expression: string): string {
  return expression.replace(FORMULA_OPERAND, (name) => words.get(name) ?? name);
}

const escape = (text: string) => text.replace(/[.*+?^${}()|[\]\\]/g, '\\$&');

/**
 * What a typed formula means in the document: each word read back to its query's name. A letter
 * typed for a query stays as written, since the document uses letters too.
 */
export function writtenExpression(words: Map<string, string>, text: string): string {
  const names = new Map<string, string>();
  for (const [name, word] of words) {
    if (word !== name) {
      names.set(word, name);
    }
  }
  if (!names.size) {
    return text;
  }
  const alternatives = [...names.keys()].sort((a, b) => b.length - a.length).map(escape);
  const pattern = new RegExp(`(?<![\\w.])(?:${alternatives.join('|')})(?![\\w.])(?!\\s*\\()`, 'g');
  return text.replace(pattern, (word) => names.get(word) ?? word);
}

/** What one output is called on the Show line and in a chart's name. */
export function outputWord(model: Named, words: Map<string, string>, name: string): string {
  if (words.has(name)) {
    return words.get(name) ?? name;
  }
  return model.formulas.length === 1 && model.formulas[0].name === name ? 'Formula' : name;
}

/**
 * The chart's name, for a panel or a monitor: what it shows, by what the shown outputs group (they
 * group alike, or the tab doesn't run). One query reads "p95 http.server.duration by
 * service.name"; several list their words.
 */
export function chartName(model: MetricsModel): string {
  const words = formulaWords(model);
  const shown = outputNames(model).filter(
    (name) => !Object.values(compareNames(model)).includes(name)
  );
  const what = shown
    .map((name) => {
      const query = model.queries.find((candidate) => candidate.name === name);
      if (query?.metric && shown.length === 1) {
        const { time, space, metric } = query.metric;
        return [time === 'rate' ? 'rate' : null, space, metric].filter(Boolean).join(' ');
      }
      return outputWord(model, words, name);
    })
    .join(' and ');
  const [drawn] = outputNames(model);
  const groups = (drawn === undefined ? undefined : outputGroupKeys(model).get(drawn)) ?? [];
  return [what || 'Metrics', groups.length ? `by ${groups.join(', ')}` : '']
    .filter(Boolean)
    .join(' ');
}

/**
 * The run's outputs labelled in the tab's words, for the legend, the table and the last values:
 * a query by its metric (and its letter where two queries read the same metric), a formula by its
 * expression in those words. A comparison copy keeps its query's label; the chart adds the shift.
 */
export function shownLabels(model: MetricsModel, outputs: MetricOutput[]): MetricOutput[] {
  const words = formulaWords(model);
  return outputs.map((output) => {
    const query = model.queries.find(({ name }) => name === (output.source ?? output.name));
    if (query) {
      const word = words.get(query.name) ?? query.name;
      const metric = query.metric?.metric;
      return { ...output, label: metric && word !== metric ? `${word} · ${metric}` : word };
    }
    const formula = model.formulas.find(({ name }) => name === output.name);
    if (formula) {
      const word = outputWord(model, words, formula.name);
      return {
        ...output,
        label: formula.expression
          ? `${word} = ${shownExpression(words, formula.expression)}`
          : word,
      };
    }
    return output;
  });
}
