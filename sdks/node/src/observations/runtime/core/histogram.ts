/**
 * Base-2 exponential histograms, as `exponential.rs` keeps them (OpenTelemetry Python 1.45.1's
 * mapping and rescaling, with its defaults): at most 160 buckets, starting at scale 20 and halving
 * the resolution until the values seen fit. A series starts every interval at scale 20.
 * Observation histograms take only non-negative values, so a series keeps a zero count and
 * positive buckets.
 */
import { append, saved } from '../primordials.js';

export const MAX_SIZE = 160;
export const MAX_SCALE = 20;
const MIN_SCALE = -10;
const MIN_NORMAL_EXPONENT = -1022;
const MAX_NORMAL_EXPONENT = 1023;
const MIN_POSITIVE = 2.2250738585072014e-308;
const INVERSE_LN_2 = 1 / 0.6931471805599453;

/**
 * The index of the bucket holding a positive, finite `value` at `scale`: bucket `i` holds
 * `(base^i, base^(i+1)]`, `base = 2^(2^-scale)`. Exactly OpenTelemetry's mapping.
 */
export function mapToIndex(value: number, scale: number): number {
  if (scale <= 0 ? value < MIN_POSITIVE : value <= MIN_POSITIVE) {
    if (scale > 0) return (MIN_NORMAL_EXPONENT << scale) - 1;
    const index = MIN_NORMAL_EXPONENT >> -scale;
    return -scale < 2 ? index - 1 : index;
  }
  // The binary exponent, and whether the value is an exact power of two (no mantissa bits).
  let exponent = saved.floor(saved.log2(value));
  if (2 ** exponent > value) exponent--;
  else if (2 ** (exponent + 1) <= value) exponent++;
  const exact = 2 ** exponent === value;
  if (scale <= 0) return (exact ? exponent - 1 : exponent) >> -scale;
  // An exact power of two is the upper edge of the bucket below.
  if (exact) return (exponent << scale) - 1;
  const maxNormal = ((MAX_NORMAL_EXPONENT + 1) << scale) - 1;
  const index = saved.floor(saved.log(value) * (INVERSE_LN_2 * (1 << scale)));
  return index >= maxNormal ? maxNormal : index;
}

/** How much coarser the scale must get for indexes `low..=high` to fit `MAX_SIZE` buckets. */
function scaleChange(low: number, high: number): number {
  let change = 0;
  while (high - low >= MAX_SIZE) {
    high >>= 1;
    low >>= 1;
    change++;
  }
  return change;
}

/** One series' histogram for the interval: `row` holds the counts of buckets `offset .. offset + len`. */
export class Exponential {
  scale = MAX_SCALE;
  zero = 0;
  offset = 0;
  len = 0;

  constructor(readonly row: Float64Array = new saved.Float64Array(MAX_SIZE)) {}

  /** Records one positive, finite value, first making the scale coarser until everything fits. */
  record(value: number): void {
    let index = mapToIndex(value, this.scale);
    if (this.len > 0) {
      const start = this.offset;
      const end = start + this.len - 1;
      const change = index < start ? scaleChange(index, end) : index > end ? scaleChange(start, index) : 0;
      if (change > 0) {
        this.downscale(change);
        index = mapToIndex(value, this.scale);
      }
    }
    this.add(index, 1);
  }

  /** Adds `len` buckets of another histogram, at the finest scale at which those of both fit. */
  merge(scale: number, offset: number, len: number, counts: Float64Array): void {
    if (len === 0) return;
    let common = this.len === 0 || scale < this.scale ? scale : this.scale;
    let low = offset >> (scale - common), high = (offset + len - 1) >> (scale - common);
    if (this.len > 0) {
      const start = this.offset >> (this.scale - common), end = (this.offset + this.len - 1) >> (this.scale - common);
      if (start < low) low = start;
      if (end > high) high = end;
    }
    common -= scaleChange(low, high);
    if (common < this.scale) this.downscale(this.scale - common);
    for (let i = 0; i < len; i++) if (counts[i] > 0) this.add((offset + i) >> (scale - common), counts[i]);
  }

  /** Counts into a bucket that fits beside those there are. */
  private add(index: number, count: number): void {
    const row = this.row;
    if (this.len === 0) {
      this.offset = index;
      this.len = 1;
    } else if (index < this.offset) {
      // Move the window's counts up to make room below.
      const shift = this.offset - index;
      for (let position = this.len - 1; position >= 0; position--) row[position + shift] = row[position];
      for (let position = 0; position < shift; position++) row[position] = 0;
      this.offset = index;
      this.len += shift;
    } else if (index - this.offset + 1 > this.len) {
      this.len = index - this.offset + 1;
    }
    row[index - this.offset] += count;
  }

  /** The scale a series that recorded only zeros reports, as OpenTelemetry's does: 0. */
  reportedScale(): number {
    return this.len === 0 ? 0 : this.scale;
  }

  /** The bucket counts, copied. */
  counts(): number[] {
    const out: number[] = [];
    for (let i = 0; i < this.len; i++) append(out, this.row[i]);
    return out;
  }

  /** Empty again, at the finest scale, for the next interval. */
  reset(): void {
    for (let i = 0; i < this.len; i++) this.row[i] = 0;
    this.scale = MAX_SCALE;
    this.zero = 0;
    this.offset = 0;
    this.len = 0;
  }

  /** Makes the buckets `change` times coarser, merging counts in place: a bucket's new position is never after its old one. */
  private downscale(change: number): void {
    const by = change < 31 ? change : 31;
    const row = this.row;
    const first = this.offset >> by;
    let len = 0;
    for (let position = 0; position < this.len; position++) {
      const count = row[position];
      row[position] = 0;
      const target = ((this.offset + position) >> by) - first;
      row[target] += count;
      if (target + 1 > len) len = target + 1;
    }
    this.offset = first;
    this.len = len;
    const scale = this.scale - by;
    this.scale = scale < MIN_SCALE ? MIN_SCALE : scale;
  }
}
