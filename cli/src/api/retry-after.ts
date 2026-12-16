/**
 * Signup and feedback accept only safe unsigned delay-seconds. An absent or
 * non-digit header allows feedback's numeric body fallback. Keep existing API
 * calls' more permissive numeric conversion so their retry behavior is unchanged.
 */
export function retryAfterSeconds(
  header: unknown,
  options: { legacyNumeric?: boolean; fallback?: unknown } = {}
): number | undefined {
  if (options.legacyNumeric) {
    const seconds = Number(header);
    return Number.isInteger(seconds) && seconds >= 0 ? seconds : undefined;
  }
  const seconds = /^\d+$/.test(String(header)) ? Number(header) : options.fallback;
  return typeof seconds === 'number' && Number.isSafeInteger(seconds) && seconds >= 0
    ? seconds
    : undefined;
}
