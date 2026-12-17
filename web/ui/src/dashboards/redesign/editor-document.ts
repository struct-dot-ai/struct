/**
 * What the dashboard editor may open. The editor works on the document parsed from the
 * version's exact text and changes only layout fields; everything else is sent back as it was
 * read. So it refuses, in few words, a document whose numbers `JSON.parse` can't keep exactly
 * (integers beyond 2^53, digits beyond a double's) and one whose layout it can't represent.
 */
import type { DashboardV1, LayoutCell, LayoutRow } from '../dashboard-v1';
import { parseDashboard } from '../dashboard-view-state';

export type EditableDocument = { ok: true; document: DashboardV1 } | { ok: false; reason: string };

/** Why a document can't be changed here; callers say what was refused ("Can't arrange: …"). */
export const REFUSED = {
  unreadable: "this version can't be read",
  numbers: 'a number in it is too long to keep exactly',
  layout: "its layout has a form this page can't edit",
} as const;

const NUMBER = /-?(?:0|[1-9]\d*)(?:\.\d+)?(?:[eE][+-]?\d+)?/y;

type Decimal = { negative: boolean; digits: string; exponent: number };

/** A decimal literal as sign, significant digits and exponent, so `1.50`, `15e-1` and `1.5` match. */
function decimal(text: string): Decimal | null {
  const match = /^(-?)(\d+)(?:\.(\d+))?(?:[eE]([+-]?\d+))?$/.exec(text);
  if (!match) {
    return null;
  }
  const fraction = match[3] ?? '';
  const all = (match[2] + fraction).replace(/^0+/, '');
  if (all === '') {
    return { negative: false, digits: '0', exponent: 0 };
  }
  const digits = all.replace(/0+$/, '');
  return {
    negative: match[1] === '-',
    digits,
    exponent: Number(match[4] ?? '0') - fraction.length + (all.length - digits.length),
  };
}

/** True when `JSON.parse` keeps the literal's exact value: `1.0` and `1e2` do, 2^53 + 1 doesn't. */
export function numberSurvives(literal: string): boolean {
  const value = Number(literal);
  if (!Number.isFinite(value)) {
    return false;
  }
  const written = decimal(literal);
  const kept = decimal(String(value));
  return (
    written !== null &&
    kept !== null &&
    written.negative === kept.negative &&
    written.digits === kept.digits &&
    written.exponent === kept.exponent
  );
}

/** Every number literal of valid JSON text, outside strings, that `JSON.parse` would change. */
export function lostNumbers(text: string): string[] {
  const lost: string[] = [];
  let inString = false;
  for (let index = 0; index < text.length; index++) {
    const char = text[index];
    if (inString) {
      if (char === '\\') {
        index++;
      } else if (char === '"') {
        inString = false;
      }
    } else if (char === '"') {
      inString = true;
    } else if (char === '-' || (char >= '0' && char <= '9')) {
      NUMBER.lastIndex = index;
      const match = NUMBER.exec(text);
      if (match) {
        if (!numberSurvives(match[0])) {
          lost.push(match[0]);
        }
        index += match[0].length - 1;
      }
    }
  }
  return lost;
}

/** `key` is the record's own property (no prototype lookups). */
export const owns = (record: object, key: string) =>
  Object.prototype.hasOwnProperty.call(record, key);

const isRecord = (value: unknown): value is Record<string, unknown> =>
  typeof value === 'object' && value !== null && !Array.isArray(value);

const CELL = /^([^:]+)(?::([1-9]\d*))?$/;

/** The ids a cell places, or null when the editor can't represent it. */
function cellIds(cell: unknown): string[] | null {
  if (typeof cell === 'string') {
    const match = CELL.exec(cell);
    return match && (match[2] === undefined || Number.isSafeInteger(Number(match[2])))
      ? [match[1]]
      : null;
  }
  if (!isRecord(cell) || !Array.isArray(cell.stack)) {
    return null;
  }
  const { stack, share } = cell;
  const plain = stack.every((id) => typeof id === 'string' && id !== '' && !id.includes(':'));
  const shareOk = share === undefined || (Number.isSafeInteger(share) && (share as number) >= 1);
  return plain && shareOk && stack.length >= 2 && stack.length <= 4 ? (stack as string[]) : null;
}

