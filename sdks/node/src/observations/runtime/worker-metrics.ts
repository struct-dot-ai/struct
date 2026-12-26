/**
 * What a worker thread measured, on its way to the main thread's metrics. The worker adds up each
 * series itself, in one of its block's two tables, and the main thread adds that to its own series
 * about once a second. So a function called very often neither fills the worker's memory nor costs
 * the main thread more, and what a frozen or terminated worker measured is there to be read.
 *
 * A table holds one cell after another: a series' numbers, then its name and its attributes as a
 * batch carries them. A measurement copies all of the cell's numbers at once, so a worker that is
 * terminated never leaves half of one behind.
 */
import { saved, slice, utf8, viewLength } from './primordials.js';
import { Encoded, fields as writeFields, Writer } from './core/codec.js';
import { GAUGE, HISTOGRAM, type MetricAction, metricKey, seriesAttributes } from './core/core.js';
import { Exponential, MAX_SIZE } from './core/histogram.js';
import { TABLE_BYTES } from '../worker-threads.js';
import type { Block } from './worker-memory.js';

/** A cell's numbers: its size in doubles, the bytes of its name, and of its name and attributes. */
const SIZE = 0;
const NAME_BYTES = 1;
const TEXT_BYTES = 2;
/** What it holds: how many measurements, when the first and the last were made, and their sum, or a gauge's last value. */
const TYPE = 3;
const COUNT = 4;
const FIRST = 5;
const LAST = 6;
const VALUE = 7;
/** A `WIDE` value's lowest 32 bits. `VALUE` has the rest. */
const LOW = 8;
const NUMBERS = 9;
/** A histogram's cell has more of them. */
const MIN = 9;
const MAX = 10;
const ZERO = 11;
const SCALE = 12;
const OFFSET = 13;
const LENGTH = 14;
const BUCKETS = 15;
const HISTOGRAM_NUMBERS = BUCKETS + MAX_SIZE;

/** A cell's type: an integer a double holds exactly, any other number, a larger integer, or a histogram. */
const INTEGER = 0;
const DOUBLE = 1;
const WIDE = 2;
const BUCKETED = 3;

/** Characters of a metric's encoding ID, with which a cell's name starts. */
const ID_LENGTH = 64;
const encoder = new TextEncoder();

interface Cell {
  numbers: Float64Array;
  histogram: Exponential | null;
  /** What to copy where in the table: its numbers with each measurement, and its text with the first. */
  copy: [Float64Array, number];
  text: [Uint8Array, number] | undefined;
}

type Cells = Record<string, Cell | undefined>;

export class MetricWriter {
  /** The table this adds to, how much of it is in use, and its cells by metric and series key. */
  private table = -1;
  private used = 0;
  private metrics = { __proto__: null } as unknown as Record<string, Cells | undefined>;
  private readonly text = new Writer(256);
  private readonly doubles: Float64Array[];
  private readonly bytes: Uint8Array[];

  constructor(private readonly block: Block) {
    this.doubles = [block.doubles(0), block.doubles(1)];
    this.bytes = [block.bytes(0), block.bytes(1)];
  }

  /** Adds a measurement to its series. False when the table has no room for a new one. */
  add(action: MetricAction, amount: number | bigint, fields: readonly unknown[], at: number): boolean {
    const key = metricKey(fields, action.attributes, action.masked);
    for (;;) {
      const { table } = this.block;
      if (table !== this.table) {
        // The main thread took the other one.
        this.table = table;
        this.used = 0;
        this.metrics = { __proto__: null } as unknown as Record<string, Cells | undefined>;
      }
      const cells = (this.metrics[action.key] ??= { __proto__: null } as unknown as Cells);
      const known = cells[key];
      if (known !== undefined && measure(known, action, amount, at)) {
        if (this.write(known)) return true;
        continue;
      }
      const cell = this.newCell(action, key, fields);
      if (cell === undefined) return false;
      measure(cell, action, amount, at);
      if (!this.write(cell)) continue;
      // Not before it is in the table: an error on the way there, such as a full stack, leaves no gap.
      cells[key] = cell;
      return true;
    }
  }

