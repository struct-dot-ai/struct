/**
 * The path-only test for files the transform never changes. It has no Babel imports, so the
 * load-time hook can rule files out on the app's thread without loading the transform.
 */
import type { UnchangedReason } from './transform.js';

export const SOURCE_EXTENSION = /\.([cm]?[jt]sx?)$/;
const DECLARATION_FILE = /\.d\.[cm]?ts$/;

/** Reasons the file's path alone rules it out, before parsing. */
export function pathExclusion(filename: string): UnchangedReason | null {
  const normalized = filename.replace(/\\/g, '/');
  const segments = normalized.split('/');
  if (segments.includes('node_modules')) return 'node_modules';
  if (segments.includes('.next')) return 'next_output';
  const base = segments[segments.length - 1] ?? '';
  if (segments.includes('__tests__') || /\.(test|spec)\./.test(base)) return 'test_file';
  if (DECLARATION_FILE.test(base)) return 'declaration_file';
  if (!SOURCE_EXTENSION.test(base)) return 'unsupported_extension';
  return null;
}
