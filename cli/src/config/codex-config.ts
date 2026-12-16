/**
 * Set one `[mcp_servers.<name>]` table in Codex's `config.toml` to `url = "<url>"`,
 * keeping every other byte (comments, formatting, other tables and keys) as it is.
 *
 * A real TOML parser (smol-toml) decides whether the file is valid, before and
 * after the edit, and confirms that the edit changed nothing but that entry. The
 * small scanner below only locates statements (table headers and key/values,
 * with strings, arrays and inline tables across lines) to find the byte ranges
 * to replace; it is not trusted to validate.
 */

import { isDeepStrictEqual } from 'util';
import { parse, TomlError as TomlParseError } from 'smol-toml';

export class TomlError extends Error {}

type TomlTable = Record<string, unknown>;

/**
 * Parse TOML, or throw `TomlError` saying where it is not valid. Never the parser's
 * message: it quotes the file, which may hold secrets (API keys, tokens).
 */
function parseToml(text: string): TomlTable {
  try {
    return parse(text) as TomlTable;
  } catch (error) {
    const where =
      error instanceof TomlParseError ? ` (line ${error.line}, column ${error.column})` : '';
    throw new TomlError(`is not valid TOML${where}`);
  }
}

/** The document without `mcp_servers.<name>` (nor an `mcp_servers` table it leaves empty). */
function withoutServer(document: TomlTable, name: string): TomlTable {
  const rest = { ...document };
  const servers = rest.mcp_servers;
  if (servers && typeof servers === 'object' && !Array.isArray(servers)) {
    const others: TomlTable = { ...(servers as TomlTable) };
    delete others[name];
    if (Object.keys(others).length > 0) {
      rest.mcp_servers = others;
    } else {
      delete rest.mcp_servers;
    }
  }
  return rest;
}

interface Statement {
  kind: 'table' | 'array-table' | 'keyval';
  /** Header path, or for a key/value the full path (enclosing table + key). */
  path: string[];
  /** The enclosing table's path (a header's own path). */
  table: string[];
  /** Offset of the start of the statement's line. */
  start: number;
  /** Offset just after the statement's line ending. */
  end: number;
}

const ESCAPES: Record<string, string> = {
  b: '\b',
  t: '\t',
  n: '\n',
  f: '\f',
  r: '\r',
  e: '\x1b',
  '"': '"',
  '\\': '\\',
};
const HEX_DIGITS: Record<string, number> = { x: 2, u: 4, U: 8 };
const BARE_KEY = /[A-Za-z0-9_-]+/y;
const SCALAR = /[0-9A-Za-z_:.+-]+/y;
const SCALAR_VALUE = /^(true|false|[+-]?(inf|nan)|[+-]?[0-9][0-9A-Za-z_:.+-]*)$/;

class Scanner {
  private i = 0;

  constructor(private readonly text: string) {}

  /** `message` is fixed text: never quote the file, which may hold secrets. */
  private fail(message: string, at = this.i): never {
    const line = this.text.slice(0, at).split('\n').length;
    throw new TomlError(`is not valid TOML (line ${line}: ${message})`);
  }

  private peek(offset = 0): string | undefined {
    return this.text[this.i + offset];
  }

  private skipSpaces(): void {
    while (this.peek() === ' ' || this.peek() === '\t') this.i++;
  }

  private skipComment(): void {
    if (this.peek() === '#') {
      while (this.i < this.text.length && this.peek() !== '\n') this.i++;
    }
  }

  /** Spaces, comments and line endings (between statements, and inside arrays). */
  private skipBlank(): void {
    for (;;) {
      this.skipSpaces();
      this.skipComment();
      if (this.peek() === '\n' || (this.peek() === '\r' && this.peek(1) === '\n')) {
        this.i += this.peek() === '\r' ? 2 : 1;
      } else {
        return;
      }
    }
  }

  /** The rest of a statement's line: spaces, an optional comment and the line ending. */
  private endOfLine(): number {
    this.skipSpaces();
    this.skipComment();
    if (this.peek() === '\r' && this.peek(1) === '\n') {
      this.i += 2;
    } else if (this.peek() === '\n') {
      this.i += 1;
    } else if (this.i < this.text.length) {
      this.fail('unexpected character'); // never quote the file: it may hold secrets
    }
    return this.i;
  }

