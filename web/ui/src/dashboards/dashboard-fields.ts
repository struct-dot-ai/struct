import type { DashboardQueryDoc } from './dashboard-v1';

type FieldValue = { value: string; count?: number; share?: number };

function record(value: unknown): Record<string, unknown> | undefined {
  return value && typeof value === 'object' && !Array.isArray(value)
    ? (value as Record<string, unknown>)
    : undefined;
}

export function dashboardFields(query: DashboardQueryDoc, result: object, top: number) {
  const wire = record(result);
  const fields = record(wire?.fields);
  if (!fields) {
    return null;
  }

  const output = typeof query.output === 'string' ? query.output : query.output?.[0];
  const source = query.queries?.find(({ name }, _, queries) =>
    output ? name === output : queries.length === 1
  );
  const names = source?.select ?? Object.keys(fields);
  const metadata = record(wire?.top);
  const groups: Array<{ name: string; values: FieldValue[] | null }> = [];
  for (const name of names) {
    if (!Object.prototype.hasOwnProperty.call(fields, name)) {
      groups.push({ name, values: null });
      continue;
    }
    const values: unknown = fields[name];
    if (!Array.isArray(values) || !values.every((value) => typeof value === 'string')) {
      return null;
    }
    const entries =
      metadata && Object.prototype.hasOwnProperty.call(metadata, name) ? metadata[name] : undefined;
    const byValue = new Map<string, FieldValue>();
    if (Array.isArray(entries)) {
      for (const entry of entries) {
        const row = record(entry);
        if (typeof row?.value !== 'string') {
          continue;
        }
        const { count, share, value } = row;
        byValue.set(value, {
          value,
          count:
            typeof count === 'number' && Number.isSafeInteger(count) && count >= 0
              ? count
              : undefined,
          share: typeof share === 'number' && share >= 0 && share <= 1 ? share : undefined,
        });
      }
    }
    groups.push({
      name,
      values: values.slice(0, top).map((value: string) => byValue.get(value) ?? { value }),
    });
  }
  return groups;
}
