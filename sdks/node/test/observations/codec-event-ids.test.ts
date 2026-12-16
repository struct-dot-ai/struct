import { expect, it } from 'vitest';
import { encodeBatch, EventRecord, SharedSpanIds, type Entry } from '../../src/observations/runtime/core/codec.js';

const entry: Entry = {
  key: 'event', kind: 0, id: new Uint8Array(32).fill(1), signature: [],
  observationId: 'event', revision: 1, functionName: null, filePath: null, line: null,
};
const trace = '0123456789abcdef0123456789abcdef';
const span = '0102030405060708';

function encode(records: EventRecord[]) {
  return encodeBatch({ stream: new Uint8Array(16), resource: [], schemaUrl: '' }, 1, new Uint8Array(16), 0n,
    records, records.length, { reasons: [], counters: [] });
}

it('copies event IDs in order, retains case-sensitive trace slots, and never reuses malformed IDs', () => {
  const otherTrace = 'a123456789abcdef0123456789abcdef';
  const enclosingTrace = 'b123456789abcdef0123456789abcdef';
  const enclosingSpan = '8192a3b4c5d6e7f8';
  const enclosing = new SharedSpanIds(enclosingTrace, span, 0x198);
  enclosing.assign(Buffer.from(enclosingSpan + enclosingTrace, 'hex'), 0);
  const otherSpan = 'ffff001122334455';
  const lastSpan = '0000000000000002';
  const rows = [
    new EventRecord(entry, 100, trace, span, 0x123, []),
    new EventRecord(entry, 100, trace.toUpperCase(), otherSpan.toUpperCase(), 0, []),
    new EventRecord(entry, 100, otherTrace, otherSpan.slice(0, -1) + 'g', 7, []),
    new EventRecord(entry, 100, otherTrace.slice(0, -1) + 'ζ', span, 7, [], enclosing),
    new EventRecord(entry, 100, '0'.repeat(32), span, 7, []),
    new EventRecord(entry, 100, otherTrace, '0'.repeat(16), 7, []),
    new EventRecord(entry, 100, otherTrace, otherSpan, 0xaf, [], enclosing),
    new EventRecord(entry, 100, trace, lastSpan, 0x80, []),
  ];
  const encoded = encode(rows);
  expect(encoded).toMatchObject({ taken: rows.length, carried: 0 });
  const tablesAndFrames = Buffer.from([
    '04', trace, trace, enclosingTrace, otherTrace,
    '08',
    `000d000001${span}2300`,
    `000d000002${otherSpan}0000`,
    '000400000000',
    `0015000003${enclosingSpan}9801${enclosingSpan}`,
    '000400000000',
    '000400000000',
    `0015000004${otherSpan}af01${enclosingSpan}`,
    `000d000001${lastSpan}8000`,
  ].join(''), 'hex');
  expect(Buffer.from(encoded!.bytes).subarray(-tablesAndFrames.length)).toEqual(tablesAndFrames);
});

it('rolls back the trace and definition slots of an event that cannot be written', () => {
  const good = new EventRecord(entry, 100, trace, span, 1, []);
  const bad = new EventRecord({ ...entry, key: 'bad', signature: [0] }, 100, trace.toUpperCase(), span, 1, [NaN]);
  expect(encode([good, bad, good])).toEqual(encode([good]));
  expect(encode([bad, good])).toEqual({ bytes: new Uint8Array(), taken: 1, carried: 0 });
});
