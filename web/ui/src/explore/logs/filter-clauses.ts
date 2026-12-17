/** Whether the keyword at `at` stands alone: after a space or `)` and before a space or `(`. */
function standsAlone(text: string, at: number, length: number): boolean {
  const before = text[at - 1];
  const after = text[at + length];
  return (
    (before === undefined || /[\s)]/.test(before)) && (after === undefined || /[\s(]/.test(after))
  );
}

/**
 * A filter's top-level `AND` clauses (`AND`, `and` or `&&` outside quotes and brackets), each as
 * written, trimmed: `[]` for an empty filter, and null when a clause can't be taken out alone (an
 * `OR` or `||` at the top level binds looser than `AND`) or the text isn't balanced.
 */
export function topLevelClauses(text: string): string[] | null {
  const clauses: string[] = [];
  let depth = 0;
  let start = 0;
  for (let i = 0; i < text.length; i++) {
    const c = text[i];
    if (c === "'" || c === '"') {
      let closed = false;
      for (i++; i < text.length; i++) {
        if (text[i] === '\\') {
          i++;
        } else if (text[i] === c) {
          closed = true;
          break;
        }
      }
      if (!closed) {
        return null;
      }
    } else if (c === '(') {
      depth++;
    } else if (c === ')') {
      depth--;
      if (depth < 0) {
        return null;
      }
    } else if (depth === 0) {
      const rest = text.slice(i, i + 4);
      if (rest.startsWith('||') || (/^or/i.test(rest) && standsAlone(text, i, 2))) {
        return null;
      }
      let and = 0;
      if (rest.startsWith('&&')) {
        and = 2;
      } else if (/^and/i.test(rest) && standsAlone(text, i, 3)) {
        and = 3;
      }
      if (and) {
        clauses.push(text.slice(start, i));
        i += and - 1;
        start = i + 1;
      }
    }
  }
  if (depth !== 0) {
    return null;
  }
  clauses.push(text.slice(start));
  const trimmed = clauses.map((clause) => clause.trim());
  if (trimmed.length === 1 && !trimmed[0]) {
    return [];
  }
  return trimmed.every(Boolean) ? trimmed : null;
}

/** The filter without `clause`, one of its top-level `AND` clauses, or null when it isn't one. */
export function withoutClause(text: string, clause: string): string | null {
  return withoutClauses(text, (kept) => kept === clause);
}

/**
 * The filter without the top-level `AND` clauses `matches` picks, the others as written, or null
 * when none matches (or a top-level `OR` keeps any clause from coming out alone).
 */
export function withoutClauses(text: string, matches: (clause: string) => boolean): string | null {
  const clauses = topLevelClauses(text);
  if (!clauses?.some(matches)) {
    return null;
  }
  return clauses.filter((kept) => !matches(kept)).join(' AND ');
}

/** Whether `text` is one bracketed group, `(` … `)`, outside quotes. */
function bracketed(text: string): boolean {
  if (!text.startsWith('(') || !text.endsWith(')')) {
    return false;
  }
  let depth = 0;
  for (let i = 0; i < text.length; i++) {
    const c = text[i];
    if (c === "'" || c === '"') {
      for (i++; i < text.length && text[i] !== c; i++) {
        if (text[i] === '\\') {
          i++;
        }
      }
    } else if (c === '(') {
      depth++;
    } else if (c === ')' && --depth === 0 && i < text.length - 1) {
      return false;
    }
  }
  return depth === 0;
}

/**
 * An equality or inequality on one field: its value unquoted, and whether it was written as a
 * number (`= 17`) rather than quoted text (`= '17'`).
 */
export type Comparison = { key: string; op: '=' | '!='; value: string; number: boolean };

