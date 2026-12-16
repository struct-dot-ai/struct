import { expect, it } from 'vitest';
import { encodeBatch, EventRecord, Writer, type Entry } from '../../src/observations/runtime/core/codec.js';

const utf8 = new TextEncoder();

function reference(value: string): Uint8Array {
  const bytes = utf8.encode(value);
  const out: number[] = [];
  let n = bytes.length;
  while (n >= 128) {
    out.push((n % 128) | 128);
    n = Math.floor(n / 128);
  }
  out.push(n, ...bytes);
  return Uint8Array.from(out);
}

const samples: string[] = ['', 'a', 'é', '€', '😀', '\uD800', 'a\uDC00b', 'naïve – 東京 😀'];
for (const unit of ['a', 'é', '€', '\uD800']) {
  for (const length of [41, 42, 43, 44]) samples.push(unit.repeat(length));
}
// A surrogate pair across the 42/43 boundary, and strings of exactly 42 and 43 UTF-16 units.
samples.push('😀'.repeat(21), 'a' + '😀'.repeat(21), '😀'.repeat(21) + 'a', 'a'.repeat(41) + '😀', 'a'.repeat(40) + '😀');

it.each(samples.map((value) => [value.length, value]))('writes %i UTF-16 units of text as its varint length and UTF-8', (_length, value) => {
  const writer = new Writer(4);
  writer.u8(7);
  writer.text(value);
  writer.u8(9);
  expect(Array.from(writer.finish())).toEqual([7, ...reference(value), 9]);
});

it('finishes in an array of exactly the bytes written, so a charge covers what delivery holds', () => {
  const writer = new Writer(64);
  writer.text('x'.repeat(100));
  const bytes = writer.finish();
  expect(bytes.byteLength).toBe(101);
  expect(bytes.buffer.byteLength).toBe(101);
  const entry: Entry = {
    key: 'event', kind: 0, id: new Uint8Array(32).fill(1), signature: [],
    observationId: 'event', revision: 1, functionName: null, filePath: null, line: null,
  };
  const records = [new EventRecord(entry, 100, '0123456789abcdef0123456789abcdef', '0102030405060708', 0x123, [])];
  const batch = encodeBatch({ stream: new Uint8Array(16), resource: [['service.name', { tag: 3, value: 'naïve – 東京 😀' }]], schemaUrl: '' },
    1, new Uint8Array(16), 0n, records, 1, { reasons: [], counters: [] });
  expect(batch?.taken).toBe(1);
  expect(batch!.bytes.buffer.byteLength).toBe(batch!.bytes.byteLength);
});
