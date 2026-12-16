// Has a side effect, so only the pure annotation lets a minifier drop an unused call.
export function makeUnused(label: string) {
  globalThis.console.debug(label);
  return { label };
}
