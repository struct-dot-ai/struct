import { epochMicros } from '../charts/telemetry-chart-time';
import { tableCell, type TableRows } from './dashboard-table';

/**
 * A table panel's sort: a column, by its key, and which way. It is view state: it
 * orders the rows the panel already holds and is never saved or sent.
 */
export type TableSort = { column: string; descending: boolean };
export type ColumnKind = 'number' | 'time' | 'text';

const NUMBER = /^[+-]?(?:\d+(?:\.\d*)?|\.\d+)(?:e[+-]?\d+)?$/i;
const TIME = /^\d{4}-\d{2}-\d{2}[T ]\d{2}:\d{2}/;
const text = new Intl.Collator('en', { numeric: true, sensitivity: 'base' });

const missing = (value: unknown) => value === undefined || value === null || value === '';

function instant(value: unknown) {
  if (typeof value !== 'string' || !TIME.test(value)) {
    return undefined;
  }
  const micros = epochMicros(value.replace(' ', 'T'));
  if (micros !== undefined) {
    return Number(micros);
  }
  const parsed = Date.parse(value);
  return Number.isFinite(parsed) ? parsed * 1000 : undefined;
}

function number(value: unknown) {
  if (typeof value === 'number') {
    return Number.isNaN(value) ? undefined : value;
  }
  return typeof value === 'string' && NUMBER.test(value.trim()) ? Number(value) : undefined;
}

/** A column is numbers or times when every cell that has a value is one; else it is text. */
export function columnKind(values: readonly unknown[]): ColumnKind {
  const present = values.filter((value) => !missing(value));
  if (!present.length) {
    return 'text';
  }
  if (present.every((value) => number(value) !== undefined)) {
    return 'number';
  }
  if (present.every((value) => instant(value) !== undefined)) {
    return 'time';
  }
  return 'text';
}

/** The first press sorts numbers and times largest and newest first, text from A; the next reverses. */
export function nextSort(current: TableSort | null, column: string, kind: ColumnKind): TableSort {
  if (current?.column === column) {
    return { column, descending: !current.descending };
  }
  return { column, descending: kind !== 'text' };
}

/**
 * The rows in the sort's order: numbers as numbers, times as times, text in natural order ignoring
 * case. Empty cells go last either way, and equal cells keep the order the server returned.
 */
export function sortedRows(data: TableRows, sort: TableSort | null): TableRows['rows'] {
  const index = sort ? data.columns.findIndex(({ key }) => key === sort.column) : -1;
  if (!sort || index < 0) {
    return data.rows;
  }
  const kind = columnKind(data.rows.map(({ cells }) => cells[index]));
  const keyOf = (value: unknown): number | string | undefined => {
    if (missing(value)) {
      return undefined;
    }
    if (kind === 'number') {
      return number(value);
    }
    if (kind === 'time') {
      return instant(value);
    }
    return tableCell(value);
  };
  const keyed = data.rows.map((row, order) => ({ row, order, key: keyOf(row.cells[index]) }));
  keyed.sort((a, b) => {
    if (a.key === undefined || b.key === undefined) {
      if (a.key === b.key) {
        return a.order - b.order;
      }
      return a.key === undefined ? 1 : -1;
    }
    const order =
      typeof a.key === 'number' && typeof b.key === 'number'
        ? a.key - b.key
        : text.compare(String(a.key), String(b.key));
    return (sort.descending ? -order : order) || a.order - b.order;
  });
  return keyed.map(({ row }) => row);
}
