/**
 * The source map an earlier build step left on a compiled file, found as Node finds it, so a
 * transform that changes the file can compose it. Shared by the load hook and the esbuild plugin.
 */
import { readFileSync } from 'node:fs';
import * as path from 'node:path';
import { fileURLToPath, pathToFileURL } from 'node:url';

import type { RawSourceMap } from './transform/source-map.js';

const DIRECTIVE_CANDIDATE = /[#@][ \t]*sourceMappingURL=/;
const DIRECTIVE = /^[#@][ \t]*sourceMappingURL=(\S+)$/;

/**
 * A cheap test for a possible `sourceMappingURL` directive: false means the text names no map.
 * Only real comment tokens count, so a true result still needs `earlierSourceMap`.
 */
export function mayReferenceSourceMap(text: string): boolean {
  return DIRECTIVE_CANDIDATE.test(text);
}

/**
 * The URL in the source's last `sourceMappingURL` comment, if any. Only real comment
 * tokens count, wherever they sit, so text inside a string or template never does.
 */
function sourceMappingUrl(comments: readonly { value: string }[]): string | null {
  const comment = lastSourceMappingComment(comments);
  return comment === null ? null : DIRECTIVE.exec(comment.value.trim())![1]!;
}

/** The source's last `sourceMappingURL` comment, the one Node reads. */
export function lastSourceMappingComment<C extends { value: string }>(
  comments: readonly C[]
): C | null {
  for (let i = comments.length - 1; i >= 0; i--) {
    if (DIRECTIVE.test(comments[i]!.value.trim())) return comments[i]!;
  }
  return null;
}

/**
 * An external map's `sources` resolve against the map's URL (after `sourceRoot` is
 * prefixed, as Node does); inline, they would resolve against the module's URL. So
 * before a map moves inline its sources become absolute URLs.
 */
function absoluteSources(mapText: string, mapUrl: URL): RawSourceMap | string {
  const map = JSON.parse(mapText) as { sources?: unknown; sourceRoot?: unknown };
  if (!map || typeof map !== 'object' || !Array.isArray(map.sources)) return mapText;
  const root = typeof map.sourceRoot === 'string' ? map.sourceRoot : '';
  // As Node's sourcesToAbsolute(): an absolute file path becomes a file URL (so `#`, `?`
  // and `%` stay part of the name); anything else resolves against the map's URL.
  map.sources = map.sources.map((source: unknown) => {
    if (typeof source !== 'string') return source;
    const joined = root + source;
    return path.isAbsolute(joined) ? pathToFileURL(joined).href : new URL(joined, mapUrl).href;
  });
  delete map.sourceRoot;
  return map as RawSourceMap;
}

/**
 * The source map an earlier step left for this module: inline as a `data:` URL, or a
 * file next to it. `undefined` when the source names none; `null` when it names one
 * that can't be read. `onMapFile` gets the path of a map file before it is read.
 */
export function earlierSourceMap(
  comments: readonly { value: string }[],
  moduleUrl: string,
  onMapFile?: (file: string) => void
): RawSourceMap | string | null | undefined {
  const reference = sourceMappingUrl(comments);
  if (reference === null) return undefined;
  try {
    if (reference.startsWith('data:')) {
      const comma = reference.indexOf(',');
      if (comma < 0) return null;
      const meta = reference.slice(5, comma);
      const payload = reference.slice(comma + 1);
      return meta.endsWith(';base64')
        ? Buffer.from(payload, 'base64').toString('utf8')
        : decodeURIComponent(payload);
    }
    const mapUrl = new URL(reference, moduleUrl);
    if (mapUrl.protocol !== 'file:') return null;
    const mapFile = fileURLToPath(mapUrl);
    onMapFile?.(mapFile);
    return absoluteSources(readFileSync(mapFile, 'utf8'), mapUrl);
  } catch {
    return null;
  }
}

export function inlineSourceMap(map: RawSourceMap): string {
  return `\n${sourceMapComment(map)}\n`;
}

/** The `sourceMappingURL` comment holding `map` inline. */
export function sourceMapComment(map: RawSourceMap): string {
  const encoded = Buffer.from(JSON.stringify(map), 'utf8').toString('base64');
  return `//# sourceMappingURL=data:application/json;charset=utf-8;base64,${encoded}`;
}
