import type { DashboardQueryDoc } from './dashboard-v1';

type Fields = Record<string, unknown>;

export type TableRows = {
  columns: Array<{ key: string; name: string; label: string }>;
  rows: Array<{ key: string; cells: unknown[] }>;
  truncated: boolean;
};

function isRecord(value: unknown): value is Fields {
  return value !== null && typeof value === 'object' && !Array.isArray(value);
}

function fieldValue(fields: Fields, name: string) {
  return Object.prototype.hasOwnProperty.call(fields, name) ? fields[name] : undefined;
}

function groupFields(group: string) {
  const fields = new Map<string, string>();
  let end = 0;
  for (const pair of group.matchAll(/((?:\\.|[^\\|=])+)=((?:\\.|[^\\|])*)(?:\||$)/gsy)) {
    fields.set(pair[1].replace(/\\(.)/gs, '$1'), pair[2].replace(/\\(.)/gs, '$1'));
    end += pair[0].length;
  }
  return end === group.length ? fields : null;
}

export function tableRows(query: DashboardQueryDoc, wire: object): TableRows | null {
  if (!isRecord(wire) || wire.ordered !== true || !Array.isArray(wire.rows)) {
    return null;
  }
  const input: unknown[] = wire.rows;
  const truncated = wire.truncated === true;
  if (query.result === 'raw') {
    const rows = [];
    const keys = new Set<string>();
    const counts = new Map<string, number>();
    for (const row of input) {
      if (!isRecord(row) || typeof row.id !== 'string' || !isRecord(row.fields)) {
        return null;
      }
      const copy = counts.get(row.id) ?? 0;
      counts.set(row.id, copy + 1);
      Object.keys(row.fields).forEach((field) => keys.add(field));
      rows.push({ key: JSON.stringify([row.id, copy]), fields: row.fields });
    }
    const output = typeof query.output === 'string' ? query.output : query.output?.[0];
    const select = (
      output ? query.queries?.find(({ name }) => name === output) : query.queries?.[0]
    )?.select;
    const names = select?.length && !select.includes('*') ? [...new Set(select)] : [...keys];
    return {
      columns: names.map((name) => ({ key: `field:${name}`, name, label: name })),
      rows: rows.map(({ key, fields }) => ({
        key,
        cells: names.map((name) => fieldValue(fields, name)),
      })),
      truncated,
    };
  }
  if (query.result !== 'table') {
    return null;
  }
  const rows = [];
  const groups = new Set<string>();
  const outputs = new Set<string>();
  for (const row of input) {
    if (!isRecord(row) || typeof row.group !== 'string' || !isRecord(row.values)) {
      return null;
    }
    const labels = groupFields(row.group);
    if (!labels) {
      return null;
    }
    labels.forEach((_, name) => groups.add(name));
    Object.keys(row.values).forEach((name) => outputs.add(name));
    rows.push({ key: row.group, labels, values: row.values });
  }
  const groupNames = [...groups];
  const outputNames = [...outputs];
  const occupied = new Set([...groupNames, ...outputNames]);
  function column(name: string, kind: 'group' | 'value') {
    let label = name;
    // Expose the unit in percentile outputs without changing sort keys or raw field names.
    if (kind === 'value' && /^p[0-9]{1,3}_(ms|s|us|ns)$/.test(name)) {
      const [percentile, unit] = name.split('_');
      const heading = `${percentile.toUpperCase()} (${unit})`;
      if (!occupied.has(heading)) {
        label = heading;
      }
    }
    if (groups.has(name) && outputs.has(name)) {
      const base = `${name} (${kind})`;
      label = base;
      for (let suffix = 2; occupied.has(label); suffix++) {
        label = `${base} ${suffix}`;
      }
      occupied.add(label);
    }
    return { key: `${kind}:${name}`, name, label };
  }
  return {
    columns: [
      ...groupNames.map((name) => column(name, 'group')),
      ...outputNames.map((name) => column(name, 'value')),
    ],
    rows: rows.map(({ key, labels, values }) => ({
      key,
      cells: [
        ...groupNames.map((name) => labels.get(name)),
        ...outputNames.map((name) => fieldValue(values, name)),
      ],
    })),
    truncated,
  };
}

export function tableCell(value: unknown) {
  if (typeof value === 'string' || typeof value === 'number' || typeof value === 'boolean') {
    return String(value);
  }
  return value == null ? '—' : (JSON.stringify(value) ?? '—');
}