  private expect(char: string): void {
    if (this.peek() !== char) {
      this.fail(`expected ${JSON.stringify(char)}`);
    }
    this.i++;
  }

  private match(pattern: RegExp): string {
    pattern.lastIndex = this.i;
    const found = pattern.exec(this.text)?.[0] ?? '';
    this.i += found.length;
    return found;
  }

  /** A dotted key, e.g. `mcp_servers . "struct"`. */
  private key(): string[] {
    const parts: string[] = [];
    for (;;) {
      this.skipSpaces();
      if (this.peek() === '"') {
        parts.push(this.basicString());
      } else if (this.peek() === "'") {
        parts.push(this.literalString());
      } else {
        const bare = this.match(BARE_KEY);
        if (!bare) this.fail('expected a key');
        parts.push(bare);
      }
      this.skipSpaces();
      if (this.peek() !== '.') return parts;
      this.i++;
    }
  }

  private basicString(): string {
    this.i++; // opening quote
    let out = '';
    for (;;) {
      const char = this.peek();
      if (char === undefined || char === '\n') this.fail('unterminated string');
      this.i++;
      if (char === '"') return out;
      if (char !== '\\') {
        out += char;
        continue;
      }
      const escape = this.peek() ?? '';
      this.i++;
      if (escape in ESCAPES) {
        out += ESCAPES[escape];
      } else if (escape in HEX_DIGITS) {
        const hex = this.text.slice(this.i, this.i + HEX_DIGITS[escape]);
        if (!/^[0-9A-Fa-f]+$/.test(hex) || hex.length !== HEX_DIGITS[escape]) {
          this.fail('invalid escape');
        }
        out += String.fromCodePoint(parseInt(hex, 16));
        this.i += hex.length;
      } else {
        this.fail('invalid escape');
      }
    }
  }

  private literalString(): string {
    const end = this.text.indexOf("'", this.i + 1);
    const newline = this.text.indexOf('\n', this.i + 1);
    if (end === -1 || (newline !== -1 && newline < end)) this.fail('unterminated string');
    const value = this.text.slice(this.i + 1, end);
    this.i = end + 1;
    return value;
  }

  private multilineString(delimiter: '"""' | "'''"): void {
    const start = this.i;
    this.i += 3;
    while (this.i < this.text.length) {
      if (delimiter === '"""' && this.peek() === '\\') {
        this.i += 2;
      } else if (this.text.startsWith(delimiter, this.i)) {
        this.i += 3;
        // Up to two more quotes belong to the string ("""a"""" ends in a quote).
        for (let extra = 0; extra < 2 && this.peek() === delimiter[0]; extra++) this.i++;
        return;
      } else {
        this.i++;
      }
    }
    this.fail('unterminated multi-line string', start);
  }

  /** Skip one value. */
  private value(): void {
    const char = this.peek();
    if (this.text.startsWith('"""', this.i)) {
      this.multilineString('"""');
    } else if (this.text.startsWith("'''", this.i)) {
      this.multilineString("'''");
    } else if (char === '"') {
      this.basicString();
    } else if (char === "'") {
      this.literalString();
    } else if (char === '[') {
      this.i++;
      for (;;) {
        this.skipBlank();
        if (this.peek() === ']') break;
        this.value();
        this.skipBlank();
        if (this.peek() !== ',') break;
        this.i++;
      }
      this.expect(']');
    } else if (char === '{') {
      this.i++;
      this.skipBlank();
      while (this.peek() !== '}') {
        this.key();
        this.expect('=');
        this.skipSpaces();
        this.value();
        this.skipBlank();
        if (this.peek() !== ',') break;
        this.i++;
        this.skipBlank();
      }
      this.expect('}');
    } else {
      const start = this.i;
      const scalar = this.match(SCALAR);
      if (!SCALAR_VALUE.test(scalar)) this.fail('expected a value', start);
      // A date-time may separate the date and the time with a space.
      if (/^\d{4}-\d{2}-\d{2}$/.test(scalar) && /^ \d{2}:/.test(this.text.slice(this.i))) {
        this.i++;
        this.match(SCALAR);
      }
    }
  }

