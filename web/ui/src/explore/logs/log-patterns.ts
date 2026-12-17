import {
  addFilterClause,
  combineFilter,
  declaresTemplate,
  facetClause,
  splitFilter,
  TEMPLATE_FIELD,
  templateDeclaration,
  type BuilderDocument,
  type ExploreDocument,
  type ExploreWindow,
} from '../../telemetry/explore-document';
import type { TableRow } from '../../telemetry/explore-results';
import { namesKey, renameKey, topLevelClauses, withoutClause } from './filter-clauses';

/** The patterns one read lists: the most logs first. */
export const PATTERN_LIMIT = 50;

/** How a pattern is made, as Struct QL's `template` (version 1) masks a log's message. */
export const PATTERN_RULE =
  'A pattern is a log’s severity and message with each word holding a digit replaced by <*>, each UUID by <uuid> and each IPv4 address by <ip>. Logs that read the same after that are counted together.';

/**
 * A log pattern: a severity and Struct QL's `template` of the message (UUIDs, IPv4 addresses and
 * every word holding a digit masked), so logs that differ only in their numbers and IDs are one.
 */
export type LogPattern = { severity: string; template: string };
export type PatternRow = LogPattern & { count: number };

/**
 * A document's filter as it reads once the pattern field is declared. Without the declaration a
 * field spelled `#template` is a log attribute, so where the filter reads it as a field it is
 * written `attributes.#template` to keep its meaning beside the declared field. A value spelled
 * `#template` (`tag = #template`, `tag IN (#template)`) is text either way and stays as written.
 */
function declaredFilter(document: BuilderDocument): string {
  const { filter } = document.queries[0];
  const text = typeof filter === 'string' ? filter : '';
  return declaresTemplate(document.derived)
    ? text
    : renameKey(text, TEMPLATE_FIELD, `attributes.${TEMPLATE_FIELD}`);
}

/**
 * The patterns of a run's logs: one `table` read counting its logs by `severity_text` and the
 * body's template over the run's window, with the run's filter, the 50 with the most logs first.
 */
export function patternsDocument(run: BuilderDocument, window: ExploreWindow): ExploreDocument {
  const filter = declaredFilter(run);
  return {
    version: 'struct-condition/1',
    kind: 'query',
    result: 'table',
    range: { start: window.start, end: window.end },
    derived: [templateDeclaration],
    queries: [
      {
        name: 'logs',
        signal: 'logs',
        ...(filter ? { filter } : {}),
        aggregation: 'count()',
        groupBy: ['severity_text', TEMPLATE_FIELD],
        order: [{ by: 'logs', direction: 'desc' }],
        limit: PATTERN_LIMIT,
      },
    ],
  };
}

/** A table group's `name=value` pairs; `\` escapes a `\`, `|` or `=` in a name or a value. */
export function groupValues(group: string): Record<string, string> {
  const values: Record<string, string> = {};
  let name = '';
  let value = '';
  let inValue = false;
  for (let i = 0; i < group.length; i++) {
    let c = group[i];
    if (c === '|') {
      if (name || inValue) {
        values[name] = value;
      }
      name = '';
      value = '';
      inValue = false;
      continue;
    }
    if (c === '=' && !inValue) {
      inValue = true;
      continue;
    }
    if (c === '\\' && i + 1 < group.length) {
      i++;
      c = group[i];
    }
    if (inValue) {
      value += c;
    } else {
      name += c;
    }
  }
  if (name || inValue) {
    values[name] = value;
  }
  return values;
}

/** The patterns a `table` read returned, in its order; a row without a template or a count is left out. */
export function readPatterns(rows: readonly TableRow[]): PatternRow[] {
  return rows.flatMap(({ group, values }) => {
    const groups = groupValues(group);
    const template = groups[TEMPLATE_FIELD] ?? '';
    const count = values.logs;
    return template && typeof count === 'number' && count > 0
      ? [{ severity: groups.severity_text ?? '', template, count }]
      : [];
  });
}

