import type { RawRow } from '../../telemetry/explore-results';
import { readValue } from '../../telemetry/explore-results';

/** A log's time in the list and Nearby: the time of day in UTC, to the millisecond. */
export function clockTime(row: RawRow): string {
  const text = readValue(row.fields.timestamp).text;
  const at = Date.parse(text);
  return Number.isFinite(at) ? new Date(at).toISOString().slice(11, 23) : text;
}

/** ERROR and above read in the status red; every other level is ink, with its word. */
export function levelOf(row: RawRow): { word: string; error: boolean } {
  const word = readValue(row.fields.severity_text).text;
  // No severity number reads as none (not 0), so the level's word decides.
  const number = Number(readValue(row.fields.severity_number).text || Number.NaN);
  return {
    word: word || (Number.isFinite(number) && number > 0 ? String(number) : ''),
    error: Number.isFinite(number) ? number >= 17 : /^(error|fatal|critical)$/i.test(word),
  };
}