  /**
   * Copies a cell into the table. False when the main thread took the table since `add` looked.
   * Nothing here allocates, so no garbage collection keeps the main thread from reading.
   */
  private write(cell: Cell): boolean {
    const { block, table } = this, { text } = cell;
    try {
      if (!block.openTable(table)) return false;
      saved.apply(saved.typedArraySet, this.doubles[table], cell.copy);
      if (text === undefined) return true;
      saved.apply(saved.typedArraySet, this.bytes[table], text);
      const used = cell.copy[1] + cell.numbers[SIZE];
      block.use(table, used);
      this.used = used;
      cell.text = undefined;
      return true;
    } finally {
      block.closeTable();
    }
  }

  /** A cell for after the last one, or undefined when it doesn't fit. */
  private newCell(action: MetricAction, key: string, fields: readonly unknown[]): Cell | undefined {
    const out = this.text;
    out.restart(16 * 1024, 256);
    const name = saved.apply(saved.textEncode, encoder, [action.key + key]) as Uint8Array;
    out.raw(name, viewLength(name));
    writeFields(out, action.entry.signature, seriesAttributes(action.masked, fields, action.attributes), false);
    const isHistogram = action.kind === HISTOGRAM, count = isHistogram ? HISTOGRAM_NUMBERS : NUMBERS;
    const at = this.used, size = count + ((out.n + 7) >> 3);
    if ((at + size) * 8 > TABLE_BYTES) return undefined;
    const numbers = new saved.Float64Array(count);
    numbers[SIZE] = size;
    numbers[NAME_BYTES] = viewLength(name);
    numbers[TEXT_BYTES] = out.n;
    numbers[TYPE] = isHistogram ? BUCKETED : INTEGER;
    return {
      numbers,
      // Its buckets are the last of the cell's numbers.
      histogram: isHistogram ? new Exponential(saved.apply(saved.typedArraySubarray, numbers, [BUCKETS]) as unknown as Float64Array) : null,
      copy: [numbers, at],
      text: [saved.apply(saved.typedArraySubarray, out.bytes, [0, out.n]) as Uint8Array, (at + count) * 8],
    };
  }
}

/**
 * Adds a measurement to a cell's numbers. False when an integer sum would no longer be exact: the
 * rest of the series goes into another cell then, and the main thread adds them up as it does its own.
 */
function measure(cell: Cell, action: MetricAction, amount: number | bigint, at: number): boolean {
  const { numbers, histogram } = cell;
  const first = numbers[COUNT] === 0;
  if (typeof amount === 'bigint' && amount >= -9007199254740991n && amount <= 9007199254740991n) amount = saved.Number(amount);
  if (histogram !== null) {
    const value = saved.Number(amount);
    if (value === 0) histogram.zero++;
    else histogram.record(value);
    numbers[VALUE] += value;
    numbers[MIN] = first || value < numbers[MIN] ? value : numbers[MIN];
    numbers[MAX] = first || value > numbers[MAX] ? value : numbers[MAX];
    numbers[ZERO] = histogram.zero;
    numbers[SCALE] = histogram.scale;
    numbers[OFFSET] = histogram.offset;
    numbers[LENGTH] = histogram.len;
  } else if (first || action.kind === GAUGE) {
    if (typeof amount === 'bigint') {
      numbers[TYPE] = WIDE;
      numbers[VALUE] = saved.Number(amount >> 32n);
      numbers[LOW] = saved.Number(amount & 0xffff_ffffn);
    } else {
      numbers[TYPE] = action.float ? DOUBLE : INTEGER;
      numbers[VALUE] = amount;
    }
  } else {
    if (numbers[TYPE] === WIDE || typeof amount === 'bigint') return false;
    const sum = numbers[VALUE] + amount;
    if (action.float) numbers[TYPE] = DOUBLE;
    else if (numbers[TYPE] === INTEGER && !saved.numberIsSafeInteger(sum)) return false;
    numbers[VALUE] = sum;
  }
  if (first) numbers[FIRST] = at;
  numbers[LAST] = at;
  numbers[COUNT]++;
  return true;
}

