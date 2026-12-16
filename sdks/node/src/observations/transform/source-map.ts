/**
 * Composes the transform's own source map with a map from an earlier step.
 *
 * The transform only inserts text, so each of its mapped positions points at an
 * unchanged token of its input. Each one is traced through the earlier map to the
 * original source (greatest segment at or before the column on that line, as
 * other remappers do). Positions the earlier map doesn't cover stay unmapped.
 */
import { decode, encode, type SourceMapSegment } from '@jridgewell/sourcemap-codec';

export interface RawSourceMap {
  version: number;
  file?: string;
  sourceRoot?: string;
  sources: (string | null)[];
  sourcesContent?: (string | null)[];
  names: string[];
  mappings: string;
}

export function parseSourceMap(map: RawSourceMap | string): RawSourceMap {
  const parsed: unknown = typeof map === 'string' ? JSON.parse(map) : map;
  if (
    !parsed ||
    typeof parsed !== 'object' ||
    typeof (parsed as RawSourceMap).mappings !== 'string' ||
    !Array.isArray((parsed as RawSourceMap).sources)
  ) {
    throw new Error('not a source map with string mappings');
  }
  return parsed as RawSourceMap;
}

function lookup(line: SourceMapSegment[] | undefined, column: number): SourceMapSegment | null {
  if (!line || line.length === 0) return null;
  let low = 0;
  let high = line.length - 1;
  let found = -1;
  while (low <= high) {
    const mid = (low + high) >> 1;
    if (line[mid]![0] <= column) {
      found = mid;
      low = mid + 1;
    } else {
      high = mid - 1;
    }
  }
  return found === -1 ? null : line[found]!;
}

/** `ours` maps output -> the transform's input; `earlier` maps that input -> the original. */
export function composeSourceMaps(ours: RawSourceMap, earlier: RawSourceMap): RawSourceMap {
  const earlierLines = decode(earlier.mappings).map((line) =>
    [...line].sort((a, b) => a[0] - b[0])
  );
  const composed: SourceMapSegment[][] = decode(ours.mappings).map((line) => {
    const out: SourceMapSegment[] = [];
    for (const segment of line) {
      // An unmapped position stays an explicit unmapped segment; dropping it would
      // stretch the previous mapping across the gap.
      const traced = segment.length === 1 ? null : lookup(earlierLines[segment[2]], segment[3]);
      if (!traced || traced.length === 1) {
        out.push([segment[0]]);
        continue;
      }
      out.push(
        traced.length === 5
          ? [segment[0], traced[1], traced[2], traced[3], traced[4]]
          : [segment[0], traced[1], traced[2], traced[3]]
      );
    }
    return out;
  });
  const result: RawSourceMap = {
    version: 3,
    sources: [...earlier.sources],
    names: [...(earlier.names ?? [])],
    mappings: encode(composed),
  };
  if (earlier.sourceRoot) result.sourceRoot = earlier.sourceRoot;
  if (earlier.sourcesContent) result.sourcesContent = [...earlier.sourcesContent];
  if (ours.file) result.file = ours.file;
  return result;
}