/**
 * A pattern's clause: `(severity_text = '<severity>' AND #template = '<template>')`, always with
 * the severity (`''` included), so the logs it keeps are only those its row counted. Struct QL
 * leaves out a group with an empty value, so a patterns read returns no row without a severity.
 */
export function patternClause({ severity, template }: LogPattern): string | null {
  const kept = facetClause(TEMPLATE_FIELD, template);
  const level = facetClause('severity_text', severity);
  return kept && level ? `(${level} AND ${kept})` : null;
}

const QUOTED = String.raw`'((?:[^'\\]|\\.)*)'`;
const PATTERN_CLAUSE = new RegExp(
  String.raw`^\(severity_text = ${QUOTED} AND #template = ${QUOTED}\)$`
);
const unquote = (text: string) => text.replace(/\\(.)/g, '$1');

/** The pattern a filter clause keeps, when it is one `patternClause` wrote. */
function clausePattern(clause: string): LogPattern | null {
  const match = PATTERN_CLAUSE.exec(clause);
  if (!match) {
    return null;
  }
  const pattern = { severity: unquote(match[1]), template: unquote(match[2]) };
  return patternClause(pattern) === clause ? pattern : null;
}

/** The pattern clause among the top-level clauses of the reader's own filter, and its pattern. */
function keptClause(filter: string): { pattern: LogPattern; clause: string } | null {
  for (const clause of topLevelClauses(filter) ?? []) {
    const pattern = clausePattern(clause);
    if (pattern) {
      return { pattern, clause };
    }
  }
  return null;
}

/**
 * The pattern a document keeps: a top-level clause `patternClause` wrote in a document that
 * declares the pattern field (without it, `#template` would name an attribute).
 */
export function keptPattern(document: ExploreDocument | undefined): LogPattern | null {
  const queries = document?.queries;
  const query: unknown = Array.isArray(queries) && queries.length === 1 ? queries[0] : null;
  if (
    !document ||
    !declaresTemplate(document.derived) ||
    typeof query !== 'object' ||
    query === null ||
    !('filter' in query) ||
    typeof query.filter !== 'string'
  ) {
    return null;
  }
  return keptClause(splitFilter(query.filter).filter)?.pattern ?? null;
}

/**
 * The draft keeping `pattern`: its clause joins the reader's filter with `AND`, in place of a
 * pattern it kept before, and the document declares the pattern field.
 */
export function withPattern(draft: BuilderDocument, pattern: LogPattern): BuilderDocument | null {
  const clause = patternClause(pattern);
  if (!clause) {
    return null;
  }
  const [query] = draft.queries;
  const parts = splitFilter(declaredFilter(draft));
  // Only a document that declares the field keeps a pattern; otherwise `#template` was an attribute.
  const before = declaresTemplate(draft.derived) ? keptClause(parts.filter) : null;
  const own = (before && withoutClause(parts.filter, before.clause)) ?? parts.filter;
  return {
    ...draft,
    // Struct QL takes `derived` from version 1 on, which is version 0 plus additions.
    ...(draft.version === 'struct-condition/0' ? { version: 'struct-condition/1' as const } : {}),
    derived: [templateDeclaration],
    queries: [{ ...query, filter: combineFilter(parts.service, addFilterClause(own, clause)) }],
  };
}

/**
 * The draft without its kept pattern's clause; it stops declaring the pattern field once no
 * clause names it.
 */
export function withoutPattern(draft: BuilderDocument): BuilderDocument {
  const [query] = draft.queries;
  const parts = splitFilter(typeof query.filter === 'string' ? query.filter : '');
  const before = keptClause(parts.filter);
  const own = (before && withoutClause(parts.filter, before.clause)) ?? parts.filter;
  const filter = combineFilter(parts.service, own);
  const { derived, ...rest } = draft;
  return {
    ...rest,
    ...(derived && namesKey(filter, TEMPLATE_FIELD) ? { derived } : {}),
    queries: [{ ...query, filter: filter || undefined }],
  };
}

/** Two patterns are the same when their severity and template are. */
export function samePattern(a: LogPattern | null, b: LogPattern | null): boolean {
  return a !== null && b !== null && a.severity === b.severity && a.template === b.template;
}