  statements(): Statement[] {
    const statements: Statement[] = [];
    let table: string[] = [];
    for (;;) {
      this.skipBlank();
      if (this.i >= this.text.length) return statements;
      const start = this.text.lastIndexOf('\n', this.i - 1) + 1;
      if (this.peek() === '[') {
        const array = this.peek(1) === '[';
        this.i += array ? 2 : 1;
        const path = this.key();
        this.expect(']');
        if (array) this.expect(']');
        table = path;
        statements.push({
          kind: array ? 'array-table' : 'table',
          path,
          table: path,
          start,
          end: this.endOfLine(),
        });
      } else {
        const key = this.key();
        this.expect('=');
        this.skipSpaces();
        this.value();
        statements.push({
          kind: 'keyval',
          path: [...table, ...key],
          table,
          start,
          end: this.endOfLine(),
        });
      }
    }
  }
}

export interface McpServerEdit {
  /** The new file contents (the input when nothing changed). */
  text: string;
  changed: boolean;
  /** An existing entry for the server was replaced. */
  replaced: boolean;
}

/**
 * Make `[mcp_servers.<name>]` in a Codex config.toml exactly `url = "<url>"`,
 * replacing any earlier definition of that server (including its sub-tables)
 * where it was, or appending it. Throws `TomlError` for a file that is not
 * well formed or that defines the server in a way this cannot replace.
 */
export function setMcpServerUrl(input: string, name: string, url: string): McpServerEdit {
  const bom = input.startsWith('\uFEFF') ? '\uFEFF' : '';
  const text = input.slice(bom.length);
  const before = parseToml(text);
  const statements = new Scanner(text).statements();
  // smol-toml uses null-prototype tables. Parse the expected entry too so both
  // strict comparisons retain the parser's representation and security checks.
  const expectedServer = parseToml(`url = ${JSON.stringify(url)}`);
  const isServer = (path: string[]) => path[0] === 'mcp_servers' && path[1] === name;
  const line = (offset: number) => text.slice(0, offset).split('\n').length;

  // Ranges [start, end) of the server's tables: a header and its key/values. Comments
  // and blank lines after its last key stay in place (they may belong to the next table).
  const ranges: { start: number; end: number }[] = [];
  for (const statement of statements) {
    const { path } = statement;
    if (statement.kind === 'table' && isServer(path)) {
      ranges.push({ start: statement.start, end: statement.end });
    } else if (statement.kind === 'keyval' && isServer(statement.table)) {
      ranges[ranges.length - 1].end = statement.end;
    } else if (
      statement.kind !== 'table' &&
      path[0] === 'mcp_servers' &&
      (path.length === 1 || path[1] === name)
    ) {
      // `mcp_servers = {...}`, `struct.url = ...` under [mcp_servers], [[mcp_servers]], ...
      throw new TomlError(
        `defines mcp_servers.${name} in a form that cannot be updated automatically (line ${line(statement.start)})`
      );
    }
  }
  // Already exactly the URL, however it is written (any string form, spacing, comments).
  if (isDeepStrictEqual((before.mcp_servers as TomlTable | undefined)?.[name], expectedServer)) {
    return { text: input, changed: false, replaced: false };
  }

  const newline = text.includes('\r\n') ? '\r\n' : '\n';
  const table = `[mcp_servers.${name}]${newline}url = ${JSON.stringify(url)}${newline}`;
  let output: string;
  if (ranges.length > 0) {
    // A later table goes with the blank lines before it, so no gap is left behind.
    for (let index = 1; index < ranges.length; index++) {
      const gap = text.slice(ranges[index - 1].end, ranges[index].start);
      ranges[index].start -= /(?:^|\n)((?:[ \t]*\r?\n)*)$/.exec(gap)?.[1].length ?? 0;
    }
    output = text.slice(0, ranges[0].start) + table;
    ranges.forEach((range, index) => {
      output += text.slice(range.end, ranges[index + 1]?.start ?? text.length);
    });
  } else {
    output = text;
    if (output && !output.endsWith('\n')) output += newline;
    if (output.trim() && !/\n[ \t]*\r?\n$/.test(output)) output += newline;
    output += table;
  }

  // The result must be valid TOML in which only the one entry changed, to exactly the URL.
  const after = parseToml(output);
  const servers = after.mcp_servers as TomlTable | undefined;
  if (
    !isDeepStrictEqual(servers?.[name], expectedServer) ||
    !isDeepStrictEqual(withoutServer(after, name), withoutServer(before, name))
  ) {
    throw new TomlError('could not be updated safely');
  }
  return { text: bom + output, changed: true, replaced: ranges.length > 0 };
}
