import { describe, expect, it } from 'vitest';
import { starterTraces, traceColumns } from '../../telemetry/explore-document';
import { durationText, fitsSpanList, startText, traceCountDocument } from './traces-documents';

const window = {
  start: '2026-11-28T10:00:00.654322Z',
  end: '2026-11-28T11:00:00.654322Z',
  span: 3_600_000_000n,
};
const spanRow = { id: 'a', fields: { timestamp: '2026-11-28T10:30:00.1Z', trace_id: 't' } };

describe('traceCountDocument', () => {
  it('counts distinct traces in Traces mode and spans in Spans mode, with the filter and window', () => {
    expect(traceCountDocument("status = 'error'", window, true)).toEqual({
      version: 'struct-condition/1',
      kind: 'query',
      result: 'time_series',
      step: '1m',
      range: { start: window.start, end: window.end },
      queries: [
        {
          name: 'spans',
          signal: 'traces',
          filter: "status = 'error'",
          aggregation: 'count_distinct(trace_id)',
        },
      ],
    });
    expect(traceCountDocument(undefined, window, false).queries).toEqual([
      { name: 'spans', signal: 'traces', aggregation: 'count()' },
    ]);
  });
});

describe('fitsSpanList', () => {
  const columns = traceColumns.map(([field]) => field as string);
  const select = (fields: string[], signal = 'traces') => ({
    ...starterTraces(undefined, 'spans'),
    queries: [{ name: 'spans', signal, select: fields }],
  });

  it('takes the Spans starter’s columns in any order', () => {
    expect(fitsSpanList(starterTraces(undefined, 'spans'), [spanRow])).toBe(true);
    expect(fitsSpanList(select([...columns].reverse()), [spanRow])).toBe(true);
  });

  it('leaves a narrower or wider selection, every column, other signals and rows without a start to the raw table', () => {
    // Without the span's name every row would read "—"; without its ids nothing could open.
    expect(fitsSpanList(select(['timestamp', 'trace_id', 'kind']), [spanRow])).toBe(false);
    expect(fitsSpanList(select(columns.filter((field) => field !== 'span.name')), [spanRow])).toBe(
      false
    );
    expect(fitsSpanList(select(columns.filter((field) => field !== 'span_id')), [spanRow])).toBe(
      false
    );
    expect(fitsSpanList(select([...columns, 'SpanAttributes']), [spanRow])).toBe(false);
    expect(fitsSpanList(select([...columns.slice(1), columns[1]]), [spanRow])).toBe(false);
    expect(fitsSpanList(select(['*']), [spanRow])).toBe(false);
    expect(fitsSpanList(select(columns, 'logs'), [spanRow])).toBe(false);
    expect(fitsSpanList(select(columns), [{ id: 'b', fields: { trace_id: 't' } }])).toBe(false);
  });
});

describe('list text', () => {
  it('writes a start in UTC to the millisecond and leaves an unreadable one as it came', () => {
    expect(startText('2026-11-28T10:30:00.123456Z')).toBe('Nov 28 10:30:00.123Z');
    expect(startText('2026-01-02T00:00:00Z')).toBe('Jan 2 00:00:00.000Z');
    expect(startText('soon')).toBe('soon');
  });

  it('writes durations in milliseconds below a second and in seconds above', () => {
    expect(durationText(240.5)).toBe('240.5 ms');
    expect(durationText(0.0004)).toBe('0 ms');
    expect(durationText(1500)).toBe('1.5 s');
    expect(durationText(Number.NaN)).toBe('');
  });
});
