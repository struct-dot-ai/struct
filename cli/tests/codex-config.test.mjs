/** Setting `[mcp_servers.struct]` in a Codex config.toml without disturbing the rest. */
import assert from 'node:assert/strict';
import { test } from 'node:test';

const { setMcpServerUrl, TomlError } = await import('../dist/config/codex-config.js');

const URL = 'https://public.example/mcp';
const TABLE = `[mcp_servers.struct]\nurl = "${URL}"\n`;
const set = (text) => setMcpServerUrl(text, 'struct', URL);

test('an empty or blank file gets just the table', () => {
  assert.deepEqual(set(''), { text: TABLE, changed: true, replaced: false });
  assert.equal(set('\n\n').text, `\n\n${TABLE}`);
  assert.equal(set('# only a comment').text, `# only a comment\n\n${TABLE}`);
});

test('strings, arrays and comments that look like tables are not tables', () => {
  const text = [
    'notes = """',
    '[mcp_servers.struct]',
    'url = "inside a string"',
    '"""',
    "raw = '''",
    '[mcp_servers.struct]',
    "'''",
    'list = [',
    '  "[mcp_servers.struct]", # a comment',
    '  { a = 1, b = [2, 3] },',
    ']',
    'when = 1979-05-27 07:32:00Z',
    'escaped = "a \\" [x] \\u00e9"',
    "literal = 'C:\\path'",
    'numbers = [1_000, -0.5e3, +inf, 0x1F, true]',
    '# [mcp_servers.struct]',
    '',
  ].join('\n');
  const { text: written, replaced } = set(text);
  assert.equal(replaced, false);
  assert.equal(written, `${text}\n${TABLE}`);
});

test('the entry is replaced in place, sub-tables included', () => {
  const text = [
    '[mcp_servers."struct" ] # old',
    "url = 'https://old.example/mcp'",
    'env_http_headers = { "X" = "Y" }',
    '[mcp_servers.other]',
    'url = "https://other.example/mcp"',
    '[mcp_servers.struct.env]',
    'TOKEN = """',
    'multi-line',
    '"""',
    '[tail]',
    'x = 1',
  ].join('\n');
  const { text: written, replaced } = set(text);
  assert.equal(replaced, true);
  assert.equal(
    written,
    [
      '[mcp_servers.struct]',
      `url = "${URL}"`,
      '[mcp_servers.other]',
      'url = "https://other.example/mcp"',
      '[tail]',
      'x = 1',
    ].join('\n')
  );
});

test('an entry that already has exactly the URL is unchanged, however it is quoted', () => {
  for (const text of [
    TABLE,
    `model = "x"\n\n[mcp_servers.struct]\nurl = '${URL}' # Struct\n\n[other]\n`,
    `[mcp_servers . "struct"]\n  url="${URL}"\n`,
    `[mcp_servers.struct]\nurl = """${URL}"""\n`,
    `[mcp_servers.struct]\nurl = '''${URL}'''\n`,
  ]) {
    assert.deepEqual(set(text), { text, changed: false, replaced: false });
  }
  // An extra key, a sub-table or another URL is replaced.
  for (const text of [
    `${TABLE}enabled = false\n`,
    `${TABLE}[mcp_servers.struct.http_headers]\nA = "b"\n`,
    `[mcp_servers.struct]\nurl = "https://old.example/mcp"\n`,
  ]) {
    assert.equal(set(text).text, TABLE);
  }
});

test('Windows line endings and a byte order mark are kept', () => {
  assert.equal(
    set('\uFEFFmodel = "x"\r\n').text,
    `\uFEFFmodel = "x"\r\n\r\n[mcp_servers.struct]\r\nurl = "${URL}"\r\n`
  );
});

test('malformed files and other forms of the entry are refused', () => {
  for (const text of [
    'a = "unterminated\n',
    'a = """never closed\n',
    'a = [1, 2\n',
    'a = { b = 1\n',
    '[table\n',
    'a = 1 b = 2\n',
    'a = bare\n',
    'just words\n',
    'a = "\\q"\n',
    'mcp_servers = {}\n',
    'mcp_servers.struct.url = "x"\n',
    '[mcp_servers]\nstruct = { url = "x" }\n',
    '[mcp_servers]\nstruct.url = "x"\n',
    '[[mcp_servers]]\nname = "x"\n',
    '[[mcp_servers.struct]]\nurl = "x"\n',
    // Well formed line by line, but not valid TOML.
    'model = "a"\nmodel = "b"\n',
    '[profiles]\nx = 1\n[profiles]\ny = 2\n',
    'model_context_window = 1oops\n',
    'a = 1e+-2\n',
    'a = 1e++2\n',
    'a = [1e--2]\n',
    'a = { value = 1e-+2 }\n',
    'when = 1979-13-45\n',
    'a.b = 1\na = 2\n',
    '[mcp_servers.struct]\nurl = "x"\n[mcp_servers.struct]\nurl = "y"\n',
    `${TABLE}url = "y"\n`,
  ]) {
    assert.throws(() => set(text), TomlError, JSON.stringify(text));
  }
  // Other servers defined these ways are fine.
  assert.equal(
    set('[mcp_servers]\nother = { url = "x" }\n').text,
    `[mcp_servers]\nother = { url = "x" }\n\n${TABLE}`
  );
});

test('parser tables preserve prototype-like keys and nested values through an edit', () => {
  const text = [
    '__proto__ = { untouched = true }',
    'constructor = { nested = [{ value = 42 }] }',
    '[mcp_servers.other]',
    'url = "https://other.example/mcp"',
    'headers = { constructor = "secret", __proto__ = "unchanged" }',
    '',
  ].join('\n');
  const edit = set(text);
  assert.equal(edit.text, `${text}\n${TABLE}`);
  assert.deepEqual(set(edit.text), { text: edit.text, changed: false, replaced: false });
  assert.equal(Object.prototype.untouched, undefined);
});
