/**
 * A time-series group key's `label=value` pairs, unescaping the server's backslash, `|` and
 * `=` escapes; null when the key isn't in that form. Struct's shared reading.
 */
export { groupFields } from '../services/documents';