function rowsIds(layout: unknown, placed: string[]): boolean {
  if (!Array.isArray(layout)) {
    return false;
  }
  return (layout as unknown[]).every((row) => {
    if (!Array.isArray(row) || row.length === 0 || row.length > 12) {
      return false;
    }
    return (row as LayoutRow).every((cell: LayoutCell) => {
      const ids = cellIds(cell);
      placed.push(...(ids ?? ['']));
      return ids !== null;
    });
  });
}

function sectionOk(section: unknown, placed: string[]): boolean {
  return (
    isRecord(section) &&
    typeof section.title === 'string' &&
    (section.collapsed === undefined || typeof section.collapsed === 'boolean') &&
    (section.repeat === undefined || isRecord(section.repeat)) &&
    rowsIds(section.layout, placed)
  );
}

/** A holder (the document or a tab) with exactly one of `layout` and `sections`. */
function holderOk(holder: Record<string, unknown>, placed: string[]): boolean {
  const hasLayout = holder.layout !== undefined;
  const hasSections = holder.sections !== undefined;
  if (hasLayout === hasSections) {
    return false;
  }
  if (hasLayout) {
    return rowsIds(holder.layout, placed);
  }
  return (
    Array.isArray(holder.sections) &&
    holder.sections.length > 0 &&
    (holder.sections as unknown[]).every((section) => sectionOk(section, placed))
  );
}

/** Why the editor can't represent this document's layout, or null when it can. */
export function layoutProblem(document: DashboardV1): string | null {
  const record = document as unknown as Record<string, unknown>;
  const placed: string[] = [];
  let ok: boolean;
  if (record.tabs !== undefined) {
    ok =
      record.layout === undefined &&
      record.sections === undefined &&
      Array.isArray(record.tabs) &&
      record.tabs.length > 0 &&
      (record.tabs as unknown[]).every(
        (tab) =>
          isRecord(tab) &&
          typeof tab.title === 'string' &&
          tab.tabs === undefined &&
          holderOk(tab, placed)
      );
  } else {
    ok = holderOk(record, placed);
  }
  const panels = Object.keys(document.panels);
  const once =
    new Set(placed).size === placed.length &&
    placed.length === panels.length &&
    placed.every((id) => owns(document.panels, id));
  return ok && once ? null : REFUSED.layout;
}

/** The document the editor may change, read from a version's exact text, or why it can't. */
export function readEditable(text: string): EditableDocument {
  let document: DashboardV1;
  try {
    document = parseDashboard(text);
  } catch {
    return { ok: false, reason: REFUSED.unreadable };
  }
  if (lostNumbers(text).length > 0) {
    return { ok: false, reason: REFUSED.numbers };
  }
  const problem = layoutProblem(document);
  return problem ? { ok: false, reason: problem } : { ok: true, document };
}

/** The text a save sends: the edited document, as the server writes a panel update. */
export function documentText(document: DashboardV1): string {
  return JSON.stringify(document, null, 2);
}

/**
 * `record` with `changes` applied in place: a changed key keeps its position, a new key goes
 * last, a key set to `undefined` is removed. Nothing else is touched.
 */
export function patch<T extends object>(record: T, changes: Record<string, unknown>): T {
  const entries: Array<[string, unknown]> = [];
  for (const [key, value] of Object.entries(record)) {
    if (!owns(changes, key)) {
      entries.push([key, value]);
    } else if (changes[key] !== undefined) {
      entries.push([key, changes[key]]);
    }
  }
  for (const [key, value] of Object.entries(changes)) {
    if (!owns(record, key) && value !== undefined) {
      entries.push([key, value]);
    }
  }
  return Object.fromEntries(entries) as T;
}

const LAYOUT_KEYS = new Set(['layout', 'sections', 'tabs']);

/** `record` with its layout field (`layout`, `sections` or `tabs`) replaced where it stood. */
export function withLayout<T extends object>(record: T, layout: Record<string, unknown>): T {
  const entries: Array<[string, unknown]> = [];
  let placed = false;
  for (const [key, value] of Object.entries(record)) {
    if (!LAYOUT_KEYS.has(key)) {
      entries.push([key, value]);
    } else if (!placed) {
      entries.push(...Object.entries(layout));
      placed = true;
    }
  }
  if (!placed) {
    entries.push(...Object.entries(layout));
  }
  return Object.fromEntries(entries) as T;
}
