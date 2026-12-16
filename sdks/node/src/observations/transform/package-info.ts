/**
 * Which package a source file belongs to, for its Observation `target.module`
 * (package name plus the file's path inside the package).
 */
import { createHash } from 'node:crypto';
import { readFileSync, statSync } from 'node:fs';
import * as path from 'node:path';

export interface PackageLocation {
  packageName: string;
  /** The file's path inside its package, with `/` separators. */
  pathInPackage: string;
  /** The package.json the name came from (or the nearest one, for the fallback). */
  packageJsonPath: string;
  /**
   * Every package.json path the lookup checked, existing or not. A change to any
   * of them (a name edited, a manifest added or removed) can change the answer,
   * so a bundler should watch them all.
   */
  checked: string[];
}

interface PackageRoot {
  name: string;
  root: string;
  packageJsonPath: string;
}

/** What a checked manifest looked like: its size, modification time and inode, and content. */
interface Stamp {
  /** `size:mtimeNs:ino`, or 'missing'. */
  stat: string;
  /** The content's hash, or null when it can't be read. */
  content: string | null;
}

interface CachedLookup {
  root: PackageRoot | null;
  checked: string[];
  /** One stamp per checked path, in order. */
  stamps: Stamp[];
  /** When the stamps' content was last read (ms since the epoch, taken before reading). */
  readAt: number;
}

/**
 * Lookups keyed by directory. Each entry is revalidated with one `stat` per
 * checked manifest, so a renamed package or a manifest added on the way is seen
 * on the next lookup, including across webpack rebuilds in one process. A rewrite
 * of the same size within one tick of the file system's clock leaves the `stat`
 * unchanged, so a manifest modified within `RACY_MS` of when it was last read is
 * read again and compared by content.
 */
const cache = new Map<string, CachedLookup>();
/** At this many cached directories the whole cache is cleared before the next entry. */
export const CACHE_LIMIT = 10_000;

/** Wider than the coarsest file clock in use (FAT's 2 seconds) and clock skew between them. */
const RACY_MS = 3_000;

/** A file's size, modification time and inode, and its modification time in ms. */
function statOf(file: string): { stat: string; mtimeMs: number | null } {
  try {
    const stats = statSync(file, { bigint: true, throwIfNoEntry: false });
    if (!stats) return { stat: 'missing', mtimeMs: null };
    return {
      stat: `${stats.size}:${stats.mtimeNs}:${stats.ino}`,
      mtimeMs: Number(stats.mtimeNs / 1_000_000n),
    };
  } catch {
    return { stat: 'missing', mtimeMs: null };
  }
}

/** A manifest's text, or null when it can't be read. */
function readText(file: string): string | null {
  try {
    return readFileSync(file, 'utf8');
  } catch {
    return null;
  }
}

function contentOf(text: string | null): string | null {
  return text === null ? null : createHash('sha256').update(text).digest('base64');
}

/**
 * True when every checked manifest is as the lookup saw it. Its `readAt` moves forward when
 * content had to be compared, so a manifest stops being racy once its clock tick is past.
 */
function unchanged(lookup: CachedLookup): boolean {
  const now = Date.now();
  let compared = false;
  for (let i = 0; i < lookup.checked.length; i++) {
    const saved = lookup.stamps[i]!;
    const { stat, mtimeMs } = statOf(lookup.checked[i]!);
    if (stat !== saved.stat) return false;
    if (mtimeMs !== null && mtimeMs + RACY_MS >= lookup.readAt) {
      if (contentOf(readText(lookup.checked[i]!)) !== saved.content) return false;
      compared = true;
    }
  }
  if (compared) lookup.readAt = now;
  return true;
}

/** The manifest's package name, from the text read for its stamp. */
function readName(text: string | null): { exists: boolean; name: string | null } {
  if (text === null) return { exists: false, name: null };
  try {
    const parsed: unknown = JSON.parse(text);
    const name =
      parsed && typeof parsed === 'object' ? (parsed as { name?: unknown }).name : undefined;
    return { exists: true, name: typeof name === 'string' && name !== '' ? name : null };
  } catch {
    return { exists: true, name: null };
  }
}

/**
 * The nearest ancestor package.json with a `name` decides the package. Folders
 * often hold a nameless package.json (only `"type"`); those are passed over. When
 * no ancestor has a name, the nearest package.json's folder name stands in.
 */
function lookUp(directory: string): CachedLookup {
  const readAt = Date.now();
  const checked: string[] = [];
  const stamps: Stamp[] = [];
  let nearestUnnamed: string | null = null;
  let current = directory;
  let root: PackageRoot | null = null;
  for (;;) {
    const packageJsonPath = path.join(current, 'package.json');
    checked.push(packageJsonPath);
    // The stat comes before the read, so a write between them shows as a changed stat later.
    const { stat } = statOf(packageJsonPath);
    const text = readText(packageJsonPath);
    stamps.push({ stat, content: contentOf(text) });
    const { exists, name } = readName(text);
    if (name !== null) {
      root = { name, root: current, packageJsonPath };
      break;
    }
    if (exists && nearestUnnamed === null) nearestUnnamed = current;
    const parent = path.dirname(current);
    if (parent === current) break;
    current = parent;
  }
  if (root === null && nearestUnnamed !== null) {
    root = {
      name: path.basename(nearestUnnamed),
      root: nearestUnnamed,
      packageJsonPath: path.join(nearestUnnamed, 'package.json'),
    };
  }
  return { root, checked, stamps, readAt };
}

function packageRootFor(directory: string): CachedLookup {
  const cached = cache.get(directory);
  if (cached && unchanged(cached)) {
    return cached;
  }
  const fresh = lookUp(directory);
  if (cache.size >= CACHE_LIMIT) cache.clear();
  cache.set(directory, fresh);
  return fresh;
}

/**
 * The package a file belongs to, or null when no package.json sits above it.
 * `checked` lists every package.json path looked at either way, so a caller can
 * watch for one being added.
 */
export function lookUpPackage(filename: string): {
  location: PackageLocation | null;
  checked: string[];
} {
  const absolute = path.resolve(filename);
  const { root, checked } = packageRootFor(path.dirname(absolute));
  if (!root) return { location: null, checked: [...checked] };
  return {
    location: {
      packageName: root.name,
      pathInPackage: path.relative(root.root, absolute).split(path.sep).join('/'),
      packageJsonPath: root.packageJsonPath,
      checked: [...checked],
    },
    checked: [...checked],
  };
}

export function locatePackage(filename: string): PackageLocation | null {
  return lookUpPackage(filename).location;
}

/** For tests: forget cached package lookups. */
export function clearPackageCache(): void {
  cache.clear();
}