/** What a worker measured in one series since the last reading. */
export interface Measured {
  /** The metric's encoding ID, hex. */
  metric: string;
  /** The series' key in its metric, as `metricKey` makes it. */
  key: string;
  attributes: Encoded;
  count: number;
  first: number;
  last: number;
  /** The sum, or a gauge's last value. */
  value: number | bigint;
  float: boolean;
  histogram: MeasuredHistogram | null;
}

export interface MeasuredHistogram {
  min: number;
  max: number;
  zero: number;
  scale: number;
  offset: number;
  /** How many buckets there are, and their counts: in the table itself, to be read at once. */
  length: number;
  counts: Float64Array;
}

/** What the main thread does with it. */
export interface MetricTarget {
  /** Whether it has every metric in `measured`, or will never have more of them. If not, that waits for a later reading. */
  knows(block: Block, measured: Readonly<Record<number, Measured>>, count: number): boolean;
  measure(measured: Measured): void;
  refuse(reason: string, count: number, id: Uint8Array | undefined): void;
}

/** Hands over all that a worker measured until now. What it measures meanwhile waits in its other table. */
export function readMetrics(block: Block, target: MetricTarget): void {
  const last = block.table;
  for (let table = block.fullTable(); table !== undefined; table = block.fullTable()) {
    const numbers = block.doubles(table), bytes = block.bytes(table), used = block.used(table);
    const measured = { __proto__: null } as unknown as Record<number, Measured>;
    let at = 0, count = 0;
    for (let size = 0; at < used; at += size) {
      size = numbers[at + SIZE];
      if (!(size >= NUMBERS && size <= used - at)) break;
      measured[count++] = readCell(numbers, bytes, at);
    }
    // Asked only now that the worker adds to the other table. Before, it could still load a function and measure there.
    if (!target.knows(block, measured, count)) return;
    // First, so an error below never has the same measurements read twice. The worker adds here again only after a later call.
    block.clearTable(table);
    if (at < used) target.refuse('decode_failed', 1, undefined);
    for (let i = 0; i < count; i++) target.measure(measured[i]);
    // A worker that has ended may have left both.
    if (table === last && !block.ended) return;
  }
}

function readCell(numbers: Float64Array, bytes: Uint8Array, at: number): Measured {
  const type = numbers[at + TYPE], value = numbers[at + VALUE], count = numbers[at + COUNT];
  const from = (at + (type === BUCKETED ? HISTOGRAM_NUMBERS : NUMBERS)) * 8, length = numbers[at + TEXT_BYTES], named = numbers[at + NAME_BYTES];
  // A copy: the worker writes here again once the table is cleared.
  const text = new saved.Uint8Array(saved.apply(saved.typedArraySubarray, bytes, [from, from + length]) as Uint8Array);
  const name = utf8(saved.apply(saved.typedArraySubarray, text, [0, named]) as Uint8Array);
  const histogram = type !== BUCKETED ? null : {
    min: numbers[at + MIN], max: numbers[at + MAX], zero: numbers[at + ZERO], scale: numbers[at + SCALE], offset: numbers[at + OFFSET],
    length: numbers[at + LENGTH],
    counts: saved.apply(saved.typedArraySubarray, numbers, [at + BUCKETS, at + BUCKETS + MAX_SIZE]) as unknown as Float64Array,
  };
  return {
    metric: slice(name, 0, ID_LENGTH), key: slice(name, ID_LENGTH), attributes: new Encoded(text, named, length - named),
    count, first: numbers[at + FIRST], last: numbers[at + LAST],
    value: type === WIDE ? (saved.BigInt(value) << 32n) + saved.BigInt(numbers[at + LOW]) : value,
    float: type === DOUBLE, histogram,
  };
}
