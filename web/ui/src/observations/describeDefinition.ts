import type { ObservationDefinitionContent } from './source';

function object(value: unknown): Record<string, unknown> {
  return value && typeof value === 'object' && !Array.isArray(value)
    ? (value as Record<string, unknown>)
    : {};
}

const captureTypes = {
  int: 'whole number',
  float: 'number',
  bool: 'true or false',
  string: 'text',
};
const readRoots = {
  result: 'the return value',
  args: 'the arguments',
  exception: 'the exception',
  duration_s: 'the elapsed time',
  locals: 'local variables',
};
/** When in its function an observation runs (`at.event`), and when its span ends, in words. */
const HOOK_WORDS = { return: 'returns', enter: 'is called', unwind: 'exits with an exception' };
const word = (words: Record<string, string>, key: unknown) =>
  typeof key === 'string' && Object.prototype.hasOwnProperty.call(words, key)
    ? words[key]
    : undefined;
const items = (value: unknown): unknown[] => (Array.isArray(value) ? value : []);

/** When in its function the observation runs, in words ("returns"), or an empty string. */
export function hookWords(definition: ObservationDefinitionContent['definition']) {
  const { event } = object(definition.at ?? object(definition.start).at);
  return word(HOOK_WORDS, event) ?? '';
}

/** The function an observation hooks, as its definition names it. */
export function targetOf(definition: ObservationDefinitionContent['definition']) {
  const symbol = object(definition.target).symbol;
  return typeof symbol === 'string' ? symbol : 'the configured target';
}

/**
 * What an observation's definition does, in words:
 * where it runs, what it captures and what it sends. One observation's page shows these lines in
 * its rail under "What it does".
 */
export function describeDefinition(definition: ObservationDefinitionContent['definition']) {
  const target = targetOf(definition);
  const start = object(definition.start);
  const { event, operation } = object(definition.at ?? start.at);
  const hook = word(HOOK_WORDS, event);
  const { call, kind } = object(operation);
  const calls = typeof call === 'string' && (event === 'before' || event === 'after');
  const verb = kind === 'await_assignment' ? 'awaits' : 'calls';
  const point = event === 'before' ? 'Before' : 'After';
  const functionPoint = hook ? `When ${target} ${hook}` : `At a configured point in ${target}`;
  const runs = calls ? `${point} ${target} ${verb} ${call}` : functionPoint;
  const ends = items(object(definition.end).events)
    .map((event) => (event === 'after' ? 'completes' : word(HOOK_WORDS, event)))
    .filter(Boolean)
    .join(' or ');
  const phases = [definition, start, ...items(definition.on).map(object)];
  const captures = phases.flatMap((phase) =>
    Object.entries(object(phase.capture)).map(([alias, value]) => {
      const { read, type } = object(value);
      const path = object(read);
      const label = word(captureTypes, type);
      const from = 'literal' in path ? 'a literal' : word(readRoots, path.root);
      return `${alias}${label ? ` (${label})` : ''}${from ? ` from ${from}` : ''}`;
    })
  );
  const sends = phases.flatMap((phase) => {
    const emit = object(phase.emit);
    const output: Array<[string, unknown]> = [
      ['Event', emit.event],
      ['Span', emit.span],
      ['Span update', emit.span_update],
      ...items(emit.metrics).map<[string, unknown]>((metric) => ['Metric', metric]),
    ];
    return output
      .filter(([, signal]) => signal != null)
      .map(([label, signal]) => {
        const { name } = object(signal);
        return typeof name === 'string' ? `${label}: ${name}` : label;
      });
  });
  return [
    ['Runs', ends ? [runs, `Ends when ${calls ? 'the call' : target} ${ends}`] : [runs]],
    ['Captures', captures.length ? [...new Set(captures)] : ['No values captured']],
    ['Sends', sends.length ? [...new Set(sends)] : ['No output declared']],
  ] as const;
}
