/** Every transformed file carries this marker, so the load-time hook skips it. */
export const GUARD_MARKER = '/*struct-observations:guarded*/';

/** True when the source already went through the transform. */
export function isMarked(source: string): boolean {
  return source.includes(GUARD_MARKER);
}
