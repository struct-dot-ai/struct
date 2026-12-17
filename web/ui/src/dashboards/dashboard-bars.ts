import type { DashboardQueryDoc } from './dashboard-v1';
import { groupFields } from '../telemetry/telemetry-group-fields';

type GroupField = [name: string, value: string];
type Category = { key: string; fields: GroupField[]; value: number };

function record(value: unknown): value is Record<string, unknown> {
  return value !== null && typeof value === 'object' && !Array.isArray(value);
}

export function barsMeasures(query: DashboardQueryDoc) {
  const outputs = typeof query.output === 'string' ? [query.output] : query.output;
  if (outputs?.length) {
    return [...new Set(outputs)];
  }
  const fallback = query.formulas?.slice(-1)[0]?.name ?? query.queries?.[0]?.name;
  return fallback ? [fallback] : [];
}

function canSum(query: DashboardQueryDoc, measure: string) {
  const source = query.queries?.find(({ name }) => name === measure);
  if (!source?.groupBy?.length || source.perEntity || source.signal === 'metrics') {
    return false;
  }
  const aggregation = source.aggregation?.trim() ?? 'count()';
  return /^count\s*\(\s*\)$/i.test(aggregation) || /^sum\s*\(\s*\S[\s\S]*\)$/i.test(aggregation);
}

export function rankedBars(
  query: DashboardQueryDoc,
  result: object,
  measure: string,
  cap: number,
  namesUnchecked: boolean
) {
  if (
    !record(result) ||
    !Array.isArray(result.rows) ||
    result.ordered !== (query.result === 'table')
  ) {
    return null;
  }
  const truncated = result.truncated === true || typeof result.nextCursor === 'string';
  const rows: unknown[] = result.rows;
  const groups = new Set<string>();
  const categories: Category[] = [];
  for (const row of rows) {
    if (
      !record(row) ||
      typeof row.group !== 'string' ||
      !record(row.values) ||
      groups.has(row.group)
    ) {
      return null;
    }
    groups.add(row.group);
    if (row.group === '') {
      return rows.length === 1 ? { kind: 'ungrouped' as const } : null;
    }
    const fields = groupFields(row.group);
    if (!fields?.length) {
      return null;
    }
    const value = row.values[measure];
    if (typeof value === 'number' && Number.isFinite(value)) {
      categories.push({ key: row.group, fields, value });
    }
  }
  if (query.result === 'scalar') {
    categories.sort((a, b) => b.value - a.value);
  }
  const visible = categories.slice(0, cap);
  const overflow = categories.slice(cap);
  const missing = rows.length - categories.length;
  const total =
    overflow.length && !truncated && !namesUnchecked && !missing && canSum(query, measure)
      ? overflow.reduce((sum, category) => sum + category.value, 0)
      : undefined;
  const other = total !== undefined && Number.isFinite(total) ? total : undefined;
  return {
    kind: 'ranked' as const,
    visible,
    other,
    hidden: overflow.length,
    missing,
    truncated,
  };
}
