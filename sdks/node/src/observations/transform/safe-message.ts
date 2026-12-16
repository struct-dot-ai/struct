/**
 * Turns any thrown value into a message without letting a hostile value escape:
 * an Error whose `message` getter throws, or an object whose string conversion
 * throws, yields a fallback instead.
 */
export const UNPRINTABLE = '(unprintable value)';

export function safeMessage(value: unknown): string {
  try {
    if (value instanceof Error) {
      const message: unknown = value.message;
      return typeof message === 'string' ? message : String(message);
    }
    return String(value);
  } catch {
    return UNPRINTABLE;
  }
}
