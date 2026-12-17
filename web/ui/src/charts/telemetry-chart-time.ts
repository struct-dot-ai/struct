/** A step's length in seconds: `5m` is 300; NaN when it isn't a step. Struct's shared reading. */
export { durationSeconds } from '../services/documents';

export function epochMicros(value: string) {
  const match =
    /^(\d{4}-\d{2}-\d{2}T\d{2}:\d{2})(?::(\d{2})(?:\.(\d{1,9}))?)?(Z|[+-]\d{2}:\d{2})$/.exec(value);
  if (!match || value.startsWith('0000')) {
    return undefined;
  }
  const [, minute, second = '00', fraction = '', zone] = match;
  const local = `${minute}:${second}`;
  const utc = Date.parse(local + zone);
  const wall = Date.parse(`${local}Z`);
  if (
    !Number.isFinite(utc) ||
    !Number.isFinite(wall) ||
    new Date(wall).toISOString().slice(0, 19) !== local
  ) {
    return undefined;
  }
  return BigInt(utc) * 1000n + BigInt(fraction.slice(0, 6).padEnd(6, '0'));
}
