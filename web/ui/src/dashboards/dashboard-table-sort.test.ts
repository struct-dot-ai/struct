import { describe, expect, it } from 'vitest';
import { columnKind, nextSort, sortedRows } from './dashboard-table-sort';
import type { TableRows } from './dashboard-table';

function table(cells: unknown[][]): TableRows {
  return {
    columns: [
      { key: 'group:route', name: 'route', label: 'route' },
      { key: 'value:hits', name: 'hits', label: 'hits' },
      { key: 'field:timestamp', name: 'timestamp', label: 'timestamp' },
    ],
    rows: cells.map((row, index) => ({ key: `row-${index}`, cells: row })),
    truncated: false,
  };
}

const keys = (rows: TableRows['rows']) => rows.map(({ key }) => key);

describe('sorting a table panel by a column', () => {
  const data = table([
    ['/b', 3, '2026-12-08T10:00:00.000002Z'],
    ['/a10', 10, '2026-12-08T09:00:00Z'],
    ['/a9', '9', '2026-12-08T10:00:00.000001Z'],
    ['/c', null, undefined],
    ['/A', 3, '2026-12-07T23:59:59Z'],
  ]);

  it('knows numbers, times and text by every cell that has a value', () => {
    expect(columnKind([3, '9', null, '', 1.5e3])).toBe('number');
    expect(columnKind(['2026-12-08T10:00:00Z', '2026-12-08 09:00:00', undefined])).toBe('time');
    expect(columnKind(['/a', 3])).toBe('text');
    expect(columnKind([null, undefined])).toBe('text');
    expect(columnKind([true, false])).toBe('text');
  });

  it('sorts numbers as numbers, largest first, and the other way on a second press', () => {
    const first = nextSort(null, 'value:hits', 'number');
    expect(first).toEqual({ column: 'value:hits', descending: true });
    expect(keys(sortedRows(data, first))).toEqual(['row-1', 'row-2', 'row-0', 'row-4', 'row-3']);
    const second = nextSort(first, 'value:hits', 'number');
    expect(second).toEqual({ column: 'value:hits', descending: false });
    // Empty cells stay last either way; equal values keep the server's order.
    expect(keys(sortedRows(data, second))).toEqual(['row-0', 'row-4', 'row-2', 'row-1', 'row-3']);
  });

  it('sorts times as instants, to the microsecond, newest first', () => {
    const sort = nextSort(null, 'field:timestamp', 'time');
    expect(keys(sortedRows(data, sort))).toEqual(['row-0', 'row-2', 'row-1', 'row-4', 'row-3']);
  });

  it('sorts text from A in natural order, ignoring case, and keeps ties stable', () => {
    const sort = nextSort(null, 'group:route', 'text');
    expect(sort.descending).toBe(false);
    // `/A` and `/a…` compare by letter first; `/a9` comes before `/a10`.
    expect(keys(sortedRows(data, sort))).toEqual(['row-4', 'row-2', 'row-1', 'row-0', 'row-3']);
    expect(keys(sortedRows(data, { ...sort, descending: true }))).toEqual([
      'row-3',
      'row-0',
      'row-1',
      'row-2',
      'row-4',
    ]);
  });

  it('leaves the server order alone without a sort or for a column it no longer has', () => {
    expect(sortedRows(data, null)).toBe(data.rows);
    expect(sortedRows(data, { column: 'value:gone', descending: true })).toBe(data.rows);
  });
});