const COMPARISON =
  /^([^\s=!<>()'"]+)\s*(==|=|!=)\s*('(?:[^'\\]|\\.)*'|"(?:[^"\\]|\\.)*"|-?\d+(?:\.\d+)?)$/;

/**
 * A clause as `<key> <op> <value>` however the reader spelled it: `=` or `==`, single or double
 * quotes, any spacing, in brackets or not; a number unquoted. Null for any other clause.
 */
export function readComparison(clause: string): Comparison | null {
  let text = clause.trim();
  while (bracketed(text)) {
    text = text.slice(1, -1).trim();
  }
  const match = COMPARISON.exec(text);
  if (!match) {
    return null;
  }
  const [, key, op, written] = match;
  const quoted = written.startsWith("'") || written.startsWith('"');
  return {
    key,
    op: op === '!=' ? '!=' : '=',
    value: quoted ? written.slice(1, -1).replace(/\\(.)/g, '$1') : written,
    number: !quoted,
  };
}

/**
 * The numeric standard log fields, which Struct QL compares as numbers whether the value is quoted
 * or not (`services/conditions/fields.py`, kinds `number` and `time`).
 */
const NUMERIC_LOG_FIELDS = new Set(['severity_number', 'timestamp']);

/**
 * Whether two clauses compare the same field the same way with the same value, as Struct QL reads
 * them. A number and quoted text are different values: on an attribute `= 17` compares numbers, so
 * it also matches "17.0", while `= '17'` matches only "17". Only on a numeric standard field are
 * `= 17` and `= '17'` one comparison.
 */
export function sameComparison(a: string, b: string): boolean {
  const left = readComparison(a);
  const right = readComparison(b);
  if (!left || !right) {
    return false;
  }
  if (left.key !== right.key || left.op !== right.op) {
    return false;
  }
  if (NUMERIC_LOG_FIELDS.has(left.key)) {
    const number = Number(left.value);
    return left.value.trim() !== '' && right.value.trim() !== '' && number === Number(right.value);
  }
  return left.number === right.number && left.value === right.value;
}

/** A filter token: a word (a key, a bare value, a number or a keyword), quoted text or a symbol. */
type Token = { text: string; start: number; end: number; word: boolean };

/** What ends a word, as Struct QL's filter lexer reads one (`FREETEXT` in FilterQuery.g4). */
const WORD_END = /[\s'"=!<>(),[\]]/;

/** `text` in the tokens Struct QL's filter lexer reads (FilterQuery.g4). */
function filterTokens(text: string): Token[] {
  const tokens: Token[] = [];
  let i = 0;
  while (i < text.length) {
    const c = text[i];
    if (/\s/.test(c)) {
      i++;
      continue;
    }
    let end = i + 1;
    let word = false;
    if (c === "'" || c === '"') {
      while (end < text.length && text[end] !== c) {
        end += text[end] === '\\' ? 2 : 1;
      }
      end = Math.min(end + 1, text.length);
    } else if ('=!<>'.includes(c)) {
      end = /^(==|!=|<>|<=|>=)/.test(text.slice(i, i + 2)) ? i + 2 : i + 1;
    } else if (!'(),[]'.includes(c)) {
      word = true;
      for (;;) {
        while (end < text.length && !WORD_END.test(text[end])) {
          end++;
        }
        // A key may go on through `[]` or `[*]`: `proto.user_objects[].name`.
        const brackets = ['[]', '[*]'].find((written) => text.startsWith(written, end));
        if (!brackets) {
          break;
        }
        end += brackets.length;
      }
    }
    tokens.push({ text: text.slice(i, end), start: i, end, word });
    i = end;
  }
  return tokens;
}

/** The words after a key that make it a comparison's field: `key IN (…)`, `key EXISTS`. */
const COMPARISON_WORDS = new Set([
  'LIKE',
  'ILIKE',
  'BETWEEN',
  'IN',
  'EXIST',
  'EXISTS',
  'REGEXP',
  'CONTAIN',
  'CONTAINS',
]);
/** The functions whose first argument is a field: `has(key, 'value')`. */
const FIELD_FUNCTIONS = new Set(['HAS', 'HASTOKEN', 'HASANY', 'HASALL']);
const KEYWORDS = new Set([...COMPARISON_WORDS, 'AND', 'OR', 'NOT']);

/**
 * The words of `text` Struct QL reads as fields: the key of a comparison (`key = …`, `key != …`,
 * `key IN (…)`, `key NOT LIKE …`, `key EXISTS`) and the first argument of `has`, `hasToken`,
 * `hasAny` and `hasAll`. Every other word is a value (`tag = #template` compares `tag` with the
 * text `#template`, and so does `tag IN (#template)`) or, standing alone, text to search for.
 */
function fieldTokens(text: string): Token[] {
  const tokens = filterTokens(text);
  const upper = (token: Token | undefined) => (token?.word ? token.text.toUpperCase() : '');
  return tokens.filter((token, at) => {
    const next = tokens[at + 1];
    return (
      token.word &&
      !KEYWORDS.has(upper(token)) &&
      ((next !== undefined && !next.word && /^(==?|!=|<>|<=?|>=?)$/.test(next.text)) ||
        COMPARISON_WORDS.has(upper(next)) ||
        (upper(next) === 'NOT' && COMPARISON_WORDS.has(upper(tokens[at + 2]))) ||
        (tokens[at - 1]?.text === '(' && FIELD_FUNCTIONS.has(upper(tokens[at - 2]))))
    );
  });
}

/**
 * `text` with `key` written as `written` wherever Struct QL reads it as a field (`fieldTokens`);
 * values, quoted text and longer keys such as `attributes.#template` stay as written.
 */
export function renameKey(text: string, key: string, written: string): string {
  let out = '';
  let from = 0;
  for (const token of fieldTokens(text)) {
    if (token.text === key) {
      out += text.slice(from, token.start) + written;
      from = token.end;
    }
  }
  return out + text.slice(from);
}

/** Whether `text` names `key` as a field (`fieldTokens`). */
export function namesKey(text: string, key: string): boolean {
  return fieldTokens(text).some((token) => token.text === key);
}
