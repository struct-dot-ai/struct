import type { CutCredit } from '../delivery.js';
import { append } from '../primordials.js';
import { MAX_BATCH_BYTES, MAX_DEFINITIONS, metricEntryBytes, metricFrameBase, metricPointBytes,
  type BatchContents, type Encoded, type Entry, type Header, type PointRecord } from './codec.js';

export interface CutDelivery {
  reserveCut(sizes: readonly number[]): CutCredit | undefined;
  publishCut(credit: CutCredit, indices: readonly number[], contents?: readonly BatchContents[]): void;
  releaseCut(credit: CutCredit): void;
  offerCut(credit: CutCredit, batch: Uint8Array | null): void;
  canReserveCut(): boolean;
}

export interface FundedFrame {
  entries: Record<string, boolean>;
  entryCount: number;
  count: number;
  rawBytes: number;
  points: PointRecord[];
}

export class MetricCut {
  readonly frames: FundedFrame[] = [];
  private readonly base: number;
  private readonly entrySizes: Record<string, number> = { __proto__: null } as unknown as Record<string, number>;

  constructor(header: Header, private readonly records: number, private readonly frameLimit: number) {
    this.base = metricFrameBase(header);
  }

  include(entry: Entry, buckets: number, attributes?: readonly unknown[] | Encoded): FundedFrame | undefined {
    let frame = this.frames.length === 0 ? undefined : this.frames[this.frames.length - 1];
    const record = metricPointBytes(entry.signature, buckets, attributes);
    const dictionary = this.entrySizes[entry.key] ??= metricEntryBytes(entry);
    if (record + dictionary + this.base > MAX_BATCH_BYTES) return undefined;
    if (frame === undefined || frame.count === this.records ||
      (!frame.entries[entry.key] && frame.entryCount === MAX_DEFINITIONS) ||
      frame.rawBytes + record + (frame.entries[entry.key] ? 0 : dictionary) > MAX_BATCH_BYTES) {
      if (this.frames.length === this.frameLimit) return undefined;
      frame = { entries: { __proto__: null } as unknown as Record<string, boolean>,
        rawBytes: this.base, count: 0, entryCount: 0, points: [] };
      append(this.frames, frame);
    }
    if (!frame.entries[entry.key]) {
      frame.entries[entry.key] = true;
      frame.rawBytes += dictionary;
      frame.entryCount++;
    }
    frame.rawBytes += record;
    frame.count++;
    return frame;
  }

  sizes(): number[] {
    const sizes: number[] = [];
    for (let i = 0; i < this.frames.length; i++) {
      const raw = this.frames[i].rawBytes;
      append(sizes, raw + ((raw + 7) >> 3) + ((raw + 63) >> 6) + 64);
    }
    return sizes;
  }
}
